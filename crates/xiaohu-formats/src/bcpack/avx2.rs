//! 16-lane AVX2 rANS payload decoder for BCPack streams.
//!
//! Steps up to 16 interleaved rANS lanes simultaneously while every lane is
//! inside a payload or draining one. Per-lane read, decode, and delivery
//! decisions are computed branchlessly as bitmasks; the 8-byte per-round input
//! budget is resolved with `POPCNT` and delivered to lanes with a single
//! `PSHUFB` shuffle; bucket lookup across all 16 lanes runs in parallel over
//! 16-bit threshold comparisons and XOR-delta folding, followed by vectorized
//! rANS division and state update.
//!
//! Fragment headers, fragment-end transitions, stream termination, zero-padding
//! verification, and error paths remain in scalar `lanes_strip`, guaranteeing
//! byte-for-byte identical output and error behavior.

use super::{LOW, Lane, ModelTable, NONE, ROUND_BYTES, Tables};
use std::arch::x86_64::*;

/// Diagnostic counters for unit tests: `[calls, vector_rounds, scalar_rounds]`.
#[cfg(test)]
pub(super) static COUNTS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Returns whether this CPU supports the AVX2 + POPCNT 16-lane fast path.
pub(super) fn usable() -> bool {
    std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("popcnt")
}

/// Sixteen 32-bit lane values: lanes `0..8` in `.0` and lanes `8..16` in `.1`.
#[derive(Clone, Copy)]
struct V(__m256i, __m256i);

#[target_feature(enable = "avx2")]
#[inline]
fn load(a: &[u32; 16]) -> V {
    // SAFETY: `a` holds 16 contiguous `u32` values; unaligned 256-bit loads are in bounds.
    unsafe {
        V(
            _mm256_loadu_si256(a.as_ptr().cast()),
            _mm256_loadu_si256(a.as_ptr().add(8).cast()),
        )
    }
}

#[target_feature(enable = "avx2")]
#[inline]
fn store(a: &mut [u32; 16], v: V) {
    // SAFETY: `a` holds 16 contiguous `u32` values; unaligned 256-bit stores are in bounds.
    unsafe {
        _mm256_storeu_si256(a.as_mut_ptr().cast(), v.0);
        _mm256_storeu_si256(a.as_mut_ptr().add(8).cast(), v.1);
    }
}

macro_rules! each {
    ($f:expr, $($a:expr),*) => {
        V($f($($a.0),*), $f($($a.1),*))
    };
}

#[target_feature(enable = "avx2")]
#[inline]
fn splat(v: u32) -> V {
    let v = _mm256_set1_epi32(v as i32);
    V(v, v)
}

/// Expands a 16-bit lane bitmask into 16 32-bit all-ones / all-zeros masks.
#[target_feature(enable = "avx2")]
#[inline]
fn mask(bits: u32) -> V {
    let lo = _mm256_setr_epi32(1, 2, 4, 8, 16, 32, 64, 128);
    let hi = _mm256_setr_epi32(256, 512, 1024, 2048, 4096, 8192, 16384, 32768);
    let b = _mm256_set1_epi32(bits as i32);
    V(
        _mm256_cmpeq_epi32(_mm256_and_si256(b, lo), lo),
        _mm256_cmpeq_epi32(_mm256_and_si256(b, hi), hi),
    )
}

/// Collapses 16 32-bit lane masks (MSB of each lane) into a 16-bit bitmask.
#[target_feature(enable = "avx2")]
#[inline]
fn bits(v: V) -> u32 {
    let lo = _mm256_movemask_ps(_mm256_castsi256_ps(v.0)) as u32;
    let hi = _mm256_movemask_ps(_mm256_castsi256_ps(v.1)) as u32;
    lo | (hi << 8)
}

/// Per-lane blend: returns `b` where `m` has its high bit set, otherwise `a`.
#[target_feature(enable = "avx2")]
#[inline]
fn select(a: V, b: V, m: V) -> V {
    V(
        _mm256_blendv_epi8(a.0, b.0, m.0),
        _mm256_blendv_epi8(a.1, b.1, m.1),
    )
}

/// For each 8-bit lane mask, stores each set lane's prefix rank (`0..8`) and
/// `0x80` for unset lanes, forming a `PSHUFB` byte-delivery shuffle control.
static RANKS: [[u8; 8]; 256] = {
    let mut t = [[0x80u8; 8]; 256];
    let mut m = 0usize;
    while m < 256 {
        let mut j = 0usize;
        let mut rank = 0u8;
        while j < 8 {
            if ((m >> j) & 1) != 0 {
                t[m][j] = rank;
                rank += 1;
            }
            j += 1;
        }
        m += 1;
    }
    t
};

