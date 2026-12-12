//! Title-present snapshots. Recycle buffers so a slow log sink cannot stall Present.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::HleModule;

struct Sample {
    frame: u64,
    time: Instant,
    counts: Vec<u64>,
}

struct Capture {
    counters: Vec<&'static AtomicU64>,
    free: Receiver<Sample>,
    ready: SyncSender<Sample>,
    last: u64,
}

static CAPTURE: OnceLock<Mutex<Capture>> = OnceLock::new();

// Temporary while the registry is being built on this thread. Direct exports
// keep the ordinary address and size when counting is disabled.
type Entries = std::collections::HashMap<usize, (usize, &'static AtomicU64)>;
thread_local! {
    static ENTRIES: std::cell::RefCell<Option<Entries>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn register(address: usize, entry: usize, count: &'static AtomicU64) -> usize {
    ENTRIES.with_borrow_mut(|entries| match entries {
        Some(entries) => {
            entries.insert(entry, (address, count));
            entry
        }
        None => address,
    })
}

pub(crate) fn instrument(build: impl FnOnce() -> Vec<HleModule>) -> Vec<HleModule> {
    ENTRIES.set(Some(Entries::new()));
    let mut modules = build();
    let entries = ENTRIES.take().unwrap();
    if !install(&modules, &entries) {
        for export in modules.iter_mut().flat_map(|m| &mut m.exports) {
            if let Some(&(address, _)) = entries.get(&export.address) {
                export.address = address;
            }
        }
    }
    modules
}

fn install(modules: &[HleModule], entries: &Entries) -> bool {
    let mut names = Vec::new();
    let mut counters = Vec::new();
    for module in modules.iter() {
        for export in &module.exports {
            if let Some(&(_, count)) = entries.get(&export.address) {
                names.push((module.name, export.name));
                counters.push(count);
            }
        }
    }

    const BUFFERS: usize = 8;
    let (recycle, free) = sync_channel(BUFFERS);
    let (ready, samples) = sync_channel(BUFFERS);
    for _ in 0..BUFFERS {
        recycle
            .send(Sample {
                frame: 0,
                time: Instant::now(),
                counts: vec![0; names.len()],
            })
            .unwrap();
    }
    if let Err(error) = std::thread::Builder::new()
        .name("HLE call counts".into())
        .spawn(move || report(names, samples, recycle))
    {
        tracing::warn!(%error, "cannot start HLE call count reporter");
        return false;
    }
    let capture = Capture {
        counters,
        free,
        ready,
        last: 0,
    };
    if CAPTURE.set(Mutex::new(capture)).is_err() {
        return false;
    }
    xiaohu_gpu::queue::HLE_COUNT_PRESENT.set(presented).is_ok()
}

fn presented(frame: u64) {
    let Some(capture) = CAPTURE.get() else { return };
    let Ok(mut capture) = capture.try_lock() else {
        return;
    };
    if frame <= capture.last {
        return;
    }
    let Ok(mut sample) = capture.free.try_recv() else {
        return;
    };
    sample.frame = frame;
    sample.time = Instant::now();
    for (slot, count) in sample.counts.iter_mut().zip(&capture.counters) {
        *slot = count.load(Ordering::Relaxed);
    }
    capture.last = frame;
    // Every sample owns one of BUFFERS tokens, so this channel has room.
    let _ = capture.ready.try_send(sample);
}

fn report(names: Vec<(&str, &str)>, samples: Receiver<Sample>, recycle: SyncSender<Sample>) {
    let Ok(mut prev) = samples.recv() else { return };
    let mut start = prev.time;
    let mut first = prev.frame;
    let mut peaks = vec![0; names.len()];
    let mut totals = vec![0; names.len()];
    let mut missed = 0;
    for sample in samples {
        let gap = sample.frame - prev.frame;
        missed += gap - 1;
        for i in 0..names.len() {
            let calls = sample.counts[i].wrapping_sub(prev.counts[i]);
            totals[i] += calls;
            if gap == 1 {
                peaks[i] = peaks[i].max(calls);
            }
        }
        if sample.time.duration_since(start) >= Duration::from_secs(1) {
            let frames = sample.frame - first;
            let mut order: Vec<_> = (0..names.len()).filter(|&i| totals[i] > 0).collect();
            order.sort_unstable_by_key(|&i| (std::cmp::Reverse(totals[i]), names[i]));
            let top: Vec<_> = order
                .iter()
                .take(20)
                .map(|&i| {
                    let (module, name) = names[i];
                    format!(
                        "{module}!{name}={}/{:.2}/{}",
                        totals[i],
                        totals[i] as f64 / frames as f64,
                        peaks[i]
                    )
                })
                .collect();
            tracing::info!(first_frame = first + 1, last_frame = sample.frame, frames, missed,
                top = %top.join(" "), "HLE calls (total/mean per title frame/peak observed single frame)");
            first = sample.frame;
            start = sample.time;
            missed = 0;
            totals.fill(0);
            peaks.fill(0);
        }
        if recycle.send(std::mem::replace(&mut prev, sample)).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    extern "system" fn mixed(a: u64, b: f64, c: u64, d: f64, e: u64, f: f64) -> f64 {
        (a + c + e) as f64 + b + d + f
    }

    #[test]
    fn counted_export_preserves_register_and_stack_arguments() {
        let make_export = || crate::hle_export!("fixture", mixed);
        assert_eq!(make_export().address, mixed as *const () as usize);
        super::ENTRIES.set(Some(super::Entries::new()));
        let entry = make_export().address;
        let entries = super::ENTRIES.take().unwrap();
        let &(direct, count) = entries.get(&entry).unwrap();
        assert_eq!(direct, mixed as *const () as usize);
        assert_eq!(make_export().address, direct);
        type Mixed = extern "system" fn(u64, f64, u64, f64, u64, f64) -> f64;
        // SAFETY: the entry tail-jumps to mixed with its complete Win64 call frame.
        let call: Mixed = unsafe { std::mem::transmute(entry) };
        let before = count.load(Ordering::Relaxed);
        assert_eq!(mixed(1, 2.5, 4, 8.5, 16, 32.5), 64.5);
        assert_eq!(count.load(Ordering::Relaxed), before);
        for _ in 0..3 {
            assert_eq!(call(1, 2.5, 4, 8.5, 16, 32.5), 64.5);
        }
        assert_eq!(count.load(Ordering::Relaxed), before + 3);
    }
}
