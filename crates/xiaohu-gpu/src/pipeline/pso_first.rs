//! Opt-in frame attribution for pipeline creation and first-use stalls.
//! Completed operations are charged to their start token. Late completions
//! can therefore contribute another row for a token in a later report.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool_default_off(&ON, "XIAOHU_DIAG_PSO_FIRST", "per-frame pipeline creation and reads")
}

#[derive(Clone, Copy)]
pub(super) enum Event {
    WithBlob,
    Cold,
    Read,
    Wait,
}

#[derive(Default)]
struct Timing {
    count: u64,
    total_us: u64,
    max_us: u64,
}

type Frames = BTreeMap<u64, [Timing; 4]>;
const LIMIT: usize = 256;
static FRAMES: Mutex<Frames> = Mutex::new(BTreeMap::new());
static DROPPED: AtomicU64 = AtomicU64::new(0);

fn add(frames: &mut Frames, frame: u64, event: Event, us: u64) -> bool {
    if frames.len() == LIMIT && !frames.contains_key(&frame) {
        return false;
    }
    let stat = &mut frames.entry(frame).or_default()[event as usize];
    stat.count += 1;
    stat.total_us += us;
    stat.max_us = stat.max_us.max(us);
    true
}

pub(super) fn record(frame: u64, event: Event, elapsed: Duration) {
    if let Ok(mut frames) = FRAMES.try_lock() {
        if add(&mut frames, frame, event, elapsed.as_micros() as u64) {
            return;
        }
    }
    DROPPED.fetch_add(1, Relaxed);
}

pub(crate) fn report() {
    if !enabled() {
        return;
    }
    let Ok(mut guard) = FRAMES.try_lock() else { return };
    let frames = std::mem::take(&mut *guard);
    let dropped = DROPPED.swap(0, Relaxed);
    drop(guard);
    if frames.is_empty() && dropped == 0 {
        return;
    }
    let mut rows = String::new();
    for (frame, stats) in frames {
        let _ = write!(rows, " {frame}");
        for stat in stats {
            let _ = write!(rows, "|{}/{}/{}", stat.count, stat.total_us, stat.max_us);
        }
    }
    tracing::info!(dropped, "pipeline first-use (frame|blob_create|cold_create|disk_read|draw_wait; count/total_us/max_us):{rows}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_attribution_keeps_categories_and_bounds_rows() {
        let mut frames = Frames::new();
        for frame in 0..LIMIT as u64 {
            assert!(add(&mut frames, frame, Event::Read, 5));
        }
        assert!(add(&mut frames, 0, Event::Read, 11));
        assert!(add(&mut frames, 0, Event::Cold, 20));
        assert!(add(&mut frames, 0, Event::Wait, 50));
        assert!(add(&mut frames, 0, Event::Wait, 125));
        let wait = &frames[&0][Event::Wait as usize];
        assert_eq!((wait.count, wait.total_us, wait.max_us), (2, 175, 125));
        assert!(!add(&mut frames, LIMIT as u64, Event::Read, 7));
        let s = &frames[&0][Event::Read as usize];
        assert_eq!((s.count, s.total_us, s.max_us), (2, 16, 11));
        assert_eq!(frames[&1][Event::Cold as usize].count, 0);
        assert_eq!(frames[&0][Event::Cold as usize].total_us, 20);
    }
}