/// For each budget `k` in `0..=8` and 8-bit mask `m`, keeps the lowest `k` set bits.
static LOWEST: [[u8; 256]; 9] = {
    let mut t = [[0u8; 256]; 9];
    let mut k = 0usize;
    while k <= 8 {
        let mut m = 0usize;
        while m < 256 {
            let mut j = 0usize;
            let mut kept = 0usize;
            let mut v = 0u8;
            while j < 8 {
                if ((m >> j) & 1) != 0 && kept < k {
                    v |= 1u8 << j;
                    kept += 1;
                }
                j += 1;
            }
            t[k][m] = v;
            m += 1;
        }
        k += 1;
    }
    t
};

/// Returns the lowest `k` (`k <= 8`) set bits of a 16-bit lane mask.
#[inline(always)]
fn lowest(bits: u32, k: u32) -> u32 {
    let lo = bits & 0xff;
    let c = lo.count_ones();
    let in_lo = u32::from(LOWEST[k as usize][lo as usize]);
    let hi_idx = ((bits >> 8) & 0xff) as usize;
    let both = lo | (u32::from(LOWEST[k.saturating_sub(c) as usize][hi_idx]) << 8);
    if c >= k { in_lo } else { both }
}

/// Loads 16 packed `u16` lane values.
#[target_feature(enable = "avx2")]
#[inline]
fn load16(a: &[u16; 16]) -> __m256i {
    // SAFETY: `a` holds 16 contiguous `u16` values (32 bytes); unaligned load is in bounds.
    unsafe { _mm256_loadu_si256(a.as_ptr().cast()) }
}

/// Zero-extends 16 packed `u16` values to 16 `u32` values.
#[target_feature(enable = "avx2")]
#[inline]
fn widen(v: __m256i) -> V {
    V(
        _mm256_cvtepu16_epi32(_mm256_castsi256_si128(v)),
        _mm256_cvtepu16_epi32(_mm256_extracti128_si256::<1>(v)),
    )
}

/// Narrows 16 `u32` values in `0..256` to 16 bytes.
#[target_feature(enable = "avx2")]
#[inline]
fn bytes(v: V) -> [u8; 16] {
    let packed = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packus_epi32(v.0, v.1));
    let row = _mm_packus_epi16(
        _mm256_castsi256_si128(packed),
        _mm256_extracti128_si256::<1>(packed),
    );
    let mut out = [0u8; 16];
    // SAFETY: `out` is 16 bytes; unaligned 128-bit store is in bounds.
    unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), row) };
    out
}

/// Transposed per-lane rANS bucket tables (column `j` = lane `j`).
///
/// For each bucket boundary `b` in `0..8`, stores `last_slot ^ 0x8000` (signed
/// comparison threshold) and the XOR deltas from bucket `b` to bucket `b + 1`
/// for `eff_freq`, `eff_start`, and `base_sym`, plus bucket 0's baseline values.
struct LaneModels {
    bound: [[u16; 16]; 8],
    freq: [[u16; 16]; 8],
    start: [[u16; 16]; 8],
    base: [[u16; 16]; 8],
    freq0: [u16; 16],
    start0: [u16; 16],
    base0: [u16; 16],
}

impl LaneModels {
    fn new() -> Self {
        Self {
            bound: [[0x7fff; 16]; 8],
            freq: [[0; 16]; 8],
            start: [[0; 16]; 8],
            base: [[0; 16]; 8],
            freq0: [0; 16],
            start0: [0; 16],
            base0: [0; 16],
        }
    }

    /// Populates column `j` from `m`.
    fn set(&mut self, j: usize, m: &ModelTable) {
        let e = &m.buckets;
        self.freq0[j] = e[0].eff_freq;
        self.start0[j] = e[0].eff_start;
        self.base0[j] = u16::from(e[0].base_sym);
        for b in 0..8 {
            self.bound[b][j] = e[b].last_slot ^ 0x8000;
            self.freq[b][j] = e[b].eff_freq ^ e[b + 1].eff_freq;
            self.start[b][j] = e[b].eff_start ^ e[b + 1].eff_start;
            self.base[b][j] = u16::from(e[b].base_sym ^ e[b + 1].base_sym);
        }
    }
}

/// XOR-reduces 8 masked delta registers together with the bucket-0 baseline.
#[target_feature(enable = "avx2")]
#[inline]
fn fold(v: [__m256i; 8], first: __m256i) -> __m256i {
    let a = _mm256_xor_si256(_mm256_xor_si256(v[0], v[1]), _mm256_xor_si256(v[2], v[3]));
    let b = _mm256_xor_si256(_mm256_xor_si256(v[4], v[5]), _mm256_xor_si256(v[6], v[7]));
    _mm256_xor_si256(_mm256_xor_si256(a, b), first)
}

