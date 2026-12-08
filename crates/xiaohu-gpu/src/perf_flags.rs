//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

#[allow(dead_code)]
#[inline]
pub(crate) fn env_bool_default_off(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on_default_off(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set XIAOHU_OPT_COPY_BATCH=0 ` in a
/// `.cmd` keeps the space, and the switch must still turn the path off.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// Whether an opt-in (default-off) flag is enabled: `1`, `on`, `true`, or `yes`
/// after trimming ASCII whitespace.
#[allow(dead_code)]
fn flag_on_default_off(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_some_and(|v| {
            v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
        })
}

#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "XIAOHU_FAST_HEAP_TABLES", "fast heap table cache")
}

#[inline]
pub(crate) fn opt_copy_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "XIAOHU_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

#[inline]
pub(crate) fn opt_view_mirror() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "XIAOHU_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

#[inline]
pub(crate) fn opt_list_reuse() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "XIAOHU_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}
#[inline]
pub(crate) fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}

#[inline]
pub(crate) fn opt_skip_untouched_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_OPT_SKIP_UNTOUCHED_LISTS",
        "skip submitting untouched title command lists",
    )
}

#[inline]
pub(crate) fn opt_dedup_fixed_state() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_OPT_DEDUP_FIXED_STATE",
        "deduplicate redundant fixed-function state calls",
    )
}

#[inline]
pub(crate) fn opt_fast_present() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_OPT_FAST_PRESENT",
        "fast-path execute_own and skip redundant backbuffer barrier",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_no_renote() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_HEAP_PASS_NO_RENOTE",
        "skip re-noting buffer slots during heap pass / deferred draw mirror",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_opt() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_HEAP_PASS_OPT",
        "single-resolve heap pass, compact Picks, and batched span refresh",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_parallel() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_HEAP_PASS_PARALLEL",
        "parallelize large heap_buffers passes over scoped worker threads",
    )
}

#[inline]
pub(crate) fn opt_uploaded_copy_pooled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_UPLOADED_COPY_POOLED",
        "place Shadow::uploaded_copy buffers in pooled card heaps",
    )
}

#[inline]
pub(crate) fn opt_pooled_copy_zero() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_POOLED_COPY_ZERO",
        "zero reused pooled uploaded-copy tails and OOM copies on the card",
    )
}

#[inline]
pub(crate) fn opt_shadow_index_keep() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_SHADOW_INDEX_KEEP",
        "keep BufferIndex valid across in-place BUFFERS write-lock updates",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_watch_index() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "XIAOHU_HEAP_PASS_WATCH_INDEX",
        "use a lazy sorted interval index over Picks::by_watch in heap_buffers",
    )
}

#[cfg(test)]
mod tests {
    use super::{flag_on, flag_on_default_off};
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(
                !flag_on(Some(OsStr::new(v))),
                "{v:?} should turn the flag off"
            );
        }
    }

    #[test]
    fn default_off_flags_require_explicit_enable() {
        assert!(!flag_on_default_off(None));
        for v in ["", "0", "off", "false", "no"] {
            assert!(!flag_on_default_off(Some(OsStr::new(v))));
        }
        for v in ["1", " 1 ", "on", "ON", "true", "yes\r\n"] {
            assert!(flag_on_default_off(Some(OsStr::new(v))));
        }
    }
}
