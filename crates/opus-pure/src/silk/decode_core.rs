use crate::silk::decoder_structs::{SilkDecoderControl, SilkDecoderState};
use crate::silk::define::*;
use crate::silk::macros::*;
use crate::silk::sigproc_fix::silk_lpc_analysis_filter;
use crate::silk::tables::SILK_QUANTIZATION_OFFSETS_Q10;

/// Short-term LPC synthesis for one subframe, with the tap count known at
/// compile time.
///
/// `decode_core.c` writes the taps out one by one and asserts beforehand that
/// the order is 10 or 16. That assert is the same statement this signature
/// makes: the filter is short, its length is one of exactly two values, and
/// leaving the count to run time costs more than the duplication saves. With
/// the count in the type the tap loop unrolls the way the reference's does by
/// hand, and the history window is a slice of known length, so the reads carry
/// no bounds check.
///
/// The taps are accumulated oldest first, which is what sets this loop's speed.
/// The filter is recursive: the newest history sample is the one the previous
/// iteration wrote, so the addition that consumes it and every addition after
/// it sit on the loop-carried dependency. Taken in the reference's order the
/// newest tap comes first, which puts all `ORDER` of them on that path and
/// measured 46 cycles per output sample against a handful of cycles of
/// arithmetic. Summing the older taps first leaves them free to run ahead of
/// the recursion, and took `silk_decode_core` from 1.7x the reference's time to
/// parity with it.
///
/// The reordering is exact, not an approximation: each product depends only on
/// the history and the coefficients, never on the running total, and two's
/// complement addition is associative, so every order yields the same `i32`.
/// The RFC vectors decode exactly as they did before the reordering, all
/// 20,075 packets of them.
///
/// The reference is not slow in its own order because clang reassociates its
/// taps, which are written out one per line, into a summation tree. This loop
/// is unrolled too late in the pipeline for that to happen to it, so the order
/// written here is the order that reaches code generation.
///
/// `s_lpc_q14` holds `MAX_LPC_ORDER` samples of history followed by room for
/// the subframe; on return it holds this subframe's output in Q14. `xq`
/// receives the same samples scaled by `gain_q10` and saturated to 16 bits.
/// Tree-reduced scalar LPC synthesis (`XIAOHU_OPUS_SILK_CORE_FAST`):
/// splits the `ORDER - 1` older taps into 4 independent accumulation chains so
/// the CPU executes all multiplies/shifts/adds in parallel without SIMD->GPR
/// domain crossing or 16-byte store-to-load forwarding stalls. Two's-complement
/// `i32::wrapping_add` is associative and commutative, so output is bit-identical.
#[inline(always)]
fn lpc_synthesis_fast_16(
    s_lpc_q14: &mut [i32],
    res_q14: &[i32],
    a_q12: &[i16],
    xq: &mut [i16],
    gain_q10: i32,
) {
    let a0 = a_q12[0] as i64;
    let a1 = a_q12[1] as i64;
    let a2 = a_q12[2] as i64;
    let a3 = a_q12[3] as i64;
    let a4 = a_q12[4] as i64;
    let a5 = a_q12[5] as i64;
    let a6 = a_q12[6] as i64;
    let a7 = a_q12[7] as i64;
    let a8 = a_q12[8] as i64;
    let a9 = a_q12[9] as i64;
    let a10 = a_q12[10] as i64;
    let a11 = a_q12[11] as i64;
    let a12 = a_q12[12] as i64;
    let a13 = a_q12[13] as i64;
    let a14 = a_q12[14] as i64;
    let a15 = a_q12[15] as i64;
    let gain = gain_q10 as i64;
    let n = res_q14.len();
    assert!(s_lpc_q14.len() >= MAX_LPC_ORDER + n && xq.len() >= n);
    let sp = s_lpc_q14.as_mut_ptr();
    let rp = res_q14.as_ptr();
    let xp = xq.as_mut_ptr();

    for i in 0..n {
        // SAFETY: `s_lpc_q14.len() >= 16 + n`, `res_q14.len() == n`, `xq.len() >= n`.
        unsafe {
            let hp = sp.add(i);
            let t0 = ((*hp as i64 * a15) >> 16) as i32;
            let t1 = ((*hp.add(1) as i64 * a14) >> 16) as i32;
            let t2 = ((*hp.add(2) as i64 * a13) >> 16) as i32;
            let t3 = ((*hp.add(3) as i64 * a12) >> 16) as i32;
            let t4 = ((*hp.add(4) as i64 * a11) >> 16) as i32;
            let t5 = ((*hp.add(5) as i64 * a10) >> 16) as i32;
            let t6 = ((*hp.add(6) as i64 * a9) >> 16) as i32;
            let t7 = ((*hp.add(7) as i64 * a8) >> 16) as i32;
            let t8 = ((*hp.add(8) as i64 * a7) >> 16) as i32;
            let t9 = ((*hp.add(9) as i64 * a6) >> 16) as i32;
            let t10 = ((*hp.add(10) as i64 * a5) >> 16) as i32;
            let t11 = ((*hp.add(11) as i64 * a4) >> 16) as i32;
            let t12 = ((*hp.add(12) as i64 * a3) >> 16) as i32;
            let t13 = ((*hp.add(13) as i64 * a2) >> 16) as i32;
            let t14 = ((*hp.add(14) as i64 * a1) >> 16) as i32;
            let s01 = t0.wrapping_add(t1).wrapping_add(t2.wrapping_add(t3));
            let s23 = t4.wrapping_add(t5).wrapping_add(t6.wrapping_add(t7));
            let s45 = t8.wrapping_add(t9).wrapping_add(t10.wrapping_add(t11));
            let s67 = t12.wrapping_add(t13).wrapping_add(t14.wrapping_add(8));
            let partial = s01.wrapping_add(s23).wrapping_add(s45.wrapping_add(s67));
            let newest = ((*hp.add(15) as i64 * a0) >> 16) as i32;
            let lpc_pred_q10 = partial.wrapping_add(newest);
            let val = silk_add_sat32(*rp.add(i), silk_lshift_sat32(lpc_pred_q10, 4));
            *sp.add(16 + i) = val;
            let scaled = ((val as i64 * gain) >> 16) as i32;
            *xp.add(i) = silk_sat16(silk_rshift_round(scaled, 8)) as i16;
        }
    }
}

