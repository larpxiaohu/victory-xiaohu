//! Ahead-of-time in-memory patching of `clwb` instructions on mapped title
//! images before any title thread runs.
//!
//! On hosts lacking `CLWB` (CPUID leaf 7, subleaf 0, EBX bit 24 = 0), every
//! `clwb` instruction traps with `STATUS_ILLEGAL_INSTRUCTION`. Because `clwb`
//! is purely a cache-writeback hint with no architecturally observable effect
//! on coherent PC memory (no persistent memory), replacing each `clwb` with a
//! canonical multi-byte NOP of identical length eliminates all runtime
//! exceptions and runs write-back loops at native speed.
//!
//! Why ahead-of-time in-memory (right after `LoadLibraryExW`, before
//! `spawn_main` / `dll.attach()`) rather than on-disk or inside the VEH:
//! - Zero concurrency / cross-modifying-code hazard: no title thread executes
//!   the image yet (several title `clwb` instructions are 5-byte unaligned
//!   encodings straddling 8-byte boundaries, so unsynchronized live patching
//!   from a VEH cannot replace them atomically).
//! - Zero disk / image-cache modification: `VirtualProtect` triggers Windows
//!   copy-on-write only on the private pages holding `clwb` (4 pages in the
//!   main title image), leaving the cached `xiaohu-image-*.dll` untouched.
//! - Zero false positives: candidates are decoded from their `.pdata` function
//!   entries with `iced-x86` and cross-checked with `console_insn::decode_clwb`.
//! - `console_insn::emulate()` retains batched loop emulation underneath as a
//!   fallback for any code not covered by ahead-of-time patching.

#![cfg(windows)]

use std::collections::BTreeMap;
use std::ffi::c_void;

use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use xiaohu_pe::ImageInfo;

use crate::console_insn;

const PAGE_SIZE: usize = 0x1000;
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// A verified `clwb` instruction inside a mapped image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClwbSite {
    pub rva: u32,
    pub len: usize,
    pub opcode_offset: usize,
}

/// Fills `dst` with Intel/AMD recommended canonical multi-byte NOPs (`0F 1F`
/// family, supported on every x86-64 processor). Never emits `clflushopt`,
/// which would evict cache lines and stall loops on memory traffic.
pub(crate) fn write_nops(mut dst: &mut [u8]) {
    while !dst.is_empty() {
        let pat: &[u8] = match dst.len() {
            1 => &[0x90],
            2 => &[0x66, 0x90],
            3 => &[0x0F, 0x1F, 0x00],
            4 => &[0x0F, 0x1F, 0x40, 0x00],
            5 => &[0x0F, 0x1F, 0x44, 0x00, 0x00],
            6 => &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
            7 => &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
            8 => &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            _ => &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        };
        dst[..pat.len()].copy_from_slice(pat);
        dst = &mut dst[pat.len()..];
    }
}

/// Opt-out switch (`XIAOHU_CLWB_PATCH=0` / `VICTORY_CLWB_PATCH=0`) to keep
/// `clwb` instructions unpatched so the VEH fallback path runs instead.
fn patch_disabled_by_env() -> bool {
    ["XIAOHU_CLWB_PATCH", "VICTORY_CLWB_PATCH"]
        .into_iter()
        .any(|k| std::env::var(k).is_ok_and(|v| v.trim() == "0"))
}

