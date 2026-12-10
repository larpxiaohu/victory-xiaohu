//! Runtime feature switches for `opus-pure` CPU optimizations.
//! Every optimization defaults to ON (pure waste removal / bit-identical SIMD);
//! set `XIAOHU_<NAME>=0` (or `VICTORY_<NAME>=0`) to disable it for A/B testing.

use std::sync::OnceLock;

fn parse_default_on(primary: &str, alias: &str) -> bool {
    let raw = std::env::var(primary)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var(alias)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        });
    let Some(v) = raw else {
        return true;
    };
    !(v == "0"
        || v.eq_ignore_ascii_case("off")
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no"))
}

macro_rules! def_default_on_switch {
    ($fn_name:ident, $override_name:ident, $xiaohu:literal, $victory:literal) => {
        #[cfg(test)]
        pub(crate) static $override_name: std::sync::atomic::AtomicU8 =
            std::sync::atomic::AtomicU8::new(0);

        #[inline(always)]
        pub(crate) fn $fn_name() -> bool {
            #[cfg(test)]
            {
                match $override_name.load(std::sync::atomic::Ordering::Relaxed) {
                    1 => return false,
                    2 => return true,
                    _ => {}
                }
            }
            static ON: OnceLock<bool> = OnceLock::new();
            *ON.get_or_init(|| parse_default_on($xiaohu, $victory))
        }
    };
}

def_default_on_switch!(
    quant_part_fast,
    TEST_QUANT_PART_FAST,
    "XIAOHU_OPUS_QUANT_PART_FAST",
    "VICTORY_OPUS_QUANT_PART_FAST"
);
def_default_on_switch!(
    up2_hq_fast,
    TEST_UP2_HQ_FAST,
    "XIAOHU_OPUS_UP2_HQ_FAST",
    "VICTORY_OPUS_UP2_HQ_FAST"
);
def_default_on_switch!(
    decode_native_fast,
    TEST_DECODE_NATIVE_FAST,
    "XIAOHU_OPUS_DECODE_NATIVE_FAST",
    "VICTORY_OPUS_DECODE_NATIVE_FAST"
);
def_default_on_switch!(
    exp_rot_fast,
    TEST_EXP_ROT_FAST,
    "XIAOHU_OPUS_EXP_ROT_FAST",
    "VICTORY_OPUS_EXP_ROT_FAST"
);
def_default_on_switch!(
    silk_pulses_fast,
    TEST_SILK_PULSES_FAST,
    "XIAOHU_OPUS_SILK_PULSES_FAST",
    "VICTORY_OPUS_SILK_PULSES_FAST"
);
def_default_on_switch!(
    mdct_bwd_fast,
    TEST_MDCT_BWD_FAST,
    "XIAOHU_OPUS_MDCT_BWD_FAST",
    "VICTORY_OPUS_MDCT_BWD_FAST"
);
def_default_on_switch!(
    celt_reset_fast,
    TEST_CELT_RESET_FAST,
    "XIAOHU_OPUS_CELT_RESET_FAST",
    "VICTORY_OPUS_CELT_RESET_FAST"
);
def_default_on_switch!(
    quant_bands_fast,
    TEST_QUANT_BANDS_FAST,
    "XIAOHU_OPUS_QUANT_BANDS_FAST",
    "VICTORY_OPUS_QUANT_BANDS_FAST"
);
