//! Tracy WAIT / HOLD lock-zone wrappers for diagnosing lock contention tails.
//! Compiles down to plain mutex locks when the `tracy` feature is off.

use std::ops::{Deref, DerefMut};
use std::sync::MutexGuard;

/// A [`MutexGuard`] paired with a Tracy HOLD zone.
///
/// `_hold` is declared before `guard` so Rust drops `_hold` first: the HOLD
/// zone closes immediately before the mutex is released, preventing false
/// overlap between consecutive holders on different threads.
pub(crate) struct Held<'a, T> {
    _hold: xiaohu_tracy::Zone,
    guard: MutexGuard<'a, T>,
}

impl<'a, T> Held<'a, T> {
    #[inline(always)]
    pub(crate) fn new(hold: xiaohu_tracy::Zone, guard: MutexGuard<'a, T>) -> Self {
        Self { _hold: hold, guard }
    }
}

impl<T> Deref for Held<'_, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for Held<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// Locks `$mutex` with coarse Tracy WAIT and HOLD zones.
macro_rules! lock_zone {
    ($mutex:expr, $wait:literal, $hold:literal) => {{
        let guard = {
            let _wait = xiaohu_tracy::zone!($wait);
            ($mutex).lock().unwrap_or_else(|e| e.into_inner())
        };
        $crate::lockzone::Held::new(xiaohu_tracy::zone!($hold), guard)
    }};
}

/// Locks `$mutex` with fine Tracy WAIT and HOLD zones (`XIAOHU_TRACY_FINE=1`).
macro_rules! lock_zone_fine {
    ($mutex:expr, $wait:literal, $hold:literal) => {{
        let guard = {
            let _wait = xiaohu_tracy::zone_fine!($wait);
            ($mutex).lock().unwrap_or_else(|e| e.into_inner())
        };
        $crate::lockzone::Held::new(xiaohu_tracy::zone_fine!($hold), guard)
    }};
}

pub(crate) use {lock_zone, lock_zone_fine};
