//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//! - [`FIXED`]: a read of a buffer the program cannot change gives the
//!   result of the same read in a block above it (one every path to it has
//!   run), as a value without an effect does: in a program that stores to
//!   no buffer, every buffer read; in any program, the reads of the host's
//!   own tables (the lists of view slots, the views' shifts and strides).
//!   The handles and bounds made from a slot so read are then one value
//!   for [`REUSE`]. A read whose first place is inside a branch or a loop
//!   stays there. Not by the view's kind alone: a program can hold a
//!   writable view of memory its read-only views lie in (one of the whole
//!   graphics heap, where its constants are).
//! - [`LICM`]: pure, non-trapping loop-invariant instructions — including
//!   constant-index `dx.op.cbufferLoadLegacy` calls whose handle and row index
//!   are loop-invariant (`XIAOHU_LICM_CBUF` / `VICTORY_LICM_CBUF`, default ON)
//!   — are hoisted out of natural loops to their dominating preheader
//!   (splitting a conditional entry edge lazily when needed).
//!
//! Which passes run is `emit::shader_opt()` (`XIAOHU_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::hash::{Hash, Hasher};

use super::{
    Attr, Bin, Cast, Const, Func, FxHashMap, FxHasher, Inst, MdDef, Module, Op, Term, Ty, TypeDef,
    V, for_each_operand, pred, successors,
};
use crate::emit::shader::{ROOT_CBV_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES};
use crate::fx::FxMap;

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub const LOADS: u32 = 16;
/// One read for one place of a buffer the program cannot change, over the
/// blocks above it.
pub const FIXED: u32 = 64;
/// Pure loop-invariant code motion (including constant-index `cbufferLoadLegacy`
/// hoisting) to dominating loop preheaders.
pub const LICM: u32 = 128;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | FIXED | LICM;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST;

/// [`Module::heap_index_kinds`]: the index of a heap handle that is not marked non-uniform.
const UNIFORM_INDEX: u8 = 1;
/// [`Module::heap_index_kinds`]: the index of a heap handle marked non-uniform.
const NON_UNIFORM_INDEX: u8 = 2;

/// Pure parser for [`licm_cbuf`]: default `1` (hoist loop-invariant
/// constant-index `dx.op.cbufferLoadLegacy` calls, including from conditional
/// blocks inside loops); `0`/`off`/`false` disables; `2` also allows
/// conditional descriptor handle hoisting. Checks `XIAOHU_LICM_CBUF` before
/// `VICTORY_LICM_CBUF`.
fn parse_licm_cbuf(
    xiaohu: Option<&std::ffi::OsStr>,
    victory: Option<&std::ffi::OsStr>,
) -> u32 {
    let Some(raw) = xiaohu.or(victory).and_then(|s| s.to_str()) else {
        return 1;
    };
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "0" | "off" | "false" => 0,
        "1" | "on" | "true" => 1,
        _ => trimmed.parse::<u32>().unwrap_or(1),
    }
}

#[cfg(test)]
thread_local! {
    static TEST_LICM_CBUF: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

/// `XIAOHU_LICM_CBUF` / `VICTORY_LICM_CBUF`: controls hoisting of
/// loop-invariant constant-index `dx.op.cbufferLoadLegacy` calls (`1` by
/// default; `0`/`off`/`false` disables for A/B benchmarking; `2` also allows
/// conditional descriptor handle hoisting).
fn licm_cbuf() -> u32 {
    #[cfg(test)]
    if let Some(level) = TEST_LICM_CBUF.get() {
        return level;
    }
    static LEVEL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        parse_licm_cbuf(
            std::env::var_os("XIAOHU_LICM_CBUF").as_deref(),
            std::env::var_os("VICTORY_LICM_CBUF").as_deref(),
        )
    })
}

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
    /// Inline ray tracing (`RayQuery`, DXR 1.1).
    pub raytracing_tier_1_1: bool,
}

/// Precomputed per-function facts hoisted across optimisation rounds.
struct FuncInfo {
    effects: Vec<Effect>,
    buf_writes: Vec<bool>,
    buf_loads: Vec<bool>,
    annotate_fn: Option<u32>,
    binding_fn: Option<u32>,
}

impl FuncInfo {
    fn of(m: &Module) -> Self {
        let mut effects = Vec::with_capacity(m.funcs.len());
        let mut buf_writes = Vec::with_capacity(m.funcs.len());
        let mut buf_loads = Vec::with_capacity(m.funcs.len());
        let mut annotate_fn = None;
        let mut binding_fn = None;
        for (idx, f) in m.funcs.iter().enumerate() {
            effects.push(effect(f));
            let name = f.name.as_str();
            let short = name.strip_prefix("dx.op.").unwrap_or(name);
            buf_writes.push(
                short.starts_with("bufferStore")
                    || short.starts_with("rawBufferStore")
                    || short.starts_with("atomic"),
            );
            buf_loads.push(short.starts_with("rawBufferLoad") || short.starts_with("bufferLoad"));
            if name == "dx.op.annotateHandle" {
                annotate_fn = Some(idx as u32);
            } else if name == "dx.op.createHandleFromBinding" {
                binding_fn = Some(idx as u32);
            }
        }
        Self {
            effects,
            buf_writes,
            buf_loads,
            annotate_fn,
            binding_fn,
        }
    }
}

const EMPTY_SLOT: u32 = u32::MAX;

/// Result of looking up (and inserting on miss) an instruction in [`InstSet`].
#[derive(Debug)]
enum Lookup {
    /// Identical earlier instruction already present in the set.
    Hit(V),
    /// Newly inserted with this hash (pass `(hash, inst_idx)` to [`InstSet::remove`]).
    Inserted(u64),
    /// Instruction kind is not value-numbered (Phi, Store, AtomicRmw, CmpXchg).
    Unkeyable,
}

/// Open-addressed hash set of instruction indices (`u32`) keyed by structural
/// value-numbering equality over `insts` and `types`, with backward-shift
/// deletion (zero tombstones, zero `Key`/`Vec<V>` heap allocations).
#[derive(Default)]
struct InstSet {
    slots: Vec<(u64, u32)>,
    len: usize,
}

#[inline]
fn inst_key_hash(insts: &[Inst], types: &[TypeDef], i: u32) -> Option<u64> {
    let inst = &insts[i as usize];
    let mut h = FxHasher::default();
    match &inst.op {
        Op::Bin(op, a, b) => {
            // Integer sums, products and bit operations whichever way round;
            // float ones as written (which NaN an operation of two NaNs gives
            // is the hardware's choice by operand).
            let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[inst.ty.0 as usize], TypeDef::Int(_));
            let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
            h.add(0);
            h.add(u64::from(*op as u8));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Cast(op, v) => {
            h.add(1);
            h.add(u64::from(*op as u8));
            h.add(u64::from(inst.ty.0));
            v.hash(&mut h);
        }
        Op::Cmp(p, a, b) => {
            h.add(2);
            h.add(u64::from(*p));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Select(c, t, f) => {
            h.add(3);
            c.hash(&mut h);
            t.hash(&mut h);
            f.hash(&mut h);
        }
        Op::Extract(a, n) => {
            h.add(4);
            a.hash(&mut h);
            h.add(u64::from(*n));
        }
        Op::Call(f, args) => {
            h.add(5);
            h.add(u64::from(*f));
            h.add(args.len() as u64);
            for a in args {
                a.hash(&mut h);
            }
        }
        Op::Gep(ty, p, idx) => {
            h.add(6);
            h.add(u64::from(ty.0));
            p.hash(&mut h);
            h.add(idx.len() as u64);
            for x in idx {
                x.hash(&mut h);
            }
        }
        Op::Load(p) => {
            h.add(7);
            p.hash(&mut h);
        }
        _ => return None,
    }
    Some(h.finish())
}

#[inline]
fn inst_key_eq(insts: &[Inst], types: &[TypeDef], a_idx: u32, b_idx: u32) -> bool {
    let ia = &insts[a_idx as usize];
    let ib = &insts[b_idx as usize];
    match (&ia.op, &ib.op) {
        (Op::Bin(op1, x1, y1), Op::Bin(op2, x2, y2)) => {
            if op1 != op2 {
                return false;
            }
            let c1 = matches!(op1, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[ia.ty.0 as usize], TypeDef::Int(_));
            let c2 = matches!(op2, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[ib.ty.0 as usize], TypeDef::Int(_));
            let (x1, y1) = if c1 && y1 < x1 { (*y1, *x1) } else { (*x1, *y1) };
            let (x2, y2) = if c2 && y2 < x2 { (*y2, *x2) } else { (*x2, *y2) };
            x1 == x2 && y1 == y2
        }
        (Op::Cast(op1, v1), Op::Cast(op2, v2)) => op1 == op2 && ia.ty == ib.ty && v1 == v2,
        (Op::Cmp(p1, x1, y1), Op::Cmp(p2, x2, y2)) => p1 == p2 && x1 == x2 && y1 == y2,
        (Op::Select(c1, t1, f1), Op::Select(c2, t2, f2)) => c1 == c2 && t1 == t2 && f1 == f2,
        (Op::Extract(x1, n1), Op::Extract(x2, n2)) => x1 == x2 && n1 == n2,
        (Op::Call(f1, args1), Op::Call(f2, args2)) => f1 == f2 && args1 == args2,
        (Op::Gep(ty1, p1, idx1), Op::Gep(ty2, p2, idx2)) => {
            ty1 == ty2 && p1 == p2 && idx1 == idx2
        }
        (Op::Load(p1), Op::Load(p2)) => p1 == p2,
        _ => false,
    }
}

impl InstSet {
    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(16);
        let mask = new_cap - 1;
        let mut next = vec![(0u64, EMPTY_SLOT); new_cap];
        for &(h, cur) in &self.slots {
            if cur == EMPTY_SLOT {
                continue;
            }
            let mut idx = (h as usize) & mask;
            while next[idx].1 != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            next[idx] = (h, cur);
        }
        self.slots = next;
    }

    fn get_or_insert(&mut self, insts: &[Inst], types: &[TypeDef], i: u32) -> Lookup {
        let Some(hash) = inst_key_hash(insts, types, i) else {
            return Lookup::Unkeyable;
        };
        if !self.slots.is_empty() {
            let mask = self.slots.len() - 1;
            let mut idx = (hash as usize) & mask;
            loop {
                let (h, cur) = self.slots[idx];
                if cur == EMPTY_SLOT {
                    if (self.len + 1) * 10 < self.slots.len() * 7 {
                        self.slots[idx] = (hash, i);
                        self.len += 1;
                        return Lookup::Inserted(hash);
                    }
                    break;
                }
                if h == hash && inst_key_eq(insts, types, cur, i) {
                    return Lookup::Hit(V::Inst(cur));
                }
                idx = (idx + 1) & mask;
            }
        }
        self.grow();
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        while self.slots[idx].1 != EMPTY_SLOT {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = (hash, i);
        self.len += 1;
        Lookup::Inserted(hash)
    }

    fn remove(&mut self, hash: u64, i: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let cur = self.slots[idx].1;
            debug_assert_ne!(cur, EMPTY_SLOT, "InstSet::remove of absent entry");
            if cur == EMPTY_SLOT {
                return;
            }
            if cur == i {
                break;
            }
            idx = (idx + 1) & mask;
        }
        let mut hole = idx;
        let mut next = (hole + 1) & mask;
        loop {
            let (h, cur) = self.slots[next];
            if cur == EMPTY_SLOT {
                break;
            }
            let ideal = (h as usize) & mask;
            let dist_hole = hole.wrapping_sub(ideal) & mask;
            let dist_next = next.wrapping_sub(ideal) & mask;
            if dist_hole < dist_next {
                self.slots[hole] = (h, cur);
                hole = next;
            }
            next = (next + 1) & mask;
        }
        self.slots[hole] = (0, EMPTY_SLOT);
        self.len -= 1;
    }

    #[inline]
    fn clear(&mut self) {
        if self.len > 0 {
            self.slots.fill((0, EMPTY_SLOT));
            self.len = 0;
        }
    }
}