/// Performs one 16-lane rANS symbol decode at states `x` using `m`.
///
/// Exact equivalence with `Lane::decode_symbol` holds for every active lane
/// (`x > LOW` and `x as u16 != 0`):
/// - All 8 bucket thresholds are compared simultaneously in 16-bit lanes and
///   XOR-telescoped to select `(eff_freq, eff_start, base_sym)`.
/// - `offset < 2^16` and `(q + 1) * freq <= 2^16`, so single-precision IEEE-754
///   division truncated toward zero yields the exact integer quotient `q`
///   (including bucket 0 where `offset < eff_freq` forces `q == 0`).
/// - `q * freq <= offset < 2^16` fits in 16 bits, and `(x >> 16) * freq` is
///   computed exactly in 32 bits from its low and high 16-bit products.
#[target_feature(enable = "avx2")]
#[inline]
fn rans(m: &LaneModels, x: V) -> (V, V) {
    let slot = each!(_mm256_and_si256, x, splat(0xffff));
    let flip = _mm256_set1_epi16(i16::MIN);
    let slot16 = _mm256_xor_si256(
        _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packus_epi32(slot.0, slot.1)),
        flip,
    );
    let zero = _mm256_setzero_si256();
    let mut freq = [zero; 8];
    let mut start = [zero; 8];
    let mut base = [zero; 8];
    for b in 0..8 {
        let passed = _mm256_cmpgt_epi16(slot16, load16(&m.bound[b]));
        freq[b] = _mm256_and_si256(passed, load16(&m.freq[b]));
        start[b] = _mm256_and_si256(passed, load16(&m.start[b]));
        base[b] = _mm256_and_si256(passed, load16(&m.base[b]));
    }
    let freq = widen(fold(freq, load16(&m.freq0)));
    let start = widen(fold(start, load16(&m.start0)));
    let base = widen(fold(base, load16(&m.base0)));
    let offset = each!(_mm256_sub_epi32, slot, start);
    let q = V(
        _mm256_cvttps_epi32(_mm256_div_ps(
            _mm256_cvtepi32_ps(offset.0),
            _mm256_cvtepi32_ps(freq.0),
        )),
        _mm256_cvttps_epi32(_mm256_div_ps(
            _mm256_cvtepi32_ps(offset.1),
            _mm256_cvtepi32_ps(freq.1),
        )),
    );
    let sym = each!(_mm256_add_epi32, base, q);
    let rem = each!(_mm256_sub_epi32, offset, each!(_mm256_mullo_epi16, q, freq));
    let upper = each!(_mm256_srli_epi32::<16>, x);
    let scaled = each!(
        _mm256_or_si256,
        each!(_mm256_mullo_epi16, upper, freq),
        each!(
            _mm256_slli_epi32::<16>,
            each!(_mm256_mulhi_epu16, upper, freq)
        )
    );
    (sym, each!(_mm256_add_epi32, scaled, rem))
}

/// Evaluates [`rans`] in batches of 16 for unit testing against `Lane::decode_symbol`.
///
/// # Safety
/// The current CPU must support AVX2 ([`usable`]).
#[cfg(test)]
#[target_feature(enable = "avx2")]
unsafe fn rans_all(t: &Tables, model: u8, xs: &[u32]) -> Vec<(u32, u32)> {
    let mut models = LaneModels::new();
    for j in 0..16 {
        models.set(j, &t.models[usize::from(model)]);
    }
    let mut decoded = Vec::with_capacity(xs.len());
    for chunk in xs.chunks_exact(16) {
        let arr: &[u32; 16] = chunk.try_into().unwrap();
        let (sym, next) = rans(&models, load(arr));
        let (mut a, mut b) = ([0u32; 16], [0u32; 16]);
        store(&mut a, sym);
        store(&mut b, next);
        decoded.extend(a.into_iter().zip(b));
    }
    decoded
}

