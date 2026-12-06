//! Clean-room AMD Zen 2 console-instruction emulation (GPL-3.0-or-later).
//!
//! Emulates the small set of AMD Zen 2 / Xbox Series instructions that raise
//! `STATUS_ILLEGAL_INSTRUCTION` on Intel hosts (`clzero`, `clwb`, `monitorx`,
//! `mwaitx`, `rdpru`, `rdpid`), with:
//! - Re-entrancy-safe per-thread writable-region caching (`Cell`, zero
//!   `RefCell` panic risk in a vectored exception handler, bounded hit budget
//!   so freed/re-protected pages are never trusted indefinitely), eliminating
//!   `VirtualQuery` stall overhead on Intel CPUs.
//! - Fast `clzero` loop step-ahead for tight compiler-emitted zeroing loops
//!   (both pointer-compare `add rax, 0x40; cmp rax, rEnd; jb/jbe/jne` and
//!   counted `add rax, 0x40; sub/dec rCnt; jne` forms), collapsing thousands
//!   of per-cache-line exceptions into a single contiguous `write_bytes` pass
//!   while preserving exact registers, `EFLAGS`, and page-boundary fault
//!   semantics.

#![cfg(windows)]

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_CONTINUE_EXECUTION};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
    PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessorNumber;

/// Maximum bytes read from `ctx.Rip` (strictly clamped to the current 4 KiB
/// page so instruction fetch never crosses into an unmapped adjacent page).
const MAX_FETCH_BYTES: usize = 24;

/// Maximum bytes zeroed in a single loop step-ahead batch (16 MiB).
const MAX_STEP_BYTES: usize = 16 * 1024 * 1024;
const MAX_STEP_LINES: usize = MAX_STEP_BYTES / 64;

/// Number of cache hits a thread takes before refreshing its remembered
/// writable spans against `VirtualQuery`, bounding staleness if a region is
/// later freed or re-protected.
const CACHE_HIT_BUDGET: u32 = 4096;

/// `EFLAGS` status bits updated by `cmp` / `sub`: CF(0), PF(2), AF(4), ZF(6), SF(7), OF(11).
const STATUS_FLAGS_MASK: u32 = 0x08D5;
/// `EFLAGS` status bits updated by `dec` (identical to `sub` except `CF` is preserved).
const DEC_FLAGS_MASK: u32 = 0x08D4;

static EMULATED_COUNT: AtomicU64 = AtomicU64::new(0);
static VIRTUAL_QUERY_COUNT: AtomicU64 = AtomicU64::new(0);
static ZEROED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Total console-only instructions/loops emulated since startup.
#[allow(dead_code)]
pub fn emulated_count() -> u64 {
    EMULATED_COUNT.load(Relaxed)
}

/// Total `VirtualQuery` calls made by `console_insn` since startup.
#[allow(dead_code)]
pub fn virtual_query_count() -> u64 {
    VIRTUAL_QUERY_COUNT.load(Relaxed)
}

/// Total bytes zeroed by `clzero` emulation since startup.
#[allow(dead_code)]
pub fn zeroed_bytes() -> u64 {
    ZEROED_BYTES.load(Relaxed)
}

/// Caching is enabled by default; `VICTORY_CLZERO_ASK=1` / `XIAOHU_CLZERO_ASK=1`
/// forces `VirtualQuery` on every `clzero` for diagnostics.
fn cache_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_CLZERO_ASK").is_none_or(|v| v != "1")
            && std::env::var_os("XIAOHU_CLZERO_ASK").is_none_or(|v| v != "1")
    })
}

#[derive(Clone, Copy)]
struct WritableSpan {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct WritableCache {
    spans: [WritableSpan; 8],
    hits: u32,
}

impl WritableCache {
    const fn empty() -> Self {
        Self {
            spans: [WritableSpan { start: 0, end: 0 }; 8],
            hits: 0,
        }
    }

