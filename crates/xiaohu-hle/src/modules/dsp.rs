//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono 1024-sample convolution streams are computed on the CPU using
//! partitioned frequency-domain convolution with a 2048-point radix-2 FFT.
//! Unsupported stream kinds, channel counts, or block sizes output silence.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering, fence};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

const BLOCK_SIZE: usize = 1024;
const FFT_SIZE: usize = 2048;
const HALF_BINS: usize = 1024;
/// Half-size complex FFT length for real-valued 2048-point transforms.
const REAL_FFT_M: usize = FFT_SIZE / 2;
const REAL_FFT_HALF: usize = REAL_FFT_M / 2;
const IR_SENTINEL: u32 = 0xFFFF_ACE1;
const IFFT_SCALE: f32 = 2.0 / (FFT_SIZE as f32);

/// Opt-out switch: `VICTORY_DSP_CONVOLVE=0` or `XIAOHU_DSP_CONVOLVE=0` outputs silence.
fn convolve_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = std::env::var("VICTORY_DSP_CONVOLVE")
            .or_else(|_| std::env::var("XIAOHU_DSP_CONVOLVE"))
            .ok();
        !matches!(v.as_deref().map(str::trim), Some("0"))
    })
}

/// Optional extra gain multiplier (`VICTORY_DSP_GAIN` / `XIAOHU_DSP_GAIN`, default 1.0
/// on top of `IFFT_SCALE`, matching baseline output level).
fn extra_gain() -> f32 {
    static GAIN: OnceLock<f32> = OnceLock::new();
    *GAIN.get_or_init(|| {
        std::env::var("VICTORY_DSP_GAIN")
            .or_else(|_| std::env::var("XIAOHU_DSP_GAIN"))
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|g| g / 2.0)
            .unwrap_or(1.0)
    })
}

/// Fast 1024-point complex FFT + real-2048 pack/unpack tables with contiguous per-stage
/// twiddles and runtime-dispatched AVX2+FMA butterflies & complex MAC.
struct FastFft {
    rev: [u16; REAL_FFT_M],
    stage_cos: Vec<f32>,
    stage_sin_fwd: Vec<f32>,
    stage_sin_inv: Vec<f32>,
    stage_off: [usize; 10],
    r_cos: [f32; REAL_FFT_HALF],
    r_sin: [f32; REAL_FFT_HALF],
    #[cfg(target_arch = "x86_64")]
    has_avx2_fma: bool,
}

static FAST_FFT: OnceLock<FastFft> = OnceLock::new();