/// Steps up to `most` payload/drain rounds across `LANES` (`1..=16`) in parallel.
///
/// Preconditions enforced by `lanes_strip`:
/// - Every lane is in phase 3 (`left > 0`) or phase 4 (draining), with
///   `lane.remaining >= most`.
/// - `*pos < records.len() * PER` and `STRIDE == LANES * PER`.
///
/// Stops cleanly before any round requiring scalar handling (fewer than 16 input
/// bytes left, no grant/delivery progress, a lane consuming its fragment's final
/// byte, an active draining lane at or below `LOW`, or an unused rANS slot `0`),
/// leaving all lane states exact for the scalar path to resume. Returns `true`
/// if at least one round was executed.
///
/// # Safety
/// The current CPU must support AVX2 and POPCNT ([`usable`]).
#[target_feature(enable = "avx2,popcnt")]
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn rounds<const LANES: usize, const PER: usize, const STRIDE: usize>(
    t: &Tables,
    lanes: &mut [Lane; LANES],
    src: &[u8],
    src_pos: &mut usize,
    records: &mut [[u8; STRIDE]],
    pos: &mut usize,
    slots: &mut u32,
    most: usize,
) -> bool {
    let positions = records.len() * PER;
    if LANES == 0 || LANES > 16 || PER == 0 || STRIDE != LANES * PER || *pos >= positions {
        return false;
    }
    let live = (1u32 << LANES) - 1;
    let mut xa = [0u32; 16];
    let mut la = [0u32; 16];
    let mut lt = [0u32; 16];
    let mut oa = [0u32; 16];
    let mut ra = [0u32; 16];
    let (mut latched, mut holding, mut payload) = (0u32, 0u32, 0u32);
    let mut models = LaneModels::new();
    for (j, lane) in lanes.iter().enumerate() {
        xa[j] = lane.x;
        la[j] = lane.left;
        if lane.phase == 3 {
            payload |= 1u32 << j;
        }
        if lane.latch >= 0 {
            lt[j] = lane.latch as u32;
            latched |= 1u32 << j;
        }
        if lane.out >= 0 {
            oa[j] = lane.out as u32;
            holding |= 1u32 << j;
        }
        models.set(j, &t.models[usize::from(lane.model)]);
    }
    // Load any symbols already published for the current position.
    {
        let rec = &records[*pos / PER];
        let sub = *pos % PER;
        for j in 0..LANES {
            ra[j] = u32::from(rec[j * PER + sub]);
        }
    }
    let zero = splat(0);
    let one = splat(1);
    let sign = splat(0x8000_0000);
    let low = splat(LOW ^ 0x8000_0000);
    let payload_v = mask(payload);
    let mut rem_rounds = most;
    let mut x = load(&xa);
    let mut left = load(&la);
    let mut latch = load(&lt);
    let mut out = load(&oa);
    let mut symbols = load(&ra);
    let mut decodes = zero;
    let mut done = *slots;
    let mut next = *src_pos;
    let mut ran = false;

    while rem_rounds > 0 && src.len().saturating_sub(next) >= 16 {
        // Phase 1: grant up to `ROUND_BYTES` input bytes and publish held symbols.
        let free = !(holding & done) & live;
        let asking = free & !latched & payload;
        let fetch = lowest(asking, ROUND_BYTES as u32);
        let active = free & !(asking & !fetch);
        let deliver = active & holding;
        if (fetch | deliver) == 0 {
            break;
        }
        let taken = fetch.count_ones() as usize;
        let latch1 = if fetch != 0 {
            // SAFETY: loop condition guarantees `src.len() - next >= 16`.
            let input = unsafe { _mm_loadu_si128(src.as_ptr().add(next).cast()) };
            let ranks_lo = u64::from_le_bytes(RANKS[(fetch & 0xff) as usize]);
            // Offset upper-lane ranks by the number of bytes taken by lanes 0..8
            // (adding `<= 8` to `0x80` preserves bit 7 and never carries across bytes).
            let lo_count = u64::from((fetch & 0xff).count_ones());
            let ranks_hi = u64::from_le_bytes(RANKS[(fetch >> 8) as usize])
                + 0x0101_0101_0101_0101 * lo_count;
            let spread = _mm_shuffle_epi8(input, _mm_set_epi64x(ranks_hi as i64, ranks_lo as i64));
            let fresh = V(
                _mm256_cvtepu8_epi32(spread),
                _mm256_cvtepu8_epi32(_mm_srli_si128::<8>(spread)),
            );
            select(latch, fresh, mask(fetch))
        } else {
            latch
        };

        // Phase 2: step every active lane (renormalize if `x < LOW`, then decode if `x > LOW`).
        let active_v = mask(active);
        let below = each!(_mm256_cmpeq_epi32, each!(_mm256_srli_epi32::<24>, x), zero);
        let read_v = each!(
            _mm256_and_si256,
            below,
            each!(_mm256_and_si256, active_v, payload_v)
        );
        let read = bits(read_v);
        let x1 = select(
            x,
            each!(_mm256_or_si256, each!(_mm256_slli_epi32::<8>, x), latch1),
            read_v,
        );
        let above = bits(each!(
            _mm256_cmpgt_epi32,
            each!(_mm256_xor_si256, x1, sign),
            low
        ));
        let decoded_v = mask(active & above);
        let unused = each!(
            _mm256_and_si256,
            decoded_v,
            each!(_mm256_cmpeq_epi32, each!(_mm256_slli_epi32::<16>, x1), zero)
        );
        let last = bits(each!(_mm256_cmpeq_epi32, left, one));
        if bits(unused) != 0 || (read & last) != 0 || (active & !payload & !above) != 0 {
            // Fragment boundary, drain completion, or unused slot error: defer to scalar.
            break;
        }
        let (sym, next_x) = rans(&models, x1);

        // Commit this round's transitions.
        latch = latch1;
        latched = (latched | fetch) & !read;
        next += taken;
        // `read_v` is `0xffff_ffff` (-1) for reading lanes, so adding decrements `left` by 1.
        left = each!(_mm256_add_epi32, left, read_v);
        if deliver != 0 {
            symbols = select(symbols, out, mask(deliver));
            holding &= !deliver;
            done |= deliver;
        }
        x = select(x1, next_x, decoded_v);
        out = select(out, sym, decoded_v);
        holding |= bits(decoded_v);
        // `decoded_v` is `0xffff_ffff` (-1) for decoded lanes, so subtracting increments count by 1.
        decodes = each!(_mm256_sub_epi32, decodes, decoded_v);
        rem_rounds -= 1;
        ran = true;

        if done == live {
            let row = bytes(symbols);
            let rec = &mut records[*pos / PER];
            let sub = *pos % PER;
            for j in 0..LANES {
                rec[j * PER + sub] = row[j];
            }
            done = 0;
            *pos += 1;
            if *pos == positions {
                break;
            }
        }
    }

    #[cfg(test)]
    {
        COUNTS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        COUNTS[1].fetch_add((most - rem_rounds) as u64, std::sync::atomic::Ordering::Relaxed);
    }
    if !ran {
        return false;
    }
    if done != 0 {
        let row = bytes(symbols);
        let rec = &mut records[*pos / PER];
        let sub = *pos % PER;
        for j in 0..LANES {
            if ((done >> j) & 1) != 0 {
                rec[j * PER + sub] = row[j];
            }
        }
    }
    let mut da = [0u32; 16];
    store(&mut xa, x);
    store(&mut la, left);
    store(&mut lt, latch);
    store(&mut oa, out);
    store(&mut da, decodes);
    for (j, lane) in lanes.iter_mut().enumerate() {
        lane.x = xa[j];
        lane.left = la[j];
        lane.latch = if ((latched >> j) & 1) != 0 {
            lt[j] as i16
        } else {
            NONE
        };
        lane.out = if ((holding >> j) & 1) != 0 {
            oa[j] as i16
        } else {
            NONE
        };
        lane.remaining -= da[j] as usize;
    }
    *slots = done;
    *src_pos = next;
    true
}

