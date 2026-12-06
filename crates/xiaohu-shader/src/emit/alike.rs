//! What every lane of a console wave holds alike, and where the whole wave stands together.
//!
//! A console wave64 compute program run as two host waves of 32 is exact only if the two
//! halves agree on everything the console has once per wave: its scalar registers, and the way
//! it goes at every branch it takes as one. The halves can only give each other values where
//! both stand (a group barrier must be reached by every thread), so the lowering has to know
//!
//! - which blocks every lane of the console wave runs together ([`Alike::all`]): no branch at
//!   which lanes may part lies between the entry and the block;
//! - which values are the same in every lane of the console wave ([`Alike::holds`]): a scalar
//!   made of such values, a VGPR written lane by lane from them, a load at such an address, a
//!   join of them where the lanes arrive together, a value the halves exchange. The compiler
//!   keeps wave-uniform data in VGPRs and fetches it with `v_readfirstlane`; of such a value
//!   each lane's own copy is the first lane's, and nothing needs exchanging.
//!
//! The two depend on each other (a branch on values alike in every lane is taken by the whole
//! wave; a join is alike only where the lanes arrive together), so they are found together as
//! the greatest fixed point: everything is taken to be alike and the wave to stay together,
//! and whatever a rule does not carry is struck until nothing changes. That is sound because
//! each rule only relies on what happened earlier in the wave's run: the first instruction to
//! make two lanes differ, or the first branch at which lanes part, would have to be one whose
//! rule holds, with everything before it alike.
//!
//! Scalars count too. Structurisation gives every lane its own copy of the scalar registers,
//! and trusts a branch on SCC to go one way for the whole wave. That is not so for a scalar
//! joined behind a branch lanes take differently, or carried out of a loop lanes leave at
//! different rounds, or taken from one host wave only (a wave OR that steers a loop over own
//! bits): a branch on such a scalar counts as one at which lanes may part, so no barrier is
//! put behind it.
//!
//! Disabled by default during lowering (see `lower::branches_around_of`), kept callable
//! for unit tests.

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::{HashMap, HashSet};

use super::wave::{self, Shape};
use crate::gfx10::{Fields, Operand};
use crate::ir::{EXEC, Inst, Program, Reg, Value};
use crate::structure::{Atom, Bool, LaneExit, Structured};

/// A natural loop: its blocks, and its blocks that end in a branch with a way out.
struct Loop {
    header: usize,
    blocks: Vec<bool>,
    exits: Vec<usize>,
}

pub(super) struct Alike {
    /// Values (scalars, SCC, VGPR dwords) alike in every lane of the console wave where they
    /// are written.
    same: HashSet<Value>,
    /// Block writing each value (none: a program input).
    def: HashMap<Value, usize>,
    loops: Vec<Loop>,
    /// Per block: the loops it lies in.
    inside: Vec<Vec<usize>>,
    /// Per loop: every branch out of it is taken by the whole wave.
    left_together: Vec<bool>,
    /// Per block closed by a branch: the whole wave goes one way.
    pub together: Vec<bool>,
    /// Per branch block: the blocks only reached one way from it (its region).
    regions: Vec<(usize, Vec<bool>)>,
    /// Per block: every lane of the console wave that has not ended runs it together.
    pub all: Vec<bool>,
}

impl Alike {
    /// Whether `v` is the same in every lane of the console wave that reads it in block `at`.
    pub(super) fn holds(&self, v: Value, at: usize) -> bool {
        self.same.contains(&v) && self.one_round(v, at)
    }

    /// Whether the lanes in block `at` all hold `v` from the same round of every loop around
    /// its writer: `at` is in the loop, or the wave leaves the loop together.
    fn one_round(&self, v: Value, at: usize) -> bool {
        match self.def.get(&v) {
            None => true,
            Some(&d) => self.inside[d].iter().all(|&l| self.loops[l].blocks[at] || self.left_together[l]),
        }
    }

    /// The branches (by block) at which lanes may part whose regions hold a block of `needs`,
    /// or `None` if one of them is not a branch on a lane mask (the wave's decision is then
    /// not one the halves can vote on).
    #[allow(dead_code)]
    pub(super) fn branches_around(&self, st: &Structured, needs: &[usize]) -> Option<Vec<usize>> {
        let mut out = Vec::new();
        for (d, region) in &self.regions {
            if !self.together[*d] && needs.iter().any(|&b| region.get(b).copied().unwrap_or(false)) {
                // A branch on a scalar the lanes do not hold alike is not one the halves can
                // vote on: fail instead of silently leaving a divergent branch unwidened around
                // cross-lane / `split_lds` barriers.
                st.wave_any.get(*d).copied().flatten()?;
                out.push(*d);
            }
        }
        Some(out)
    }
}

