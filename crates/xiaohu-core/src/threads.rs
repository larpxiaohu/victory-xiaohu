//! Lightweight cross-crate hooks for background thread placement and hybrid
//! CPU core-count hints, registered once at startup by `xiaohu-hle::placement`
//! and consumed by worker pools in `xiaohu-gpu` and `xiaohu-hle` without
//! introducing cyclic crate dependencies.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

static BACKGROUND_HINT: OnceLock<fn()> = OnceLock::new();
static HYBRID_FAST_CORES: AtomicUsize = AtomicUsize::new(0);

/// Register the process-wide background-thread placement callback (for example
/// steering worker threads onto compute-tile E-cores on hybrid Intel CPUs).
pub fn set_background_hint(hint: fn()) {
    let _ = BACKGROUND_HINT.set(hint);
}

/// Apply the registered background-thread placement hint to the calling thread,
/// if one was installed at startup.
#[inline]
pub fn hint_background() {
    if let Some(hint) = BACKGROUND_HINT.get() {
        hint();
    }
}

/// Record the number of P-cores (fast cores) on a hybrid CPU so GPU worker
/// pools (such as parallel command-list recording) avoid oversubscribing them.
pub fn set_hybrid_fast_cores(count: usize) {
    HYBRID_FAST_CORES.store(count, Ordering::Relaxed);
}

/// Return the hybrid P-core count when running on a hybrid CPU, or `None` on
/// homogeneous CPUs.
#[inline]
pub fn hybrid_fast_cores() -> Option<usize> {
    let n = HYBRID_FAST_CORES.load(Ordering::Relaxed);
    (n > 0).then_some(n)
}
