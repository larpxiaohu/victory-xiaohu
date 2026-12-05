//! The title's `Sleep`, `SleepEx`, and `SwitchToThread`, passed to the host
//! with `Sleep`'s call site noted for frame-wait diagnostics
//! (`xiaohu_gpu::framewaits`), plus opt-in adaptive high-resolution spin-yield
//! backoff (`VICTORY_HLE_FAST=1` / `VICTORY_SPIN_BACKOFF=1` /
//! `XIAOHU_SPIN_BACKOFF=1`, strictly off when unset).
//!
//! When spin backoff is enabled:
//! - Preserves a 20-second startup pass-through window so early init DAG
//!   workers never experience timer skew.
//! - Never delays `THREAD_PRIORITY_TIME_CRITICAL` (`15`, audio) threads,
//!   caching the thread's priority against a shared epoch bumped by
//!   `kernel::SetThreadPriority`.
//! - Gives short handoff spins the full 8-yield / 150 us grace period before
//!   escalating to 150 us -> 400 us `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`
//!   ticks, slashing busy-spin CPU wattage and SMT contention while preserving
//!   sub-millisecond wake-up latency and Win32 `GetLastError()`.
#![allow(non_snake_case)]

use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, SetLastError};
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentThread,
    GetThreadPriority, INFINITE, SetWaitableTimerEx, TIMER_ALL_ACCESS, WaitForSingleObject,
};

use crate::{HleModule, hle_export, runtime};

/// Bumped whenever `kernel::SetThreadPriority` succeeds so per-thread
/// `TIME_CRITICAL` priority caches stay exact with zero locking.
static PRIORITY_EPOCH: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(crate) fn priority_epoch() -> u64 {
    PRIORITY_EPOCH.load(Ordering::Acquire)
}

#[inline]
pub(crate) fn bump_priority_epoch() {
    PRIORITY_EPOCH.fetch_add(1, Ordering::Release);
}

fn spin_backoff_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_HLE_FAST").is_some_and(|v| v == "1")
            || std::env::var_os("VICTORY_SPIN_BACKOFF").is_some_and(|v| v == "1")
            || std::env::var_os("XIAOHU_SPIN_BACKOFF").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "Xiaohu adaptive spin-yield backoff enabled (Sleep(0)/SleepEx(0,0)/SwitchToThread)"
            );
        }
        on
    })
}

const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
const STARTUP_BYPASS: Duration = Duration::from_secs(20);
const RESET_GAP: Duration = Duration::from_micros(64);
const MIN_STREAK: u32 = 8;
const PHASE1_AT: Duration = Duration::from_micros(150);
const PHASE2_AT: Duration = Duration::from_micros(500);
const PHASE1_WAIT_100NS: i64 = -1_500; // 150 us relative
const PHASE2_WAIT_100NS: i64 = -4_000; // 400 us relative

static STARTUP_AT: OnceLock<Instant> = OnceLock::new();

#[inline]
fn in_startup_window(now: Instant, startup: Instant) -> bool {
    now.saturating_duration_since(startup) < STARTUP_BYPASS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Yield,
    HighResWait(i64),
}

struct BackoffState {
    last_yield: Option<Instant>,
    streak_start: Instant,
    streak: u32,
    priority_epoch: u64,
    time_critical: bool,
}

impl BackoffState {
    fn new(now: Instant) -> Self {
        Self {
            last_yield: None,
            streak_start: now,
            streak: 0,
            priority_epoch: 0,
            time_critical: false,
        }
    }

    #[inline]
    fn decide_with_startup(
        &mut self,
        now: Instant,
        is_time_critical: bool,
        in_startup: bool,
    ) -> Action {
        if is_time_critical || in_startup {
            self.last_yield = None;
            self.streak = 0;
            self.streak_start = now;
            return Action::Yield;
        }
        match self.last_yield {
            Some(prev) if now.saturating_duration_since(prev) <= RESET_GAP => {
                self.streak = self.streak.saturating_add(1);
            }
            _ => {
                self.streak = 1;
                self.streak_start = now;
            }
        }
        self.last_yield = Some(now);
        if self.streak < MIN_STREAK {
            return Action::Yield;
        }
        let elapsed = now.saturating_duration_since(self.streak_start);
        if elapsed < PHASE1_AT {
            Action::Yield
        } else if elapsed < PHASE2_AT {
            Action::HighResWait(PHASE1_WAIT_100NS)
        } else {
            Action::HighResWait(PHASE2_WAIT_100NS)
        }
    }

    #[inline]
    fn finish_wait(&mut self, after: Instant) {
        self.last_yield = Some(after);
    }
}

struct ThreadSpin {
    state: BackoffState,
    timer: HANDLE,
    timer_checked: bool,
}

impl ThreadSpin {
    fn new() -> Self {
        Self {
            state: BackoffState::new(Instant::now()),
            timer: std::ptr::null_mut(),
            timer_checked: false,
        }
    }

    #[inline]
    fn is_time_critical(&mut self) -> bool {
        let epoch = priority_epoch();
        if self.state.priority_epoch != epoch {
            // SAFETY: querying the calling thread's own priority.
            let prio = unsafe { GetThreadPriority(GetCurrentThread()) };
            self.state.time_critical = prio == THREAD_PRIORITY_TIME_CRITICAL;
            self.state.priority_epoch = epoch;
        }
        self.state.time_critical
    }