/// The analysis of `p` as `st` structures it. `own_reads`: `v_readfirstlane` results that are
/// the lane's own value by another rule (a waterfall loop's descriptor dwords), which differ
/// from lane to lane. `None` with an indirect exit.
pub(super) fn find(p: &Program, st: &Structured, own_reads: &[Value]) -> Option<Alike> {
    let n = p.blocks.len();
    let regions = super::lower::branch_regions(st, true)?;
    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut index = vec![usize::MAX; n];
    for (k, &b) in order.iter().enumerate() {
        index[b] = k;
    }
    let idom = crate::ir::idoms(&p.blocks, &order, &index);
    let dominates = |a: usize, mut b: usize| loop {
        if a == b {
            break true;
        }
        let d = idom.get(b).copied().unwrap_or(usize::MAX);
        if d == b || d == usize::MAX {
            break false;
        }
        b = d;
    };
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };
    let reached = |b: usize| index[b] != usize::MAX;
    // ---- loops ----
    let mut loops: Vec<Loop> = Vec::new();
    for &h in &order {
        let mut work: Vec<usize> = p.blocks[h].preds.iter().copied().filter(|&q| reached(q) && dominates(h, q)).collect();
        if work.is_empty() {
            continue;
        }
        let mut blocks = vec![false; n];
        blocks[h] = true;
        while let Some(b) = work.pop() {
            if !blocks[b] {
                blocks[b] = true;
                work.extend(p.blocks[b].preds.iter().copied().filter(|&q| reached(q)));
            }
        }
        let exits = (0..n)
            .filter(|&b| blocks[b] && matches!(st.exits[b], LaneExit::Branch { .. }) && succ(b).iter().any(|&t| !blocks[t]))
            .collect();
        loops.push(Loop { header: h, blocks, exits });
    }
    let inside: Vec<Vec<usize>> = (0..n).map(|b| (0..loops.len()).filter(|&l| loops[l].blocks[b]).collect()).collect();
    // ---- the blocks between a join and its dominator ----
    // (from the dominator on without passing the join, and from which the join is reached
    // without passing the dominator: where the lanes arriving at the join may have parted)
    let between = |b: usize| -> Vec<usize> {
        let d = idom[b];
        if d == usize::MAX || d == b {
            return Vec::new();
        }
        let mut fwd = vec![false; n];
        let mut work = vec![d];
        while let Some(x) = work.pop() {
            if fwd[x] || x == b {
                continue;
            }
            fwd[x] = true;
            work.extend(succ(x));
        }
        let mut back = vec![false; n];
        let mut work: Vec<usize> = p.blocks[b].preds.clone();
        while let Some(x) = work.pop() {
            if back[x] || !reached(x) {
                continue;
            }
            back[x] = true;
            if x != d {
                work.extend(p.blocks[x].preds.iter().copied());
            }
        }
        (0..n).filter(|&x| fwd[x] && back[x]).collect()
    };
    let region_of: Vec<Option<usize>> = {
        let mut m = vec![None; n];
        for (idx, &(d, _)) in regions.iter().enumerate() {
            m[d] = Some(idx);
        }
        m
    };
    // Exact join-edge divergence filter: a branch `x` can send two lanes to join `b` via
    // different predecessors in `allowed` only if both arms of `x` reach at least one pred in
    // `allowed` before reconverging at a post-dominator of `x` (staying inside `x`'s region),
    // and the two arms together reach at least two distinct preds. Unrelated inner per-lane
    // branches that reconverge before `b` are excluded, preventing false scalar-branch
    // conservatism.
    let split_branches = |b: usize, candidates: &[usize], allowed: &[bool], restrict_in: Option<&[bool]>| -> Vec<usize> {
        let allowed_count = allowed.iter().filter(|&&v| v).count();
        if allowed_count <= 1 {
            return Vec::new();
        }
        let reach_arm = |x: usize, arm: usize, r_x: &[bool]| -> Vec<usize> {
            if arm == b {
                return if allowed[x] { vec![x] } else { Vec::new() };
            }
            if !r_x[arm] || restrict_in.is_some_and(|m| !m[arm]) {
                return Vec::new();
            }
            let mut seen = vec![false; n];
            let mut stack = vec![arm];
            let mut out = Vec::new();
            seen[arm] = true;
            while let Some(u) = stack.pop() {
                for s in succ(u) {
                    if s == b {
                        if allowed[u] && !out.contains(&u) {
                            out.push(u);
                        }
                    } else if r_x[s] && !seen[s] && restrict_in.is_none_or(|m| m[s]) {
                        seen[s] = true;
                        stack.push(s);
                    }
                }
            }
            out
        };
        let mut out = Vec::new();
        for &x in candidates {
            let LaneExit::Branch { taken, not_taken, .. } = st.exits[x] else {
                continue;
            };
            let Some(ri) = region_of[x] else {
                continue;
            };
            let r_x = &regions[ri].1;
            let t = reach_arm(x, taken, r_x);
            if t.is_empty() {
                continue;
            }
            let f = reach_arm(x, not_taken, r_x);
            if f.is_empty() {
                continue;
            }
            if t.len() == 1 && f.len() == 1 && t[0] == f[0] {
                continue;
            }
            out.push(x);
        }
        out
    };
    let mut join_outer: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut join_inner: HashMap<usize, Vec<usize>> = HashMap::new();
    for b in (0..n).filter(|&b| reached(b) && !p.blocks[b].phis.is_empty()) {
        let lp = loops.iter().position(|l| l.header == b);
        let btw = between(b);
        match lp {
            Some(l) => {
                let lo = &loops[l];
                let mut entry_preds = vec![false; n];
                let mut latch_preds = vec![false; n];
                for &q in &p.blocks[b].preds {
                    if !reached(q) {
                        continue;
                    }
                    if dominates(b, q) {
                        latch_preds[q] = true;
                    } else {
                        entry_preds[q] = true;
                    }
                }
                let outer_cands: Vec<usize> = btw.into_iter().filter(|&x| !lo.blocks[x]).collect();
                let inner_cands: Vec<usize> = (0..n).filter(|&x| lo.blocks[x]).collect();
                join_outer.insert(b, split_branches(b, &outer_cands, &entry_preds, None));
                join_inner.insert(b, split_branches(b, &inner_cands, &latch_preds, Some(&lo.blocks)));
            }
            None => {
                let mut all_preds = vec![false; n];
                for &q in &p.blocks[b].preds {
                    if reached(q) {
                        all_preds[q] = true;
                    }
                }
                join_outer.insert(b, split_branches(b, &btw, &all_preds, None));
            }
        }
    }
    // ---- everything alike until a rule says otherwise ----
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let mut def: HashMap<Value, usize> = HashMap::new();
    let mut same: HashSet<Value> = HashSet::new();
    for &(reg, v) in &p.inputs {
        // (the wave's scalars on entry; not the lanes' thread ids)
        if matches!(reg, Reg::S(c) if c != EXEC && c != EXEC + 1) {
            same.insert(v);
        }
    }
    let sections: Vec<HashMap<usize, wave::Section>> = (0..n).map(|b| wave::sections(p, b)).collect();
    for (b, block) in p.blocks.iter().enumerate() {
        for phi in &block.phis {
            def.insert(phi.value, b);
            if reached(b) && !matches!(phi.reg, Reg::S(c) if c == EXEC || c == EXEC + 1) && !is_mask(phi.value) {
                same.insert(phi.value);
            }
        }
        for inst in &block.insts {
            for &(reg, w) in &inst.writes {
                def.insert(w, b);
                // A lane mask is no number. One a compare wrote stands for the lanes' own bits
                // of the compare (`Atom::Lane`), alike when what it compares is.
                let compare = matches!(inst.fields, Fields::Valu(_)) && matches!(reg, Reg::S(_)) && is_mask(w);
                if reached(b) && (compare || !is_mask(w)) && !matches!(reg, Reg::S(c) if c == EXEC || c == EXEC + 1) {
                    same.insert(w);
                }
            }
        }
    }
    let mut a = Alike {
        same,
        def,
        left_together: vec![true; loops.len()],
        loops,
        inside,
        together: vec![true; n],
        regions,
        all: vec![true; n],
    };
    loop {
        // the branches the whole wave takes one way, and where it stands together
        let bool_alike = |a: &Alike, b: Bool, at: usize| {
            st.bools.support(b).iter().all(|atom| match *atom {
                Atom::Uniform(v) | Atom::Lane(v) => a.holds(v, at),
                _ => false,
            })
        };
        let together: Vec<bool> = (0..n)
            .map(|b| match st.exits[b] {
                LaneExit::Branch { when, .. } => st.wide.contains(&b) || bool_alike(&a, when, b),
                _ => true,
            })
            .collect();
        a.together = together;
        a.left_together = a.loops.iter().map(|l| l.exits.iter().all(|&e| a.together[e])).collect();
        let mut all = vec![true; n];
        for (d, region) in &a.regions {
            if !a.together[*d] {
                for b in (0..n).filter(|&b| region[b]) {
                    all[b] = false;
                }
            }
        }
        a.all = all;
        let mut struck: Vec<Value> = Vec::new();
        for &b in &order {
            let block = &p.blocks[b];
            // joins: every lane arrives by the same edge, with a value alike on it
            if !block.phis.is_empty() {
                let outer = join_outer[&b].iter().all(|&x| a.together[x]);
                let inner = join_inner.get(&b).is_none_or(|xs| xs.iter().all(|&x| a.together[x]));
                let arrive = inner && outer;
                for phi in &block.phis {
                    if !a.same.contains(&phi.value) {
                        continue;
                    }
                    let ok = arrive
                        && block.preds.iter().zip(&phi.args).all(|(&q, &arg)| !reached(q) || a.holds(arg, q));
                    if !ok {
                        struck.push(phi.value);
                    }
                }
            }
            for (i, inst) in block.insts.iter().enumerate() {
                if !inst.writes.iter().any(|w| a.same.contains(&w.1)) {
                    continue;
                }
                // inside a whole-wave section: by what the simulation found the value to be
                if let Some((_, sec)) = sections[b].iter().find(|(s, sec)| i > **s && i < sec.end) {
                    for &(_, w) in &inst.writes {
                        let ok = match sec.shapes.get(&w) {
                            Some(&Shape::K(_)) => true,
                            Some(&Shape::Value(v)) => a.holds(v, b),
                            // a reduction over the wave: the halves exchange it where both stand
                            Some(&Shape::Active(..) | &Shape::ActiveF64(..)) => a.all[b],
                            _ => false,
                        };
                        if !ok && a.same.contains(&w) {
                            struck.push(w);
                        }
                    }
                    continue;
                }
                let (numbers, bits) = rule(p, st, &a, b, i, inst, own_reads, &bool_alike);
                for &(reg, w) in &inst.writes {
                    let compare = matches!(inst.fields, Fields::Valu(_)) && matches!(reg, Reg::S(_)) && is_mask(w);
                    let ok = if compare { bits } else { numbers };
                    if !ok && a.same.contains(&w) {
                        struck.push(w);
                    }
                }
            }
        }
        if struck.is_empty() {
            return Some(a);
        }
        for v in struck {
            a.same.remove(&v);
        }
    }
}

