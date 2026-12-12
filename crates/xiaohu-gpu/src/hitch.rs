//! Host thread-time overlapping each interval between title presents.
//! A frame boundary splits open calls, including calls on background workers.
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use crate::slowtrace::Total;

static ENABLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn init() {
    static FLAG: OnceLock<bool> = OnceLock::new();
    ENABLED.store(
        crate::perf_flags::env_bool_default_off(
            &FLAG,
            "XIAOHU_HITCH_EXPLAIN",
            "explain title frames over 50 ms",
        ),
        Ordering::Relaxed,
    );
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    HeapPass,
    Pipeline,
    Allocation,
    Paging,
    FileRead,
    ThinSettle,
    Present,
}

const KINDS: usize = Kind::Present as usize + 1;

struct Window {
    since: Option<Instant>,
    totals: [Total; KINDS],
}

impl Window {
    const fn new() -> Self {
        Self {
            since: None,
            totals: [const { Total::new() }; KINDS],
        }
    }

    fn finish(&mut self, now: Instant) -> Option<(Duration, [u64; KINDS])> {
        let elapsed = self.since.replace(now).map(|last| now - last);
        let us = self.totals.each_mut().map(|total| {
            total.advance(now);
            std::mem::take(&mut total.ns) / 1000
        });
        elapsed
            .filter(|dt| *dt > Duration::from_millis(50))
            .map(|dt| (dt, us))
    }
}

// This lock protects timestamps and counters only. File, driver and logging
// calls all run outside it.
static WINDOW: Mutex<Window> = Mutex::new(Window::new());

impl Kind {
    #[inline]
    pub(crate) fn enter(self) -> Option<Guard> {
        if !ENABLED.load(Ordering::Relaxed) {
            return None;
        }
        let mut window = WINDOW.lock().unwrap();
        let total = &mut window.totals[self as usize];
        total.advance(Instant::now());
        total.active += 1;
        Some(Guard(self))
    }
}

pub(crate) struct Guard(Kind);

impl Drop for Guard {
    fn drop(&mut self) {
        let mut window = WINDOW.lock().unwrap();
        let total = &mut window.totals[self.0 as usize];
        total.advance(Instant::now());
        total.active -= 1;
    }
}

/// Keep the returned guard across the host-side file read.
#[inline]
#[must_use]
pub fn file_read() -> impl Sized {
    Kind::FileRead.enter()
}

pub(crate) fn present(frame: u64) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let sample = {
        let mut window = WINDOW.lock().unwrap();
        window.finish(Instant::now())
    };
    if let Some((
        elapsed,
        [
            heap_pass_us,
            pipeline_us,
            allocation_us,
            paging_api_us,
            file_read_us,
            thin_settle_us,
            dxgi_present_us,
        ],
    )) = sample
    {
        tracing::info!(
            frame,
            frame_us = elapsed.as_micros() as u64,
            heap_pass_us,
            pipeline_us,
            allocation_us,
            paging_api_us,
            file_read_us,
            thin_settle_us,
            dxgi_present_us,
            "hitch explainer: title present interval, overlapping host thread-microseconds"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_between_file_calls_is_excluded() {
        let mut window = Window::new();
        let start = Instant::now();
        assert!(window.finish(start).is_none());
        let file = Kind::FileRead as usize;
        for (ms, active) in [(5, 1), (10, 0), (70, 1), (72, 0)] {
            window.totals[file].advance(start + Duration::from_millis(ms));
            window.totals[file].active = active;
        }
        let (_, us) = window.finish(start + Duration::from_millis(100)).unwrap();
        assert_eq!(us[file], 7_000);
    }

    #[test]
    fn hitch_window_splits_open_calls_and_excludes_exactly_50_ms() {
        let mut window = Window::new();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let file = Kind::FileRead as usize;
        assert!(window.finish(start).is_none());
        window.totals[file].advance(at(40));
        window.totals[file].active = 2;
        assert!(window.finish(at(50)).is_none());
        window.totals[file].advance(at(60));
        window.totals[file].active = 1;
        let (elapsed, us) = window.finish(at(101)).unwrap();
        assert_eq!(elapsed, Duration::from_millis(51));
        assert_eq!(us[file], 61_000);
        assert_eq!(us[Kind::HeapPass as usize], 0);
    }
}