    fn wait_high_res(&mut self, due_100ns: i64) -> bool {
        // SAFETY: plain TEB last-error save/restore.
        let saved_err = unsafe { GetLastError() };
        if !self.timer_checked {
            self.timer_checked = true;
            // SAFETY: unnamed high-resolution waitable timer owned by this thread.
            self.timer = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
        }
        let waited = if !self.timer.is_null() {
            // SAFETY: valid timer handle and stack `due_100ns`; no completion routine.
            let ok = unsafe {
                SetWaitableTimerEx(
                    self.timer,
                    &due_100ns,
                    0,
                    None,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                )
            };
            if ok != 0 {
                // SAFETY: waiting on our own thread-local timer.
                unsafe { WaitForSingleObject(self.timer, INFINITE) };
                true
            } else {
                false
            }
        } else {
            false
        };
        // SAFETY: restore caller's Win32 last-error code.
        unsafe { SetLastError(saved_err) };
        waited
    }
}

impl Drop for ThreadSpin {
    fn drop(&mut self) {
        if !self.timer.is_null() {
            // SAFETY: handle created by `CreateWaitableTimerExW` for this thread alone.
            unsafe { CloseHandle(self.timer) };
            self.timer = std::ptr::null_mut();
        }
    }
}

thread_local! {
    static TLS_SPIN: RefCell<ThreadSpin> = RefCell::new(ThreadSpin::new());
}

fn maybe_backoff() -> bool {
    if !spin_backoff_enabled() {
        return false;
    }
    let now = Instant::now();
    if in_startup_window(now, *STARTUP_AT.get_or_init(Instant::now)) {
        return false;
    }
    TLS_SPIN
        .try_with(|cell| {
            let Ok(mut tls) = cell.try_borrow_mut() else {
                return false;
            };
            let tc = tls.is_time_critical();
            match tls.state.decide_with_startup(now, tc, false) {
                Action::Yield => false,
                Action::HighResWait(due_100ns) => {
                    let ok = tls.wait_high_res(due_100ns);
                    if ok {
                        tls.state.finish_wait(Instant::now());
                    }
                    ok
                }
            }
        })
        .unwrap_or(false)
}

/// `Sleep(ms)`: the return address is the place, and it is on the stack
/// only here, before any frame of ours.
#[unsafe(naked)]
extern "system" fn Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {from}", from = sym sleep_from)
}

/// `Sleep(ms)` called from `caller`.
extern "system" fn sleep_from(ms: u32, caller: usize) {
    // An offset past the image's end is a caller above the title, and
    // reads as one.
    let place = runtime::main_image()
        .and_then(|base| caller.checked_sub(base))
        .unwrap_or(0);
    xiaohu_gpu::framewaits::title_sleep(place, ms, || {
        if ms == 0 && maybe_backoff() {
            return;
        }
        // SAFETY: plain wait.
        unsafe { windows_sys::Win32::System::Threading::Sleep(ms) };
    });
}

/// `SleepEx(ms, alertable)`: passes through unchanged unless opt-in spin
/// backoff is active on a non-alertable `SleepEx(0, 0)` spin loop.
pub extern "system" fn SleepEx(ms: u32, alertable: i32) -> u32 {
    if ms == 0 && alertable == 0 && maybe_backoff() {
        return 0;
    }
    // SAFETY: forwarding the title's arguments unchanged.
    unsafe { windows_sys::Win32::System::Threading::SleepEx(ms, alertable) }
}

/// `SwitchToThread()`: passes through unchanged unless opt-in spin backoff
/// engages on a prolonged busy-spin loop.
pub extern "system" fn SwitchToThread() -> i32 {
    if maybe_backoff() {
        return 1;
    }
    // SAFETY: plain yield on the calling thread.
    unsafe { windows_sys::Win32::System::Threading::SwitchToThread() }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "waits",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-synch-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![
            hle_export!(Sleep),
            hle_export!(SleepEx),
            hle_export!(SwitchToThread),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_state_respects_startup_audio_grace_and_phases() {
        let t0 = Instant::now();
        let mut st = BackoffState::new(t0);

        // Startup window always yields.
        assert_eq!(st.decide_with_startup(t0, false, true), Action::Yield);
        assert_eq!(st.streak, 0);

        // TIME_CRITICAL audio always yields.
        assert_eq!(st.decide_with_startup(t0, true, false), Action::Yield);
        assert_eq!(st.streak, 0);

        // First 7 yields stay in grace period even past PHASE1_AT.
        let mut t = t0;
        for _ in 0..7 {
            assert_eq!(st.decide_with_startup(t, false, false), Action::Yield);
            t += Duration::from_micros(25);
        }
        // 8th yield at 175 us (>= 150 us) enters Phase 1 (150 us wait).
        assert_eq!(
            st.decide_with_startup(t, false, false),
            Action::HighResWait(PHASE1_WAIT_100NS)
        );
        // Continuing past 500 us enters Phase 2 (400 us wait).
        let mut t2 = t;
        for _ in 0..10 {
            t2 += Duration::from_micros(40);
            let _ = st.decide_with_startup(t2, false, false);
        }
        assert_eq!(
            st.decide_with_startup(t2 + Duration::from_micros(10), false, false),
            Action::HighResWait(PHASE2_WAIT_100NS)
        );

        // A gap > RESET_GAP resets the streak back to 1 (Yield).
        let after_work = t2 + Duration::from_micros(200);
        assert_eq!(
            st.decide_with_startup(after_work, false, false),
            Action::Yield
        );
        assert_eq!(st.streak, 1);
    }

    #[test]
    fn waits_exports_are_registered() {
        assert_eq!(
            crate::registry::lookup("kernel32.dll", "Sleep"),
            Some(Sleep as *const () as usize)
        );
        assert_eq!(
            crate::registry::lookup("kernel32.dll", "SleepEx"),
            Some(SleepEx as *const () as usize)
        );
        assert_eq!(
            crate::registry::lookup("kernel32.dll", "SwitchToThread"),
            Some(SwitchToThread as *const () as usize)
        );
    }
}