fn fast_fft() -> &'static FastFft {
    FAST_FFT.get_or_init(|| {
        let bits = REAL_FFT_M.trailing_zeros();
        let mut rev = [0u16; REAL_FFT_M];
        for (i, slot) in rev.iter_mut().enumerate() {
            *slot = (i.reverse_bits() >> (usize::BITS - bits)) as u16;
        }
        let mut stage_cos = Vec::with_capacity(REAL_FFT_M);
        let mut stage_sin_fwd = Vec::with_capacity(REAL_FFT_M);
        let mut stage_sin_inv = Vec::with_capacity(REAL_FFT_M);
        let mut stage_off = [0usize; 10];
        for (s, off) in stage_off.iter_mut().enumerate() {
            *off = stage_cos.len();
            let len = 2usize << s;
            let half = len / 2;
            for k in 0..half {
                let a = -2.0 * std::f64::consts::PI * k as f64 / len as f64;
                let (s_val, c_val) = a.sin_cos();
                stage_cos.push(c_val as f32);
                stage_sin_fwd.push(s_val as f32);
                stage_sin_inv.push((-s_val) as f32);
            }
        }
        let mut r_cos = [0f32; REAL_FFT_HALF];
        let mut r_sin = [0f32; REAL_FFT_HALF];
        for k in 0..REAL_FFT_HALF {
            let a = -2.0 * std::f64::consts::PI * k as f64 / FFT_SIZE as f64;
            let (s_val, c_val) = a.sin_cos();
            r_cos[k] = c_val as f32;
            r_sin[k] = s_val as f32;
        }
        FastFft {
            rev,
            stage_cos,
            stage_sin_fwd,
            stage_sin_inv,
            stage_off,
            r_cos,
            r_sin,
            #[cfg(target_arch = "x86_64")]
            has_avx2_fma: std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma"),
        }
    })
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn fft_stage_avx2(
    re: &mut [f32; REAL_FFT_M],
    im: &mut [f32; REAL_FFT_M],
    len: usize,
    w_cos: &[f32],
    w_sin: &[f32],
) {
    use std::arch::x86_64::*;
    let half = len / 2;
    debug_assert!(half >= 8 && half.is_multiple_of(8));
    let mut start = 0;
    while start < REAL_FFT_M {
        let mut k = 0;
        while k < half {
            // SAFETY: `start + k + half + 8 <= REAL_FFT_M` and `k + 8 <= half`.
            unsafe {
                let wr = _mm256_loadu_ps(w_cos.as_ptr().add(k));
                let wi = _mm256_loadu_ps(w_sin.as_ptr().add(k));
                let a = start + k;
                let b = a + half;
                let ar = _mm256_loadu_ps(re.as_ptr().add(a));
                let ai = _mm256_loadu_ps(im.as_ptr().add(a));
                let br = _mm256_loadu_ps(re.as_ptr().add(b));
                let bi = _mm256_loadu_ps(im.as_ptr().add(b));
                let tr = _mm256_fmsub_ps(br, wr, _mm256_mul_ps(bi, wi));
                let ti = _mm256_fmadd_ps(br, wi, _mm256_mul_ps(bi, wr));
                _mm256_storeu_ps(re.as_mut_ptr().add(a), _mm256_add_ps(ar, tr));
                _mm256_storeu_ps(im.as_mut_ptr().add(a), _mm256_add_ps(ai, ti));
                _mm256_storeu_ps(re.as_mut_ptr().add(b), _mm256_sub_ps(ar, tr));
                _mm256_storeu_ps(im.as_mut_ptr().add(b), _mm256_sub_ps(ai, ti));
            }
            k += 8;
        }
        start += len;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn mac_bins_avx2(
    yr: &mut [f32; HALF_BINS],
    yi: &mut [f32; HALF_BINS],
    xr: &[f32],
    xi: &[f32],
    hr: &[f32],
    hi: &[f32],
) {
    use std::arch::x86_64::*;
    debug_assert!(
        xr.len() == HALF_BINS
            && xi.len() == HALF_BINS
            && hr.len() == HALF_BINS
            && hi.len() == HALF_BINS
    );
    let mut bin = 0;
    while bin < HALF_BINS {
        // SAFETY: all slices have exact length `HALF_BINS = 1024`, a multiple of 8.
        unsafe {
            let xrv = _mm256_loadu_ps(xr.as_ptr().add(bin));
            let xiv = _mm256_loadu_ps(xi.as_ptr().add(bin));
            let hrv = _mm256_loadu_ps(hr.as_ptr().add(bin));
            let hiv = _mm256_loadu_ps(hi.as_ptr().add(bin));
            let mut yrv = _mm256_loadu_ps(yr.as_ptr().add(bin));
            let mut yiv = _mm256_loadu_ps(yi.as_ptr().add(bin));
            yrv = _mm256_fmadd_ps(xrv, hrv, yrv);
            yrv = _mm256_fnmadd_ps(xiv, hiv, yrv);
            yiv = _mm256_fmadd_ps(xrv, hiv, yiv);
            yiv = _mm256_fmadd_ps(xiv, hrv, yiv);
            _mm256_storeu_ps(yr.as_mut_ptr().add(bin), yrv);
            _mm256_storeu_ps(yi.as_mut_ptr().add(bin), yiv);
        }
        bin += 8;
    }
}

impl FastFft {
    fn run_1024(&self, re: &mut [f32; REAL_FFT_M], im: &mut [f32; REAL_FFT_M], inverse: bool) {
        for i in 0..REAL_FFT_M {
            let j = self.rev[i] as usize;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        // Stage 0 (len = 2): twiddle is (1, 0).
        for start in (0..REAL_FFT_M).step_by(2) {
            let (a, b) = (start, start + 1);
            let (ar, ai, br, bi) = (re[a], im[a], re[b], im[b]);
            re[a] = ar + br;
            im[a] = ai + bi;
            re[b] = ar - br;
            im[b] = ai - bi;
        }
        // Stage 1 (len = 4): twiddles are (1, 0) and (0, +-1).
        if inverse {
            for start in (0..REAL_FFT_M).step_by(4) {
                let (r0, i0, r2, i2) = (re[start], im[start], re[start + 2], im[start + 2]);
                re[start] = r0 + r2;
                im[start] = i0 + i2;
                re[start + 2] = r0 - r2;
                im[start + 2] = i0 - i2;

                let (r1, i1, r3, i3) = (re[start + 1], im[start + 1], re[start + 3], im[start + 3]);
                re[start + 1] = r1 - i3;
                im[start + 1] = i1 + r3;
                re[start + 3] = r1 + i3;
                im[start + 3] = i1 - r3;
            }
        } else {
            for start in (0..REAL_FFT_M).step_by(4) {
                let (r0, i0, r2, i2) = (re[start], im[start], re[start + 2], im[start + 2]);
                re[start] = r0 + r2;
                im[start] = i0 + i2;
                re[start + 2] = r0 - r2;
                im[start + 2] = i0 - i2;

                let (r1, i1, r3, i3) = (re[start + 1], im[start + 1], re[start + 3], im[start + 3]);
                re[start + 1] = r1 + i3;
                im[start + 1] = i1 - r3;
                re[start + 3] = r1 - i3;
                im[start + 3] = i1 + r3;
            }
        }
        let stage_sin = if inverse {
            &self.stage_sin_inv
        } else {
            &self.stage_sin_fwd
        };
        // Stage 2 (len = 8, half = 4): scalar contiguous twiddles.
        {
            let off = self.stage_off[2];
            let wc = &self.stage_cos[off..off + 4];
            let ws = &stage_sin[off..off + 4];
            for start in (0..REAL_FFT_M).step_by(8) {
                for k in 0..4 {
                    let (wr, wi) = (wc[k], ws[k]);
                    let (a, b) = (start + k, start + k + 4);
                    let (br, bi) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                    re[b] = re[a] - br;
                    im[b] = im[a] - bi;
                    re[a] += br;
                    im[a] += bi;
                }
            }
        }
        // Stages 3..10 (len = 16..=1024, half = 8..=512): AVX2+FMA or scalar.
        for s in 3..10 {
            let len = 2usize << s;
            let half = len / 2;
            let off = self.stage_off[s];
            let wc = &self.stage_cos[off..off + half];
            let ws = &stage_sin[off..off + half];
            #[cfg(target_arch = "x86_64")]
            if self.has_avx2_fma {
                // SAFETY: `has_avx2_fma` checked via `is_x86_feature_detected!`.
                unsafe { fft_stage_avx2(re, im, len, wc, ws) };
                continue;
            }
            for start in (0..REAL_FFT_M).step_by(len) {
                for k in 0..half {
                    let (wr, wi) = (wc[k], ws[k]);
                    let (a, b) = (start + k, start + k + half);
                    let (br, bi) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                    re[b] = re[a] - br;
                    im[b] = im[a] - bi;
                    re[a] += br;
                    im[a] += bi;
                }
            }
        }
    }

    /// Forward 2048-point real FFT of a zero-padded 1024-sample block, producing bins `0..1024`.
    fn real_forward_2048(
        &self,
        input: &[f32],
        re: &mut [f32; REAL_FFT_M],
        im: &mut [f32; REAL_FFT_M],
        out_re: &mut [f32],
        out_im: &mut [f32],
    ) {
        for k in 0..REAL_FFT_HALF {
            let even = input[2 * k];
            let odd = input[2 * k + 1];
            re[k] = if even.is_finite() { even } else { 0.0 };
            im[k] = if odd.is_finite() { odd } else { 0.0 };
        }
        re[REAL_FFT_HALF..].fill(0.0);
        im[REAL_FFT_HALF..].fill(0.0);
        self.run_1024(re, im, false);
        out_re[0] = re[0] + im[0];
        out_im[0] = 0.0;
        out_re[REAL_FFT_HALF] = re[REAL_FFT_HALF];
        out_im[REAL_FFT_HALF] = -im[REAL_FFT_HALF];
        for k in 1..REAL_FFT_HALF {
            let j = REAL_FFT_M - k;
            let (rk, ik, rj, ij) = (re[k], im[k], re[j], im[j]);
            let er = 0.5 * (rk + rj);
            let ei = 0.5 * (ik - ij);
            let or = 0.5 * (ik + ij);
            let oi = 0.5 * (rj - rk);
            let (wr, wi) = (self.r_cos[k], self.r_sin[k]);
            let tr = or * wr - oi * wi;
            let ti = or * wi + oi * wr;
            out_re[k] = er + tr;
            out_im[k] = ei + ti;
            out_re[j] = er - tr;
            out_im[j] = ti - ei;
        }
    }

    /// Inverse 2048-point real FFT from Hermitian-symmetric lower bins `0..1024` (Nyquist = 0),
    /// writing the second half (`1024..2048`) with `IFFT_SCALE` and linear `gains` ramp.
    fn real_inverse_2048_second_half(
        &self,
        yr: &[f32; HALF_BINS],
        yi: &[f32; HALF_BINS],
        z_re: &mut [f32; REAL_FFT_M],
        z_im: &mut [f32; REAL_FFT_M],
        output: &mut [f32],
        gains: [f32; 2],
        scale_mul: f32,
    ) {
        z_re[0] = 0.5 * yr[0];
        z_im[0] = 0.5 * yr[0];
        z_re[REAL_FFT_HALF] = yr[REAL_FFT_HALF];
        z_im[REAL_FFT_HALF] = -yi[REAL_FFT_HALF];
        for k in 1..REAL_FFT_HALF {
            let j = REAL_FFT_M - k;
            let (rk, ik, rj, ij) = (yr[k], yi[k], yr[j], yi[j]);
            let er = 0.5 * (rk + rj);
            let ei = 0.5 * (ik - ij);
            let dr = 0.5 * (rk - rj);
            let di = 0.5 * (ik + ij);
            let (wr, wi) = (self.r_cos[k], self.r_sin[k]);
            let or = dr * wr + di * wi;
            let oi = di * wr - dr * wi;
            z_re[k] = er - oi;
            z_im[k] = ei + or;
            z_re[j] = er + oi;
            z_im[j] = or - ei;
        }
        self.run_1024(z_re, z_im, true);
        // Half-size 1024-pt IFFT produces half the unnormalized 2048-pt sum;
        // multiply by 2.0 * IFFT_SCALE to match the exact 2048-pt IFFT output.
        let base_scale = 2.0 * IFFT_SCALE * scale_mul;
        let gain_start = gains[0];
        let gain_step = (gains[1] - gains[0]) / (BLOCK_SIZE as f32);
        for i in 0..REAL_FFT_HALF {
            let idx = 2 * i;
            let g0 = gain_start + gain_step * (idx as f32);
            let g1 = gain_start + gain_step * ((idx + 1) as f32);
            output[idx] = z_re[REAL_FFT_HALF + i] * base_scale * g0;
            output[idx + 1] = z_im[REAL_FFT_HALF + i] * base_scale * g1;
        }
    }
}

struct Scratch {
    re: [f32; REAL_FFT_M],
    im: [f32; REAL_FFT_M],
    yr: [f32; HALF_BINS],
    yi: [f32; HALF_BINS],
}

struct ConvolutionState {
    h_re: Vec<f32>,
    h_im: Vec<f32>,
    h_nonzero: Vec<bool>,
    num_partitions: usize,
    x_re: Vec<f32>,
    x_im: Vec<f32>,
    x_nonzero: Vec<bool>,
    ring_head: usize,
    quiet: usize,
    scratch: Box<Scratch>,
}

impl ConvolutionState {
    /// Parses a partitioned frequency-domain IR for mono 1024-sample convolution.
    fn from_desc(desc: &StreamDesc) -> Option<Self> {
        let (kind, frames, channels, ir_floats, ir) =
            (desc.kind, desc.frames, desc.channels, desc.ir_floats, desc.ir);
        if kind != CONVOLUTION || channels != 1 || frames != BLOCK_SIZE as u32 || ir.is_null() {
            return None;
        }
        let mut num_partitions = (ir_floats as usize) / FFT_SIZE;
        if num_partitions == 0 {
            return None;
        }
        // SAFETY: `ir` is non-null and the title provides at least `ir_floats` f32 values.
        let ir_slice = unsafe { std::slice::from_raw_parts(ir, num_partitions * FFT_SIZE) };
        if ir_slice[(num_partitions - 1) * FFT_SIZE].to_bits() == IR_SENTINEL {
            num_partitions -= 1;
        }
        if num_partitions == 0 {
            return None;
        }
        let mut h_re = vec![0.0f32; num_partitions * HALF_BINS];
        let mut h_im = vec![0.0f32; num_partitions * HALF_BINS];
        let mut h_nonzero = vec![false; num_partitions];
        for p in 0..num_partitions {
            let part = &ir_slice[p * FFT_SIZE..(p + 1) * FFT_SIZE];
            let base = p * HALF_BINS;
            let mut nz = false;
            for b in 0..HALF_BINS {
                let r = part[2 * b];
                let i = part[2 * b + 1];
                let r = if r.is_finite() { r } else { 0.0 };
                let i = if i.is_finite() { i } else { 0.0 };
                h_re[base + b] = r;
                h_im[base + b] = i;
                nz |= r != 0.0 || i != 0.0;
            }
            h_nonzero[p] = nz;
        }
        Some(Self {
            h_re,
            h_im,
            h_nonzero,
            num_partitions,
            x_re: vec![0.0f32; num_partitions * HALF_BINS],
            x_im: vec![0.0f32; num_partitions * HALF_BINS],
            x_nonzero: vec![false; num_partitions],
            ring_head: 0,
            quiet: usize::MAX,
            scratch: Box::new(Scratch {
                re: [0.0; REAL_FFT_M],
                im: [0.0; REAL_FFT_M],
                yr: [0.0; HALF_BINS],
                yi: [0.0; HALF_BINS],
            }),
        })
    }

    fn process(&mut self, input: &[f32], output: &mut [f32], gains: [f32; 2]) {
        // Treat subnormals and decaying tails below -300 dBFS as silent so
        // quiet reverb tails hit the fast silent-bypass instead of running
        // 2048-point CPU FFT convolution on denormal noise.
        let silent = input.iter().all(|&v| v.abs() < 1e-15 || !v.is_finite());
        self.quiet = if silent { self.quiet.saturating_add(1) } else { 0 };
        let head = self.ring_head;
        let head_offset = head * HALF_BINS;
        let fft = fast_fft();
        if silent {
            if self.x_nonzero[head] {
                self.x_re[head_offset..head_offset + HALF_BINS].fill(0.0);
                self.x_im[head_offset..head_offset + HALF_BINS].fill(0.0);
                self.x_nonzero[head] = false;
            }
            if self.quiet >= self.num_partitions {
                self.ring_head = (head + 1) % self.num_partitions;
                output.fill(0.0);
                return;
            }
        } else {
            fft.real_forward_2048(
                input,
                &mut self.scratch.re,
                &mut self.scratch.im,
                &mut self.x_re[head_offset..head_offset + HALF_BINS],
                &mut self.x_im[head_offset..head_offset + HALF_BINS],
            );
            self.x_nonzero[head] = true;
        }

        self.scratch.yr.fill(0.0);
        self.scratch.yi.fill(0.0);
        let mut any_term = false;
        for k in 0..self.num_partitions {
            if !self.h_nonzero[k] {
                continue;
            }
            let slot = (head + self.num_partitions - k) % self.num_partitions;
            if !self.x_nonzero[slot] {
                continue;
            }
            any_term = true;
            let x_off = slot * HALF_BINS;
            let h_off = k * HALF_BINS;
            let xr = &self.x_re[x_off..x_off + HALF_BINS];
            let xi = &self.x_im[x_off..x_off + HALF_BINS];
            let hr = &self.h_re[h_off..h_off + HALF_BINS];
            let hi = &self.h_im[h_off..h_off + HALF_BINS];
            #[cfg(target_arch = "x86_64")]
            if fft.has_avx2_fma {
                // SAFETY: `has_avx2_fma` checked via `is_x86_feature_detected!`.
                unsafe {
                    mac_bins_avx2(&mut self.scratch.yr, &mut self.scratch.yi, xr, xi, hr, hi);
                }
                continue;
            }
            for b in 0..HALF_BINS {
                self.scratch.yr[b] += xr[b] * hr[b] - xi[b] * hi[b];
                self.scratch.yi[b] += xr[b] * hi[b] + xi[b] * hr[b];
            }
        }

        self.ring_head = (head + 1) % self.num_partitions;
        if !any_term {
            output.fill(0.0);
            return;
        }
        fft.real_inverse_2048_second_half(
            &self.scratch.yr,
            &self.scratch.yi,
            &mut self.scratch.re,
            &mut self.scratch.im,
            output,
            gains,
            extra_gain(),
        );
    }
}

/// Whether the CPU convolution reverb is enabled. Read once so the audio
/// command path does not query the process environment for every block.
fn reverb_enabled_value(value: Option<&str>) -> bool {
    !value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

fn reverb_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let val = std::env::var("XIAOHU_DSP_REVERB")
            .or_else(|_| std::env::var("VICTORY_DSP_REVERB"))
            .ok();
        let enabled = reverb_enabled_value(val.as_deref());
        if !enabled {
            tracing::info!("audio DSP: CPU convolution reverb disabled; passing dry input through");
        }
        enabled
    })
}

/// Dry bypass for a convolution stream, preserving the DSP command's gain ramp.
fn dry_passthrough(input: &[f32], output: &mut [f32], gains: [f32; 2]) {
    let gain_step = (gains[1] - gains[0]) / (BLOCK_SIZE as f32);
    for i in 0..BLOCK_SIZE {
        output[i] = input[i] * (gains[0] + gain_step * i as f32);
    }
}

pub struct Dsp {
    max_streams: u32,
    active: AtomicU32,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    status: Box<Status>,
    convolution: Option<ConvolutionState>,
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: AtomicU32::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut cur = dsp.active.load(Ordering::Relaxed);
        loop {
            if cur >= dsp.max_streams {
                return E_OUTOFMEMORY;
            }
            match dsp.active.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
    let new = Box::new(Stream {
        dsp,
        frames: desc.frames,
        channels: desc.channels,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
        convolution: if convolve_enabled() {
            ConvolutionState::from_desc(desc)
        } else {
            None
        },
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    dsp.active.fetch_sub(1, Ordering::AcqRel);
    S_OK
}

/// Processes one block and publishes completion: mono 1024-sample convolution
/// runs on the CPU; unsupported modes write silence.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if !command.output.is_null() {
        if let Some(conv) = stream.convolution.as_mut()
            && !command.input.is_null()
        {
            // SAFETY: mono 1024-sample convolution stream; title provides one
            // `BLOCK_SIZE` input block and one `BLOCK_SIZE` output block.
            let (input, output) = unsafe {
                (
                    std::slice::from_raw_parts(command.input, BLOCK_SIZE),
                    std::slice::from_raw_parts_mut(command.output, BLOCK_SIZE),
                )
            };
            if reverb_enabled() {
                conv.process(input, output, command.gains);
            } else {
                dry_passthrough(input, output, command.gains);
            }
        } else {
            let samples = (stream.frames * stream.channels) as usize;
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads; the
    // release fence ensures output samples are visible before `completed`.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        fence(Ordering::Release);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_desc(kind: u32, frames: u32, channels: u32, ir: &[f32]) -> StreamDesc {
        StreamDesc {
            kind,
            options: 0,
            frames,
            channels,
            ir_floats: ir.len() as u32,
            ir: if ir.is_empty() {
                std::ptr::null()
            } else {
                ir.as_ptr()
            },
        }
    }

    #[test]
    fn convolution_bin_scale_and_gain_ramp() {
        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("mono 1024 convolution");

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&input, &mut output, [0.25, 0.75]);

        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                    * IFFT_SCALE
                    * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "sample {i}: got {sample}, expected {expected}"
            );
        }
    }

    #[test]
    fn ir_sentinel_skips_final_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE] = f32::from_bits(IR_SENTINEL);
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("1 valid partition remains");
        assert_eq!(conv.num_partitions, 1);

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![1.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        let mut only_sentinel = vec![0.0f32; FFT_SIZE];
        only_sentinel[0] = f32::from_bits(IR_SENTINEL);
        let empty_desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &only_sentinel);
        assert!(ConvolutionState::from_desc(&empty_desc).is_none());
    }

    #[test]
    fn spectrum_ring_delays_by_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("2-partition convolution");

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos() * IFFT_SCALE;
            assert!(
                (sample - expected).abs() < 1e-5,
                "delayed sample {i}: got {sample}, expected {expected}"
            );
        }

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));
    }

    #[test]
    fn reverb_switch_defaults_on_and_accepts_off_values() {
        assert!(reverb_enabled_value(None));
        assert!(reverb_enabled_value(Some("1")));
        assert!(reverb_enabled_value(Some("true")));
        assert!(!reverb_enabled_value(Some("0")));
        assert!(!reverb_enabled_value(Some("off")));
        assert!(!reverb_enabled_value(Some(" false ")));
    }

    #[test]
    fn dry_bypass_preserves_input_and_gain_ramp() {
        let input = vec![1.0f32; BLOCK_SIZE];
        let mut output = vec![0.0f32; BLOCK_SIZE];
        dry_passthrough(&input, &mut output, [0.25, 0.75]);
        assert!((output[0] - 0.25).abs() < 1e-6);
        assert!((output[BLOCK_SIZE - 1] - (0.25 + 0.5 * 1023.0 / 1024.0)).abs() < 1e-6);
    }

    #[test]
    fn unsupported_modes_output_silence_and_publish_completion() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        let hr = XDspConnectWithMaximumStreamLimit(
            dsp_mem.as_mut_ptr().cast(),
            dsp_mem.len() as u32,
            1,
            4,
            2,
            &mut dsp,
        );
        assert_eq!(hr, S_OK);
        assert!(!dsp.is_null());

        for (kind, channels) in [(CONVOLUTION, 2), (2, 1)] {
            let desc = make_desc(kind, BLOCK_SIZE as u32, channels, &[]);
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(
                XDspActivate(dsp, &desc, &mut status_ptr, &mut stream),
                S_OK
            );
            assert!(!status_ptr.is_null());
            assert!(!stream.is_null());

            let samples = BLOCK_SIZE * channels as usize;
            let input = vec![1.0f32; samples];
            let mut output = vec![1.0f32; samples];
            let cmd = Command {
                gains: [1.0, 1.0],
                input: input.as_ptr(),
                output: output.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0u32;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, 1);
            assert!(output.iter().all(|&s| s == 0.0));

            // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
            let status = unsafe { &*status_ptr };
            assert_eq!(status.submitted, 1);
            assert_eq!(status.completed, 1);
            assert_eq!(status.result, S_OK);

            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn subnormal_input_hits_silent_bypass() {
        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("mono 1024 convolution");

        let mut subnormal = vec![f32::from_bits(1); BLOCK_SIZE];
        subnormal[17] = -1e-20;
        subnormal[33] = 1e-40;
        subnormal[64] = f32::NAN;
        let mut output = vec![1.0f32; BLOCK_SIZE];

        conv.process(&subnormal, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s == 0.0));
        assert!(!conv.x_nonzero[0], "subnormal block must bypass FFT ring");
        assert!(conv.quiet >= conv.num_partitions);

        // Audible signal above the silence floor still runs convolution normally.
        let mut quiet_audible = vec![0.0f32; BLOCK_SIZE];
        quiet_audible[0] = 1e-12;
        conv.process(&quiet_audible, &mut output, [1.0, 1.0]);
        assert_eq!(conv.quiet, 0);
        assert!(conv.x_nonzero[0]);

        // Once the input decays back into subnormals, the ring slot clears and
        // silent bypass engages immediately after `num_partitions` quiet blocks.
        output.fill(1.0);
        conv.process(&subnormal, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s == 0.0));
        assert!(!conv.x_nonzero[0]);
        assert_eq!(conv.quiet, 1);
    }
}