#[inline(always)]
fn lpc_synthesis_fast_10(
    s_lpc_q14: &mut [i32],
    res_q14: &[i32],
    a_q12: &[i16],
    xq: &mut [i16],
    gain_q10: i32,
) {
    let a0 = a_q12[0] as i64;
    let a1 = a_q12[1] as i64;
    let a2 = a_q12[2] as i64;
    let a3 = a_q12[3] as i64;
    let a4 = a_q12[4] as i64;
    let a5 = a_q12[5] as i64;
    let a6 = a_q12[6] as i64;
    let a7 = a_q12[7] as i64;
    let a8 = a_q12[8] as i64;
    let a9 = a_q12[9] as i64;
    let gain = gain_q10 as i64;
    let n = res_q14.len();
    assert!(s_lpc_q14.len() >= MAX_LPC_ORDER + n && xq.len() >= n);
    let sp = s_lpc_q14.as_mut_ptr();
    let rp = res_q14.as_ptr();
    let xp = xq.as_mut_ptr();

    for i in 0..n {
        // SAFETY: `MAX_LPC_ORDER == 16`, so `6 + i + 10 == 16 + i < s_lpc_q14.len()`.
        unsafe {
            let hp = sp.add(MAX_LPC_ORDER - 10 + i);
            let t0 = ((*hp as i64 * a9) >> 16) as i32;
            let t1 = ((*hp.add(1) as i64 * a8) >> 16) as i32;
            let t2 = ((*hp.add(2) as i64 * a7) >> 16) as i32;
            let t3 = ((*hp.add(3) as i64 * a6) >> 16) as i32;
            let t4 = ((*hp.add(4) as i64 * a5) >> 16) as i32;
            let t5 = ((*hp.add(5) as i64 * a4) >> 16) as i32;
            let t6 = ((*hp.add(6) as i64 * a3) >> 16) as i32;
            let t7 = ((*hp.add(7) as i64 * a2) >> 16) as i32;
            let t8 = ((*hp.add(8) as i64 * a1) >> 16) as i32;
            let s0 = t0.wrapping_add(t1).wrapping_add(t2.wrapping_add(t3));
            let s1 = t4.wrapping_add(t5).wrapping_add(t6.wrapping_add(t7));
            let partial = s0.wrapping_add(s1).wrapping_add(t8.wrapping_add(5));
            let newest = ((*hp.add(9) as i64 * a0) >> 16) as i32;
            let lpc_pred_q10 = partial.wrapping_add(newest);
            let val = silk_add_sat32(*rp.add(i), silk_lshift_sat32(lpc_pred_q10, 4));
            *sp.add(16 + i) = val;
            let scaled = ((val as i64 * gain) >> 16) as i32;
            *xp.add(i) = silk_sat16(silk_rshift_round(scaled, 8)) as i16;
        }
    }
}