#[cfg(test)]
mod tests {
    use super::super::{
        AVX2_OVERRIDE, BC1_WIDTHS, BC2_WIDTHS, BC3_WIDTHS, BC4_WIDTHS, BC5_WIDTHS, BC6_WIDTHS,
        BC7_WIDTHS, BUCKETS, Error, MODELS, PIPELINE_MIN_BLOCKS, TABLES_SIZE, decode,
        decode_pipelined,
    };
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering::Relaxed;

    struct OverrideGuard;

    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            AVX2_OVERRIDE.set(0);
        }
    }

    fn xorshift64(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// Builds synthetic table blobs exercising edge bucket distributions:
    /// `mode = 0`: uniform power-of-2 buckets;
    /// `mode = 1`: 1-slot upper buckets (`f[b >= 1] = 1`);
    /// `mode = 2`: minimal bucket-0 (`f[0] = 1`, only slot 0 in bucket 0).
    fn synthetic_tables(mode: u8) -> Vec<u8> {
        let mut raw = Vec::with_capacity(TABLES_SIZE);
        for m in 0..MODELS {
            let g = m / 16;
            let used = g + 2;
            let upper_slots: u32 = (1..used).map(|b| 1u32 << (b - 1)).sum();
            let tail_slots: u32 = (2..used).map(|b| 1u32 << (b - 1)).sum();
            for b in 0..BUCKETS {
                let f: u16 = if b >= used {
                    0
                } else {
                    match mode {
                        0 => 1u16 << (15 - g),
                        1 => {
                            if b == 0 {
                                ((1u32 << 16) - upper_slots) as u16
                            } else {
                                1
                            }
                        }
                        _ => {
                            if b == 0 {
                                1
                            } else if b == 1 {
                                ((1u32 << 16) - 1 - tail_slots) as u16
                            } else {
                                1
                            }
                        }
                    }
                };
                raw.extend_from_slice(&f.to_le_bytes());
            }
        }
        // Rank tables (256 + 64 + 256 + 64 + 64 = 704 bytes).
        raw.extend((0..=255u8).map(|v| v & 0x77));
        raw.extend(0..64u8);
        raw.extend(0..=255u8);
        raw.extend((0..64u8).map(|v| (v & 7) | ((v >> 3) << 4)));
        raw.extend(0..64u8);
        // BC7 control words: define code 0 as mode 6 (1 subset).
        for code in 0..512u16 {
            let ctrl: u16 = if code == 0 { 0x46 } else { 0 };
            raw.extend_from_slice(&ctrl.to_le_bytes());
        }
        raw.resize(TABLES_SIZE, 0);
        raw
    }

    /// Encodes a single rANS fragment for `model = (width - shrink) * 16 + (shape & 15)`.
    fn encode_fragment(
        t: &Tables,
        width: u8,
        shrink: u8,
        shape: u8,
        reset: bool,
        symbols: &[u8],
    ) -> Vec<u8> {
        let group = width - shrink;
        let model = usize::from(group * 16 + (shape & 15));
        let mt = &t.models[model];
        let mut x = LOW;
        let mut bytes = Vec::new();
        for &s in symbols.iter().rev() {
            let (freq, start) = if s == 0 {
                (
                    u32::from(mt.buckets[0].eff_freq),
                    u32::from(mt.buckets[0].eff_start),
                )
            } else {
                let k = (8 - s.leading_zeros()) as usize;
                let entry = &mt.buckets[k];
                let f = u32::from(entry.eff_freq);
                let st =
                    u32::from(entry.eff_start) + (u32::from(s) - u32::from(entry.base_sym)) * f;
                (f, st)
            };
            while x >= (freq << 16) {
                bytes.push(x as u8);
                x >>= 8;
            }
            x = ((x / freq) << 16) + (x % freq) + start;
        }
        bytes.extend_from_slice(&x.to_le_bytes());
        bytes.reverse();
        let mut header = (shrink << 6) | (shape & 15);
        if reset {
            header |= 0x10;
        }
        let mut out = vec![header];
        if bytes.len() > 256 {
            out[0] |= 0x20;
            let n = bytes.len() - 257;
            out.extend_from_slice(&[n as u8, (n >> 8) as u8]);
        } else {
            out.push((bytes.len() - 1) as u8);
        }
        out.extend(bytes);
        out
    }

    fn valid_records(bc: u8, t: &Tables, blocks: usize, mut seed: u64) -> Vec<Vec<u8>> {
        let (widths, per): (&[u8], usize) = match bc {
            1 => (&BC1_WIDTHS, 1),
            2 => (&BC2_WIDTHS, 2),
            3 => (&BC3_WIDTHS, 2),
            4 => (&BC4_WIDTHS, 1),
            5 => (&BC5_WIDTHS, 2),
            6 => (&BC6_WIDTHS, 2),
            _ => (&BC7_WIDTHS, 2),
        };
        let valid_ctrl7: Vec<u16> = (0..512u16)
            .filter(|&c| t.ctrl7_meta[usize::from(c)].ctrl != 0)
            .collect();
        (0..blocks)
            .map(|bi| {
                let mut r: Vec<u8> = (0..widths.len() * per)
                    .map(|k| {
                        let alphabet = 1u32 << (widths[k / per] + 1);
                        (xorshift64(&mut seed) as u32 % alphabet) as u8
                    })
                    .collect();
                if bc == 6 {
                    r[30] = (bi % 14) as u8;
                } else if bc == 7 {
                    let code = valid_ctrl7[bi % valid_ctrl7.len()];
                    r[30] = (code & 31) as u8;
                    r[31] = ((code >> 5) & 15) as u8;
                }
                r
            })
            .collect()
    }

    /// Encodes multi-fragment per-lane rANS streams and interleaves them under
    /// the exact 8-byte lane schedule.
    fn encode_multi_fragment_stream(
        t: &Tables,
        widths: &[u8],
        per: usize,
        records: &[Vec<u8>],
        chunk_syms: usize,
    ) -> Vec<u8> {
        let blocks = records.len();
        let symbols = blocks * per;
        let mut queues: Vec<VecDeque<u8>> = (0..widths.len())
            .map(|j| {
                let syms: Vec<u8> = records
                    .iter()
                    .flat_map(|r| r[j * per..j * per + per].iter().copied())
                    .collect();
                let mut lane_bytes = Vec::new();
                for (ci, chunk) in syms.chunks(chunk_syms).enumerate() {
                    let shape = ((j * 5 + ci * 3) & 15) as u8;
                    lane_bytes.extend(encode_fragment(t, widths[j], 0, shape, true, chunk));
                }
                VecDeque::from(lane_bytes)
            })
            .collect();

        let mut out = Vec::new();
        let mut lanes = vec![Lane::new(symbols); widths.len()];
        let mut pos = 0usize;
        let mut slots = 0u32;
        let live = (1u32 << widths.len()) - 1;
        loop {
            let mut taken = 0usize;
            let mut stalled = 0u32;
            for (j, lane) in lanes.iter_mut().enumerate() {
                let bit = 1u32 << j;
                let blocked = lane.out >= 0 && (slots & bit) != 0;
                let need = lane.latch < 0 && (lane.phase < 3 || (lane.phase == 3 && lane.left > 0));
                if blocked || (need && taken == ROUND_BYTES) {
                    stalled |= bit;
                    continue;
                }
                if need {
                    let b = queues[j]
                        .pop_front()
                        .expect("synthetic lane encoder ran out of bytes");
                    out.push(b);
                    lane.latch = i16::from(b);
                    taken += 1;
                }
                if lane.out >= 0 {
                    lane.out = NONE;
                    slots |= bit;
                }
            }
            let mut finished = true;
            for (j, (lane, &w)) in lanes.iter_mut().zip(widths).enumerate() {
                if (stalled & (1u32 << j)) == 0 {
                    lane.step_slow(w, t).expect("synthetic lane step failed");
                }
                finished &= lane.phase == 5 && lane.out < 0;
            }
            if slots == live {
                slots = 0;
                pos += 1;
            }
            if finished {
                assert_eq!(pos, symbols);
                assert!(queues.iter().all(|q| q.is_empty()));
                break;
            }
        }
        out
    }

    fn compare_scalar_and_avx2(bc: u8, src: &[u8], out_len: usize, t: &Tables) -> Result<(), Error> {
        let _guard = OverrideGuard;
        let mut out_scalar = vec![0x5au8; out_len];
        let mut out_avx2 = vec![0xa5u8; out_len];

        AVX2_OVERRIDE.set(1);
        let res_scalar = decode(bc, src, &mut out_scalar, t);

        AVX2_OVERRIDE.set(2);
        let res_avx2 = decode(bc, src, &mut out_avx2, t);

        assert_eq!(
            res_scalar, res_avx2,
            "BC{bc} result mismatch (len={out_len})"
        );
        if res_scalar.is_ok() {
            assert_eq!(
                out_scalar, out_avx2,
                "BC{bc} decoded output mismatch (len={out_len})"
            );
        }
        res_scalar
    }

    /// Compares vectorized `rans` against scalar `Lane::decode_symbol` across
    /// all 128 models, all bucket boundaries, and edge-case tables.
    #[test]
    fn vector_rans_matches_scalar_all_models() {
        if !usable() {
            return;
        }
        let builtin = Tables::builtin().unwrap();
        let uniform = Tables::parse(&synthetic_tables(0)).unwrap();
        let narrow = Tables::parse(&synthetic_tables(1)).unwrap();
        let min_b0 = Tables::parse(&synthetic_tables(2)).unwrap();
        let mut seed = 0x1234_5678_9abc_def1u64;

        for (label, t) in [
            ("builtin", &builtin),
            ("uniform", &uniform),
            ("narrow", &narrow),
            ("min_b0", &min_b0),
        ] {
            for model in 0..MODELS as u8 {
                let m = &t.models[usize::from(model)];
                let mut xs = Vec::new();
                for hi in [0x100u32, 0x101, 0x7fff, 0xffff] {
                    for b in 0..BUCKETS {
                        for d in [0u32, 1, 2] {
                            for edge in [
                                u32::from(m.buckets[b].eff_start),
                                u32::from(m.buckets[b].last_slot),
                            ] {
                                for slot in [edge.saturating_sub(d), (edge + d).min(65535)] {
                                    if slot != 0 {
                                        xs.push((hi << 16) | slot);
                                    }
                                }
                            }
                        }
                    }
                }
                let random_samples = if label == "builtin" { 2048 } else { 256 };
                for _ in 0..random_samples {
                    let x = (xorshift64(&mut seed) >> 16) as u32;
                    if x > LOW && (x as u16) != 0 {
                        xs.push(x);
                    }
                }
                xs.truncate(xs.len() / 16 * 16);
                // SAFETY: guarded by `usable()` above.
                let got = unsafe { rans_all(t, model, &xs) };
                for (&x, (sym, next)) in xs.iter().zip(got) {
                    let (s, n) = Lane::decode_symbol(m, x);
                    assert_eq!(
                        (u32::from(s), n),
                        (sym & 0xff, next),
                        "{label} model {model} state {x:#x}"
                    );
                }
            }
        }
    }

    /// Verifies byte-exact identity between AVX2 and scalar `fast::decode`
    /// across all 7 BC formats (12, 15, and 16 lanes), strip boundaries, short
    /// and long multi-fragment streams, and varying zero/nonzero tail lengths.
    #[test]
    fn vector_decode_matches_scalar_all_formats_and_alignments() {
        if !usable() {
            return;
        }
        let t = Tables::builtin().unwrap();
        let formats: [(u8, &[u8], usize, usize); 7] = [
            (1, &BC1_WIDTHS, 1, 8),
            (2, &BC2_WIDTHS, 2, 16),
            (3, &BC3_WIDTHS, 2, 16),
            (4, &BC4_WIDTHS, 1, 8),
            (5, &BC5_WIDTHS, 2, 16),
            (6, &BC6_WIDTHS, 2, 16),
            (7, &BC7_WIDTHS, 2, 16),
        ];

        let calls_before = COUNTS[0].load(Relaxed);
        let rounds_before = COUNTS[1].load(Relaxed);
        for (bc, widths, per, block_bytes) in formats {
            for blocks in [1usize, 2, 7, 15, 16, 17, 255, 256, 257, 511, 512, 513] {
                for chunk_syms in [29usize, 400] {
                    let seed = 0x9e37_79b9_7f4a_7c15u64
                        ^ (u64::from(bc) << 40)
                        ^ ((blocks as u64) << 16)
                        ^ (chunk_syms as u64);
                    let recs = valid_records(bc, &t, blocks, seed);
                    let src = encode_multi_fragment_stream(&t, widths, per, &recs, chunk_syms);
                    compare_scalar_and_avx2(bc, &src, blocks * block_bytes, &t)
                        .unwrap_or_else(|e| panic!("BC{bc} {blocks} blocks failed: {e}"));

                    // Verify trailing zero-padding tail lengths and nonzero tail rejection.
                    if blocks == 257 && chunk_syms == 400 {
                        for pad in [1usize, 7, 15, 16, 17, 31] {
                            let mut padded = src.clone();
                            padded.resize(src.len() + pad, 0);
                            compare_scalar_and_avx2(bc, &padded, blocks * block_bytes, &t)
                                .unwrap_or_else(|e| {
                                    panic!("BC{bc} zero-padded +{pad} failed: {e}")
                                });
                            // A nonzero byte at the very end must be rejected identically.
                            let mut bad_tail = padded;
                            *bad_tail.last_mut().unwrap() = 0x01;
                            assert!(
                                compare_scalar_and_avx2(bc, &bad_tail, blocks * block_bytes, &t)
                                    .is_err()
                            );
                        }
                    }
                }
            }
        }
        assert!(
            COUNTS[0].load(Relaxed) > calls_before && COUNTS[1].load(Relaxed) > rounds_before,
            "expected AVX2 vector rounds to execute"
        );
    }

    /// Verifies identical error and output behavior on truncated and bit-corrupted
    /// streams across all 7 BC formats.
    #[test]
    fn vector_decode_matches_scalar_truncated_and_corrupt() {
        if !usable() {
            return;
        }
        let t = Tables::builtin().unwrap();
        let formats: [(u8, &[u8], usize, usize); 7] = [
            (1, &BC1_WIDTHS, 1, 8),
            (2, &BC2_WIDTHS, 2, 16),
            (3, &BC3_WIDTHS, 2, 16),
            (4, &BC4_WIDTHS, 1, 8),
            (5, &BC5_WIDTHS, 2, 16),
            (6, &BC6_WIDTHS, 2, 16),
            (7, &BC7_WIDTHS, 2, 16),
        ];
        let mut seed = 0x0dd0_5eed_cafe_f00du64;

        for (bc, widths, per, block_bytes) in formats {
            let blocks = 300usize;
            let recs = valid_records(bc, &t, blocks, 0x55aa_1234_5678_9abcu64 ^ u64::from(bc));
            let src = encode_multi_fragment_stream(&t, widths, per, &recs, 120);
            let out_len = blocks * block_bytes;

            for cut in [
                0,
                1,
                7,
                15,
                16,
                src.len() / 2,
                src.len().saturating_sub(17),
                src.len().saturating_sub(16),
                src.len().saturating_sub(15),
                src.len().saturating_sub(1),
            ] {
                let _ = compare_scalar_and_avx2(bc, &src[..cut], out_len, &t);
            }

            for _ in 0..8 {
                let mut bad = src.clone();
                let at = (xorshift64(&mut seed) as usize) % bad.len();
                bad[at] ^= 1u8 << (xorshift64(&mut seed) % 8);
                let _ = compare_scalar_and_avx2(bc, &bad, out_len, &t);
            }
        }
    }

    /// Verifies byte-exact identity when running through `decode_pipelined`
    /// (Stage A rANS on calling thread + Stage B reconstruction on a worker thread).
    #[test]
    fn vector_decode_pipelined_matches_scalar() {
        if !usable() {
            return;
        }
        let t = Tables::builtin().unwrap();
        let _guard = OverrideGuard;

        for (bc, widths, per, block_bytes) in [
            (1u8, &BC1_WIDTHS[..], 1usize, 8usize),
            (7u8, &BC7_WIDTHS[..], 2usize, 16usize),
        ] {
            let blocks = PIPELINE_MIN_BLOCKS;
            let recs = valid_records(bc, &t, blocks, 0xfeed_f00d_1234_5678u64 ^ u64::from(bc));
            let src = encode_multi_fragment_stream(&t, widths, per, &recs, 512);
            let out_len = blocks * block_bytes;

            let mut out_scalar = vec![0x5au8; out_len];
            let mut out_avx2 = vec![0xa5u8; out_len];

            AVX2_OVERRIDE.set(1);
            let mut handle_s = None;
            decode_pipelined(bc, &src, &mut out_scalar, &t, PIPELINE_MIN_BLOCKS, |job| {
                handle_s = Some(std::thread::spawn(job));
                Ok(())
            })
            .unwrap();
            if let Some(h) = handle_s {
                h.join().unwrap();
            }

            AVX2_OVERRIDE.set(2);
            let mut handle_v = None;
            decode_pipelined(bc, &src, &mut out_avx2, &t, PIPELINE_MIN_BLOCKS, |job| {
                handle_v = Some(std::thread::spawn(job));
                Ok(())
            })
            .unwrap();
            if let Some(h) = handle_v {
                h.join().unwrap();
            }

            assert_eq!(out_scalar, out_avx2, "pipelined BC{bc} output mismatch");
        }
    }
}
