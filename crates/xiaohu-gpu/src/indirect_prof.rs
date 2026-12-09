//! Verification counters for the `=verify` modes of the indirect/views/barriers
//! CPU optimization switches.
//!
//! When any switch is in `SwitchMode::Verify`, both the old and new paths run
//! side by side, every checked operation increments `ok` or `diff`, the first
//! few differences per switch are logged with details, and a summary line is
//! emitted every 5 seconds from `shadow::memory_line`.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::perf_flags::SwitchMode;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum VerifySwitch {
    FastIndirect = 0,
    FastPlacedView = 1,
    FastViewCopy = 2,
    FastRefresh = 3,
    FastBarriers = 4,
}

const N: usize = 5;
const MAX_DIFF_LOGS: u64 = 16;

static OK: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static DIFF: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

#[inline]
pub(crate) fn note_ok(sw: VerifySwitch) {
    OK[sw as usize].fetch_add(1, Relaxed);
}

#[cold]
pub(crate) fn note_diff(sw: VerifySwitch, detail: std::fmt::Arguments<'_>) {
    let n = DIFF[sw as usize].fetch_add(1, Relaxed) + 1;
    if n <= MAX_DIFF_LOGS {
        let name = match sw {
            VerifySwitch::FastIndirect => "XIAOHU_FAST_INDIRECT",
            VerifySwitch::FastPlacedView => "XIAOHU_FAST_PLACED_VIEW",
            VerifySwitch::FastViewCopy => "XIAOHU_FAST_VIEW_COPY",
            VerifySwitch::FastRefresh => "XIAOHU_FAST_REFRESH",
            VerifySwitch::FastBarriers => "XIAOHU_FAST_BARRIERS",
        };
        tracing::warn!(switch = name, diff_num = n, "verify mismatch: {detail}");
    }
}

/// Logs cumulative verify counters every 5 seconds whenever any switch is in
/// `SwitchMode::Verify`.
pub(crate) fn report() {
    let any_verify = crate::perf_flags::fast_indirect() == SwitchMode::Verify
        || crate::perf_flags::fast_placed_view() == SwitchMode::Verify
        || crate::perf_flags::fast_view_copy() == SwitchMode::Verify
        || crate::perf_flags::fast_refresh() == SwitchMode::Verify
        || crate::perf_flags::fast_barriers() == SwitchMode::Verify;
    if !any_verify {
        return;
    }
    tracing::info!(
        "verify-counters: fast_indirect ok={} diff={} | fast_placed_view ok={} diff={} | \
         fast_view_copy ok={} diff={} | fast_refresh ok={} diff={} | fast_barriers ok={} diff={}",
        OK[0].load(Relaxed),
        DIFF[0].load(Relaxed),
        OK[1].load(Relaxed),
        DIFF[1].load(Relaxed),
        OK[2].load(Relaxed),
        DIFF[2].load(Relaxed),
        OK[3].load(Relaxed),
        DIFF[3].load(Relaxed),
        OK[4].load(Relaxed),
        DIFF[4].load(Relaxed),
    );
}
