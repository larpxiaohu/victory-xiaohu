use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

static ENABLED: AtomicBool = AtomicBool::new(false);
// A single snapshot contains current depth (low word) and peak (high word).
// The queue cannot hold 2^32 live listings in practice; saturate if it ever does.
#[derive(Default)]
struct Depth(AtomicU64);

impl Depth {
    fn set(&self, n: usize) {
        let n = n.min(u32::MAX as usize) as u64;
        let _ = self.0.fetch_update(Relaxed, Relaxed, |old| {
            Some(((old >> 32).max(n) << 32) | n)
        });
    }

    fn current(&self) -> usize {
        self.0.load(Relaxed) as u32 as usize
    }

    fn take_peak(&self) -> u64 {
        let old = self.0.fetch_update(Relaxed, Relaxed, |old| {
            let current = old & u32::MAX as u64;
            Some((current << 32) | current)
        }).unwrap();
        old >> 32
    }
}

static DEPTH: Depth = Depth(AtomicU64::new(0));
pub(super) static BUSY: AtomicUsize = AtomicUsize::new(0);
pub(super) static WORKERS: AtomicUsize = AtomicUsize::new(0);
pub(super) static STALE: AtomicU64 = AtomicU64::new(0);

pub(super) fn enabled() -> bool {
    ENABLED.load(Relaxed)
}

// Called while holding READY, including when a stale entry is removed.
pub(super) fn depth(n: usize) {
    DEPTH.set(n);
}

#[derive(Default)]
pub(super) struct SubmitTimes {
    pub(super) queued: Duration,
    pub(super) idle: Duration,
    pub(super) running: Duration,
}

static SUBMIT_US: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

impl SubmitTimes {
    pub(super) fn record(self, elapsed: Duration) {
        let other = elapsed.saturating_sub(self.queued + self.idle + self.running);
        for (counter, time) in SUBMIT_US
            .iter()
            .zip([self.queued, self.idle, self.running, other])
        {
            counter.fetch_add(time.as_micros() as u64, Relaxed);
        }
    }
}

pub(super) fn start() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    if !crate::perf_flags::env_bool_default_off(
        &FLAG,
        "XIAOHU_DIAG_THINQUEUE",
        "thin-list queue diagnostics",
    ) {
        return false;
    }
    if let Err(error) = std::thread::Builder::new()
        .name("thin-queue-diag".into())
        .spawn(report)
    {
        tracing::warn!(%error, "thin-list queue diagnostics unavailable");
        return false;
    }
    ENABLED.store(true, Relaxed);
    true
}

#[cfg(test)]
#[test]
fn peak_includes_standing_depth_at_each_boundary() {
    let depth = Depth::default();
    depth.set(10);
    assert_eq!(depth.take_peak(), 10);
    depth.set(9);
    assert_eq!(depth.current(), 9);
    assert_eq!(depth.take_peak(), 10);
    assert_eq!(depth.take_peak(), 9);
}

// Sample independently of submit cadence so long stalls and idle gaps are visible.
fn report() {
    let mut window = Instant::now();
    let (mut samples, mut depths, mut busy, mut idle) = (0usize, 0usize, 0usize, 0usize);
    loop {
        std::thread::sleep(Duration::from_millis(10));
        samples += 1;
        depths += DEPTH.current();
        let active = BUSY.load(Relaxed);
        busy += active;
        idle += WORKERS.load(Relaxed).saturating_sub(active);
        if window.elapsed() < Duration::from_secs(1) {
            continue;
        }
        let us = SUBMIT_US.each_ref().map(|counter| counter.swap(0, Relaxed));
        let peak = DEPTH.take_peak();
        tracing::info!(
            window_ms = window.elapsed().as_millis() as u64,
            samples,
            queue_depth_mean = depths as f64 / samples as f64,
            queue_depth_peak = peak,
            translators_busy_mean = busy as f64 / samples as f64,
            translators_idle_mean = idle as f64 / samples as f64,
            stale_pops = STALE.swap(0, Relaxed),
            submit_translate_queued_us = us[0],
            submit_translate_idle_us = us[1],
            submit_wait_running_us = us[2],
            submit_other_us = us[3],
            "thin-list queue diagnostics (submit totals approximate at window boundaries)"
        );
        (samples, depths, busy, idle) = (0, 0, 0, 0);
        window = Instant::now();
    }
}