/// Precomputed per-function category for [`Module::usage`].
#[derive(Clone, Copy)]
enum UsageCall {
    Other,
    Wave,
    Heap,
    Atomic64,
    TypedLoad,
    RayQuery,
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
    /// Immediate dominator per block (`usize::MAX` if unreachable; `0` for entry).
    idom: Vec<usize>,
}

/// Whether block `a` dominates block `b` in the dominator tree `idom`.
fn dominates(idom: &[usize], a: usize, b: usize) -> bool {
    if a >= idom.len() || b >= idom.len() || idom[a] == usize::MAX || idom[b] == usize::MAX {
        return false;
    }
    let mut cur = b;
    loop {
        if cur == a {
            return true;
        }
        if cur == 0 {
            return false;
        }
        cur = idom[cur];
    }
}

/// A natural loop identified by its header and reachable member blocks.
struct NaturalLoop {
    header: usize,
    in_loop: Vec<bool>,
    size: usize,
}

/// Whether an `Effect::Writes` call may alter active lanes (such as
/// `dx.op.discard`) or have unrecognised control effects, ending the
/// `guaranteed` execution prefix of a loop entry chain.
fn stops_guaranteed(f: &Func) -> bool {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    !(name.starts_with("storeOutput")
        || name.starts_with("storePatchConstant")
        || name.starts_with("emitIndices")
        || name.starts_with("setMeshOutputCounts")
        || name.starts_with("bufferStore")
        || name.starts_with("rawBufferStore")
        || name.starts_with("textureStore")
        || name.starts_with("atomic")
        || name == "barrier"
        || name.starts_with("rayQuery_"))
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there
/// (direct-indexed by instruction ID: `0 = unknown, 1 = false, 2 = true`), and
/// comparisons (by their operands) with a known outcome, backed by flat undo
/// stacks to avoid per-block heap allocations during the dominator-tree walk.
struct Facts {
    bits: Vec<u8>,
    bits_undo: Vec<u32>,
    compares: FxHashMap<(u8, V, V), bool>,
    compares_undo: Vec<(u8, V, V)>,
}

impl Facts {
    fn new(num_insts: usize) -> Self {
        Self {
            bits: vec![0; num_insts],
            bits_undo: Vec::new(),
            compares: FxHashMap::default(),
            compares_undo: Vec::new(),
        }
    }
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        let run_merge = passes & (FOLD | REUSE | FACTS | LOADS | FIXED) != 0;
        let run_licm = passes & LICM != 0;
        let run_dead = passes & DEAD != 0;
        if !run_merge && !run_licm && !run_dead {
            return;
        }
        let info = FuncInfo::of(self);
        if (run_merge || run_licm) && !self.blocks.is_empty() {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), a branch
            // that goes one way leaves blocks with one way in, and LICM
            // exposes hoisted values to REUSE/FOLD outside the loop.
            let mut tree = Some(self.dominator_tree());
            for _ in 0..4 {
                let mut changed = false;
                if run_merge {
                    let t = tree.get_or_insert_with(|| self.dominator_tree());
                    changed |= self.merge(passes, &info, t);
                    if passes & FOLD != 0 && self.prune() {
                        changed = true;
                        tree = None;
                    }
                }
                if run_licm {
                    let t = tree.get_or_insert_with(|| self.dominator_tree());
                    let (hoisted, split) = self.licm(&info.effects, t);
                    if hoisted {
                        changed = true;
                    }
                    if split {
                        tree = None;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        if run_dead {
            self.drop_dead(&info.effects);
        }
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
            idom,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits[i as usize] != 0 {
            return;
        }
        facts.bits[i as usize] = if holds { 2 } else { 1 };
        facts.bits_undo.push(i);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, depth - 1);
                self.learn(b, true, facts, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, depth - 1);
                self.learn(b, false, facts, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, depth - 1);
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    facts.compares_undo.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The value of a 32-bit float constant, given directly, as a bitcast of a
    /// 32-bit integer constant, or via exact unary `-0.0 - k` / `FAbs(k)`.
    pub(crate) fn float_k(&self, v: V) -> Option<f32> {
        self.float_k_in(v, 4)
    }

    fn float_k_in(&self, v: V, depth: u32) -> Option<f32> {
        match v {
            V::Const(i) => match &self.consts.get(i as usize)?.1 {
                Const::Float(bits) => Some(f32::from_bits(*bits)),
                _ => None,
            },
            V::Inst(i) => {
                let depth = depth.checked_sub(1)?;
                let inst = self.insts.get(i as usize)?;
                if self.types.get(inst.ty.0 as usize) != Some(&TypeDef::Float) {
                    return None;
                }
                match &inst.op {
                    Op::Cast(Cast::Bitcast, x) => {
                        if let Some((bits, k)) = self.int_k(*x) {
                            (bits == 32).then_some(f32::from_bits(k as u32))
                        } else if let V::Inst(j) = *x
                            && let Some(inner) = self.insts.get(j as usize)
                            && let Op::Cast(Cast::Bitcast, y) = inner.op
                            && self.type_of(y) == inst.ty
                        {
                            self.float_k_in(y, depth)
                        } else {
                            None
                        }
                    }
                    Op::Bin(Bin::Sub, z, x) => {
                        let zk = self.float_k_in(*z, depth)?;
                        if zk.to_bits() == 0x8000_0000 {
                            let xk = self.float_k_in(*x, depth)?;
                            Some(f32::from_bits(xk.to_bits() ^ 0x8000_0000))
                        } else {
                            None
                        }
                    }
                    Op::Call(_, args)
                        if args.len() == 2
                            && self.int_k(args[0]).is_some_and(|(_, c)| c == 6) =>
                    {
                        let xk = self.float_k_in(args[1], depth)?;
                        Some(f32::from_bits(xk.to_bits() & 0x7FFF_FFFF))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// For a 32-bit float that is provably finite (never Inf or NaN) for every
    /// input: an upper bound `b` on `log2(|v|)` such that `|v| <= 2^b`.
    pub(crate) fn bounded(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(k) = self.float_k(v) {
            return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(i) = v else { return None };
        let inst = self.insts.get(i as usize)?;
        if self.types.get(inst.ty.0 as usize) != Some(&TypeDef::Float) {
            return None;
        }
        let depth = depth.checked_sub(1)?;
        let of = |x: V| self.bounded(x, depth);
        // Stay below 2^126 so rounding cannot overflow to Inf (f32 max > 2^127).
        let held = |b: f32| (b < 126.0).then_some(b);
        match &inst.op {
            Op::Cast(Cast::UiToFp | Cast::SiToFp, x) => {
                let bits = self.int_bits(self.type_of(*x))?;
                (bits <= 64).then_some(bits as f32)
            }
            Op::Cast(Cast::Bitcast, x) => match *x {
                V::Inst(j) => match self.insts.get(j as usize)?.op {
                    Op::Cast(Cast::Bitcast, y) if self.type_of(y) == inst.ty => of(y),
                    _ => None,
                },
                _ => None,
            },
            Op::Bin(Bin::Mul, a, b) => held(of(*a)? + of(*b)?),
            Op::Bin(Bin::Add | Bin::Sub, a, b) => held(of(*a)?.max(of(*b)?) + 1.0),
            Op::Select(_, a, b) => Some(of(*a)?.max(of(*b)?)),
            Op::Call(_, args) => {
                let (_, code) = self.int_k(*args.first()?)?;
                match (code, &args[1..]) {
                    // Saturate clamps NaN/±Inf to [0, 1].
                    (7, [_]) => Some(0.0),
                    // FAbs preserves magnitude bound.
                    (6, [x]) => of(*x),
                    // Frc / Cos / Sin of a finite value lie in [-1, 1].
                    (22 | 12 | 13, [x]) => of(*x).map(|_| 0.0),
                    // Rounding modes increase magnitude by at most 1.0.
                    (26..=29, [x]) => held(of(*x)?.max(0.0) + 1.0),
                    // FMax (35) / FMin (36): both operands bounded, or a clamp
                    // `FMin(k_hi, FMax(k_lo, x))` (or reversed) with two finite
                    // constants (DXIL FMin/FMax pick the finite operand on NaN).
                    (35 | 36, [a, b]) => match (of(*a), of(*b)) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        _ => {
                            let other = if code == 35 { 36 } else { 35 };
                            let (inner, k) = if self.float_k(*b).is_some() {
                                (*a, *b)
                            } else {
                                (*b, *a)
                            };
                            let kb = self.float_k(k).and_then(|_| of(k))?;
                            let V::Inst(j) = inner else { return None };
                            let inner_inst = self.insts.get(j as usize)?;
                            if self.types.get(inner_inst.ty.0 as usize) != Some(&TypeDef::Float) {
                                return None;
                            }
                            let Op::Call(_, inner_args) = &inner_inst.op else {
                                return None;
                            };
                            if inner_args.len() != 3 {
                                return None;
                            }
                            let (_, inner_code) = self.int_k(*inner_args.first()?)?;
                            if inner_code != other {
                                return None;
                            }
                            let low = inner_args[1..]
                                .iter()
                                .find(|x| self.float_k(**x).is_some_and(f32::is_finite))?;
                            Some(kb.max(of(*low)?))
                        }
                    },
                    // FMad: a * b + c.
                    (46, [a, b, c]) => held((of(*a)? + of(*b)?).max(of(*c)?) + 1.0),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    _ => None,
                }
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) =
                    (&self.consts[x as usize].1, &self.consts[y as usize].1)
                else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                // or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    return Some(x);
                }
                None
            }
            Op::Select(c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                let mut inner = false;
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1)
                    && self.int_k(t).is_some_and(|k| k.1 == 1)
                    && self.int_k(f).is_some_and(|k| k.1 == 0)
                {
                    return Some(c);
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        let V::Const(c) = x else { return None };
                        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
                        match self.consts[c as usize].1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    /// Whether the program holds a store to a buffer or an atomic (texture
    /// stores change no buffer).
    fn stores_to_buffers(&self, buf_writes: &[bool]) -> bool {
        if !buf_writes.iter().any(|&s| s) {
            return false;
        }
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            matches!(self.insts[i as usize].op, Op::Call(f, _) if buf_writes[f as usize])
        })
    }

    /// [`FIXED`]: whether `i` reads a buffer the program cannot change:
    /// any buffer read where the program stores to none (`every`), else a
    /// read of one of the host's own tables, which no view of the title's
    /// lies in.
    fn fixed_read(&self, info: &FuncInfo, i: u32, every: bool) -> bool {
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        if !info.buf_loads[*f as usize] {
            return false;
        }
        if every {
            return true;
        }
        let call = |v: V, want: Option<u32>| -> Option<&[V]> {
            let want = want?;
            let V::Inst(a) = v else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            (*f == want).then_some(&args[..])
        };
        // The handle's binding: (first, last, space, class), class 0 an SRV.
        let binding = || -> Option<bool> {
            let annotated = call(*args.get(1)?, info.annotate_fn)?;
            let made = call(*annotated.get(1)?, info.binding_fn)?;
            let V::Const(bind) = *made.get(1)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
                return None;
            };
            let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
                Const::Int(x) => Some(x as u64 & 0xffff_ffff),
                _ => None,
            };
            let tables = [SLOT_TABLES, SLOT_SHIFTS, SLOT_STRIDES].map(u64::from);
            Some(tables.contains(&field(0)?) && field(2)? == u64::from(ROOT_CBV_SPACE) && field(3)? == 0)
        };
        binding().unwrap_or(false)
    }

    /// Per instruction: how the handles `createHandleFromHeap` makes with it as their index
    /// take it, [`UNIFORM_INDEX`] and [`NON_UNIFORM_INDEX`] (0: none does).
    ///
    /// A buffer's size query gets a handle of its own with a non-uniform index (the lowering's
    /// `size_view_handle`: AMD's `amdxc64` crashes with a null read at 0x8 when a `getDimensions`
    /// shares a uniform heap handle with the buffer's loads). Its index is computed apart from
    /// the loads' handle's, the same way: one value for both, after a merge of the two, crashes
    /// the same compiler again (`amdxc64.dll+0x861b9f`). [`Self::merge`] keeps two such indices
    /// apart when [`crate::emit::amd_heap_index_split`] is active.
    fn heap_index_kinds(&self) -> Vec<u8> {
        let mut kinds = vec![0u8; self.insts.len()];
        for inst in &self.insts {
            let Op::Call(f, args) = &inst.op else { continue };
            if !self.funcs[*f as usize].name.starts_with("dx.op.createHandleFromHeap") {
                continue;
            }
            // (opcode, index, samplerHeap, nonUniformIndex)
            let (Some(&V::Inst(index)), Some(&flag)) = (args.get(1), args.get(3)) else {
                continue;
            };
            kinds[index as usize] |= match self.int_k(flag) {
                Some((_, 0)) => UNIFORM_INDEX,
                _ => NON_UNIFORM_INDEX,
            };
        }
        kinds
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`FIXED`]: one walk over the
    /// dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32, info: &FuncInfo, tree: &Tree) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let split_heap = crate::emit::amd_heap_index_split();
        let mut index_kinds = if split_heap {
            self.heap_index_kinds()
        } else {
            Vec::new()
        };
        // Two values that index handles of different kinds stay two (see
        // `heap_index_kinds`); a merge makes the kept one index both kinds.
        let kinds_apart = |kinds: &[u8], i: u32, first: V| {
            if kinds.is_empty() {
                return false;
            }
            let V::Inst(f) = first else { return false };
            let (a, b) = (kinds[i as usize], kinds[f as usize]);
            a != 0 && b != 0 && a != b
        };
        // A value kept apart from the first of its key (by kind, above) is the
        // first of its own kind for that key: later equal values of that kind
        // merge into it rather than each staying apart.
        let mut alt_known: FxHashMap<(u32, u8), u32> = FxHashMap::default();
        let mut alt_known_undo: Vec<(u32, u8)> = Vec::new();
        let mut alt_read: FxHashMap<(u32, u8), u32> = FxHashMap::default();
        let mut alt_joins: FxHashMap<(u32, u8), u32> = FxHashMap::default();
        let fixed = (passes & FIXED != 0).then(|| !self.stores_to_buffers(&info.buf_writes));
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known = InstSet::default();
        let mut known_undo: Vec<(u64, u32)> = Vec::new();
        // The reads of the block being walked since its last store.
        let mut read = InstSet::default();
        let mut facts = Facts::new(self.insts.len());
        let mut joins: FxHashMap<Vec<(usize, V)>, V> = FxHashMap::default();
        let mut phi_key: Vec<(usize, V)> = Vec::new();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(usize, usize, usize, usize),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(known_mark, bits_mark, cmp_mark, alt_mark) => {
                    for (hash, idx) in known_undo.drain(known_mark..).rev() {
                        known.remove(hash, idx);
                    }
                    for key in alt_known_undo.drain(alt_mark..) {
                        alt_known.remove(&key);
                    }
                    for idx in facts.bits_undo.drain(bits_mark..) {
                        facts.bits[idx as usize] = 0;
                    }
                    for k in facts.compares_undo.drain(cmp_mark..) {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let known_mark = known_undo.len();
            let bits_mark = facts.bits_undo.len();
            let cmp_mark = facts.compares_undo.len();
            let alt_mark = alt_known_undo.len();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, 8);
            }
            let has_bits = !facts.bits_undo.is_empty();
            let known_bit = |facts_bits: &[u8], v: V| match v {
                V::Inst(idx) => match facts_bits[idx as usize] {
                    2 => yes,
                    1 => no,
                    _ => v,
                },
                _ => v,
            };
            read.clear();
            alt_read.clear();
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                joins.clear();
                alt_joins.clear();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    phi_key.clear();
                    phi_key.extend(incoming.iter().map(|&(v, from)| (from, resolve(&repl, v))));
                    phi_key.sort_unstable();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    phi_key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&phi_key) {
                        Some(&first) if !kinds_apart(&index_kinds, p, first) => {
                            if !index_kinds.is_empty()
                                && let V::Inst(f) = first
                            {
                                index_kinds[f as usize] |= index_kinds[p as usize];
                            }
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        Some(&first) => {
                            // Apart by kind: the first of this kind, if any.
                            let V::Inst(f) = first else { unreachable!() };
                            let slot = (f, index_kinds[p as usize]);
                            match alt_joins.get(&slot) {
                                Some(&r) => {
                                    repl[p as usize] = Some(V::Inst(r));
                                    changed = true;
                                }
                                None => {
                                    alt_joins.insert(slot, p);
                                }
                            }
                        }
                        None => {
                            joins.insert(phi_key.clone(), V::Inst(p));
                        }
                    }
                }
            }
            let mut body = std::mem::take(&mut self.blocks[b].body);
            let mut write = 0;
            for read_idx in 0..body.len() {
                let i = body[read_idx];
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    if !has_bits {
                        return v;
                    }
                    let bit = known_bit(&facts.bits, v);
                    changed |= bit != v;
                    bit
                });
                if !facts.compares.is_empty()
                    && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(&info.effects, i);
                let unchanging = match class {
                    Effect::Pure => passes & REUSE != 0,
                    Effect::Reads => fixed.is_some_and(|every| self.fixed_read(info, i, every)),
                    _ => false,
                };
                if unchanging {
                    match known.get_or_insert(&self.insts, &self.types, i) {
                        Lookup::Hit(first) if !kinds_apart(&index_kinds, i, first) => {
                            if !index_kinds.is_empty()
                                && let V::Inst(f) = first
                            {
                                index_kinds[f as usize] |= index_kinds[i as usize];
                            }
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        Lookup::Hit(first) => {
                            // Apart by kind: the first of this kind, if any.
                            let V::Inst(f) = first else { unreachable!() };
                            let slot = (f, index_kinds[i as usize]);
                            if let Some(&r) = alt_known.get(&slot) {
                                repl[i as usize] = Some(V::Inst(r));
                                changed = true;
                                continue;
                            }
                            alt_known.insert(slot, i);
                            alt_known_undo.push(slot);
                        }
                        Lookup::Inserted(hash) => known_undo.push((hash, i)),
                        Lookup::Unkeyable => {}
                    }
                }
                // Reads of memory, and wave operations (the same lanes run
                // the whole block): the block's own earlier one.
                if passes & LOADS != 0
                    && matches!(class, Effect::Reads | Effect::Lanes)
                    && let Lookup::Hit(first) = read.get_or_insert(&self.insts, &self.types, i)
                {
                    if !kinds_apart(&index_kinds, i, first) {
                        if !index_kinds.is_empty()
                            && let V::Inst(f) = first
                        {
                            index_kinds[f as usize] |= index_kinds[i as usize];
                        }
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    // Apart by kind: the first of this kind, if any.
                    let V::Inst(f) = first else { unreachable!() };
                    let slot = (f, index_kinds[i as usize]);
                    if let Some(&r) = alt_read.get(&slot) {
                        repl[i as usize] = Some(V::Inst(r));
                        changed = true;
                        continue;
                    }
                    alt_read.insert(slot, i);
                }
                if class == Effect::Writes {
                    read.clear();
                    alt_read.clear();
                }
                body[write] = i;
                write += 1;
            }
            body.truncate(write);
            self.blocks[b].body = body;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = resolve(&repl, c);
                let c = if has_bits { known_bit(&facts.bits, c) } else { c };
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(known_mark, bits_mark, cmp_mark, alt_mark));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// Whether a `dx.op.*` name is a pure value-only math intrinsic safe to
    /// execute speculatively (never accesses descriptors, resources, inputs,
    /// or memory, and never traps on any bit pattern).
    fn is_speculatable_pure_call(name: &str) -> bool {
        let base = name.split('.').next().unwrap_or(name);
        matches!(
            base,
            "unary"
                | "unaryBits"
                | "binary"
                | "tertiary"
                | "quaternary"
                | "isSpecialFloat"
                | "legacyF16ToF32"
                | "legacyF32ToF16"
                | "makeDouble"
                | "splitDouble"
                | "dot2"
                | "dot3"
                | "dot4"
        )
    }

    /// Whether `ptr` is a provably in-bounds constant-index GEP into an
    /// immutable constant global array whose element type matches `load_ty`.
    fn is_in_bounds_const_global_ptr(&self, ptr: V, load_ty: Ty) -> bool {
        let V::Inst(g) = ptr else { return false };
        let Op::Gep(_, V::Global(gid), idx) = &self.insts[g as usize].op else {
            return false;
        };
        let global = &self.globals[*gid as usize];
        if global.init.is_none() {
            return false;
        }
        let TypeDef::Array(len, elem_ty) = self.types[global.ty.0 as usize] else {
            return false;
        };
        if elem_ty != load_ty || idx.len() != 2 {
            return false;
        }
        let Some((_, 0)) = self.int_k(idx[0]) else {
            return false;
        };
        let Some((bits, k)) = self.int_k(idx[1]) else {
            return false;
        };
        let s = signed(bits, k);
        s >= 0 && (s as u64) < u64::from(len)
    }

    /// Whether instruction `i` inside a loop is pure, non-trapping, and safe to
    /// hoist to the loop preheader (`guaranteed`: `i` executes on every entry
    /// to the loop with the exact same active lanes as the preheader, before
    /// any `dx.op.discard` or unknown side-effecting call).
    fn can_hoist(&self, effects: &[Effect], i: u32, guaranteed: bool) -> bool {
        let inst = &self.insts[i as usize];
        if self.is_void(inst.ty) {
            return false;
        }
        match &inst.op {
            Op::Bin(Bin::UDiv | Bin::URem, _, rhs) => {
                self.int_k(*rhs).is_some_and(|(_, k)| k != 0)
            }
            Op::Bin(Bin::SDiv, _, rhs) => self
                .int_k(*rhs)
                .is_some_and(|(bits, k)| k != 0 && signed(bits, k) != -1),
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => true,
            Op::Load(p) => {
                self.class(effects, i) == Effect::Pure
                    && (guaranteed || self.is_in_bounds_const_global_ptr(*p, inst.ty))
            }
            Op::Call(f, args) => {
                if effects[*f as usize] != Effect::Pure {
                    return false;
                }
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("cbufferLoadLegacy") {
                    let level = licm_cbuf();
                    if level == 0 {
                        return false;
                    }
                    // A constant-index constant buffer row reads identically in
                    // every lane and cannot fault, so it may hoist out of
                    // conditional blocks inside loops too.
                    return guaranteed || args.get(2).is_some_and(|&ix| self.int_k(ix).is_some());
                }
                if guaranteed {
                    return true;
                }
                if Self::is_speculatable_pure_call(name) {
                    return true;
                }
                licm_cbuf() >= 2
                    && matches!(
                        name,
                        "createHandleFromHeap" | "createHandleFromBinding" | "annotateHandle"
                    )
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) | Op::Phi(_) => false,
        }
    }

    /// Whether every operand of instruction `i` is defined outside the loop
    /// `in_loop` and dominates `dom_target`.
    fn operands_invariant(
        &self,
        i: u32,
        in_loop: &[bool],
        def_block: &[usize],
        idom: &[usize],
        dom_target: usize,
    ) -> bool {
        let mut ok = true;
        for_each_operand(&self.insts[i as usize].op, |v| {
            if let V::Inst(op) = v {
                let b = def_block[op as usize];
                if b == usize::MAX || in_loop[b] || !dominates(idom, b, dom_target) {
                    ok = false;
                }
            }
        });
        ok
    }

    /// Splits conditional entry edge `entry_pred -> header` into
    /// `entry_pred -> ph -> header`, updating header phis, `tree`, and outer
    /// loop memberships.
    fn split_preheader(
        &mut self,
        entry_pred: usize,
        header: usize,
        tree: &mut Tree,
        loops: &mut [NaturalLoop],
        cur_idx: usize,
    ) -> usize {
        let ph = self.new_block();
        self.blocks[ph].term = Some(Term::Br(header));
        match self.blocks[entry_pred].term {
            Some(Term::CondBr(c, t, f)) => {
                let t = if t == header { ph } else { t };
                let f = if f == header { ph } else { f };
                self.blocks[entry_pred].term = Some(Term::CondBr(c, t, f));
            }
            _ => unreachable!("split_preheader called on non-CondBr predecessor"),
        }
        for n in 0..self.blocks[header].phis.len() {
            let p = self.blocks[header].phis[n];
            if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                for (_, from) in incoming {
                    if *from == entry_pred {
                        *from = ph;
                    }
                }
            }
        }
        tree.idom.push(entry_pred);
        tree.idom[header] = ph;
        tree.preds.push(vec![entry_pred]);
        for p in &mut tree.preds[header] {
            if *p == entry_pred {
                *p = ph;
            }
        }
        tree.children.push(vec![header]);
        for c in &mut tree.children[entry_pred] {
            if *c == header {
                *c = ph;
            }
        }
        if let Some(pos) = tree.order.iter().position(|&b| b == header) {
            tree.order.insert(pos, ph);
        }
        for (k, lp) in loops.iter_mut().enumerate() {
            let in_outer = k != cur_idx && lp.in_loop[entry_pred] && lp.in_loop[header];
            lp.in_loop.push(in_outer);
            if in_outer {
                lp.size += 1;
            }
        }
        ph
    }

    /// [`LICM`]: hoists pure, non-trapping loop-invariant instructions (including
    /// constant-index `dx.op.cbufferLoadLegacy` calls) out of natural loops
    /// (innermost first) to their dominating preheader.
    ///
    /// Returns `(any_changed, any_split)`.
    fn licm(&mut self, effects: &[Effect], tree: &mut Tree) -> (bool, bool) {
        if self.blocks.is_empty() {
            return (false, false);
        }
        // Group all backedges `(latch -> header)` by header.
        let mut latches_by_header: FxMap<usize, Vec<usize>> = FxMap::default();
        for &b in &tree.order {
            for &s in successors(self.blocks[b].term).iter() {
                if dominates(&tree.idom, s, b) {
                    latches_by_header.entry(s).or_default().push(b);
                }
            }
        }
        if latches_by_header.is_empty() {
            return (false, false);
        }
        let n_blocks = self.blocks.len();
        let mut loops: Vec<NaturalLoop> = Vec::with_capacity(latches_by_header.len());
        for (header, latches) in latches_by_header {
            if header == 0 {
                continue;
            }
            let mut in_loop = vec![false; n_blocks];
            in_loop[header] = true;
            let mut work = Vec::new();
            for latch in latches {
                if !in_loop[latch] {
                    in_loop[latch] = true;
                    work.push(latch);
                }
            }
            while let Some(b) = work.pop() {
                for &p in &tree.preds[b] {
                    if !in_loop[p] {
                        in_loop[p] = true;
                        work.push(p);
                    }
                }
            }
            let size = in_loop.iter().filter(|&&x| x).count();
            loops.push(NaturalLoop {
                header,
                in_loop,
                size,
            });
        }
        // Innermost loops first, deterministically ordered by header.
        loops.sort_by_key(|l| (l.size, l.header));

        let mut def_block = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_block[i as usize] = b;
            }
        }

        let mut any_changed = false;
        let mut any_split = false;
        for idx in 0..loops.len() {
            let header = loops[idx].header;
            let outside_preds: Vec<usize> = tree.preds[header]
                .iter()
                .copied()
                .filter(|&p| !loops[idx].in_loop[p])
                .collect();
            if outside_preds.len() != 1 {
                continue;
            }
            let entry_pred = outside_preds[0];
            let mut preheader = match self.blocks[entry_pred].term {
                Some(Term::Br(t)) if t == header => Some(entry_pred),
                Some(Term::CondBr(_, t, f)) if (t == header) != (f == header) => None,
                _ => continue,
            };

            // Blocks reached unconditionally from `header` along a single-pred /
            // single-succ `Term::Br` chain without any intervening lane-killing
            // call (e.g. `dx.op.discard`).
            let mut guaranteed_blocks = vec![false; self.blocks.len()];
            let mut cur = header;
            loop {
                if guaranteed_blocks[cur] {
                    break;
                }
                guaranteed_blocks[cur] = true;
                let stops = self.blocks[cur].body.iter().any(|&inst_id| {
                    matches!(
                        self.insts[inst_id as usize].op,
                        Op::Call(f, _)
                            if effects[f as usize] == Effect::Writes
                                && stops_guaranteed(&self.funcs[f as usize])
                    )
                });
                if stops {
                    break;
                }
                match self.blocks[cur].term {
                    Some(Term::Br(next))
                        if loops[idx].in_loop[next]
                            && next != header
                            && tree.preds[next].len() == 1
                            && tree.preds[next][0] == cur =>
                    {
                        cur = next;
                    }
                    _ => break,
                }
            }
            let loop_blocks: Vec<usize> = tree
                .order
                .iter()
                .copied()
                .filter(|&b| loops[idx].in_loop[b])
                .collect();

            loop {
                let mut round_changed = false;
                for &b in &loop_blocks {
                    let mut guaranteed = guaranteed_blocks[b];
                    let body = std::mem::take(&mut self.blocks[b].body);
                    let mut kept = Vec::with_capacity(body.len());
                    for i in body {
                        if let Op::Call(f, _) = self.insts[i as usize].op
                            && effects[f as usize] == Effect::Writes
                            && stops_guaranteed(&self.funcs[f as usize])
                        {
                            guaranteed = false;
                        }
                        let dom_target = preheader.unwrap_or(entry_pred);
                        if self.can_hoist(effects, i, guaranteed)
                            && self.operands_invariant(
                                i,
                                &loops[idx].in_loop,
                                &def_block,
                                &tree.idom,
                                dom_target,
                            )
                        {
                            let ph = match preheader {
                                Some(ph) => ph,
                                None => {
                                    let ph = self.split_preheader(
                                        entry_pred,
                                        header,
                                        tree,
                                        &mut loops,
                                        idx,
                                    );
                                    preheader = Some(ph);
                                    any_split = true;
                                    ph
                                }
                            };
                            self.blocks[ph].body.push(i);
                            def_block[i as usize] = ph;
                            round_changed = true;
                            any_changed = true;
                        } else {
                            kept.push(i);
                        }
                    }
                    self.blocks[b].body = kept;
                }
                if !round_changed {
                    break;
                }
            }
        }
        (any_changed, any_split)
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    fn drop_dead(&mut self, effects: &[Effect]) {
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        let mut call_kind = Vec::with_capacity(self.funcs.len());
        let mut annotate_id = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            let full = f.name.as_str();
            if full == "dx.op.annotateHandle" {
                annotate_id = Some(idx as u32);
            }
            let name = full.strip_prefix("dx.op.").unwrap_or(full);
            let kind = if name.starts_with("wave") || name.starts_with("quad") {
                UsageCall::Wave
            } else if name == "createHandleFromHeap" {
                UsageCall::Heap
            } else if name.starts_with("atomic") && name.ends_with(".i64") {
                UsageCall::Atomic64
            } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                UsageCall::TypedLoad
            } else if name == "allocateRayQuery" || name.starts_with("rayQuery_") {
                UsageCall::RayQuery
            } else {
                UsageCall::Other
            };
            call_kind.push(kind);
        }
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let target = annotate_id?;
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if *f != target {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                match call_kind[*f as usize] {
                    UsageCall::Wave => u.wave_ops = true,
                    UsageCall::Heap => match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    },
                    UsageCall::Atomic64 => u.atomic64 = true,
                    UsageCall::TypedLoad => {
                        u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                            |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                        );
                    }
                    UsageCall::RayQuery => u.raytracing_tier_1_1 = true,
                    UsageCall::Other => {}
                }
            }
        }
        u
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsStr;

    use super::*;
    use crate::emit::shader::Shader;
    use crate::emit::validator::Validator;

    struct LicmCbufGuard(Option<u32>);

    impl LicmCbufGuard {
        fn set(level: u32) -> Self {
            Self(TEST_LICM_CBUF.replace(Some(level)))
        }
    }

    impl Drop for LicmCbufGuard {
        fn drop(&mut self) {
            TEST_LICM_CBUF.set(self.0);
        }
    }

    fn inst_id(v: V) -> u32 {
        match v {
            V::Inst(i) => i,
            _ => panic!("expected V::Inst, got {v:?}"),
        }
    }

    fn declare(
        m: &mut Module,
        name: &str,
        ret: Ty,
        params: Vec<Ty>,
        attr: Option<Attr>,
        body: bool,
    ) -> V {
        let fty = m.func_ty(ret, params);
        m.ptr(fty);
        m.function(name, fty, attr, body)
    }

    struct Kit {
        m: Module,
        b: usize,
        reads: V,
        writes: V,
    }

    fn kit() -> Kit {
        let mut m = Module::default();
        let void = m.void();
        let i32t = m.int(32);
        declare(&mut m, "main", void, vec![], None, true);
        let reads = declare(
            &mut m,
            "dx.op.rawBufferLoad.i32",
            i32t,
            vec![i32t, i32t],
            Some(Attr::ReadOnly),
            false,
        );
        let writes = declare(
            &mut m,
            "dx.op.rawBufferStore.i32",
            void,
            vec![i32t, i32t],
            Some(Attr::NoUnwind),
            false,
        );
        let b = m.new_block();
        Kit {
            m,
            b,
            reads,
            writes,
        }
    }

    #[test]
    fn parse_licm_cbuf_handles_aliases_and_disable_tokens() {
        let os = OsStr::new;
        assert_eq!(parse_licm_cbuf(None, None), 1);
        for off in ["0", "off", "OFF", "false", "False", " 0 ", " off "] {
            assert_eq!(parse_licm_cbuf(Some(os(off)), None), 0, "xiaohu={off:?}");
            assert_eq!(parse_licm_cbuf(None, Some(os(off))), 0, "victory={off:?}");
        }
        for on in ["1", "on", "ON", "true", "True", " 1 "] {
            assert_eq!(parse_licm_cbuf(Some(os(on)), None), 1, "xiaohu={on:?}");
            assert_eq!(parse_licm_cbuf(None, Some(os(on))), 1, "victory={on:?}");
        }
        assert_eq!(parse_licm_cbuf(Some(os("2")), None), 2);
        // XIAOHU_LICM_CBUF takes precedence over VICTORY_LICM_CBUF.
        assert_eq!(parse_licm_cbuf(Some(os("0")), Some(os("1"))), 0);
        assert_eq!(parse_licm_cbuf(Some(os("1")), Some(os("0"))), 1);
    }

    #[test]
    fn licm_hoists_constant_index_cbuffer_load_and_extract_from_conditional_loop_branch() {
        let _guard = LicmCbufGuard::set(1);
        let mut k = kit();
        let (i32t, i1t) = (k.m.int(32), k.m.int(1));
        let cbuf_ret = k
            .m
            .named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);
        let heap = declare(
            &mut k.m,
            "dx.op.createHandleFromHeap",
            i32t,
            vec![i32t, i32t, i1t, i1t],
            Some(Attr::ReadNone),
            false,
        );
        let cb = declare(
            &mut k.m,
            "dx.op.cbufferLoadLegacy.i32",
            cbuf_ret,
            vec![i32t, i32t, i32t],
            Some(Attr::ReadOnly),
            false,
        );
        let (k0, k1, k3, k4, k59, k218) = (
            k.m.i32(0),
            k.m.i32(1),
            k.m.i32(3),
            k.m.i32(4),
            k.m.i32(59),
            k.m.i32(218),
        );
        let no = k.m.bool(false);
        let cond_val = k.m.call(k.b, k.reads, vec![k1, k0]);
        let handle = k.m.call(k.b, heap, vec![k218, k0, no, no]);

        let (head, guarded, latch, exit) = (
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
        );
        k.m.terminate(k.b, Term::Br(head));
        let idx = k.m.phi(head, i32t);
        let has = k.m.cmp(head, pred::NE, cond_val, k0);
        k.m.terminate(head, Term::CondBr(has, guarded, latch));

        // Constant row index with dominating handle -> hoists along with extractvalue.
        let const_row = k.m.call(guarded, cb, vec![k59, handle, k3]);
        let const_lane = k.m.extract(guarded, const_row, 0);
        // Loop-varying index -> must stay in guarded.
        let loop_row = k.m.call(guarded, cb, vec![k59, handle, idx]);
        let loop_lane = k.m.extract(guarded, loop_row, 0);
        // Loop-invariant dynamic index in a conditional block -> must stay in guarded.
        let dyn_row = k.m.call(guarded, cb, vec![k59, handle, cond_val]);
        let dyn_lane = k.m.extract(guarded, dyn_row, 0);

        let s1 = k.m.bin(guarded, Bin::Add, const_lane, loop_lane);
        let s2 = k.m.bin(guarded, Bin::Add, s1, dyn_lane);
        k.m.call(guarded, k.writes, vec![idx, s2]);
        k.m.terminate(guarded, Term::Br(latch));

        let next = k.m.bin(latch, Bin::Add, idx, k1);
        let more = k.m.cmp(latch, pred::IULT, next, k4);
        k.m.terminate(latch, Term::CondBr(more, head, exit));
        k.m.set_phi(idx, vec![(k0, k.b), (next, latch)]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(LICM);

        let pre = &k.m.blocks[k.b].body;
        let pos_h = pre.iter().position(|&id| id == inst_id(handle)).expect("handle in preheader");
        let pos_row = pre.iter().position(|&id| id == inst_id(const_row)).expect("const row hoisted");
        let pos_ext = pre.iter().position(|&id| id == inst_id(const_lane)).expect("extract hoisted");
        assert!(pos_h < pos_row && pos_row < pos_ext, "strict def-before-use order in preheader");
        assert!(!k.m.blocks[guarded].body.contains(&inst_id(const_row)));
        assert!(!k.m.blocks[guarded].body.contains(&inst_id(const_lane)));

        for stay in [loop_row, loop_lane, dyn_row, dyn_lane] {
            assert!(
                k.m.blocks[guarded].body.contains(&inst_id(stay)),
                "dynamic-index cbufferLoadLegacy {stay:?} must stay in conditional block"
            );
            assert!(!pre.contains(&inst_id(stay)));
        }
        // Verifies reverse-postorder SSA relative value ids (no forward refs outside phis).
        let bytes = k.m.write();
        assert!(!bytes.is_empty());
    }

    #[test]
    fn licm_splits_conditional_preheader_and_updates_header_phis() {
        let _guard = LicmCbufGuard::set(1);
        let mut k = kit();
        let (i32t, i1t) = (k.m.int(32), k.m.int(1));
        let cbuf_ret = k
            .m
            .named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);
        let heap = declare(
            &mut k.m,
            "dx.op.createHandleFromHeap",
            i32t,
            vec![i32t, i32t, i1t, i1t],
            Some(Attr::ReadNone),
            false,
        );
        let cb = declare(
            &mut k.m,
            "dx.op.cbufferLoadLegacy.i32",
            cbuf_ret,
            vec![i32t, i32t, i32t],
            Some(Attr::ReadOnly),
            false,
        );
        let (k0, k1, k2, k4, k59, k218) = (
            k.m.i32(0),
            k.m.i32(1),
            k.m.i32(2),
            k.m.i32(4),
            k.m.i32(59),
            k.m.i32(218),
        );
        let no = k.m.bool(false);
        let cond_val = k.m.call(k.b, k.reads, vec![k1, k0]);
        let enter = k.m.cmp(k.b, pred::NE, cond_val, k0);
        let handle = k.m.call(k.b, heap, vec![k218, k0, no, no]);

        let (head, guarded, latch, exit) = (
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
            k.m.new_block(),
        );
        // Conditional entry into the loop forces lazy preheader splitting.
        k.m.terminate(k.b, Term::CondBr(enter, head, exit));
        let idx = k.m.phi(head, i32t);
        let take = k.m.cmp(head, pred::NE, idx, k0);
        k.m.terminate(head, Term::CondBr(take, guarded, latch));

        let row = k.m.call(guarded, cb, vec![k59, handle, k2]);
        let lane = k.m.extract(guarded, row, 1);
        k.m.call(guarded, k.writes, vec![idx, lane]);
        k.m.terminate(guarded, Term::Br(latch));

        let next = k.m.bin(latch, Bin::Add, idx, k1);
        let more = k.m.cmp(latch, pred::IULT, next, k4);
        k.m.terminate(latch, Term::CondBr(more, head, exit));
        k.m.set_phi(idx, vec![(k0, k.b), (next, latch)]);
        k.m.terminate(exit, Term::Ret);

        k.m.optimise(LICM);

        let ph = match k.m.blocks[k.b].term {
            Some(Term::CondBr(_, t, f)) => {
                assert_eq!(f, exit);
                assert_ne!(t, head, "conditional entry edge must be split into a preheader");
                t
            }
            other => panic!("unexpected entry terminator: {other:?}"),
        };
        assert!(matches!(k.m.blocks[ph].term, Some(Term::Br(t)) if t == head));
        let pos_row = k.m.blocks[ph]
            .body
            .iter()
            .position(|&id| id == inst_id(row))
            .expect("row hoisted to split preheader");
        let pos_ext = k.m.blocks[ph]
            .body
            .iter()
            .position(|&id| id == inst_id(lane))
            .expect("extract hoisted to split preheader");
        assert!(pos_row < pos_ext);
        assert!(!k.m.blocks[k.b].body.contains(&inst_id(row)));
        assert!(!k.m.blocks[guarded].body.contains(&inst_id(row)));
        if let Op::Phi(incoming) = &k.m.insts[inst_id(idx) as usize].op {
            assert!(
                incoming.contains(&(k0, ph)) && !incoming.contains(&(k0, k.b)),
                "header phi entry edge must be retargeted to split preheader"
            );
        } else {
            panic!("expected phi");
        }
        assert!(!k.m.write().is_empty());
    }

    #[test]
    fn licm_respects_loop_defined_handle_discard_nested_loops_and_toggle() {
        // 1. Handle defined inside a conditional block in the loop MUST NOT hoist
        //    at default level 1, so cbufferLoadLegacy using it stays put too.
        {
            let _guard = LicmCbufGuard::set(1);
            let mut k = kit();
            let (i32t, i1t) = (k.m.int(32), k.m.int(1));
            let cbuf_ret = k
                .m
                .named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);
            let heap = declare(
                &mut k.m,
                "dx.op.createHandleFromHeap",
                i32t,
                vec![i32t, i32t, i1t, i1t],
                Some(Attr::ReadNone),
                false,
            );
            let cb = declare(
                &mut k.m,
                "dx.op.cbufferLoadLegacy.i32",
                cbuf_ret,
                vec![i32t, i32t, i32t],
                Some(Attr::ReadOnly),
                false,
            );
            let (k0, k1, k3, k4, k59, k218) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(3),
                k.m.i32(4),
                k.m.i32(59),
                k.m.i32(218),
            );
            let no = k.m.bool(false);
            let slot = k.m.call(k.b, k.reads, vec![k0, k0]);

            let (head, guarded, latch, exit) = (
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
            );
            k.m.terminate(k.b, Term::Br(head));
            let idx = k.m.phi(head, i32t);
            let valid = k.m.cmp(head, pred::NE, slot, k0);
            k.m.terminate(head, Term::CondBr(valid, guarded, latch));

            let loop_handle = k.m.call(guarded, heap, vec![k218, slot, no, no]);
            let row = k.m.call(guarded, cb, vec![k59, loop_handle, k3]);
            let lane = k.m.extract(guarded, row, 0);
            k.m.call(guarded, k.writes, vec![idx, lane]);
            k.m.terminate(guarded, Term::Br(latch));

            let next = k.m.bin(latch, Bin::Add, idx, k1);
            let more = k.m.cmp(latch, pred::IULT, next, k4);
            k.m.terminate(latch, Term::CondBr(more, head, exit));
            k.m.set_phi(idx, vec![(k0, k.b), (next, latch)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            for v in [loop_handle, row, lane] {
                assert!(
                    k.m.blocks[guarded].body.contains(&inst_id(v)),
                    "loop-defined handle and its cbufferLoadLegacy must stay inside loop"
                );
                assert!(!k.m.blocks[k.b].body.contains(&inst_id(v)));
            }
            assert!(!k.m.write().is_empty());
        }

        // 2. XIAOHU_LICM_CBUF=0 disables cbufferLoadLegacy hoisting.
        {
            let _guard = LicmCbufGuard::set(0);
            let mut k = kit();
            let (i32t, i1t) = (k.m.int(32), k.m.int(1));
            let cbuf_ret = k
                .m
                .named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);
            let heap = declare(
                &mut k.m,
                "dx.op.createHandleFromHeap",
                i32t,
                vec![i32t, i32t, i1t, i1t],
                Some(Attr::ReadNone),
                false,
            );
            let cb = declare(
                &mut k.m,
                "dx.op.cbufferLoadLegacy.i32",
                cbuf_ret,
                vec![i32t, i32t, i32t],
                Some(Attr::ReadOnly),
                false,
            );
            let (k0, k1, k3, k4, k59, k218) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(3),
                k.m.i32(4),
                k.m.i32(59),
                k.m.i32(218),
            );
            let no = k.m.bool(false);
            let cond_val = k.m.call(k.b, k.reads, vec![k1, k0]);
            let handle = k.m.call(k.b, heap, vec![k218, k0, no, no]);

            let (head, guarded, latch, exit) = (
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
            );
            k.m.terminate(k.b, Term::Br(head));
            let idx = k.m.phi(head, i32t);
            let has = k.m.cmp(head, pred::NE, cond_val, k0);
            k.m.terminate(head, Term::CondBr(has, guarded, latch));
            let row = k.m.call(guarded, cb, vec![k59, handle, k3]);
            let lane = k.m.extract(guarded, row, 0);
            k.m.call(guarded, k.writes, vec![idx, lane]);
            k.m.terminate(guarded, Term::Br(latch));
            let next = k.m.bin(latch, Bin::Add, idx, k1);
            let more = k.m.cmp(latch, pred::IULT, next, k4);
            k.m.terminate(latch, Term::CondBr(more, head, exit));
            k.m.set_phi(idx, vec![(k0, k.b), (next, latch)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            assert!(k.m.blocks[guarded].body.contains(&inst_id(row)));
            assert!(k.m.blocks[guarded].body.contains(&inst_id(lane)));
            assert!(!k.m.blocks[k.b].body.contains(&inst_id(row)));
        }

        // 3. Nested loops hoist invariant constant-index cbufferLoadLegacy all the
        //    way out to the outermost preheader (innermost-first ordering).
        {
            let _guard = LicmCbufGuard::set(1);
            let mut k = kit();
            let (i32t, i1t) = (k.m.int(32), k.m.int(1));
            let cbuf_ret = k
                .m
                .named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);
            let heap = declare(
                &mut k.m,
                "dx.op.createHandleFromHeap",
                i32t,
                vec![i32t, i32t, i1t, i1t],
                Some(Attr::ReadNone),
                false,
            );
            let cb = declare(
                &mut k.m,
                "dx.op.cbufferLoadLegacy.i32",
                cbuf_ret,
                vec![i32t, i32t, i32t],
                Some(Attr::ReadOnly),
                false,
            );
            let (k0, k1, k4, k59, k218) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(4),
                k.m.i32(59),
                k.m.i32(218),
            );
            let no = k.m.bool(false);
            let handle = k.m.call(k.b, heap, vec![k218, k0, no, no]);

            let (outer_h, inner_h, inner_g, inner_l, outer_l, exit) = (
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
                k.m.new_block(),
            );
            k.m.terminate(k.b, Term::Br(outer_h));
            let oi = k.m.phi(outer_h, i32t);
            k.m.terminate(outer_h, Term::Br(inner_h));
            let ii = k.m.phi(inner_h, i32t);
            let cond = k.m.cmp(inner_h, pred::NE, ii, k0);
            k.m.terminate(inner_h, Term::CondBr(cond, inner_g, inner_l));
            let row = k.m.call(inner_g, cb, vec![k59, handle, k1]);
            let lane = k.m.extract(inner_g, row, 2);
            k.m.call(inner_g, k.writes, vec![ii, lane]);
            k.m.terminate(inner_g, Term::Br(inner_l));
            let next_i = k.m.bin(inner_l, Bin::Add, ii, k1);
            let more_i = k.m.cmp(inner_l, pred::IULT, next_i, k4);
            k.m.terminate(inner_l, Term::CondBr(more_i, inner_h, outer_l));
            let next_o = k.m.bin(outer_l, Bin::Add, oi, k1);
            let more_o = k.m.cmp(outer_l, pred::IULT, next_o, k4);
            k.m.terminate(outer_l, Term::CondBr(more_o, outer_h, exit));
            k.m.set_phi(oi, vec![(k0, k.b), (next_o, outer_l)]);
            k.m.set_phi(ii, vec![(k0, outer_h), (next_i, inner_l)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            assert!(k.m.blocks[k.b].body.contains(&inst_id(row)));
            assert!(k.m.blocks[k.b].body.contains(&inst_id(lane)));
            assert!(!k.m.blocks[inner_g].body.contains(&inst_id(row)));
            assert!(!k.m.write().is_empty());
        }

        // 4. `dx.op.discard` in the loop header terminates the `guaranteed` prefix.
        {
            let _guard = LicmCbufGuard::set(1);
            let mut k = kit();
            let (void, i32t, i1t) = (k.m.void(), k.m.int(32), k.m.int(1));
            let discard = declare(
                &mut k.m,
                "dx.op.discard",
                void,
                vec![i32t, i1t],
                Some(Attr::NoUnwind),
                false,
            );
            let heap = declare(
                &mut k.m,
                "dx.op.createHandleFromHeap",
                i32t,
                vec![i32t, i32t, i1t, i1t],
                Some(Attr::ReadNone),
                false,
            );
            let (k0, k1, k4, k82, k218) = (
                k.m.i32(0),
                k.m.i32(1),
                k.m.i32(4),
                k.m.i32(82),
                k.m.i32(218),
            );
            let no = k.m.bool(false);
            let slot = k.m.call(k.b, k.reads, vec![k0, k0]);
            let kill = k.m.cmp(k.b, pred::EQ, slot, k0);

            let (head, exit) = (k.m.new_block(), k.m.new_block());
            k.m.terminate(k.b, Term::Br(head));
            let idx = k.m.phi(head, i32t);
            let before_discard = k.m.call(head, heap, vec![k218, k0, no, no]);
            k.m.call(head, discard, vec![k82, kill]);
            let after_discard = k.m.call(head, heap, vec![k218, slot, no, no]);
            let sum = k.m.bin(head, Bin::Add, before_discard, after_discard);
            k.m.call(head, k.writes, vec![idx, sum]);
            let next = k.m.bin(head, Bin::Add, idx, k1);
            let more = k.m.cmp(head, pred::IULT, next, k4);
            k.m.terminate(head, Term::CondBr(more, head, exit));
            k.m.set_phi(idx, vec![(k0, k.b), (next, head)]);
            k.m.terminate(exit, Term::Ret);

            k.m.optimise(LICM);
            assert!(
                k.m.blocks[k.b].body.contains(&inst_id(before_discard)),
                "handle before discard in header is guaranteed and hoists"
            );
            assert!(
                k.m.blocks[head].body.contains(&inst_id(after_discard)),
                "handle after discard in header must not hoist speculatively"
            );
            assert!(!k.m.write().is_empty());
        }
    }

    #[test]
    fn bounded_and_float_k_exact_semantics() {
        let mut k = kit();
        let (i32t, i64t, f32t) = (k.m.int(32), k.m.int(64), k.m.float());
        let unary = declare(
            &mut k.m,
            "dx.op.unary.f32",
            f32t,
            vec![i32t, f32t],
            Some(Attr::ReadNone),
            false,
        );
        let binary = declare(
            &mut k.m,
            "dx.op.binary.f32",
            f32t,
            vec![i32t, f32t, f32t],
            Some(Attr::ReadNone),
            false,
        );

        let k2_f = k.m.f32(2.0f32.to_bits());
        let k2_i = k.m.i32(2.0f32.to_bits());
        let k2_bc = k.m.cast(k.b, Cast::Bitcast, k2_i, f32t);
        let neg0 = k.m.f32(0x8000_0000);
        let neg2 = k.m.bin(k.b, Bin::Sub, neg0, k2_bc);
        let k6 = k.m.i32(6);
        let abs_neg2 = k.m.call(k.b, unary, vec![k6, neg2]);
        assert_eq!(k.m.float_k(k2_f), Some(2.0));
        assert_eq!(k.m.float_k(k2_bc), Some(2.0));
        assert_eq!(k.m.float_k(neg2), Some(-2.0));
        assert_eq!(k.m.float_k(abs_neg2), Some(2.0));

        // Dynamic load is unbounded; UiToFp(i32) is <= 2^32; UiToFp(i64) is <= 2^64.
        let k0 = k.m.i32(0);
        let dyn_i = k.m.call(k.b, k.reads, vec![k0, k0]);
        let dyn_f = k.m.cast(k.b, Cast::Bitcast, dyn_i, f32t);
        let u32_f = k.m.cast(k.b, Cast::UiToFp, dyn_i, f32t);
        let dyn_i64 = k.m.cast(k.b, Cast::ZExt, dyn_i, i64t);
        let u64_f = k.m.cast(k.b, Cast::UiToFp, dyn_i64, f32t);
        let u64_sq = k.m.bin(k.b, Bin::Mul, u64_f, u64_f);
        assert_eq!(k.m.bounded(dyn_f, 12), None);
        assert_eq!(k.m.bounded(u32_f, 12), Some(32.0));
        assert_eq!(k.m.bounded(u64_f, 12), Some(64.0));
        assert_eq!(k.m.bounded(u64_sq, 12), None, "2^64 * 2^64 can overflow f32");

        // Saturate (7) bounds arbitrary dynamic values to [0, 1].
        let k7 = k.m.i32(7);
        let sat = k.m.call(k.b, unary, vec![k7, dyn_f]);
        assert_eq!(k.m.bounded(sat, 12), Some(0.0));

        // Sin (13) of unbounded input can produce NaN; of bounded input lies in [-1, 1].
        let k13 = k.m.i32(13);
        let sin_dyn = k.m.call(k.b, unary, vec![k13, dyn_f]);
        let sin_sat = k.m.call(k.b, unary, vec![k13, sat]);
        assert_eq!(k.m.bounded(sin_dyn, 12), None);
        assert_eq!(k.m.bounded(sin_sat, 12), Some(0.0));

        // Round_pi (28) of 0.001 is 1.0 (= 2^0), so bound must never be negative.
        let k28 = k.m.i32(28);
        let tiny = k.m.f32(0.001f32.to_bits());
        let rounded = k.m.call(k.b, unary, vec![k28, tiny]);
        assert!(
            k.m.bounded(rounded, 12).is_some_and(|b| b >= 0.0),
            "ceil(0.001) == 1.0 must have log2 bound >= 0.0"
        );

        // Clamp FMin(10.0, FMax(-5.0, dyn_f)) is provably bounded to <= 16 (2^4).
        let (k35, k36) = (k.m.i32(35), k.m.i32(36));
        let lo = k.m.f32((-5.0f32).to_bits());
        let hi = k.m.f32(10.0f32.to_bits());
        let clamped_lo = k.m.call(k.b, binary, vec![k35, dyn_f, lo]);
        let clamped = k.m.call(k.b, binary, vec![k36, clamped_lo, hi]);
        assert_eq!(k.m.bounded(clamped_lo, 12), None);
        assert_eq!(k.m.bounded(clamped, 12), Some(4.0));

        // Inf and NaN are never bounded.
        let inf = k.m.f32(f32::INFINITY.to_bits());
        let nan = k.m.f32(f32::NAN.to_bits());
        assert_eq!(k.m.bounded(inf, 12), None);
        assert_eq!(k.m.bounded(nan, 12), None);
    }

    #[test]
    fn licm_cbuf_real_compute_shader_validates_with_dxil_dll() {
        let _guard = LicmCbufGuard::set(1);
        let mut s = Shader::new(false);
        s.threads = Some([32, 1, 1]);
        let entry = s.entry;
        let cbv = s.root_cbv_handle(0);
        let uav = s.root_uav_handle(1);
        let i32t = s.t.i32;
        let void = s.t.void;
        let cbuf_ret = s.t.cbuf_ret;

        let (k0, k1, k2, k4) = (s.m.i32(0), s.m.i32(1), s.m.i32(2), s.m.i32(4));
        let tid = s.op(entry, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
        let byte_off = s.m.bin(entry, Bin::Shl, tid, k2);
        let nz = s.m.cmp(entry, pred::NE, tid, k0);

        let (head, guarded, latch, exit) = (
            s.m.new_block(),
            s.m.new_block(),
            s.m.new_block(),
            s.m.new_block(),
        );
        s.m.terminate(entry, Term::Br(head));
        let idx = s.m.phi(head, i32t);
        let acc = s.m.phi(head, i32t);
        s.m.terminate(head, Term::CondBr(nz, guarded, latch));

        // Constant-index cbufferLoadLegacy inside conditional loop branch.
        let row = s.op(guarded, "cbufferLoadLegacy.i32", Attr::ReadOnly, cbuf_ret, 59, &[cbv, k2]);
        let lane = s.m.extract(guarded, row, 1);
        let acc_g = s.m.bin(guarded, Bin::Add, acc, lane);
        s.m.terminate(guarded, Term::Br(latch));

        let acc_next = s.m.phi(latch, i32t);
        s.m.set_phi(acc_next, vec![(acc, head), (acc_g, guarded)]);
        let next = s.m.bin(latch, Bin::Add, idx, k1);
        let more = s.m.cmp(latch, pred::IULT, next, k4);
        s.m.terminate(latch, Term::CondBr(more, head, exit));
        s.m.set_phi(idx, vec![(k0, entry), (next, latch)]);
        s.m.set_phi(acc, vec![(k0, entry), (acc_next, latch)]);

        let undef = s.m.undef(i32t);
        let mask = s.m.i8(1);
        let align = s.m.i32(4);
        s.op(
            exit,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            void,
            140,
            &[uav, byte_off, undef, acc_next, undef, undef, undef, mask, align],
        );
        s.m.terminate(exit, Term::Ret);

        s.m.optimise(MODULE);
        let pos_cbv = s.m.blocks[entry]
            .body
            .iter()
            .position(|&id| id == inst_id(cbv))
            .expect("cbv handle in entry");
        let pos_row = s.m.blocks[entry]
            .body
            .iter()
            .position(|&id| id == inst_id(row))
            .expect("constant-index cbufferLoadLegacy hoisted to entry");
        let pos_lane = s.m.blocks[entry]
            .body
            .iter()
            .position(|&id| id == inst_id(lane))
            .expect("extractvalue hoisted to entry");
        assert!(pos_cbv < pos_row && pos_row < pos_lane);
        assert!(!s.m.blocks[guarded].body.contains(&inst_id(row)));

        let mut dxil = s.finish();
        match Validator::load(Validator::default_path().as_deref()) {
            Ok(mut v) => v.validate(&mut dxil).expect("dxil.dll accepts LICM-hoisted shader"),
            Err(e) => eprintln!("no dxil.dll ({e}): skipped validation"),
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum RefKey {
        Bin(u8, V, V),
        Cast(u8, Ty, V),
        Cmp(u8, V, V),
        Select(V, V, V),
        Extract(V, u32),
        Call(u32, Vec<V>),
        Gep(Ty, V, Vec<V>),
        Load(V),
    }

    fn ref_key(insts: &[Inst], types: &[TypeDef], i: u32) -> Option<RefKey> {
        let inst = &insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && matches!(types[inst.ty.0 as usize], TypeDef::Int(_));
                let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
                RefKey::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => RefKey::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => RefKey::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => RefKey::Select(*c, *t, *f),
            Op::Extract(a, n) => RefKey::Extract(*a, *n),
            Op::Call(f, args) => RefKey::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => RefKey::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => RefKey::Load(*p),
            _ => return None,
        })
    }

    #[test]
    fn inst_set_backward_shift_matches_hashmap_across_stress_ops() {
        let types = vec![TypeDef::Int(32), TypeDef::Float, TypeDef::Int(1)];
        let (i32t, f32t, i1t) = (Ty(0), Ty(1), Ty(2));

        // Build a diverse pool of instructions covering all 8 keyable Op variants
        // (including commutative int vs non-commutative float Bin, duplicate Calls/Geps)
        // plus unkeyable Phi/Store.
        let mut insts = Vec::new();
        let vals = [V::Const(0), V::Const(1), V::Const(2), V::Const(3), V::Const(4), V::Const(5)];
        for round in 0..3 {
            for &a in &vals {
                for &b in &vals {
                    // Commutative int Add (reversed on round 1 -> must collide!)
                    let (x, y) = if round == 1 { (b, a) } else { (a, b) };
                    insts.push(Inst { ty: i32t, op: Op::Bin(Bin::Add, x, y) });
                    // Non-commutative float Add (reversed -> must NOT collide when a != b!)
                    insts.push(Inst { ty: f32t, op: Op::Bin(Bin::Add, x, y) });
                    // Non-commutative int Sub
                    insts.push(Inst { ty: i32t, op: Op::Bin(Bin::Sub, x, y) });
                }
            }
            for k in 0..16u32 {
                insts.push(Inst { ty: f32t, op: Op::Cast(Cast::Bitcast, vals[(k % 6) as usize]) });
                insts.push(Inst { ty: i1t, op: Op::Cmp(pred::EQ, vals[(k % 6) as usize], vals[((k + 1) % 6) as usize]) });
                insts.push(Inst { ty: i32t, op: Op::Select(vals[0], vals[(k % 6) as usize], vals[((k + 2) % 6) as usize]) });
                insts.push(Inst { ty: i32t, op: Op::Extract(vals[(k % 6) as usize], k % 4) });
                insts.push(Inst { ty: i32t, op: Op::Call(k % 3, vec![vals[0], vals[(k % 6) as usize], vals[((k + 3) % 6) as usize]]) });
                insts.push(Inst { ty: i32t, op: Op::Gep(i32t, V::Global(0), vec![vals[0], vals[(k % 6) as usize]]) });
                insts.push(Inst { ty: i32t, op: Op::Load(vals[(k % 6) as usize]) });
            }
            insts.push(Inst { ty: i32t, op: Op::Phi(vec![(vals[0], 0)]) });
            insts.push(Inst { ty: i32t, op: Op::Store(vals[0], vals[1]) });
        }

        let mut set = InstSet::default();
        let mut ref_map: HashMap<RefKey, V> = HashMap::new();
        let mut active: Vec<(u64, u32, RefKey)> = Vec::new();
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for step in 0..2_000 {
            let action = next() % 10;
            if action == 0 && !active.is_empty() && step % 37 == 0 {
                set.clear();
                ref_map.clear();
                active.clear();
                assert_eq!(set.len, 0);
            } else if action < 4 && !active.is_empty() {
                // Remove from arbitrary position to exercise backward-shift across wrap boundaries.
                let pos = (next() as usize) % active.len();
                let (hash, idx, key) = active.swap_remove(pos);
                set.remove(hash, idx);
                let removed = ref_map.remove(&key);
                assert_eq!(removed, Some(V::Inst(idx)));
                assert_eq!(set.len, ref_map.len());
            } else {
                let idx = (next() as usize % insts.len()) as u32;
                let rk = ref_key(&insts, &types, idx);
                match (set.get_or_insert(&insts, &types, idx), rk) {
                    (Lookup::Unkeyable, None) => {}
                    (Lookup::Hit(got), Some(key)) => {
                        assert_eq!(ref_map.get(&key).copied(), Some(got));
                    }
                    (Lookup::Inserted(hash), Some(key)) => {
                        assert!(ref_map.insert(key.clone(), V::Inst(idx)).is_none());
                        active.push((hash, idx, key));
                    }
                    other => panic!("InstSet/HashMap divergence at step {step}: {other:?}"),
                }
                assert_eq!(set.len, ref_map.len());
            }
        }
        // Drain everything in reverse (LIFO dominator-tree pattern).
        while let Some((hash, idx, key)) = active.pop() {
            set.remove(hash, idx);
            assert_eq!(ref_map.remove(&key), Some(V::Inst(idx)));
        }
        assert_eq!(set.len, 0);
        assert!(ref_map.is_empty());
    }

    fn build_random_module(seed: u64) -> Module {
        let mut rng = seed ^ 0x517c_c1b7_2722_0a95;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut m = Module::default();
        let void = m.void();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let bind_ty = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let ptr_i8 = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_ret = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);

        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        let _main = m.function("main", main_ty, None, true);

        let f_bind_ty = m.func_ty(handle_ty, vec![i32t, bind_ty, i32t, i1t]);
        m.ptr(f_bind_ty);
        let f_bind = m.function("dx.op.createHandleFromBinding", f_bind_ty, Some(Attr::ReadNone), false);

        let f_ann_ty = m.func_ty(handle_ty, vec![i32t, handle_ty, props_ty]);
        m.ptr(f_ann_ty);
        let f_ann = m.function("dx.op.annotateHandle", f_ann_ty, Some(Attr::ReadNone), false);

        let f_load_ty = m.func_ty(res_ret, vec![i32t, handle_ty, i32t, i32t, i8t, i32t]);
        m.ptr(f_load_ty);
        let f_load = m.function("dx.op.rawBufferLoad.i32", f_load_ty, Some(Attr::ReadOnly), false);

        let f_store_ty = m.func_ty(void, vec![i32t, handle_ty, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t]);
        m.ptr(f_store_ty);
        let f_store = m.function("dx.op.rawBufferStore.i32", f_store_ty, Some(Attr::NoUnwind), false);

        let f_bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.ptr(f_bin_ty);
        let f_bin = m.function("dx.op.binary.i32", f_bin_ty, Some(Attr::ReadNone), false);

        let f_wave_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(f_wave_ty);
        let f_wave = m.function("dx.op.waveReadLaneFirst.i32", f_wave_ty, Some(Attr::ReadOnly), false);

        // Unused function + unused constant table to exercise DEAD cleanup.
        let f_dead_ty = m.func_ty(i32t, vec![i32t]);
        m.ptr(f_dead_ty);
        let _f_dead = m.function("dx.op.unusedHelper", f_dead_ty, Some(Attr::ReadNone), false);
        let arr_ty = m.array(4, i32t);
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c2 = m.i32(2);
        let c3 = m.i32(3);
        let tbl_init = m.aggregate(arr_ty, &[c0, c1, c2, c3]);
        let live_tbl = m.constant_global("live_tbl", tbl_init);
        let _dead_tbl = m.constant_global("dead_tbl", tbl_init);
        let lds = m.global("lds", arr_ty, 3);

        let b_entry = m.new_block();
        let b_then = m.new_block();
        let b_else = m.new_block();
        let b_join = m.new_block();
        let b_loop = m.new_block();
        let b_exit = m.new_block();

        let slot = m.i32(u32::from(SLOT_TABLES));
        let space = m.i32(ROOT_CBV_SPACE);
        let srv_cls = m.i8(0);
        let uav_cls = m.i8(1);
        let bind_srv = m.aggregate(bind_ty, &[slot, slot, space, srv_cls]);
        let bind_uav = m.aggregate(bind_ty, &[c1, c1, space, uav_cls]);
        let c11 = m.i32(11);
        let c16 = m.i32(16);
        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_load = m.i32(139);
        let op_store = m.i32(140);
        let op_bin = m.i32(40);
        let op_wave = m.i32(118);
        let b_false = m.bool(false);
        let props = m.aggregate(props_ty, &[c11, c0]);
        let h_raw = m.call(b_entry, f_bind, vec![op_bind, bind_srv, slot, b_false]);
        let h_srv = m.call(b_entry, f_ann, vec![op_ann, h_raw, props]);
        let h_uav_raw = m.call(b_entry, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b_entry, f_ann, vec![op_ann, h_uav_raw, props]);

        let undef = m.undef(i32t);
        let mask15 = m.i8(15);
        let four = m.i32(4);
        let mut pool: Vec<V> = vec![c0, c1, c2, c3];

        // Entry: fixed loads, ALU, branch facts (And / Cmp).
        for k in 0..8 {
            let off = m.i32(((next() % 4) as u32) * 4);
            let r = m.call(b_entry, f_load, vec![op_load, h_srv, off, undef, mask15, four]);
            let v = m.extract(b_entry, r, (k % 4) as u32);
            pool.push(v);
        }
        let cmp_a = m.cmp(b_entry, pred::IULT, pool[4], pool[5]);
        let cmp_b = m.cmp(b_entry, pred::NE, pool[6], c0);
        let cond = m.bin(b_entry, Bin::And, cmp_a, cmp_b);
        m.terminate(b_entry, Term::CondBr(cond, b_then, b_else));

        // Both branches emit redundant ALU, opposite compares, selects, casts, GEPs, loads, waves.
        let mut branch_out = [c0; 2];
        for (bi, &blk) in [b_then, b_else].iter().enumerate() {
            let mut local = pool.clone();
            for _ in 0..24 {
                let a = local[next() as usize % local.len()];
                let b = local[next() as usize % local.len()];
                let v = match next() % 8 {
                    0 => m.bin(blk, Bin::Add, a, b),
                    1 => m.bin(blk, Bin::Xor, a, b),
                    2 => m.bin(blk, Bin::And, a, b),
                    3 => {
                        let f = m.cast(blk, Cast::Bitcast, a, f32t);
                        m.cast(blk, Cast::Bitcast, f, i32t)
                    }
                    4 => {
                        let c = m.cmp(blk, pred::IUGE, pool[4], pool[5]);
                        m.select(blk, c, a, b)
                    }
                    5 => {
                        let off = m.i32(((next() % 4) as u32) * 4);
                        let r = m.call(blk, f_load, vec![op_load, h_srv, off, undef, mask15, four]);
                        m.extract(blk, r, 0)
                    }
                    6 => m.call(blk, f_bin, vec![op_bin, a, b]),
                    _ => {
                        let p = m.element(blk, live_tbl, c1);
                        m.load(blk, p)
                    }
                };
                local.push(v);
            }
            let last_v = *local.last().unwrap();
            let w1 = m.call(blk, f_wave, vec![op_wave, last_v]);
            let w2 = m.call(blk, f_wave, vec![op_wave, last_v]);
            let sum = m.bin(blk, Bin::Add, w1, w2);
            if bi == 0 && seed.is_multiple_of(2) {
                let p = m.element(blk, lds, c0);
                m.store(blk, p, sum);
            }
            branch_out[bi] = sum;
            m.terminate(blk, Term::Br(b_join));
        }

        // Duplicate phis in join block -> REUSE deduplicates them.
        let p1 = m.phi(b_join, i32t);
        let p2 = m.phi(b_join, i32t);
        m.set_phi(p1, vec![(branch_out[0], b_then), (branch_out[1], b_else)]);
        m.set_phi(p2, vec![(branch_out[1], b_else), (branch_out[0], b_then)]);
        let joined = m.bin(b_join, Bin::Add, p1, p2);
        // Constant branch on some seeds to exercise prune().
        if seed.is_multiple_of(3) {
            let always = m.bool(true);
            m.terminate(b_join, Term::CondBr(always, b_loop, b_exit));
        } else {
            m.terminate(b_join, Term::Br(b_loop));
        }

        // Loop with induction phi + invariant table read.
        let l_phi = m.phi(b_loop, i32t);
        let inv_r = m.call(b_loop, f_load, vec![op_load, h_srv, c0, undef, mask15, four]);
        let inv_v = m.extract(b_loop, inv_r, 0);
        let l_next = m.bin(b_loop, Bin::Add, l_phi, inv_v);
        let l_cmp = m.cmp(b_loop, pred::IULT, l_next, c16);
        m.set_phi(l_phi, vec![(joined, b_join), (l_next, b_loop)]);
        m.terminate(b_loop, Term::CondBr(l_cmp, b_loop, b_exit));

        let exit_phi = m.phi(b_exit, i32t);
        if seed.is_multiple_of(3) {
            m.set_phi(exit_phi, vec![(joined, b_join), (l_next, b_loop)]);
        } else {
            m.set_phi(exit_phi, vec![(l_next, b_loop)]);
        }
        m.call(
            b_exit,
            f_store,
            vec![op_store, h_uav, c0, undef, exit_phi, exit_phi, exit_phi, exit_phi, mask15, four],
        );
        m.terminate(b_exit, Term::Ret);
        m
    }

    #[test]
    fn optimise_usage_and_write_are_deterministic_across_random_modules() {
        for seed in 0..50u64 {
            let mut m1 = build_random_module(seed);
            let mut m2 = build_random_module(seed);
            m1.optimise(ALL);
            m2.optimise(ALL);
            assert_eq!(m1.usage(), m2.usage());
            m1.single_latches();
            m2.single_latches();
            let b1 = m1.write();
            let b2 = m2.write();
            assert_eq!(b1, b2, "non-deterministic output on seed {seed}");
            assert!(b1.starts_with(b"BC\xC0\xDE"));
            // Unused helper function & unused constant table must be dropped.
            assert!(!m1.funcs.iter().any(|f| f.name == "dx.op.unusedHelper"));
            assert!(!m1.globals.iter().any(|g| g.name == "dead_tbl"));
        }
    }

    #[test]
    #[ignore = "release microbenchmark"]
    fn benchmark_bitcode_opt_and_write() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1) Print combined digest of 50 seeded modules (for cross-branch bit-exact checks).
        let mut digest = blake3::Hasher::new();
        for seed in 0..50u64 {
            let mut m = build_random_module(seed);
            m.optimise(ALL);
            let u = m.usage();
            m.single_latches();
            let bytes = m.write();
            digest.update(&[
                u8::from(u.wave_ops),
                u8::from(u.int64),
                u8::from(u.typed_uav_loads),
                u8::from(u.heap_views),
                u8::from(u.heap_samplers),
                u8::from(u.atomic64),
            ]);
            digest.update(&(bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
        println!("50-module blake3={}", digest.finalize().to_hex());

        // 2) Benchmark building + optimising + writing 2,000 complex modules.
        let t0 = Instant::now();
        let mut total_bytes = 0usize;
        for seed in 0..2_000u64 {
            let mut m = build_random_module(seed);
            m.optimise(ALL);
            let _ = black_box(m.usage());
            m.single_latches();
            total_bytes += black_box(m.write()).len();
        }
        let elapsed_mod = t0.elapsed();

        // 3) Benchmark large single-shader lowering + opt + write (200 shaders × 400 loop steps).
        let mut big_digest = blake3::Hasher::new();
        let t1 = Instant::now();
        let mut big_bytes = 0usize;
        for k in 0..200u32 {
            let mut s = crate::emit::shader::Shader::new(false);
            s.threads = Some([64, 1, 1]);
            let b = s.entry;
            let h_srv = s.root_srv_handle(0);
            let h_uav = s.root_uav_handle(1);
            let undef = s.m.undef(s.t.i32);
            let mask = s.m.i8(15);
            let four = s.m.i32(4);
            let mut acc = s.m.i32(k);
            for step in 0..400u32 {
                let off = s.m.i32((step % 32) * 4);
                let r = s.op(b, "rawBufferLoad.i32", Attr::ReadOnly, s.t.res_ret, 139, &[h_srv, off, undef, mask, four]);
                let v0 = s.m.extract(b, r, 0);
                let v1 = s.m.extract(b, r, 1);
                let m0 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[v0, v1]);
                let m1 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[v0, v1]);
                let sum = s.m.bin(b, Bin::Add, m0, m1);
                acc = s.m.bin(b, Bin::Xor, acc, sum);
            }
            let out_off = s.m.i32(0);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[h_uav, out_off, undef, acc, acc, acc, acc, mask, four]);
            s.m.terminate(b, Term::Ret);
            let dxil = black_box(s.finish());
            if k < 4 {
                big_digest.update(&dxil);
            }
            big_bytes += dxil.len();
        }
        let elapsed_big = t1.elapsed();
        println!("large-shader blake3={}", big_digest.finalize().to_hex());

        println!(
            "2000 complex modules (build+opt+usage+write): {:.2}ms ({total_bytes} bytes)",
            elapsed_mod.as_secs_f64() * 1e3
        );
        println!(
            "200 large shaders (Shader::op+opt+write+md5): {:.2}ms ({big_bytes} bytes)",
            elapsed_big.as_secs_f64() * 1e3
        );
    }

    /// Two equal indices, one for a handle marked non-uniform and one for a handle that is
    /// not (when `second_non_uniform` is false): the index arguments of the two handles after
    /// [`REUSE`].
    fn handle_indices(second_non_uniform: bool) -> (V, V) {
        let mut m = Module::default();
        let (i32t, void) = (m.int(32), m.void());
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(tid_ty);
        let tid = m.function("dx.op.threadIdInGroup.i32", tid_ty, Some(Attr::ReadNone), false);
        let bool_t = m.int(1);
        let heap_ty = m.func_ty(i32t, vec![i32t, i32t, bool_t, bool_t]);
        m.ptr(heap_ty);
        let heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t, i32t, i32t]);
        m.ptr(sink_ty);
        let sink = m.function("dx.op.sink", sink_ty, Some(Attr::NoUnwind), false);
        let b = m.new_block();
        let (k95, k0, k1, k218) = (m.i32(95), m.i32(0), m.i32(1), m.i32(218));
        let (yes, no) = (m.bool(true), m.bool(false));
        let lane = m.call(b, tid, vec![k95, k0]);
        let idx_a = m.bin(b, Bin::Add, lane, k1);
        let first = m.call(b, heap, vec![k218, idx_a, no, yes]);
        let idx_b = m.bin(b, Bin::Add, lane, k1);
        let second_flag = if second_non_uniform { yes } else { no };
        let second = m.call(b, heap, vec![k218, idx_b, no, second_flag]);
        m.call(b, sink, vec![k0, first, second]);
        m.terminate(b, Term::Ret);
        m.optimise(REUSE);
        let index = |m: &Module, h: V| {
            let V::Inst(i) = h else { panic!() };
            let Op::Call(_, args) = &m.insts[i as usize].op else { panic!() };
            args[1]
        };
        (index(&m, first), index(&m, second))
    }

    /// The index of each of three heap handles made from one value computed three times, the
    /// handles' non-uniform marks `flags`, after [`REUSE`].
    fn three_handle_indices(flags: [bool; 3]) -> [V; 3] {
        let mut m = Module::default();
        let (i32t, void) = (m.int(32), m.void());
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(tid_ty);
        let tid = m.function("dx.op.threadIdInGroup.i32", tid_ty, Some(Attr::ReadNone), false);
        let bool_t = m.int(1);
        let heap_ty = m.func_ty(i32t, vec![i32t, i32t, bool_t, bool_t]);
        m.ptr(heap_ty);
        let heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t, i32t, i32t, i32t]);
        m.ptr(sink_ty);
        let sink = m.function("dx.op.sink", sink_ty, Some(Attr::NoUnwind), false);
        let b = m.new_block();
        let (k95, k0, k1, k218) = (m.i32(95), m.i32(0), m.i32(1), m.i32(218));
        let no = m.bool(false);
        let lane = m.call(b, tid, vec![k95, k0]);
        let mut handles = Vec::new();
        for flag in flags {
            let index = m.bin(b, Bin::Add, lane, k1);
            let flag = m.bool(flag);
            handles.push(m.call(b, heap, vec![k218, index, no, flag]));
        }
        m.call(b, sink, vec![k0, handles[0], handles[1], handles[2]]);
        m.terminate(b, Term::Ret);
        m.optimise(REUSE);
        let index = |m: &Module, h: V| {
            let V::Inst(i) = h else { panic!() };
            let Op::Call(_, args) = &m.insts[i as usize].op else { panic!() };
            args[1]
        };
        [index(&m, handles[0]), index(&m, handles[1]), index(&m, handles[2])]
    }

    #[test]
    fn the_index_of_a_non_uniform_heap_handle_is_kept_apart_from_an_equal_uniform_one() {
        crate::emit::with_amd_heap_index_split(true, || {
            let (non_uniform, uniform) = handle_indices(false);
            assert_ne!(non_uniform, uniform);
            let (first, second) = handle_indices(true);
            assert_eq!(first, second);
        });
    }

    #[test]
    fn indices_of_one_kind_still_merge_after_one_of_the_other_kind() {
        crate::emit::with_amd_heap_index_split(true, || {
            let [u, n1, n2] = three_handle_indices([false, true, true]);
            assert_ne!(u, n1);
            assert_eq!(n1, n2);
            let [n, u1, u2] = three_handle_indices([true, false, false]);
            assert_ne!(n, u1);
            assert_eq!(u1, u2);
            let [a, b, c] = three_handle_indices([true, true, true]);
            assert!(a == b && b == c);
        });
    }

    #[test]
    fn heap_indices_merge_normally_when_amd_split_is_off() {
        // Non-AMD default: REUSE merges equal indices regardless of handle kind,
        // preserving byte-for-byte identical output on NVIDIA/Intel.
        crate::emit::with_amd_heap_index_split(false, || {
            let (non_uniform, uniform) = handle_indices(false);
            assert_eq!(non_uniform, uniform);
        });
    }
}
