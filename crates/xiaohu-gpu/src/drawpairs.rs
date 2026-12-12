//! Opportunity counter for consecutive direct draws in the same recording.
//! Counts overlapping pairs. No command or binding is changed.
use crate::host::HostList;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;
use xiaohu_shader::dxbc::{Container, FourCC};

#[inline]
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool_default_off(
        &ON,
        "XIAOHU_DIAG_DRAWPAIRS",
        "count adjacent direct draw pairs",
    )
}

#[inline]
pub(crate) fn interrupt(list: &HostList) {
    if let Some(broken) = &list.pair_broken {
        broken.store(true, Relaxed);
    }
}

// Prepared once for the actual VS/PS bytecode. Unknown signatures fail closed.
pub(crate) fn shader_ok(bytes: &[u8]) -> bool {
    let Ok(container) = Container::parse(bytes) else {
        return false;
    };
    container
        .part(FourCC::ISG1)
        .is_some_and(|part| signature_ok(part.data))
}

fn signature_ok(data: &[u8]) -> bool {
    let word = |at: usize| {
        data.get(at..at + 4)
            .map(|s| u32::from_le_bytes(s.try_into().unwrap()) as usize)
    };
    let (Some(count), Some(start)) = (word(0), word(4)) else {
        return false;
    };
    if start < 8 || start > data.len() || count > (data.len() - start) / 32 {
        return false;
    }
    (0..count).all(|i| {
        let row = start + 32 * i;
        let Some(name) = word(row + 4).and_then(|at| data.get(at..)) else {
            return false;
        };
        let Some(end) = name.iter().position(|&c| c == 0) else {
            return false;
        };
        end != 0
            && word(row + 12) != Some(7)
            && !name[..end].eq_ignore_ascii_case(b"SV_PrimitiveID")
    })
}

#[derive(Default)]
pub(crate) struct PairState {
    pub previous: Option<Draw>,
    pub shader_ok: bool,
}

pub(crate) struct History(pub Option<Box<PairState>>);

impl History {
    fn new(enabled: bool) -> Self {
        Self(enabled.then(Box::default))
    }
}

impl Default for History {
    fn default() -> Self {
        Self::new(enabled())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Draw {
    first: u32,
    count: u32,
    base: Option<i32>,
    instance: u32,
    topology: u32,
    pso: usize,
    frame: u64,
    list_key: (u64, u64),
    descriptor_seq: u64,
}

impl Draw {
    pub(crate) fn candidate(
        topology: u32,
        count: u32,
        instances: u32,
        first: u32,
        base: Option<i32>,
        instance: u32,
        pso: usize,
        list_key: (u64, u64),
        allowed: bool,
    ) -> Option<Self> {
        let width = match topology {
            1 => 1,
            2 => 2,
            4 => 3,
            _ => return None,
        };
        if !allowed
            || instances != 1
            || pso == 0
            || count == 0
            || count % width != 0
            || first.checked_add(count).is_none()
        {
            return None;
        }
        Some(Self {
            first,
            count,
            base,
            instance,
            topology,
            pso,
            frame: crate::frame::current(),
            list_key,
            descriptor_seq: crate::descriptor::stage::seq(),
        })
    }

    fn joins(self, next: Self) -> bool {
        self.first.checked_add(self.count) == Some(next.first)
            && self.base == next.base
            && self.instance == next.instance
            && self.pso == next.pso
            && self.list_key == next.list_key
            && self.topology == next.topology
            && self.frame == next.frame
            && self.descriptor_seq == next.descriptor_seq
            && self
                .count
                .checked_add(next.count)
                .is_some_and(|n| self.base.is_some() || n != 3)
    }
}

static CALLS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static PAIRS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) fn observe(
    list: &HostList,
    previous: &mut Option<Draw>,
    current: Option<Draw>,
    indexed: bool,
) {
    let slot = usize::from(indexed);
    CALLS[slot].fetch_add(1, Relaxed);
    if list.pair_broken.as_ref().is_some_and(|broken| !broken.swap(false, Relaxed))
        && let (Some(a), Some(b)) = (*previous, current)
        && a.joins(b)
    {
        PAIRS[slot].fetch_add(1, Relaxed);
    }
    *previous = current;
}

pub(crate) fn report() {
    if !enabled() {
        return;
    }
    static START: OnceLock<Instant> = OnceLock::new();
    static SECOND: AtomicU64 = AtomicU64::new(0);
    let now = START.get_or_init(Instant::now).elapsed().as_secs();
    if SECOND.fetch_max(now, Relaxed) < now {
        tracing::info!(
            direct_calls = CALLS[0].swap(0, Relaxed),
            direct_pairs = PAIRS[0].swap(0, Relaxed),
            indexed_calls = CALLS[1].swap(0, Relaxed),
            indexed_pairs = PAIRS[1].swap(0, Relaxed),
            "adjacent direct draw candidates since last report (overlapping pairs)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_histories_have_no_draw_slot() {
        assert!(History::new(false).0.is_none());
        assert!(History::new(true).0.as_deref().unwrap().previous.is_none());
    }

    #[test]
    fn join_requires_matching_contiguous_ranges_and_draw_local_semantics() {
        let a = Draw::candidate(4, 6, 1, 0, None, 0, 1, (1, 0), true).unwrap();
        let b = Draw { first: 6, ..a };
        assert!(a.joins(b));
        assert!(!a.joins(Draw { first: 7, ..b }));
        assert!(!a.joins(Draw { base: Some(0), ..b }));
        assert!(!a.joins(Draw { instance: 1, ..b }));
        for (topology, count, instances) in [(5, 6, 1), (4, 4, 1), (4, 6, 2)] {
            assert!(
                Draw::candidate(topology, count, instances, 0, None, 0, 1, (1, 0), true).is_none()
            );
        }
        assert!(Draw::candidate(4, 3, 1, 0, Some(0), 0, 1, (1, 0), true).is_some());
    }

    #[test]
    fn unknown_or_primitive_id_input_is_excluded() {
        let mut sig = vec![0; 40];
        sig[0] = 1;
        sig[4] = 8;
        sig[12] = 40;
        sig.extend_from_slice(b"TEXCOORD\0");
        assert!(signature_ok(&sig));
        sig[20] = 7;
        assert!(!signature_ok(&sig));
        sig[20] = 0;
        sig.truncate(40);
        sig.extend_from_slice(b"sv_primitiveid\0");
        assert!(!signature_ok(&sig));
        assert!(!signature_ok(&sig[..39]));
    }
}