    fn lookup(&mut self, addr: usize, end: usize) -> Option<usize> {
        if self.hits >= CACHE_HIT_BUDGET {
            *self = Self::empty();
            return None;
        }
        for i in 0..self.spans.len() {
            let s = self.spans[i];
            if addr >= s.start && end <= s.end {
                self.hits += 1;
                if i != 0 {
                    // Move-to-front so active zeroing regions hit slot 0 immediately.
                    self.spans[..=i].rotate_right(1);
                }
                return Some(s.end);
            }
        }
        None
    }

    fn insert(&mut self, start: usize, end: usize) {
        self.spans.rotate_right(1);
        self.spans[0] = WritableSpan { start, end };
    }
}

thread_local! {
    static WRITABLE_CACHE: Cell<WritableCache> = const { Cell::new(WritableCache::empty()) };
}

/// Verifies that `[addr, addr + len)` is committed and writable, returning the
/// exclusive end address of the verified contiguous writable region.
fn writable_span_end(addr: usize, len: usize) -> Option<usize> {
    let end = addr.checked_add(len)?;
    if cache_enabled() {
        let cached = WRITABLE_CACHE.with(|cell| {
            let mut cache = cell.get();
            let hit = cache.lookup(addr, end);
            cell.set(cache);
            hit
        });
        if let Some(span_end) = cached {
            return Some(span_end);
        }
    }

    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    VIRTUAL_QUERY_COUNT.fetch_add(1, Relaxed);
    // SAFETY: `mbi` is valid writable storage for `VirtualQuery`.
    let got = unsafe { VirtualQuery(addr as *const _, &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>()) };
    if got == 0 || mbi.State != MEM_COMMIT {
        return None;
    }
    let prot = mbi.Protect;
    if (prot & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
        return None;
    }
    let base = prot & 0xFF;
    let writable = matches!(
        base,
        PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
    );
    if !writable {
        return None;
    }
    let span_start = mbi.BaseAddress as usize;
    let span_end = span_start.saturating_add(mbi.RegionSize);
    if end > span_end {
        return None;
    }
    if cache_enabled() {
        WRITABLE_CACHE.with(|cell| {
            let mut cache = cell.get();
            cache.insert(span_start, span_end);
            cell.set(cache);
        });
    }
    Some(span_end)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmpKind {
    /// Continue while `rax < end` (`cmp rax, rEnd; jb` or `cmp rEnd, rax; ja`).
    Below,
    /// Continue while `rax <= end` (`cmp rax, rEnd; jbe` or `cmp rEnd, rax; jae`).
    BelowOrEqual,
    /// Continue while `rax != end` (`cmp rax, rEnd; jne` or `cmp rEnd, rax; jne`).
    NotEqual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClzeroLoopKind {
    PointerCmp {
        end_reg: u8,
        kind: CmpKind,
        /// True when the compare is `cmp rEnd, rax` instead of `cmp rax, rEnd`.
        reversed_cmp: bool,
    },
    Counted {
        count_reg: u8,
        /// True for `dec rCnt` (preserves CF); false for `sub rCnt, 1`.
        is_dec: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClzeroLoop {
    kind: ClzeroLoopKind,
    /// Total byte length from `clzero` through the end of the backward `jcc`.
    len: usize,
}

/// Attempts to decode a tight `clzero` zeroing loop starting at `code[0]`,
/// where `clzero_len` is the byte length of the leading `clzero` instruction
/// (3 for `0F 01 FC`, 4 with a redundant REX prefix).
fn match_clzero_loop(code: &[u8], clzero_len: usize) -> Option<ClzeroLoop> {
    // Must be immediately followed by `add rax, 0x40` (`48 83 C0 40`).
    let after_add = clzero_len + 4;
    if code.get(clzero_len..after_add)? != [0x48, 0x83, 0xC0, 0x40] {
        return None;
    }

    // Form 1: Pointer compare (`cmp rax, rEnd` or `cmp rEnd, rax`) + `jcc rel8`.
    if let Some(&[rex, op, modrm, jcc, rel8]) = code.get(after_add..after_add + 5)
        && (rex & 0xFA) == 0x48
        && matches!(op, 0x39 | 0x3B)
        && (modrm >> 6) == 3
    {
        let loop_len = after_add + 5;
        if i32::from(rel8 as i8) == -(loop_len as i32) {
            let reg_field = ((modrm >> 3) & 7) | (((rex >> 2) & 1) << 3);
            let rm_field = (modrm & 7) | ((rex & 1) << 3);
            // `0x39` computes `r/m - reg`; `0x3B` computes `reg - r/m`.
            let (lhs, rhs) = if op == 0x39 {
                (rm_field, reg_field)
            } else {
                (reg_field, rm_field)
            };
            if lhs == 0 && rhs != 0 {
                let cmp_kind = match jcc {
                    0x72 => Some(CmpKind::Below),
                    0x76 => Some(CmpKind::BelowOrEqual),
                    0x75 => Some(CmpKind::NotEqual),
                    _ => None,
                };
                if let Some(kind) = cmp_kind {
                    return Some(ClzeroLoop {
                        kind: ClzeroLoopKind::PointerCmp {
                            end_reg: rhs,
                            kind,
                            reversed_cmp: false,
                        },
                        len: loop_len,
                    });
                }
            } else if rhs == 0 && lhs != 0 {
                let cmp_kind = match jcc {
                    0x77 => Some(CmpKind::Below),
                    0x73 => Some(CmpKind::BelowOrEqual),
                    0x75 => Some(CmpKind::NotEqual),
                    _ => None,
                };
                if let Some(kind) = cmp_kind {
                    return Some(ClzeroLoop {
                        kind: ClzeroLoopKind::PointerCmp {
                            end_reg: lhs,
                            kind,
                            reversed_cmp: true,
                        },
                        len: loop_len,
                    });
                }
            }
        }
    }

    // Form 2a: Counted `sub rCnt, 1` (`48|49 83 E8|rm 01`) + `jne rel8` (`75 rel8`).
    if let Some(&[rex, 0x83, modrm, 0x01, 0x75, rel8]) = code.get(after_add..after_add + 6)
        && matches!(rex, 0x48 | 0x49)
        && (modrm & 0xF8) == 0xE8
    {
        let loop_len = after_add + 6;
        let count_reg = (modrm & 7) | ((rex & 1) << 3);
        if count_reg != 0 && i32::from(rel8 as i8) == -(loop_len as i32) {
            return Some(ClzeroLoop {
                kind: ClzeroLoopKind::Counted {
                    count_reg,
                    is_dec: false,
                },
                len: loop_len,
            });
        }
    }

    // Form 2b: Counted `dec rCnt` (`48|49 FF C8|rm`) + `jne rel8` (`75 rel8`).
    if let Some(&[rex, 0xFF, modrm, 0x75, rel8]) = code.get(after_add..after_add + 5)
        && matches!(rex, 0x48 | 0x49)
        && (modrm & 0xF8) == 0xC8
    {
        let loop_len = after_add + 5;
        let count_reg = (modrm & 7) | ((rex & 1) << 3);
        if count_reg != 0 && i32::from(rel8 as i8) == -(loop_len as i32) {
            return Some(ClzeroLoop {
                kind: ClzeroLoopKind::Counted {
                    count_reg,
                    is_dec: true,
                },
                len: loop_len,
            });
        }
    }

    None
}

fn gpr_mut(ctx: &mut CONTEXT, reg: u8) -> &mut u64 {
    match reg & 15 {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        _ => &mut ctx.R15,
    }
}

/// Computes the x86-64 status flags (`CF, PF, AF, ZF, SF, OF`) produced by
/// 64-bit subtraction `a - b` (`cmp a, b` / `sub a, b`).
fn sub_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    let cf = u32::from(a < b);
    let pf = u32::from((r as u8).count_ones().is_multiple_of(2)) << 2;
    let af = (((a ^ b ^ r) >> 4) as u32 & 1) << 4;
    let zf = u32::from(r == 0) << 6;
    let sf = ((r >> 63) as u32) << 7;
    let of = ((((a ^ b) & (a ^ r)) >> 63) as u32) << 11;
    cf | pf | af | zf | sf | of
}

/// Attempts fast step-ahead execution of a matched `clzero` loop.
/// Returns `true` if handled (either finished the whole loop or advanced a
/// multi-line chunk up to the writable span boundary); `false` falls back to
/// single-instruction `clzero`.
fn try_step_clzero_loop(ctx: &mut CONTEXT, lp: ClzeroLoop) -> bool {
    let cur = ctx.Rax;
    let line0 = (cur as usize) & !63usize;
    let Some(span_end) = writable_span_end(line0, 64) else {
        return false;
    };
    let max_iters_in_span = span_end.saturating_sub(line0) / 64;
    if max_iters_in_span == 0 {
        return false;
    }

    let total_iters: u64 = match lp.kind {
        ClzeroLoopKind::PointerCmp { end_reg, kind, .. } => {
            let end = *gpr_mut(ctx, end_reg);
            match kind {
                CmpKind::Below => {
                    if cur >= end {
                        return false;
                    }
                    let diff = end - cur;
                    let iters = diff.div_ceil(64);
                    // Guard against u64 wrap-around on the final `add rax, 64`.
                    if cur.checked_add(iters.saturating_mul(64)).is_none() {
                        return false;
                    }
                    iters
                }
                CmpKind::BelowOrEqual => {
                    if cur > end {
                        return false;
                    }
                    let diff = end - cur;
                    let iters = (diff / 64).saturating_add(1);
                    if cur.checked_add(iters.saturating_mul(64)).is_none() {
                        return false;
                    }
                    iters
                }
                CmpKind::NotEqual => {
                    if cur >= end || !(end - cur).is_multiple_of(64) {
                        return false;
                    }
                    (end - cur) / 64
                }
            }
        }
        ClzeroLoopKind::Counted { count_reg, .. } => {
            let cnt = *gpr_mut(ctx, count_reg);
            if cnt == 0 || cur.checked_add(cnt.saturating_mul(64)).is_none() {
                return false;
            }
            cnt
        }
    };

    if total_iters == 0 {
        return false;
    }

    let step_cap = max_iters_in_span.min(MAX_STEP_LINES) as u64;
    if total_iters <= step_cap {
        let bytes = (total_iters as usize) * 64;
        // SAFETY: `[line0, line0 + bytes)` lies strictly inside `[line0, span_end)`,
        // verified committed and writable by `writable_span_end`.
        unsafe { std::ptr::write_bytes(line0 as *mut u8, 0, bytes) };
        let final_rax = cur + bytes as u64;
        ctx.Rax = final_rax;
        match lp.kind {
            ClzeroLoopKind::PointerCmp {
                end_reg,
                reversed_cmp,
                ..
            } => {
                let end = *gpr_mut(ctx, end_reg);
                let flags = if reversed_cmp {
                    sub_flags(end, final_rax)
                } else {
                    sub_flags(final_rax, end)
                };
                ctx.EFlags = (ctx.EFlags & !STATUS_FLAGS_MASK) | flags;
            }
            ClzeroLoopKind::Counted { count_reg, is_dec } => {
                *gpr_mut(ctx, count_reg) = 0;
                // Final iteration executed `1 - 1 = 0`.
                let flags = sub_flags(1, 1);
                let mask = if is_dec {
                    DEC_FLAGS_MASK
                } else {
                    STATUS_FLAGS_MASK
                };
                ctx.EFlags = (ctx.EFlags & !mask) | (flags & mask);
            }
        }
        ctx.Rip += lp.len as u64;
        EMULATED_COUNT.fetch_add(1, Relaxed);
        ZEROED_BYTES.fetch_add(bytes as u64, Relaxed);
        return true;
    }

    // Partial chunk when the loop crosses a memory-region boundary or exceeds
    // `MAX_STEP_BYTES`: zero up to `step_cap` lines while leaving at least one
    // iteration for the next entry at `ctx.Rip` so region boundaries and any
    // trailing unmapped/read-only page fault identically to hardware.
    let chunk = step_cap.min(total_iters - 1);
    if chunk < 2 {
        return false;
    }
    let bytes = (chunk as usize) * 64;
    // SAFETY: `[line0, line0 + bytes)` lies strictly inside `[line0, span_end)`.
    unsafe { std::ptr::write_bytes(line0 as *mut u8, 0, bytes) };
    ctx.Rax = cur + bytes as u64;
    if let ClzeroLoopKind::Counted { count_reg, .. } = lp.kind {
        *gpr_mut(ctx, count_reg) -= chunk;
    }
    EMULATED_COUNT.fetch_add(1, Relaxed);
    ZEROED_BYTES.fetch_add(bytes as u64, Relaxed);
    true
}

/// Emulates a console-only x86-64 instruction at `ctx.Rip`.
///
/// Returns `EXCEPTION_CONTINUE_EXECUTION` (`-1`) if handled, or `0` to let
/// subsequent exception handlers run.
///
/// # Safety
/// `ctx` must point to a valid faulting thread context whose `Rip` is readable.
pub unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip as usize;
    if rip < 0x10000 {
        return 0;
    }
    // Read up to 24 bytes without crossing a 4 KiB page boundary.
    let avail = (0x1000 - (rip & 0xFFF)).min(MAX_FETCH_BYTES);
    if avail < 3 {
        return 0;
    }
    let mut code = [0u8; MAX_FETCH_BYTES];
    // SAFETY: caller guarantees `Rip` lies on a readable code page.
    unsafe {
        std::ptr::copy_nonoverlapping(rip as *const u8, code.as_mut_ptr(), avail);
    }

    // Legacy prefixes (`0x66`, `0x67`, `0xF3`) and optional REX (`0x40..=0x4F`).
    let mut i = 0usize;
    let mut has_66 = false;
    let mut has_67 = false;
    let mut has_f3 = false;
    let mut rex: u8 = 0;
    while i < avail {
        match code[i] {
            0x66 => {
                has_66 = true;
                i += 1;
            }
            0x67 => {
                has_67 = true;
                i += 1;
            }
            0xF3 => {
                has_f3 = true;
                i += 1;
            }
            b @ 0x40..=0x4F => {
                rex = b;
                i += 1;
                break;
            }
            _ => break,
        }
    }

    if i + 3 <= avail && code[i] == 0x0F && code[i + 1] == 0x01 {
        let insn_len = i + 3;
        match code[i + 2] {
            // CLZERO: zeroes the 64-byte cache line containing rAX (or eAX with 0x67).
            0xFC => {
                if !has_67 && !has_66 && !has_f3 {
                    if let Some(lp) = match_clzero_loop(&code[..avail], insn_len)
                        && try_step_clzero_loop(ctx, lp)
                    {
                        return EXCEPTION_CONTINUE_EXECUTION;
                    }
                }
                let raw_addr = if has_67 {
                    (ctx.Rax as u32) as usize
                } else {
                    ctx.Rax as usize
                };
                let line = raw_addr & !63usize;
                if writable_span_end(line, 64).is_none() {
                    return 0;
                }
                // SAFETY: verified writable committed 64-byte aligned line.
                unsafe { std::ptr::write_bytes(line as *mut u8, 0, 64) };
                ctx.Rip += insn_len as u64;
                EMULATED_COUNT.fetch_add(1, Relaxed);
                ZEROED_BYTES.fetch_add(64, Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            // MONITORX: benign wait-setup hint on non-AMD hosts.
            0xFA => {
                ctx.Rip += insn_len as u64;
                EMULATED_COUNT.fetch_add(1, Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            // MWAITX: wait hint; issue a lightweight CPU pause before resuming.
            0xFB => {
                std::hint::spin_loop();
                ctx.Rip += insn_len as u64;
                EMULATED_COUNT.fetch_add(1, Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            // RDPRU: read processor register (APERF/MPERF); return 0 in EDX:EAX.
            0xFD => {
                ctx.Rax = 0;
                ctx.Rdx = 0;
                ctx.Rip += insn_len as u64;
                EMULATED_COUNT.fetch_add(1, Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            _ => {}
        }
    }

    // CLWB (`66 [REX] 0F AE /6`, memory operand): cache-line write-back hint;
    // safe no-op on coherent x86 hosts lacking the instruction.
    if has_66 && !has_f3 && i + 3 <= avail && code[i] == 0x0F && code[i + 1] == 0xAE {
        let modrm = code[i + 2];
        let reg = (modrm >> 3) & 7;
        let mod_bits = (modrm >> 6) & 3;
        if reg == 6 && mod_bits != 3 {
            let rm = modrm & 7;
            let mut len = i + 3;
            let has_sib = rm == 4;
            if has_sib {
                if len >= avail {
                    return 0;
                }
                let sib = code[len];
                len += 1;
                if mod_bits == 0 && (sib & 7) == 5 {
                    len += 4;
                }
            }
            len += match mod_bits {
                0 if rm == 5 => 4,
                1 => 1,
                2 => 4,
                _ => 0,
            };
            if len <= avail {
                ctx.Rip += len as u64;
                EMULATED_COUNT.fetch_add(1, Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        }
    }

    // RDPID r64 (`F3 [REX] 0F C7 /7`, ModRM mod=11, reg=7).
    if has_f3 && !has_66 && i + 3 <= avail && code[i] == 0x0F && code[i + 1] == 0xC7 {
        let modrm = code[i + 2];
        if (modrm & 0xF8) == 0xF8 {
            let dst = (modrm & 7) | ((rex & 1) << 3);
            // SAFETY: plain query of current logical processor index.
            let cpu = unsafe { GetCurrentProcessorNumber() };
            *gpr_mut(ctx, dst) = u64::from(cpu);
            ctx.Rip += (i + 3) as u64;
            EMULATED_COUNT.fetch_add(1, Relaxed);
            return EXCEPTION_CONTINUE_EXECUTION;
        }
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, VirtualAlloc, VirtualFree,
    };

    fn blank_ctx(rip: usize) -> CONTEXT {
        // SAFETY: zeroed CONTEXT is valid for unit-testing register/RIP updates.
        let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
        ctx.Rip = rip as u64;
        ctx
    }

    #[test]
    fn single_instructions_and_clwb_encodings() {
        // MONITORX
        let code: [u8; 3] = [0x0F, 0x01, 0xFA];
        let mut ctx = blank_ctx(code.as_ptr() as usize);
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, code.as_ptr() as u64 + 3);

        // MWAITX
        let code: [u8; 3] = [0x0F, 0x01, 0xFB];
        let mut ctx = blank_ctx(code.as_ptr() as usize);
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, code.as_ptr() as u64 + 3);

        // RDPRU zeroes RAX and RDX
        let code: [u8; 3] = [0x0F, 0x01, 0xFD];
        let mut ctx = blank_ctx(code.as_ptr() as usize);
        ctx.Rax = 0xDEAD;
        ctx.Rdx = 0xBEEF;
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rax, 0);
        assert_eq!(ctx.Rdx, 0);
        assert_eq!(ctx.Rip, code.as_ptr() as u64 + 3);

        // CLWB with REX + SIB + disp32 (10 bytes total: previously truncated at 8 bytes!)
        let clwb_10: [u8; 10] = [0x66, 0x41, 0x0F, 0xAE, 0xB4, 0x24, 0x40, 0x01, 0x00, 0x00];
        let mut ctx = blank_ctx(clwb_10.as_ptr() as usize);
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, clwb_10.as_ptr() as u64 + 10);

        // CLFLUSHOPT (/7) must NOT be treated as CLWB (/6).
        let clflushopt: [u8; 4] = [0x66, 0x0F, 0xAE, 0x38];
        let mut ctx = blank_ctx(clflushopt.as_ptr() as usize);
        assert_eq!(unsafe { emulate(&mut ctx) }, 0);

        // RDPID r9 (`F3 41 0F C7 F9`)
        let rdpid_r9: [u8; 5] = [0xF3, 0x41, 0x0F, 0xC7, 0xF9];
        let mut ctx = blank_ctx(rdpid_r9.as_ptr() as usize);
        ctx.R9 = u64::MAX;
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, rdpid_r9.as_ptr() as u64 + 5);
        assert!(ctx.R9 < 1024);
    }

    #[test]
    fn clzero_pointer_compare_loops_step_ahead_and_preserve_guards() {
        // Allocate an aligned buffer with 64-byte sentinel guards before and after.
        #[repr(C, align(64))]
        struct Buf([u8; 64 * 10]);
        let mut buf = Buf([0xAAu8; 64 * 10]);
        let base = buf.0.as_mut_ptr() as usize;
        let start = base + 64;
        let end = start + 64 * 8; // 8 cache lines = 512 bytes

        // Pattern A1: `clzero; add rax, 0x40; cmp rax, r10; jb top`
        let loop_jb: [u8; 12] = [
            0x0F, 0x01, 0xFC, // clzero
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x4C, 0x39, 0xD0, // cmp rax, r10
            0x72, 0xF4, // jb -12
        ];
        let mut ctx = blank_ctx(loop_jb.as_ptr() as usize);
        ctx.Rax = start as u64;
        ctx.R10 = end as u64;
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, loop_jb.as_ptr() as u64 + loop_jb.len() as u64);
        assert_eq!(ctx.Rax, end as u64);
        // `cmp end, end` -> ZF=1, CF=0.
        assert_ne!(ctx.EFlags & (1 << 6), 0);
        assert_eq!(ctx.EFlags & 1, 0);
        assert!(buf.0[..64].iter().all(|&b| b == 0xAA), "leading guard untouched");
        assert!(buf.0[64..64 * 9].iter().all(|&b| b == 0), "8 lines zeroed");
        assert!(buf.0[64 * 9..].iter().all(|&b| b == 0xAA), "trailing guard untouched");

        // Pattern A2: reversed `cmp rcx, rax; ja top` (`0x39`)
        buf.0.fill(0x55);
        let loop_ja: [u8; 12] = [
            0x0F, 0x01, 0xFC, // clzero
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x48, 0x39, 0xC1, // cmp rcx, rax
            0x77, 0xF4, // ja -12
        ];
        let mut ctx = blank_ctx(loop_ja.as_ptr() as usize);
        ctx.Rax = start as u64;
        ctx.Rcx = end as u64;
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, loop_ja.as_ptr() as u64 + loop_ja.len() as u64);
        assert_eq!(ctx.Rax, end as u64);
        assert!(buf.0[..64].iter().all(|&b| b == 0x55));
        assert!(buf.0[64..64 * 9].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 9..].iter().all(|&b| b == 0x55));

        // Pattern A3: `cmp rax, rdx; jbe top` with inclusive last line
        buf.0.fill(0x77);
        let loop_jbe: [u8; 12] = [
            0x0F, 0x01, 0xFC, // clzero
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x48, 0x39, 0xD0, // cmp rax, rdx
            0x76, 0xF4, // jbe -12
        ];
        let mut ctx = blank_ctx(loop_jbe.as_ptr() as usize);
        ctx.Rax = start as u64;
        ctx.Rdx = (end - 64) as u64; // inclusive last line -> zeroes 8 lines, exits with rax == end
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, loop_jbe.as_ptr() as u64 + loop_jbe.len() as u64);
        assert_eq!(ctx.Rax, end as u64);
        assert!(buf.0[..64].iter().all(|&b| b == 0x77));
        assert!(buf.0[64..64 * 9].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 9..].iter().all(|&b| b == 0x77));
    }

    #[test]
    fn clzero_counted_loops_and_dec_preserves_carry() {
        #[repr(C, align(64))]
        struct Buf([u8; 64 * 6]);
        let mut buf = Buf([0xCCu8; 64 * 6]);
        let start = buf.0.as_mut_ptr() as usize + 64;

        // Form 2a: `sub rcx, 1; jne top`
        let loop_sub: [u8; 13] = [
            0x0F, 0x01, 0xFC, // clzero
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x48, 0x83, 0xE9, 0x01, // sub rcx, 1
            0x75, 0xF3, // jne -13
        ];
        let mut ctx = blank_ctx(loop_sub.as_ptr() as usize);
        ctx.Rax = start as u64;
        ctx.Rcx = 4;
        ctx.EFlags = 1; // CF=1 before loop; `sub` clears CF
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, loop_sub.as_ptr() as u64 + loop_sub.len() as u64);
        assert_eq!(ctx.Rax, (start + 4 * 64) as u64);
        assert_eq!(ctx.Rcx, 0);
        assert_eq!(ctx.EFlags & 1, 0, "sub clears CF");
        assert_ne!(ctx.EFlags & (1 << 6), 0, "ZF set on zero");
        assert!(buf.0[..64].iter().all(|&b| b == 0xCC));
        assert!(buf.0[64..64 * 5].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 5..].iter().all(|&b| b == 0xCC));

        // Form 2b: `dec r9; jne top` preserves CF
        buf.0.fill(0x33);
        let loop_dec: [u8; 12] = [
            0x0F, 0x01, 0xFC, // clzero
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x49, 0xFF, 0xC9, // dec r9
            0x75, 0xF4, // jne -12
        ];
        let mut ctx = blank_ctx(loop_dec.as_ptr() as usize);
        ctx.Rax = start as u64;
        ctx.R9 = 4;
        ctx.EFlags = 1; // CF=1 must be preserved by `dec`
        assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
        assert_eq!(ctx.Rip, loop_dec.as_ptr() as u64 + loop_dec.len() as u64);
        assert_eq!(ctx.Rax, (start + 4 * 64) as u64);
        assert_eq!(ctx.R9, 0);
        assert_eq!(ctx.EFlags & 1, 1, "dec preserves CF");
        assert_ne!(ctx.EFlags & (1 << 6), 0, "ZF set on zero");
        assert!(buf.0[..64].iter().all(|&b| b == 0x33));
        assert!(buf.0[64..64 * 5].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 5..].iter().all(|&b| b == 0x33));
    }

