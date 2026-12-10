//! One tracing setup for every Xiaohu binary.
//!
//! Filter with `XIAOHU_LOG` (falls back to `VICTORY_LOG`, then `RUST_LOG`), e.g.
//! `XIAOHU_LOG=xiaohu_loader=trace,info`. A plain release build logs info
//! and above whatever the filter asks for; a build with the `diagnostics`
//! feature can log every level and by default logs the layer's own debug
//! lines too.
//!
//! File logging: set `XIAOHU_LOG_FILE=<path>` (or `VICTORY_LOG_FILE=<path>`).
//! Xiaohu `run --execute` and `play` automatically log to
//! `%LOCALAPPDATA%\victory\logs\xiaohu-v3-<timestamp>-<pid>.log` (keeping the
//! 10 newest logs).
//!
//! Async log writer: set `XIAOHU_LOG_THREAD=1` (or `VICTORY_LOG_THREAD=1`) to
//! offload stderr/file writes onto a dedicated `xiaohu-log` thread so pipe
//! backpressure never stalls frame submission. Call [`flush`] before exit.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::policy::ensure_outside_repo;

/// Filename prefix for Xiaohu v3 run log files under `%LOCALAPPDATA%\victory\logs`.
pub const LOG_PREFIX: &str = "xiaohu-v3-";

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// The filter without `XIAOHU_LOG`/`VICTORY_LOG`: info, and in a diagnostics
/// build the debug lines of the layer's own crates (every target starting `xiaohu`).
const DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,xiaohu=debug"
} else {
    "info"
};

/// Maximum queued lines when `XIAOHU_LOG_THREAD=1` / `VICTORY_LOG_THREAD=1`.
const QUEUE: usize = 16_384;

static DROPPED: AtomicU64 = AtomicU64::new(0);
static SENT: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);

/// Waits until queued log lines are flushed (at most 250 ms); instant no-op
/// when synchronous logging (the default) is active.
pub fn flush() {
    let target = SENT.load(Ordering::Acquire);
    if target == 0 {
        return;
    }
    let began = std::time::Instant::now();
    while WRITTEN.load(Ordering::Acquire) < target
        && began.elapsed() < std::time::Duration::from_millis(250)
    {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Formats a UTC Unix timestamp as `YYYYMMDD-HHMMSS`.
fn stamp_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Prepares a fresh `xiaohu-v3-<YYYYMMDD-HHMMSS>-<pid>.log` path inside `logs_dir`,
/// ensuring `logs_dir` is outside the source tree and pruning older `xiaohu-v3-*.log`
/// files so at most the 10 newest remain.
pub fn prepare_run_log(logs_dir: &Path) -> Result<PathBuf> {
    ensure_outside_repo(logs_dir)?;
    std::fs::create_dir_all(logs_dir)
        .with_context(|| format!("creating {}", logs_dir.display()))?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(logs_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(LOG_PREFIX))
                && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("log"))
        })
        .collect();
    old.sort();
    for gone in old.iter().rev().skip(9) {
        let _ = std::fs::remove_file(gone);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    Ok(logs_dir.join(format!("{LOG_PREFIX}{}-{}.log", stamp_utc(now), std::process::id())))
}

#[derive(Clone, Copy)]
enum Dest {
    Console,
    File,
}

struct QueuedLine {
    dest: Dest,
    bytes: Vec<u8>,
    queue: SyncSender<(Dest, Vec<u8>)>,
}