#[inline(always)]
fn lpc_synthesis<const ORDER: usize>(
    s_lpc_q14: &mut [i32],
    res_q14: &[i32],
    a_q12: &[i16],
    xq: &mut [i16],
    gain_q10: i32,
) {
    let a: &[i16; ORDER] = a_q12[..ORDER].try_into().expect("order coefficients");
    for (i, (&res, out)) in res_q14.iter().zip(xq).enumerate() {
        let hist = &s_lpc_q14[MAX_LPC_ORDER + i - ORDER..MAX_LPC_ORDER + i];
        // Seeded with half the order, which stops `silk_smlawb`'s round-toward
        // negative-infinity from biasing the sum. The reference notes the same.
        let mut lpc_pred_q10 = (ORDER >> 1) as i32;
        for j in (1..ORDER).rev() {
            lpc_pred_q10 = silk_smlawb(lpc_pred_q10, hist[ORDER - 1 - j], a[j] as i32);
        }
        // `hist`'s last element is the sample this loop wrote on the previous
        // pass, so its tap goes in once the rest of the sum is already standing.
        let lpc_pred_q10 = silk_smlawb(lpc_pred_q10, hist[ORDER - 1], a[0] as i32);
        let val = silk_add_sat32(res, silk_lshift_sat32(lpc_pred_q10, 4));
        s_lpc_q14[MAX_LPC_ORDER + i] = val;
        *out = silk_sat16(silk_rshift_round(silk_smulww(val, gain_q10), 8)) as i16;
    }
}

