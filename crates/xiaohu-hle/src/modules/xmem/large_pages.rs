//! Startup-only large-page backing for large host-backed XMemAllocDefault blocks.
//! A bitmap keeps allocation bounded. A race for a run falls back to the host heap.
use std::alloc::Layout;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, GetLastError};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, SE_LOCK_MEMORY_NAME, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Memory::{
    GetLargePageMinimum, MEM_COMMIT, MEM_LARGE_PAGES, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SLOT: usize = 1 << 20;
const BYTES: usize = 64 * SLOT;
static POOL: OnceLock<Option<Pool>> = OnceLock::new();

struct Pool {
    base: usize,
    used: AtomicU64,
}

pub(super) fn init() {
    POOL.get_or_init(|| {
        if std::env::var_os("XIAOHU_LARGE_PAGES").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return None;
        }
        let base = reserve()?;
        tracing::info!(bytes = BYTES, "xmem: large-page title heap available");
        Some(Pool {
            base,
            used: AtomicU64::new(0),
        })
    });
}

fn reserve() -> Option<usize> {
    // SAFETY: all Win32 pointers refer to local storage for the duration of
    // the call. The process owns the pool until exit. Restore the previous
    // privilege state before returning, including on allocation failure.
    unsafe {
        let page = GetLargePageMinimum();
        if page == 0 || !BYTES.is_multiple_of(page) || !page.is_multiple_of(SLOT) {
            return None;
        }
        let mut wanted = TOKEN_PRIVILEGES::default();
        if LookupPrivilegeValueW(
            std::ptr::null(),
            SE_LOCK_MEMORY_NAME,
            &mut wanted.Privileges[0].Luid,
        ) == 0
        {
            return None;
        }
        wanted.PrivilegeCount = 1;
        wanted.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return None;
        }
        let mut previous = TOKEN_PRIVILEGES::default();
        let mut returned = 0;
        let enabled = AdjustTokenPrivileges(
            token,
            0,
            &wanted,
            size_of::<TOKEN_PRIVILEGES>() as u32,
            &mut previous,
            &mut returned,
        ) != 0
            && GetLastError() == ERROR_SUCCESS;
        let mut base = std::ptr::null_mut();
        if enabled {
            base = VirtualAlloc(
                std::ptr::null(),
                BYTES,
                MEM_RESERVE | MEM_COMMIT | MEM_LARGE_PAGES,
                PAGE_READWRITE,
            );
            if previous.PrivilegeCount != 0 {
                for attempt in 1..=2 {
                    let restored = AdjustTokenPrivileges(
                        token,
                        0,
                        &previous,
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    );
                    // A nonzero return can still mean ERROR_NOT_ALL_ASSIGNED.
                    let win32_error = GetLastError();
                    if restored != 0 && win32_error == ERROR_SUCCESS {
                        break;
                    }
                    if attempt == 1 {
                        tracing::warn!(
                            win32_error,
                            "xmem: retrying SeLockMemoryPrivilege restoration"
                        );
                    } else {
                        tracing::error!(
                            win32_error,
                            "xmem: process token may still have SeLockMemoryPrivilege enabled"
                        );
                    }
                }
            }
        }
        CloseHandle(token);
        (!base.is_null()).then_some(base as usize)
    }
}

impl Pool {
    fn allocate(&self, layout: Layout) -> Option<*mut u8> {
        if !(SLOT / 2..=BYTES).contains(&layout.size()) || layout.align() > SLOT {
            return None;
        }
        let count = layout.size().div_ceil(SLOT);
        let mask = u64::MAX >> (64 - count);
        let used = self.used.load(Ordering::Relaxed);
        let mut start = used.trailing_ones() as usize;
        while start + count <= 64 {
            let run = mask << start;
            let occupied = used & run;
            if occupied == 0 {
                self.used
                    .compare_exchange(used, used | run, Ordering::Acquire, Ordering::Relaxed)
                    .ok()?;
                return Some((self.base + start * SLOT) as *mut u8);
            }
            start = 64 - occupied.leading_zeros() as usize;
        }
        None
    }

    fn release(&self, block: usize, size: usize) -> bool {
        let offset = block.wrapping_sub(self.base);
        if offset >= BYTES {
            return false;
        }
        let mask = u64::MAX >> (64 - size.div_ceil(SLOT));
        self.used
            .fetch_and(!(mask << (offset / SLOT)), Ordering::Release);
        true
    }
}

pub(super) fn allocate(layout: Layout) -> Option<*mut u8> {
    POOL.get()?.as_ref()?.allocate(layout)
}

pub(super) fn release(block: *mut u8, size: usize) -> bool {
    POOL.get()
        .and_then(Option::as_ref)
        .is_some_and(|p| p.release(block as usize, size))
}

/// Sampled by the existing working-set diagnostic. Slots are one MiB each.
pub(super) fn occupied_slots() -> Option<u32> {
    Some(
        POOL.get()?
            .as_ref()?
            .used
            .load(Ordering::Relaxed)
            .count_ones(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(bytes: usize) -> Layout {
        Layout::from_size_align(bytes, 16).unwrap()
    }

    #[test]
    fn fragmented_runs_can_be_reused_and_coalesced() {
        let base = 16 * SLOT;
        let pool = Pool {
            base,
            used: AtomicU64::new(0),
        };
        let request = layout(SLOT + 16);
        assert_eq!(pool.allocate(request).unwrap() as usize, base);
        assert_eq!(
            pool.allocate(layout(SLOT)).unwrap() as usize,
            base + 2 * SLOT
        );
        assert!(pool.release(base, request.size()));
        assert_eq!(
            pool.allocate(layout(61 * SLOT)).unwrap() as usize,
            base + 3 * SLOT
        );
        assert!(pool.allocate(layout(3 * SLOT)).is_none());
        assert_eq!(pool.allocate(request).unwrap() as usize, base);
        assert!(pool.allocate(request).is_none());
        assert!(pool.release(base, request.size()));
        assert!(pool.release(base + 2 * SLOT, SLOT));
        assert!(pool.release(base + 3 * SLOT, 61 * SLOT));
        assert_eq!(pool.allocate(layout(BYTES)).unwrap() as usize, base);
        assert!(pool.release(base, BYTES));
        assert_eq!(pool.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn ineligible_blocks_use_the_host_heap() {
        let base = 16 * SLOT;
        let pool = Pool {
            base,
            used: AtomicU64::new(0),
        };
        for request in [
            layout(SLOT / 2 - 1),
            layout(BYTES + 1),
            Layout::from_size_align(SLOT, 2 * SLOT).unwrap(),
        ] {
            assert!(pool.allocate(request).is_none());
        }
        assert!(!pool.release(base - 16, SLOT));
        assert!(!pool.release(base + BYTES, SLOT));
        assert_eq!(pool.used.load(Ordering::Relaxed), 0);
    }
}
