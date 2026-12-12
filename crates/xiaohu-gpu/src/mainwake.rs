//! Raw QPC events from the retail job-group wait, final signal and title Present.
//! Formatting and I/O stay on the reporting thread.
use std::fmt::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::{
    Foundation::{GetLastError, SetLastError},
    System::{
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        Threading::GetCurrentThreadId,
    },
};

const CAPACITY: usize = 8192;
struct Event {
    tick: i64,
    kind: char,
    tid: u32,
    handle: usize,
}
static EVENTS: OnceLock<SyncSender<Event>> = OnceLock::new();
static MAIN: AtomicU32 = AtomicU32::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);

pub fn requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool_default_off(&ON, "XIAOHU_DIAG_MAINWAKE", "job-group wake timing")
}

pub fn mark_main() {
    if EVENTS.get().is_some() {
        MAIN.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    }
}

pub fn is_main() -> bool {
    MAIN.load(Ordering::Relaxed) == unsafe { GetCurrentThreadId() }
}

#[inline]
pub(crate) fn present() {
    if EVENTS.get().is_some() {
        event('P', 0);
    }
}

pub fn event(kind: char, handle: usize) {
    let Some(events) = EVENTS.get() else { return };
    let error = unsafe { GetLastError() };
    let mut tick = 0;
    unsafe { QueryPerformanceCounter(&mut tick) };
    let tid = unsafe { GetCurrentThreadId() };
    if events
        .try_send(Event {
            tick,
            kind,
            tid,
            handle,
        })
        .is_err()
    {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
    unsafe { SetLastError(error) };
}

pub struct Recorder {
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn start() -> Option<Recorder> {
    let mut hz = 0;
    if unsafe { QueryPerformanceFrequency(&mut hz) } == 0 || hz <= 0 {
        return None;
    }
    let (sender, events) = mpsc::sync_channel::<Event>(CAPACITY);
    let (stop, stopping) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("mainwake-report".into())
        .spawn(move || {
            let mut batch = String::new();
            loop {
                let finished = stopping.recv_timeout(Duration::from_secs(1))
                    != Err(mpsc::RecvTimeoutError::Timeout);
                batch.clear();
                for e in events.try_iter().take(CAPACITY) {
                    let _ = write!(batch, " {}:{}:{}:{:x}", e.tick, e.kind, e.tid, e.handle);
                }
                let lost = LOST.swap(0, Ordering::Relaxed);
                tracing::info!("mainwake hz={hz} lost={lost} events={batch}");
                if finished {
                    break;
                }
            }
        })
        .map_err(|err| tracing::warn!("mainwake reporter unavailable: {err}"))
        .ok()?;
    let recorder = Recorder {
        stop,
        worker: Some(worker),
    };
    EVENTS.set(sender).ok()?;
    Some(recorder)
}