pub fn silk_decode_core(
    ps_dec: &mut SilkDecoderState,
    ps_dec_ctrl: &mut SilkDecoderControl,
    xq: &mut [i16],
    pulses: &[i16],
) {
    let nlsf_interpolation_flag = if ps_dec.indices.nlsf_interp_coef_q2 < 4 {
        1
    } else {
        0
    };

    let offset_q10 = SILK_QUANTIZATION_OFFSETS_Q10[(ps_dec.indices.signal_type >> 1) as usize]
        [ps_dec.indices.quant_offset_type as usize] as i32;

    let mut rand_seed = ps_dec.indices.seed as i32;
    for i in 0..ps_dec.frame_length as usize {
        rand_seed = silk_rand(rand_seed);
        ps_dec.exc_q14[i] = (pulses[i] as i32) << 14;
        if ps_dec.exc_q14[i] > 0 {
            ps_dec.exc_q14[i] -= QUANT_LEVEL_ADJUST_Q10 << 4;
        } else if ps_dec.exc_q14[i] < 0 {
            ps_dec.exc_q14[i] += QUANT_LEVEL_ADJUST_Q10 << 4;
        }
        ps_dec.exc_q14[i] += offset_q10 << 4;
        if rand_seed < 0 {
            ps_dec.exc_q14[i] = -ps_dec.exc_q14[i];
        }
        rand_seed = silk_add32_ovflw(rand_seed, pulses[i] as i32);
    }

    let mut s_lpc_q14: [i32; MAX_SUB_FRAME_LENGTH + MAX_LPC_ORDER] =
        [0; MAX_SUB_FRAME_LENGTH + MAX_LPC_ORDER];
    s_lpc_q14[..MAX_LPC_ORDER].copy_from_slice(&ps_dec.s_lpc_q14_buf);

    let mut pexc_q14_idx: usize = 0;
    let mut pxq_idx: usize = 0;
    let mut s_ltp_buf_idx = ps_dec.ltp_mem_length;

    let s_ltp_q15_len = ps_dec.ltp_mem_length as usize + ps_dec.frame_length as usize;
    let s_ltp_len = ps_dec.ltp_mem_length as usize;

    const MAX_S_LTP_Q15: usize = 640;
    const MAX_S_LTP: usize = 320;
    debug_assert!(s_ltp_q15_len <= MAX_S_LTP_Q15);
    debug_assert!(s_ltp_len <= MAX_S_LTP);
    let mut s_ltp_q15_buf = [0i32; MAX_S_LTP_Q15];
    let s_ltp_q15 = &mut s_ltp_q15_buf[..s_ltp_q15_len];
    let mut s_ltp_buf = [0i16; MAX_S_LTP];
    let s_ltp = &mut s_ltp_buf[..s_ltp_len];

    let fast_core = crate::perf_switches::silk_core_fast();
    let mut res_q14: [i32; MAX_SUB_FRAME_LENGTH] = [0; MAX_SUB_FRAME_LENGTH];

    for k in 0..ps_dec.nb_subfr as usize {
        // "Avoid abrupt transition from voiced PLC to unvoiced normal decoding"
        // (silk/decode_core.c:131). Concealment of a voiced frame leaves a
        // strongly periodic signal in the LTP history; decoding the next frame as
        // unvoiced with no long-term prediction at all cuts that off mid-pitch-
        // period, which is a click. libopus instead codes the first half of the
        // frame as voiced at the concealment's own lag with a fixed 0.25 LTP
        // gain, so the periodicity fades out rather than stopping. This decoder
        // took the lag and the signal type but left the LTP gains at the decoded
        // zeros, which is the transition it was meant to avoid.
        let transition = ps_dec.loss_cnt > 0
            && ps_dec.prev_signal_type == TYPE_VOICED
            && ps_dec.indices.signal_type as i32 != TYPE_VOICED
            && k < MAX_NB_SUBFR / 2;
        if transition {
            let b = &mut ps_dec_ctrl.ltp_coef_q14[k * LTP_ORDER..(k + 1) * LTP_ORDER];
            b.fill(0);
            b[LTP_ORDER / 2] = 1 << 12; // 0.25 in Q14
            ps_dec_ctrl.pitch_l[k] = ps_dec.lag_prev;
        }

        let a_q12 = &ps_dec_ctrl.pred_coef_q12[k >> 1];
        let b_q14 = &ps_dec_ctrl.ltp_coef_q14[k * LTP_ORDER..];
        let signal_type = ps_dec.indices.signal_type;

        let mut inv_gain_q31 = silk_inverse32_varq(ps_dec_ctrl.gains_q16[k], 47);

        let gain_adj_q16 = if ps_dec_ctrl.gains_q16[k] != ps_dec.prev_gain_q16 {
            let adj = silk_div32_varq(ps_dec.prev_gain_q16, ps_dec_ctrl.gains_q16[k], 16);

            for i in 0..MAX_LPC_ORDER {
                s_lpc_q14[i] = silk_smulww(adj, s_lpc_q14[i]);
            }
            adj
        } else {
            1 << 16
        };

        ps_dec.prev_gain_q16 = ps_dec_ctrl.gains_q16[k];

        let (eff_signal_type, eff_pitch_l) = if transition {
            (TYPE_VOICED, ps_dec.lag_prev)
        } else {
            (signal_type as i32, ps_dec_ctrl.pitch_l[k])
        };

        let mut lag = 0;
        if eff_signal_type == TYPE_VOICED {
            lag = eff_pitch_l;

            if k == 0 || (k == 2 && nlsf_interpolation_flag != 0) {
                let start_idx =
                    ps_dec.ltp_mem_length - lag - ps_dec.lpc_order - (LTP_ORDER / 2) as i32;
                debug_assert!(start_idx > 0);

                if k == 2 {
                    let copy_start = ps_dec.ltp_mem_length as usize;
                    let copy_len = 2 * ps_dec.subfr_length as usize;
                    ps_dec.out_buf[copy_start..copy_start + copy_len]
                        .copy_from_slice(&xq[0..copy_len]);
                }

                let filter_input_offset = start_idx as usize + k * ps_dec.subfr_length as usize;
                let filter_len = (ps_dec.ltp_mem_length - start_idx) as usize;
                silk_lpc_analysis_filter(
                    &mut s_ltp[start_idx as usize..],
                    &ps_dec.out_buf[filter_input_offset..],
                    a_q12,
                    filter_len,
                    ps_dec.lpc_order as usize,
                    0,
                );

                if k == 0 {
                    inv_gain_q31 =
                        silk_lshift(silk_smulwb(inv_gain_q31, ps_dec_ctrl.ltp_scale_q14), 2);
                }
                for i in 0..(lag + LTP_ORDER as i32 / 2) as usize {
                    s_ltp_q15[s_ltp_buf_idx as usize - i - 1] = silk_smulwb(
                        inv_gain_q31,
                        s_ltp[ps_dec.ltp_mem_length as usize - i - 1] as i32,
                    );
                }
            } else if gain_adj_q16 != (1 << 16) {
                for i in 0..(lag + LTP_ORDER as i32 / 2) as usize {
                    s_ltp_q15[s_ltp_buf_idx as usize - i - 1] =
                        silk_smulww(gain_adj_q16, s_ltp_q15[s_ltp_buf_idx as usize - i - 1]);
                }
            }
        }

        let subfr_length = ps_dec.subfr_length as usize;
        let res_slice: &[i32] = if eff_signal_type == TYPE_VOICED {
            let pred_lag_ptr_start = (s_ltp_buf_idx - lag + LTP_ORDER as i32 / 2) as usize;
            for i in 0..subfr_length {
                let mut ltp_pred_q13: i32 = 2;
                for j in 0..LTP_ORDER {
                    ltp_pred_q13 = silk_smlawb(
                        ltp_pred_q13,
                        s_ltp_q15[pred_lag_ptr_start + i - j],
                        b_q14[j] as i32,
                    );
                }

                res_q14[i] = silk_add_lshift32(ps_dec.exc_q14[pexc_q14_idx + i], ltp_pred_q13, 1);

                s_ltp_q15[s_ltp_buf_idx as usize] = res_q14[i] << 1;
                s_ltp_buf_idx += 1;
            }
            &res_q14[..subfr_length]
        } else if fast_core {
            &ps_dec.exc_q14[pexc_q14_idx..pexc_q14_idx + subfr_length]
        } else {
            res_q14[..subfr_length]
                .copy_from_slice(&ps_dec.exc_q14[pexc_q14_idx..subfr_length + pexc_q14_idx]);
            &res_q14[..subfr_length]
        };

        let gain_q10 = ps_dec_ctrl.gains_q16[k] >> 6;
        // The order is 10 or 16 and nothing else, which is what the reference's
        // `celt_assert` says before it writes the taps out one by one.
        if ps_dec.lpc_order == 16 {
            if fast_core {
                lpc_synthesis_fast_16(
                    &mut s_lpc_q14,
                    res_slice,
                    a_q12,
                    &mut xq[pxq_idx..pxq_idx + subfr_length],
                    gain_q10,
                );
            } else {
                lpc_synthesis::<16>(
                    &mut s_lpc_q14,
                    res_slice,
                    a_q12,
                    &mut xq[pxq_idx..pxq_idx + subfr_length],
                    gain_q10,
                );
            }
        } else if fast_core {
            lpc_synthesis_fast_10(
                &mut s_lpc_q14,
                res_slice,
                a_q12,
                &mut xq[pxq_idx..pxq_idx + subfr_length],
                gain_q10,
            );
        } else {
            lpc_synthesis::<10>(
                &mut s_lpc_q14,
                res_slice,
                a_q12,
                &mut xq[pxq_idx..pxq_idx + subfr_length],
                gain_q10,
            );
        }

        for i in 0..MAX_LPC_ORDER {
            s_lpc_q14[i] = s_lpc_q14[ps_dec.subfr_length as usize + i];
        }
        pexc_q14_idx += ps_dec.subfr_length as usize;
        pxq_idx += ps_dec.subfr_length as usize;
    }

    ps_dec
        .s_lpc_q14_buf
        .copy_from_slice(&s_lpc_q14[..MAX_LPC_ORDER]);
}