/// Whether instruction `i` of block `b` writes numbers alike in every lane of the console
/// wave, and (a compare, a carry) lane bits alike in every lane, given what is alike so far.
#[allow(clippy::too_many_arguments)]
fn rule(
    p: &Program,
    st: &Structured,
    a: &Alike,
    b: usize,
    i: usize,
    inst: &Inst,
    own_reads: &[Value],
    bool_alike: &dyn Fn(&Alike, Bool, usize) -> bool,
) -> (bool, bool) {
    let name = inst.name();
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let exec = |r: Reg| matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1);
    // a lane mask as an operand: every lane's bit of it alike
    let mask_alike = |v: Value| {
        let lo = st.highs.get(&v).copied().unwrap_or(v);
        st.masks.get(&lo).is_some_and(|&m| bool_alike(a, m, b))
    };
    // Every register the instruction reads as an operand (not EXEC, which masks it, nor the
    // old value of a VGPR it purely overwrites), INCLUDING read-modify-write destinations
    // (`v_fmac_*`, `v_mac_*`, `v_dot*c_*`, 16-bit partial writes that preserve the other half,
    // and `_d16`/`_d16_hi` partial loads).
    let operands = || {
        let mut regs = super::made::operands(p, inst);
        match &inst.fields {
            Fields::Valu(v)
                if (super::made::partial(name) || v.opsel >> 3 & 1 != 0)
                    && let Some(Operand::Vector { reg, dwords }) = v.dst =>
            {
                for k in 0..dwords {
                    regs.push(Reg::V(reg + k));
                }
            }
            Fields::Buffer {
                data: Some(Operand::Vector { reg, dwords }),
                ..
            } if name.ends_with("_d16") || name.ends_with("_d16_hi") => {
                for k in 0..*dwords {
                    regs.push(Reg::V(reg + k));
                }
            }
            Fields::Image {
                data: Operand::Vector { reg, dwords },
                ..
            } if name.ends_with("_d16_hi") => {
                for k in 0..*dwords {
                    regs.push(Reg::V(reg + k));
                }
            }
            _ => {}
        }
        inst.reads.iter().filter(|r| regs.contains(&r.0) && !exec(r.0)).all(|&(reg, x)| match reg {
            Reg::S(_) if is_mask(x) => mask_alike(x),
            _ => a.holds(x, b),
        })
    };
    // lanes outside EXEC keep the old value: alike only if every lane is outside or none is,
    // and the old value is alike too
    let guard = || match st.guards[b][i] {
        None => true,
        Some(g) => {
            bool_alike(a, g, b)
                && inst.writes.iter().filter(|w| matches!(w.0, Reg::V(_))).all(|w| inst.read(w.0).is_none_or(|old| a.holds(old, b)))
        }
    };
    match &inst.fields {
        Fields::Sop { .. } => {
            let masky = inst.writes.iter().any(|&(r, w)| matches!(r, Reg::S(_)) && (is_mask(w) || exec(r)));
            if masky {
                // SCC of a mask operation as data is "some lane of the wave has it": the halves
                // exchange it where both stand
                (a.all[b], false)
            } else if super::lower::reads_mask_as_data(st, inst) {
                // a ballot: the halves exchange it where the mask is written, if both stand
                // there
                let ok = inst.reads.iter().all(|&(reg, x)| {
                    if exec(reg) || is_mask(x) {
                        let lo = st.highs.get(&x).copied().unwrap_or(x);
                        a.def.get(&lo).is_none_or(|&d| a.all[d])
                    } else {
                        a.holds(x, b)
                    }
                });
                (ok, false)
            } else {
                (inst.reads.iter().all(|&(_, x)| a.holds(x, b)), false)
            }
        }
        Fields::Smem { .. } => (inst.reads.iter().all(|&(_, x)| a.holds(x, b)), false),
        Fields::Valu(v) => {
            match name {
                "v_readfirstlane_b32" => {
                    if inst.writes.iter().any(|w| own_reads.contains(&w.1)) {
                        return (false, false);
                    }
                    // of a value alike in every lane, the lane's own; else the halves
                    // exchange the first lane's where both stand
                    let src = match v.src.first() {
                        Some(&Operand::Vector { reg, .. }) => inst.read(Reg::V(reg)),
                        _ => None,
                    };
                    return (src.is_some_and(|x| a.holds(x, b)) || a.all[b], false);
                }
                // the lane that holds it gives it to both halves where both stand
                "v_readlane_b32" => return (a.all[b], false),
                _ => {}
            }
            if v.dpp.is_some()
                || v.sdwa.is_some()
                || name.starts_with("v_mbcnt")
                || name.starts_with("v_cmpx")
                || name.contains("lane")
                || name.starts_with("v_movrel")
                || name.starts_with("v_swap")
                || name.starts_with("v_interp")
            {
                return (false, false);
            }
            // (EXEC named as a source — or `execz` const 252 — is a lane mask read lane by lane)
            if v.src.iter().any(|o| {
                matches!(*o, Operand::Scalar { code, .. } if code == EXEC || code == EXEC + 1)
                    || *o == Operand::Const(252)
            }) {
                return (false, false);
            }
            let ops = operands();
            (ops && guard(), ops)
        }
        // a load at an address alike in every lane reads one value
        Fields::Buffer { .. } if name.starts_with("buffer_load_") => (operands() && guard(), false),
        Fields::Image { .. }
            if name.starts_with("image_load") || name.starts_with("image_sample") || name.starts_with("image_gather") =>
        {
            (operands() && guard(), false)
        }
        _ => (false, false),
    }
}