/// Scans an executable section slice for genuine `clwb` instructions by
/// pre-filtering for `[0x0F, 0xAE]` preceded by `0x66`, decoding each
/// enclosing `.pdata` function from its entry with `iced-x86`, and
/// cross-checking every match with `console_insn::decode_clwb`.
pub(crate) fn find_clwb_sites_in_slice(
    code: &[u8],
    section_rva: u32,
    functions: &[(u32, u32)],
) -> Vec<ClwbSite> {
    let section_end = section_rva.saturating_add(code.len() as u32);
    // 1. Fast pre-scan for `0F AE` with a `66` prefix byte nearby.
    let mut candidates: Vec<u32> = Vec::new();
    let mut i = 1usize;
    while i + 2 < code.len() {
        if code[i] == 0x0F && code[i + 1] == 0xAE {
            let modrm = code[i + 2];
            if (modrm >> 6) != 3 && ((modrm >> 3) & 7) == 6 {
                let prefix_start = i.saturating_sub(4);
                if code[prefix_start..i].contains(&0x66) {
                    candidates.push(section_rva + i as u32);
                }
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }

    // 2. Decode each candidate's enclosing function once with iced-x86 and
    //    cross-check every `Mnemonic::Clwb` with `console_insn::decode_clwb`.
    let mut sites: Vec<ClwbSite> = Vec::new();
    let mut done_until = section_rva;
    let mut ins = Instruction::default();
    for at in candidates {
        if at < done_until {
            continue;
        }
        let idx = functions.partition_point(|&(begin, _)| begin <= at);
        let (begin, end) = match idx.checked_sub(1).map(|k| functions[k]) {
            Some((b, e)) if at < e => (b.max(section_rva), e.min(section_end)),
            before => (
                before.map_or(section_rva, |(_, e)| e.max(section_rva)),
                functions
                    .get(idx)
                    .map_or(section_end, |&(b, _)| b.min(section_end)),
            ),
        };
        if begin >= end {
            continue;
        }
        let slice_start = (begin - section_rva) as usize;
        let slice_end = (end - section_rva) as usize;
        let fn_bytes = &code[slice_start..slice_end];
        let mut pos = 0usize;
        while pos < fn_bytes.len() {
            if fn_bytes[pos] == 0xCC {
                pos += 1;
                continue;
            }
            let mut decoder = Decoder::with_ip(
                64,
                &fn_bytes[pos..],
                u64::from(begin) + pos as u64,
                DecoderOptions::NONE,
            );
            let mut good = 0usize;
            while decoder.can_decode() {
                decoder.decode_out(&mut ins);
                if ins.is_invalid() {
                    break;
                }
                if ins.mnemonic() == Mnemonic::Clwb {
                    let ins_rva = ins.ip() as u32;
                    let ins_len = ins.len();
                    let rel = (ins_rva - section_rva) as usize;
                    if let Some(ins_slice) = code.get(rel..rel + ins_len)
                        && let Some(decoded) = console_insn::decode_clwb(ins_slice)
                        && decoded.len == ins_len
                    {
                        sites.push(ClwbSite {
                            rva: ins_rva,
                            len: ins_len,
                            opcode_offset: decoded.opcode_offset,
                        });
                    }
                }
                good = decoder.position();
            }
            pos += good.max(1);
        }
        done_until = end;
    }
    sites
}

/// Reads the sorted `(begin_rva, end_rva)` `.pdata` function table of a mapped
/// PE32+ image at `base`. Returns an empty vector if unavailable.
///
/// # Safety
/// `base` is a mapped PE32+ image of at least `size_of_image` bytes.
unsafe fn read_pdata_functions(base: usize, size_of_image: u32) -> Vec<(u32, u32)> {
    // SAFETY: reading mapped PE headers within `size_of_image`.
    unsafe {
        let img_len = size_of_image as usize;
        if img_len < 0x100 {
            return Vec::new();
        }
        let u16_at = |at: usize| -> Option<u16> {
            (at.checked_add(2)? <= img_len)
                .then(|| ((base + at) as *const u16).read_unaligned())
        };
        let u32_at = |at: usize| -> Option<u32> {
            (at.checked_add(4)? <= img_len)
                .then(|| ((base + at) as *const u32).read_unaligned())
        };
        if u16_at(0) != Some(0x5A4D) {
            return Vec::new();
        }
        let Some(pe) = u32_at(0x3C).map(|v| v as usize) else {
            return Vec::new();
        };
        if u32_at(pe) != Some(0x4550) || u16_at(pe + 24) != Some(0x20B) {
            return Vec::new();
        }
        let optional = pe + 24;
        // Data directory 3 = IMAGE_DIRECTORY_ENTRY_EXCEPTION (.pdata).
        let (Some(table), Some(size)) = (u32_at(optional + 112 + 24), u32_at(optional + 112 + 28))
        else {
            return Vec::new();
        };
        if table == 0 || size < 12 {
            return Vec::new();
        }
        let table = table as usize;
        let Some(table_end) = table.checked_add(size as usize) else {
            return Vec::new();
        };
        if table_end > img_len {
            return Vec::new();
        }
        let count = (size as usize) / 12;
        let mut functions = Vec::with_capacity(count);
        for i in 0..count {
            let entry = table + 12 * i;
            let b = ((base + entry) as *const u32).read_unaligned();
            let e = ((base + entry + 4) as *const u32).read_unaligned();
            if b < e && e <= size_of_image {
                functions.push((b, e));
            }
        }
        functions.sort_unstable();
        functions
    }
}

/// Finds every verified `clwb` instruction across all executable sections of
/// the mapped image at `base`.
///
/// # Safety
/// `base` is a mapped PE32+ image matching `info`, with no title thread writing
/// to its code sections.
pub(crate) unsafe fn find_clwb_sites_in_image(base: usize, info: &ImageInfo) -> Vec<ClwbSite> {
    // SAFETY: mapped image headers within `info.size_of_image`.
    let functions = unsafe { read_pdata_functions(base, info.size_of_image) };
    let mut sites = Vec::new();
    for section in &info.sections {
        if (section.characteristics & SCN_MEM_EXECUTE) == 0 {
            continue;
        }
        let avail = info.size_of_image.saturating_sub(section.rva);
        let len = section.virtual_size.min(avail) as usize;
        if len < 4 {
            continue;
        }
        // SAFETY: executable section lies inside the mapped image.
        let bytes = unsafe { std::slice::from_raw_parts((base + section.rva as usize) as *const u8, len) };
        sites.extend(find_clwb_sites_in_slice(bytes, section.rva, &functions));
    }
    sites
}

/// Applies `patch_one` to every site in `sites`, batching `VirtualProtect` and
/// `FlushInstructionCache` by 4 KiB page (falling back to per-site protection
/// if a site straddles a page boundary). Returns `(patched_sites, pages)`.
///
/// # Safety
/// Every site in `sites` lies in mapped code of `base`, and no thread is
/// executing those bytes.
pub(crate) unsafe fn apply_sites(
    base: usize,
    sites: &[ClwbSite],
    mut patch_one: impl FnMut(&mut [u8], ClwbSite),
) -> (usize, usize) {
    let mut by_page: BTreeMap<usize, Vec<ClwbSite>> = BTreeMap::new();
    let mut straddling: Vec<ClwbSite> = Vec::new();
    for &site in sites {
        let addr = base + site.rva as usize;
        let page = addr & !(PAGE_SIZE - 1);
        let end_page = (addr + site.len - 1) & !(PAGE_SIZE - 1);
        if end_page == page {
            by_page.entry(page).or_default().push(site);
        } else {
            straddling.push(site);
        }
    }

    let mut patched = 0usize;
    let mut pages = 0usize;
    for (page, page_sites) in by_page {
        let mut old = 0u32;
        // SAFETY: `page` lies in mapped image code.
        if unsafe { VirtualProtect(page as *const c_void, PAGE_SIZE, PAGE_EXECUTE_READWRITE, &mut old) }
            == 0
        {
            tracing::warn!(
                target: "xiaohu_loader::console_insn",
                page = format_args!("{page:#x}"),
                error = %std::io::Error::last_os_error(),
                "clwb: VirtualProtect failed for page; falling back to exception handler"
            );
            continue;
        }
        for site in page_sites {
            let ptr = (base + site.rva as usize) as *mut u8;
            // SAFETY: inside `page`, now writable, no thread executing it.
            let slice = unsafe { std::slice::from_raw_parts_mut(ptr, site.len) };
            patch_one(slice, site);
            patched += 1;
        }
        let mut ignored = 0u32;
        // SAFETY: restoring original page protection and flushing icache.
        unsafe {
            VirtualProtect(page as *const c_void, PAGE_SIZE, old, &mut ignored);
            FlushInstructionCache(GetCurrentProcess(), page as *const c_void, PAGE_SIZE);
        }
        pages += 1;
    }

    for site in straddling {
        let addr = base + site.rva as usize;
        let mut old = 0u32;
        // SAFETY: straddling site lies in mapped image code.
        if unsafe { VirtualProtect(addr as *const c_void, site.len, PAGE_EXECUTE_READWRITE, &mut old) }
            == 0
        {
            tracing::warn!(
                target: "xiaohu_loader::console_insn",
                rva = format_args!("{:#x}", site.rva),
                error = %std::io::Error::last_os_error(),
                "clwb: VirtualProtect failed for straddling site; falling back to exception handler"
            );
            continue;
        }
        // SAFETY: writable span of length `site.len`.
        let slice = unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, site.len) };
        patch_one(slice, site);
        patched += 1;
        let mut ignored = 0u32;
        // SAFETY: restoring original protection and flushing icache.
        unsafe {
            VirtualProtect(addr as *const c_void, site.len, old, &mut ignored);
            FlushInstructionCache(GetCurrentProcess(), addr as *const c_void, site.len);
        }
        pages += 2;
    }
    (patched, pages)
}

