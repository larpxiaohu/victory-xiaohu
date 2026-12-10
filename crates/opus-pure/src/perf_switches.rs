use std::sync::OnceLock;

fn env_on(slot: &'static OnceLock<bool>, xiaohu: &str, victory: &str) -> bool {
    *slot.get_or_init(|| {
        let val = std::env::var(xiaohu)
            .or_else(|_| std::env::var(victory))
            .ok();
        !val.as_deref().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            )
        })
    })
}

/// AVX2 `lpc_synthesis` + zero-copy unvoiced residual in `silk_decode_core`.
/// Bit-identical sample output; default ON.
#[inline]
pub(crate) fn silk_core_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_on(&ON, "XIAOHU_OPUS_SILK_CORE_FAST", "VICTORY_OPUS_SILK_CORE_FAST")
}

/// Allocation/copy removal & AVX2 prefilter/deemphasis in `CeltDecoder::decode_impl_from_rc`.
/// Sample-identical output; default ON.
#[inline]
pub(crate) fn celt_dec_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_on(&ON, "XIAOHU_OPUS_CELT_DEC_FAST", "VICTORY_OPUS_CELT_DEC_FAST")
}

/// AVX2 butterfly kernels in `opus_fft_impl`.
/// Sample-identical output; default ON.
#[inline]
pub(crate) fn fft_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_on(&ON, "XIAOHU_OPUS_FFT_FAST", "VICTORY_OPUS_FFT_FAST")
}

/// AVX2 FIR inner loop in `SilkResampler::iir_fir_block`.
/// Bit-identical sample output; default ON.
#[inline]
pub(crate) fn resample_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_on(&ON, "XIAOHU_OPUS_RESAMPLE_FAST", "VICTORY_OPUS_RESAMPLE_FAST")
}