impl Write for QueuedLine {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for QueuedLine {
    fn drop(&mut self) {
        if self.bytes.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.bytes);
        match self.queue.try_send((self.dest, bytes)) {
            Ok(()) => {
                SENT.fetch_add(1, Ordering::AcqRel);
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

struct QueuedWriter {
    dest: Dest,
    queue: SyncSender<(Dest, Vec<u8>)>,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for QueuedWriter {
    type Writer = QueuedLine;

    fn make_writer(&'a self) -> QueuedLine {
        QueuedLine {
            dest: self.dest,
            bytes: Vec::with_capacity(256),
            queue: self.queue.clone(),
        }
    }
}

fn write_loop(lines: Receiver<(Dest, Vec<u8>)>, mut file: Option<std::fs::File>) {
    let mut console = std::io::stderr();
    while let Ok((dest, bytes)) = lines.recv() {
        match dest {
            Dest::Console => {
                let _ = console.write_all(&bytes);
            }
            Dest::File => {
                if let Some(f) = file.as_mut() {
                    let _ = f.write_all(&bytes);
                }
            }
        }
        WRITTEN.fetch_add(1, Ordering::Release);
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let note = format!("xiaohu-log: dropped {dropped} log lines (queue full)\n");
            let _ = console.write_all(note.as_bytes());
            if let Some(f) = file.as_mut() {
                let _ = f.write_all(note.as_bytes());
            }
        }
    }
}

fn open_log_file(path: &OsStr) -> Option<std::fs::File> {
    let p = Path::new(path);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    for attempt in 0..4 {
        match std::fs::OpenOptions::new().create(true).append(true).open(p) {
            Ok(f) => return Some(f),
            Err(_) if attempt < 3 => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => {
                eprintln!(
                    "Xiaohu log file could not be opened ({}): {e}; logging to console only",
                    p.display()
                );
                return None;
            }
        }
    }
    None
}

fn log_file_env() -> Option<std::ffi::OsString> {
    std::env::var_os("XIAOHU_LOG_FILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("VICTORY_LOG_FILE").filter(|v| !v.is_empty()))
}

fn use_async_thread() -> bool {
    let is_one = |k: &str| std::env::var(k).is_ok_and(|v| v.trim() == "1");
    is_one("XIAOHU_LOG_THREAD") || is_one("VICTORY_LOG_THREAD")
}

pub fn init() {
    let filter = filter(
        std::env::var("XIAOHU_LOG").ok(),
        std::env::var("VICTORY_LOG").ok(),
        std::env::var("RUST_LOG").ok(),
    );

    let file = log_file_env().and_then(|p| open_log_file(&p));

    if use_async_thread() {
        let (queue, lines) = std::sync::mpsc::sync_channel::<(Dest, Vec<u8>)>(QUEUE);
        let has_file = file.is_some();
        let started = std::thread::Builder::new()
            .name("xiaohu-log".to_owned())
            .spawn(move || write_loop(lines, file))
            .is_ok();
        if started {
            let file_layer = has_file.then(|| {
                tracing_subscriber::fmt::layer()
                    .with_target(true)
                    .with_ansi(false)
                    .with_writer(QueuedWriter {
                        dest: Dest::File,
                        queue: queue.clone(),
                    })
            });
            let _ = tracing_subscriber::registry()
                .with(CAP)
                .with(filter)
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_target(true)
                        .with_writer(QueuedWriter {
                            dest: Dest::Console,
                            queue,
                        }),
                )
                .with(file_layer)
                .try_init();
            return;
        }
        let retry_file = log_file_env().and_then(|p| open_log_file(&p));
        init_sync(filter, retry_file);
        return;
    }

    init_sync(filter, file);
}

fn init_sync(filter: EnvFilter, file: Option<std::fs::File>) {
    let file_layer = file.map(|f| {
        tracing_subscriber::fmt::layer()
            .with_target(true)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
    });
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_writer(std::io::stderr),
        )
        .with(file_layer)
        .try_init();
}

/// The filter `XIAOHU_LOG`'s value asks for, else `VICTORY_LOG`'s, else
/// `RUST_LOG`'s, else [`DEFAULT`]. Surrounding whitespace goes, as cmd keeps
/// it (`set XIAOHU_LOG=info && ...` stores `"info "`, which the filter would
/// read as a target named `info `), and an empty value is as unset (the
/// filter reads it as no level at all, not even errors).
fn filter(xiaohu: Option<String>, victory: Option<String>, rust: Option<String>) -> EnvFilter {
    [xiaohu, victory, rust]
        .into_iter()
        .flatten()
        .map(|v| v.trim().to_owned())
        .find(|v| !v.is_empty())
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(xiaohu: Option<&str>, victory: Option<&str>, rust: Option<&str>) -> String {
        filter(
            xiaohu.map(str::to_owned),
            victory.map(str::to_owned),
            rust.map(str::to_owned),
        )
        .to_string()
    }

    #[test]
    fn utc_stamp_formats_known_epoch() {
        assert_eq!(stamp_utc(0), "19700101-000000");
        assert_eq!(stamp_utc(1_735_689_600), "20250101-000000");
    }

    #[test]
    fn prepare_run_log_uses_xiaohu_v3_prefix_and_prunes_old() {
        let dir = std::env::temp_dir().join(format!("xiaohu-log-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..12 {
            std::fs::write(dir.join(format!("{LOG_PREFIX}20260101-0000{i:02}-1.log")), "x")
                .unwrap();
        }
        let next = prepare_run_log(&dir).unwrap();
        assert!(
            next.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(LOG_PREFIX)
        );
        let remaining: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
            .collect();
        assert_eq!(remaining.len(), 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_value_is_as_unset() {
        assert_eq!(read(Some(""), None, None), DEFAULT);
        assert_eq!(read(Some("  "), None, None), DEFAULT);
        assert_eq!(read(Some(""), Some("  "), Some("warn")), "warn");
        assert_eq!(read(Some(""), Some("debug"), Some("warn")), "debug");
        let off = filter(Some(String::new()), None, None).max_level_hint();
        assert_ne!(
            off,
            Some(LevelFilter::OFF),
            "an empty XIAOHU_LOG must not silence every line"
        );
    }

    #[test]
    fn the_spaces_cmd_keeps_are_not_part_of_the_filter() {
        assert_eq!(read(Some("info "), None, None), "info");
        assert_eq!(
            read(Some("xiaohu_loader=trace,info "), None, None),
            "xiaohu_loader=trace,info"
        );
        assert_eq!(read(None, Some(" warn "), None), "warn");
        assert_eq!(read(None, None, Some(" debug\r")), "debug");
    }

    #[test]
    fn xiaohu_log_wins_over_victory_and_rust_log() {
        assert_eq!(read(Some("warn"), Some("debug"), Some("trace")), "warn");
        assert_eq!(read(None, Some("debug"), Some("trace")), "debug");
        assert_eq!(read(None, None, Some("trace")), "trace");
        assert_eq!(read(None, None, None), DEFAULT);
    }
}