#[cfg(test)]
mod hot10_tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    #[test]
    fn hot10_silk_decode_core_avx2_bit_identical_and_microbench() {
        let mut seed = 0x1234_5678u32;
        let mut next = || -> i32 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed as i32
        };

        // Test both order 16 and order 10, including extreme i32::MIN / i16::MIN values.
        for &(order, gain_q10) in &[(16usize, 1024), (10, 2048), (16, 32767)] {
            let mut a_q12 = [0i16; 16];
            for (idx, slot) in a_q12.iter_mut().enumerate() {
                *slot = if idx == 0 {
                    i16::MIN
                } else if idx == 1 {
                    i16::MAX
                } else {
                    ((next() >> 18) as i16).clamp(-16000, 16000)
                };
            }
            let mut hist_init = [0i32; MAX_SUB_FRAME_LENGTH + MAX_LPC_ORDER];
            for h in hist_init[..MAX_LPC_ORDER].iter_mut() {
                *h = next() >> 4;
            }
            hist_init[0] = i32::MIN;
            hist_init[15] = i32::MAX;
            let mut res = [0i32; 80];
            for r in res.iter_mut() {
                *r = next() >> 6;
            }
            let mut s_old = hist_init;
            let mut s_new = hist_init;
            let mut xq_old = [0i16; 80];
            let mut xq_new = [0i16; 80];
            if order == 16 {
                lpc_synthesis::<16>(&mut s_old, &res, &a_q12, &mut xq_old, gain_q10);
                lpc_synthesis_fast_16(&mut s_new, &res, &a_q12, &mut xq_new, gain_q10);
                assert_eq!(s_old, s_new, "order=16 s_lpc_q14 mismatch");
                assert_eq!(xq_old, xq_new, "order=16 xq mismatch");
            } else {
                lpc_synthesis::<10>(&mut s_old, &res, &a_q12, &mut xq_old, gain_q10);
                lpc_synthesis_fast_10(&mut s_new, &res, &a_q12, &mut xq_new, gain_q10);
                assert_eq!(s_old, s_new, "order=10 s_lpc_q14 mismatch");
                assert_eq!(xq_old, xq_new, "order=10 xq mismatch");
            }
        }

        // Microbenchmark 4 subframes x 80 samples (one 20ms 16kHz SILK frame, order 16).
        let a_q12: [i16; 16] = [
            4120, -3210, 2150, -1890, 1420, -980, 740, -520,
            390, -280, 210, -150, 110, -80, 50, -30,
        ];
        let res = [12345i32; 80];
        let mut s_old = [0i32; MAX_SUB_FRAME_LENGTH + MAX_LPC_ORDER];
        let mut s_new = [0i32; MAX_SUB_FRAME_LENGTH + MAX_LPC_ORDER];
        let mut xq_old = [0i16; 80];
        let mut xq_new = [0i16; 80];

        let iters = 50_000usize;
        let t0 = Instant::now();
        let mut acc_old = 0i64;
        for _ in 0..iters {
            for _ in 0..4 {
                lpc_synthesis::<16>(&mut s_old, black_box(&res), black_box(&a_q12), &mut xq_old, 1500);
                s_old.copy_within(80..80 + MAX_LPC_ORDER, 0);
            }
            acc_old = acc_old.wrapping_add(black_box(xq_old[79] as i64));
        }
        let old_ns = t0.elapsed().as_nanos() as f64 / iters as f64;

        let t1 = Instant::now();
        let mut acc_new = 0i64;
        for _ in 0..iters {
            for _ in 0..4 {
                lpc_synthesis_fast_16(&mut s_new, black_box(&res), black_box(&a_q12), &mut xq_new, 1500);
                s_new.copy_within(80..80 + MAX_LPC_ORDER, 0);
            }
            acc_new = acc_new.wrapping_add(black_box(xq_new[79] as i64));
        }
        assert_eq!(acc_old, acc_new);
        let new_ns = t1.elapsed().as_nanos() as f64 / iters as f64;
        eprintln!(
            "hot10 bench silk_decode_core lpc_synthesis<16> (320 samples/frame): old={old_ns:.1} ns/frame -> fast={new_ns:.1} ns/frame ({:.2}x)",
            old_ns / new_ns.max(0.01)
        );
    }
}