    #[test]
    fn writable_cache_eliminates_repeated_virtual_query_and_rejects_readonly() {
        // Fresh thread so cache state and query counts are deterministic.
        std::thread::spawn(|| {
            // SAFETY: allocates a committed read-write page.
            let rw = unsafe { VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
            assert!(!rw.is_null());
            let code: [u8; 3] = [0x0F, 0x01, 0xFC];
            let mut ctx = blank_ctx(code.as_ptr() as usize);
            ctx.Rax = rw as u64;
            assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
            let q1 = virtual_query_count();
            // Second clzero on the same committed page hits the per-thread cache!
            ctx.Rip = code.as_ptr() as u64;
            ctx.Rax = rw as u64 + 64;
            assert_eq!(unsafe { emulate(&mut ctx) }, EXCEPTION_CONTINUE_EXECUTION);
            let q2 = virtual_query_count();
            assert_eq!(q1, q2, "cached writable region must avoid VirtualQuery");

            // SAFETY: allocates a read-only page; clzero must refuse without faulting.
            let ro = unsafe { VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READONLY) };
            assert!(!ro.is_null());
            ctx.Rip = code.as_ptr() as u64;
            ctx.Rax = ro as u64;
            assert_eq!(unsafe { emulate(&mut ctx) }, 0);

            // SAFETY: freeing allocations made above.
            unsafe {
                VirtualFree(rw, 0, MEM_RELEASE);
                VirtualFree(ro, 0, MEM_RELEASE);
            }
        })
        .join()
        .unwrap();
    }
}