/// Patches every `clwb` instruction in a freshly loaded image:
/// - Normally, when the host lacks `CLWB` (and `XIAOHU_CLWB_PATCH != 0`), or
///   when `XIAOHU_TEST_NO_CLWB=patch`, replaces each `clwb` with a same-length
///   canonical multi-byte NOP so no exception ever fires.
/// - When `XIAOHU_TEST_NO_CLWB=1|loop|single`, replaces each `clwb`'s `0xAE`
///   opcode byte with `0x0B` (`UD2`), producing a same-length stand-in
///   (`66 [REX] 0F 0B <modrm>...`) that raises `STATUS_ILLEGAL_INSTRUCTION` on
///   CLWB-capable CPUs so the VEH path can be tested faithfully here.
///
/// # Safety
/// `base` was just mapped with `LoadLibraryExW` and matches `info`; no thread
/// is executing code in this image yet.
pub(crate) unsafe fn patch_loaded_image(base: usize, info: &ImageInfo) {
    let test_mode = console_insn::test_no_clwb_mode();
    let do_standin = test_mode.uses_standin();
    let do_nop_patch = test_mode == console_insn::TestNoClwbMode::AheadOfTimePatch
        || (test_mode == console_insn::TestNoClwbMode::Off
            && !console_insn::host_features().clwb
            && !patch_disabled_by_env());
    if !do_standin && !do_nop_patch {
        return;
    }
    // SAFETY: forwarded from caller.
    let sites = unsafe { find_clwb_sites_in_image(base, info) };
    if sites.is_empty() {
        return;
    }
    if do_standin {
        // SAFETY: forwarded from caller; no thread is executing the image yet.
        let (patched, pages) = unsafe {
            apply_sites(base, &sites, |slice, site| {
                // `66 [REX] 0F AE <modrm>...` -> `66 [REX] 0F 0B <modrm>...`
                // Exact same byte length; `0F 0B` (`UD2`) raises `#UD`
                // (`0xC000001D`) with `Rip` at the `0x66` prefix while keeping
                // ModRM/SIB/disp intact for the VEH decoder.
                slice[site.opcode_offset + 1] = 0x0B;
            })
        };
        tracing::info!(
            target: "xiaohu_loader::console_insn",
            sites = patched,
            pages,
            mode = ?test_mode,
            "clwb: replaced {patched} sites with #UD stand-in across {pages} pages (XIAOHU_TEST_NO_CLWB)"
        );
    } else {
        // SAFETY: forwarded from caller; no thread is executing the image yet.
        let (patched, pages) = unsafe {
            apply_sites(base, &sites, |slice, _| {
                write_nops(slice);
            })
        };
        let why = if test_mode == console_insn::TestNoClwbMode::AheadOfTimePatch {
            "XIAOHU_TEST_NO_CLWB=patch"
        } else {
            "host lacks clwb"
        };
        tracing::info!(
            target: "xiaohu_loader::console_insn",
            sites = patched,
            pages,
            "clwb: patched {patched} sites to NOPs ahead of time across {pages} pages ({why})"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc,
        VirtualFree,
    };

    #[test]
    fn write_nops_decodes_cleanly_for_every_length_1_to_15() {
        for len in 1..=15usize {
            let mut buf = vec![0xCCu8; len];
            write_nops(&mut buf);
            let mut decoder = Decoder::with_ip(64, &buf, 0x1000, DecoderOptions::NONE);
            let mut total = 0usize;
            while decoder.can_decode() {
                let ins = decoder.decode();
                assert!(!ins.is_invalid(), "len={len}: invalid nop bytes {buf:02x?}");
                assert_eq!(ins.mnemonic(), Mnemonic::Nop, "len={len}: non-nop {ins:?}");
                total += ins.len();
            }
            assert_eq!(total, len, "len={len}: decoded byte count mismatch");
        }
    }

    #[test]
    fn scanner_finds_all_real_clwb_and_skips_immediates_and_clflushopt() {
        let mut code = Vec::new();
        // False positive 1: `call rel32` whose displacement holds `66 0F AE 30`.
        code.extend_from_slice(&[0xE8, 0x66, 0x0F, 0xAE, 0x30]);
        // False positive 2: `mov rax, imm64` whose immediate holds `66 41 0F AE 31`.
        code.extend_from_slice(&[0x48, 0xB8, 0x90, 0x66, 0x41, 0x0F, 0xAE, 0x31, 0x00, 0x00]);
        // False positive 3: `clflushopt [rax]` (`/7`, NOT `clwb` `/6`).
        code.extend_from_slice(&[0x66, 0x0F, 0xAE, 0x38]);

        // Real site 1: video loop `clwb [rax]` (4 bytes).
        let r1 = 0x1000 + code.len() as u32;
        code.extend_from_slice(&[
            0x66, 0x0F, 0xAE, 0x30, 0x48, 0x83, 0xC0, 0x40, 0x48, 0x39, 0xC8, 0x76, 0xF3,
        ]);
        // Real site 2: gameplay loop `clwb [rcx]` (4 bytes).
        let r2 = 0x1000 + code.len() as u32;
        code.extend_from_slice(&[
            0x66, 0x0F, 0xAE, 0x31, 0x48, 0x83, 0xC1, 0x40, 0x48, 0x39, 0xC1, 0x76, 0xF3,
        ]);
        // Real site 3: `clwb [r9]` (5 bytes).
        let r3 = 0x1000 + code.len() as u32;
        code.extend_from_slice(&[
            0x66, 0x41, 0x0F, 0xAE, 0x31, 0x49, 0x83, 0xC1, 0x40, 0x49, 0x39, 0xC1, 0x76, 0xF2,
        ]);
        // Real site 4: `clwb [r8]` (5 bytes).
        let r4 = 0x1000 + code.len() as u32;
        code.extend_from_slice(&[
            0x66, 0x41, 0x0F, 0xAE, 0x30, 0x49, 0x83, 0xC0, 0x40, 0x4D, 0x39, 0xC8, 0x76, 0xF2,
        ]);
        // Real site 5: 10-byte `clwb [r12 + 0x140]`.
        let r5 = 0x1000 + code.len() as u32;
        code.extend_from_slice(&[0x66, 0x41, 0x0F, 0xAE, 0xB4, 0x24, 0x40, 0x01, 0x00, 0x00]);
        code.push(0xC3); // ret

        let funcs = [(0x1000u32, 0x1000u32 + code.len() as u32)];
        let found = find_clwb_sites_in_slice(&code, 0x1000, &funcs);
        assert_eq!(
            found,
            vec![
                ClwbSite { rva: r1, len: 4, opcode_offset: 1 },
                ClwbSite { rva: r2, len: 4, opcode_offset: 1 },
                ClwbSite { rva: r3, len: 5, opcode_offset: 2 },
                ClwbSite { rva: r4, len: 5, opcode_offset: 2 },
                ClwbSite { rva: r5, len: 10, opcode_offset: 2 },
            ]
        );
    }

    #[test]
    fn patch_in_memory_executes_patched_loop_natively() {
        // Function (win64 ABI: rcx = start, rdx = limit -> rax = final pointer):
        //   mov rax, rcx         ; 48 89 c8
        //   mov rcx, rdx         ; 48 89 d1
        // top:
        //   clwb [rax]           ; 66 0f ae 30  (offset 6)
        //   add rax, 0x40        ; 48 83 c0 40
        //   cmp rax, rcx         ; 48 39 c8
        //   jbe top              ; 76 f3
        //   ret                  ; c3
        let fn_bytes: [u8; 20] = [
            0x48, 0x89, 0xC8,
            0x48, 0x89, 0xD1,
            0x66, 0x0F, 0xAE, 0x30,
            0x48, 0x83, 0xC0, 0x40,
            0x48, 0x39, 0xC8,
            0x76, 0xF3,
            0xC3,
        ];
        // SAFETY: allocate private executable page, patch `clwb` to NOP, execute natively, free.
        unsafe {
            let mem = VirtualAlloc(
                std::ptr::null(),
                PAGE_SIZE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            assert!(!mem.is_null());
            std::ptr::copy_nonoverlapping(fn_bytes.as_ptr(), mem.cast::<u8>(), fn_bytes.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(mem, PAGE_SIZE, PAGE_EXECUTE_READ, &mut old), 0);

            let sites = find_clwb_sites_in_slice(&fn_bytes, 0, &[(0, fn_bytes.len() as u32)]);
            assert_eq!(sites, vec![ClwbSite { rva: 6, len: 4, opcode_offset: 1 }]);

            let (patched, pages) = apply_sites(mem as usize, &sites, |slice, _| write_nops(slice));
            assert_eq!((patched, pages), (1, 1));
            assert_eq!(
                std::slice::from_raw_parts((mem as usize + 6) as *const u8, 4),
                &[0x0F, 0x1F, 0x40, 0x00]
            );

            // Call with a dummy unmapped address range! Because `clwb` was
            // replaced by a NOP, no memory access or `#UD` occurs at all.
            let func: extern "win64" fn(u64, u64) -> u64 = std::mem::transmute(mem);
            assert_eq!(func(0x10000, 0x10000 + 64 * 50 - 1), 0x10000 + 64 * 50);

            assert_ne!(VirtualFree(mem, 0, MEM_RELEASE), 0);
        }
    }

    #[test]
    fn ud2_standin_traps_live_and_distinguishes_batched_vs_single_veh() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use windows_sys::Win32::Foundation::EXCEPTION_ILLEGAL_INSTRUCTION;
        use windows_sys::Win32::System::Diagnostics::Debug::{
            AddVectoredExceptionHandler, EXCEPTION_POINTERS, RemoveVectoredExceptionHandler,
        };

        // Bare `UD2` (`0F 0B`) must NEVER match the `66 [REX] 0F 0B /6` stand-in.
        assert_eq!(console_insn::decode_clwb_with_standin(&[0x0F, 0x0B, 0x30, 0x90], true), None);
        // Stand-in must NOT match when `allow_standin == false`.
        assert_eq!(console_insn::decode_clwb_with_standin(&[0x66, 0x0F, 0x0B, 0x30], false), None);

        static TRAP_COUNT: AtomicUsize = AtomicUsize::new(0);
        static FORCE_SINGLE: AtomicBool = AtomicBool::new(false);
        static PAGE_LO: AtomicUsize = AtomicUsize::new(0);
        static PAGE_HI: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "system" fn test_veh(info: *mut EXCEPTION_POINTERS) -> i32 {
            // SAFETY: system-provided exception pointers during live `#UD` trap.
            unsafe {
                let rec = &*(*info).ExceptionRecord;
                let ctx = &mut *(*info).ContextRecord;
                let rip = ctx.Rip as usize;
                if rec.ExceptionCode == EXCEPTION_ILLEGAL_INSTRUCTION
                    && rip >= PAGE_LO.load(Ordering::Acquire)
                    && rip < PAGE_HI.load(Ordering::Acquire)
                {
                    TRAP_COUNT.fetch_add(1, Ordering::Relaxed);
                    return console_insn::emulate_with_options(
                        ctx,
                        true,
                        FORCE_SINGLE.load(Ordering::Acquire),
                    );
                }
            }
            0
        }

        // Function 1: 4-byte video loop (`clwb [rax]; add rax, 0x40; cmp rax, rcx; jbe -13; ret`).
        let fn1: [u8; 20] = [
            0x48, 0x89, 0xC8, // mov rax, rcx
            0x48, 0x89, 0xD1, // mov rcx, rdx
            0x66, 0x0F, 0xAE, 0x30, // clwb [rax]
            0x48, 0x83, 0xC0, 0x40, // add rax, 0x40
            0x48, 0x39, 0xC8, // cmp rax, rcx
            0x76, 0xF3, // jbe -13
            0xC3, // ret
        ];
        // Function 2: 5-byte REX loop (`clwb [r9]; add r9, 0x40; cmp r9, rax; jbe -14; mov rax, r9; ret`).
        let fn2: [u8; 27] = [
            0x49, 0x89, 0xC9, // mov r9, rcx
            0x48, 0x89, 0xD0, // mov rax, rdx
            0x66, 0x41, 0x0F, 0xAE, 0x31, // clwb [r9]
            0x49, 0x83, 0xC1, 0x40, // add r9, 0x40
            0x49, 0x39, 0xC1, // cmp r9, rax
            0x76, 0xF2, // jbe -14
            0x4C, 0x89, 0xC8, // mov rax, r9
            0xC3, // ret
            0xCC, 0xCC, 0xCC,
        ];

        // SAFETY: allocate private executable page, apply `#UD` stand-in, run live under VEH, clean up.
        unsafe {
            let mem = VirtualAlloc(
                std::ptr::null(),
                PAGE_SIZE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            assert!(!mem.is_null());
            let base = mem as usize;
            std::ptr::copy_nonoverlapping(fn1.as_ptr(), base as *mut u8, fn1.len());
            std::ptr::copy_nonoverlapping(fn2.as_ptr(), (base + 64) as *mut u8, fn2.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(mem, PAGE_SIZE, PAGE_EXECUTE_READ, &mut old), 0);

            let mut sites = find_clwb_sites_in_slice(&fn1, 0, &[(0, fn1.len() as u32)]);
            sites.extend(find_clwb_sites_in_slice(
                &fn2,
                64,
                &[(64, 64 + fn2.len() as u32)],
            ));
            assert_eq!(sites.len(), 2);
            let (patched, _) = apply_sites(base, &sites, |slice, site| {
                slice[site.opcode_offset + 1] = 0x0B;
            });
            assert_eq!(patched, 2);

            PAGE_LO.store(base, Ordering::Release);
            PAGE_HI.store(base + PAGE_SIZE, Ordering::Release);
            let veh = AddVectoredExceptionHandler(1, Some(test_veh));
            assert!(!veh.is_null());

            let f1: extern "win64" fn(u64, u64) -> u64 = std::mem::transmute(base);
            let f2: extern "win64" fn(u64, u64) -> u64 = std::mem::transmute(base + 64);

            // Released single-instruction order: 100 lines -> 100 traps.
            FORCE_SINGLE.store(true, Ordering::Release);
            TRAP_COUNT.store(0, Ordering::Relaxed);
            assert_eq!(f1(0x10000, 0x10000 + 64 * 100 - 1), 0x10000 + 64 * 100);
            assert_eq!(TRAP_COUNT.load(Ordering::Relaxed), 100);

            // Fixed batched-loop path: 100 lines -> 1 trap for both 4B and 5B REX loops.
            FORCE_SINGLE.store(false, Ordering::Release);
            TRAP_COUNT.store(0, Ordering::Relaxed);
            assert_eq!(f1(0x10000, 0x10000 + 64 * 100 - 1), 0x10000 + 64 * 100);
            assert_eq!(TRAP_COUNT.load(Ordering::Relaxed), 1);

            TRAP_COUNT.store(0, Ordering::Relaxed);
            assert_eq!(f2(0x20000, 0x20000 + 64 * 40 - 1), 0x20000 + 64 * 40);
            assert_eq!(TRAP_COUNT.load(Ordering::Relaxed), 1);

            RemoveVectoredExceptionHandler(veh);
            assert_ne!(VirtualFree(mem, 0, MEM_RELEASE), 0);
        }
    }
}
