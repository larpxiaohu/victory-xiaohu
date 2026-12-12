//! CPU thread-time across title presents. Categories and parallel workers can overlap.
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Submit,
    Copy,
    Texture,
    Fence,
    Streaming,
    Pipeline,
    Allocator,
}

const KINDS: usize = Kind::Allocator as usize + 1;
static ENABLED: AtomicBool = AtomicBool::new(false);
static TOTALS: [Mutex<Total>; KINDS] = [const { Mutex::new(Total::new()) }; KINDS];

pub(crate) fn init() {
    let enabled = std::env::var("XIAOHU_SLOW_FRAME_TRACE").as_deref() == Ok("1");
    ENABLED.store(enabled, Ordering::Relaxed);
    tracing::info!(enabled, "slow frame trace (XIAOHU_SLOW_FRAME_TRACE)");
}

// Integrate the number of active calls. Each lock covers only bookkeeping,
// never the operation being measured. A present can sample an unfinished call.
pub(super) struct Total {
    updated: Option<Instant>,
    pub(super) active: u32,
    pub(super) ns: u64,
    starts: u64,
}

impl Total {
    pub(super) const fn new() -> Self {
        Self {
            updated: None,
            active: 0,
            ns: 0,
            starts: 0,
        }
    }

    pub(super) fn advance(&mut self, now: Instant) {
        if let Some(last) = self.updated.replace(now) {
            self.ns += (now - last).as_nanos() as u64 * u64::from(self.active);
        }
    }
}

impl Kind {
    #[inline]
    pub(crate) fn enter(self) -> Option<Guard> {
        if !ENABLED.load(Ordering::Relaxed) {
            return None;
        }
        let mut total = TOTALS[self as usize].lock().unwrap();
        total.advance(Instant::now());
        total.starts += 1;
        total.active += 1;
        Some(Guard(self))
    }
}

pub(crate) struct Guard(Kind);

impl Drop for Guard {
    fn drop(&mut self) {
        let mut total = TOTALS[self.0 as usize].lock().unwrap();
        total.advance(Instant::now());
        total.active -= 1;
    }
}

#[derive(Clone, Copy, Default)]
struct Boundary {
    at: Option<Instant>,
    // Cumulative thread-nanoseconds and calls started.
    totals: [(u64, u64); KINDS],
}

impl Boundary {
    fn activity(self, before: Self) -> [(u64, u64); KINDS] {
        std::array::from_fn(|i| {
            let (ns, starts) = self.totals[i];
            let (old_ns, old_starts) = before.totals[i];
            ((ns - old_ns) / 1000, starts - old_starts)
        })
    }
}

#[derive(Default)]
pub(crate) struct Frames {
    ring: [Boundary; 3],
    sequence: u64,
}

impl Frames {
    pub(crate) fn present(&mut self, now: Instant) {
        if !ENABLED.load(Ordering::Relaxed) {
            return;
        }
        let here = self.sequence as usize % self.ring.len();
        let before = self.ring[(here + 2) % 3];
        let earlier = self.ring[(here + 1) % 3];
        let current = Boundary {
            at: Some(now),
            totals: std::array::from_fn(|i| {
                let mut total = TOTALS[i].lock().unwrap();
                total.advance(Instant::now());
                (total.ns, total.starts)
            }),
        };
        self.ring[here] = current;
        self.sequence += 1;
        if let Some(last) = before.at {
            let interval = now.duration_since(last);
            if interval > Duration::from_millis(50) {
                let previous = earlier.at.map(|_| before.activity(earlier));
                tracing::info!(
                    present = self.sequence, frame_us = interval.as_micros() as u64,
                    current = ?current.activity(before), previous = ?previous,
                    "slow frame trace: (thread_us, starts) for submit, copy, texture, fence, streaming, pipeline, allocator"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfinished_parallel_calls_contribute_to_both_present_intervals() {
        let start = Instant::now();
        let mut total = Total::new();
        let sample = |total: &mut Total, ms| {
            total.advance(start + Duration::from_millis(ms));
            total.ns
        };
        sample(&mut total, 0);
        total.active = 1;
        sample(&mut total, 5);
        total.active = 2;
        let first = sample(&mut total, 10);
        sample(&mut total, 14);
        total.active = 1;
        let second = sample(&mut total, 20);
        assert_eq!((first, second - first), (15_000_000, 14_000_000));
    }
}
