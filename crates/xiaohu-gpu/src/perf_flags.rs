//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

/// Tri-state mode for opt-in (default-off) performance switches with a side-by-side
/// verification mode (`=verify`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OptMode {
    Off,
    On,
    Verify,
}

impl OptMode {
    #[inline(always)]
    pub(crate) fn is_on(self) -> bool {
        matches!(self, OptMode::On)
    }

    #[inline(always)]
    pub(crate) fn is_verify(self) -> bool {
        matches!(self, OptMode::Verify)
    }

    #[inline(always)]
    pub(crate) fn active(self) -> bool {
        self != OptMode::Off
    }
}

fn parse_opt_mode(primary: Option<&std::ffi::OsStr>, alias: Option<&std::ffi::OsStr>) -> OptMode {
    let raw = primary.or(alias).and_then(|v| v.to_str()).map(str::trim);
    match raw {
        Some(v) if v.eq_ignore_ascii_case("verify") => OptMode::Verify,
        Some(v)
            if v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes") =>
        {
            OptMode::On
        }
        _ => OptMode::Off,
    }
}

#[inline]
pub(crate) fn env_opt_mode(
    cell: &OnceLock<OptMode>,
    var: &str,
    alias: &str,
    label: &str,
) -> OptMode {
    *cell.get_or_init(|| {
        let mode = parse_opt_mode(
            std::env::var_os(var).as_deref(),
            std::env::var_os(alias).as_deref(),
        );
        let mode_str = match mode {
            OptMode::Off => "off",
            OptMode::On => "on",
            OptMode::Verify => "verify",
        };
        tracing::info!(mode = mode_str, "perf: {label} ({var} / {alias})");
        mode
    })
}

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

#[inline]
pub(crate) fn opt_heap_pass_inc_watch() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_HEAP_PASS_INC_WATCH",
        "VICTORY_HEAP_PASS_INC_WATCH",
        "maintain Picks::watch_index incrementally across small by_watch mutations",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_min_par() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_HEAP_PASS_MIN_PAR",
        "VICTORY_HEAP_PASS_MIN_PAR",
        "raise heap_buffers parallel thread-spawn threshold from 256 to 2048 slots",
    )
}

#[inline]
pub(crate) fn opt_skip_fresh_state_clear() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_SKIP_FRESH_STATE_CLEAR",
        "VICTORY_SKIP_FRESH_STATE_CLEAR",
        "skip redundant draw::State::clear on provably fresh states in list::reset",
    )
}

#[inline]
pub(crate) fn opt_retire_com_batch() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_RETIRE_COM_BATCH",
        "VICTORY_RETIRE_COM_BATCH",
        "route batched release-only descriptor COM handles to RETIRED_RELEASE",
    )
}

/// Precomputed stage/user-data plan, single-lookup `Built` access, reusable
/// byte-view/twin scratch, and 1-entry `list_views` cache in `draw::State::bind`.
#[inline]
pub(crate) fn bind_table_plan() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_BIND_TABLE_PLAN",
        "VICTORY_BIND_TABLE_PLAN",
        "precomputed bind table/user-data plan and reusable scratch",
    )
}

/// Single seqlock record read per non-carried entry, combined kept-view probe,
/// single-pass owed-bitset rebuild, fast transient layout verification, and
/// zero-clone fed-heap constant resolution in `draw::State::stand`.
#[inline]
pub(crate) fn bind_rebuild_fast() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_BIND_REBUILD_FAST",
        "VICTORY_BIND_REBUILD_FAST",
        "fast table rebuild, single seqlock read, and combined kept-view probe",
    )
}

/// Per-list kept pipeline/root cache, `CAST_USE` dirty gate, cached `Shadow`
/// GPU base address, and zero-clone `Memo::find_ref` in `draw::State::bind`.
#[inline]
pub(crate) fn bind_setup_fast() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_BIND_SETUP_FAST",
        "VICTORY_BIND_SETUP_FAST",
        "fast bind PSO/root setup and zero-clone root view resolution",
    )
}

/// Skip a whole stage inside `draw::State::bind` when its pipeline stage,
/// host list, root inputs, epochs, and persistent table versions are provably
/// unchanged and no per-draw work is owed.
#[inline]
pub(crate) fn bind_stage_skip() -> OptMode {
    static MODE: OnceLock<OptMode> = OnceLock::new();
    env_opt_mode(
        &MODE,
        "XIAOHU_BIND_STAGE_SKIP",
        "VICTORY_BIND_STAGE_SKIP",
        "skip unchanged bind stages on the same host list",
    )
}

/// Tri-state mode for opt-in (default-off) CPU optimization switches with a
/// side-by-side verification mode (`<switch>=verify`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitchMode {
    Off,
    On,
    Verify,
}

impl SwitchMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SwitchMode::Off => "off",
            SwitchMode::On => "on",
            SwitchMode::Verify => "verify",
        }
    }
}

/// Parses a default-off `XIAOHU_*` / `VICTORY_*` switch (`off|0|false|no`,
/// `on|1|true|yes`, or `verify`). `XIAOHU_*` takes precedence over `VICTORY_*`
/// when set and non-empty. Returns `(mode, unrecognized_raw)`.
pub(crate) fn parse_switch_mode<'a>(
    xiaohu: Option<&'a str>,
    victory: Option<&'a str>,
) -> (SwitchMode, Option<&'a str>) {
    let raw = xiaohu
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| victory.map(str::trim).filter(|v| !v.is_empty()));
    let Some(v) = raw else {
        return (SwitchMode::Off, None);
    };
    if v == "0"
        || v.eq_ignore_ascii_case("off")
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no")
    {
        (SwitchMode::Off, None)
    } else if v == "1"
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
    {
        (SwitchMode::On, None)
    } else if v.eq_ignore_ascii_case("verify") {
        (SwitchMode::Verify, None)
    } else {
        (SwitchMode::Off, Some(v))
    }
}

#[inline]
fn env_switch_mode(cell: &OnceLock<SwitchMode>, var: &str, alias: &str) -> SwitchMode {
    *cell.get_or_init(|| {
        let x = std::env::var(var).ok();
        let v = std::env::var(alias).ok();
        let (mode, bad) = parse_switch_mode(x.as_deref(), v.as_deref());
        if let Some(raw) = bad {
            tracing::warn!(var, value = raw, "unrecognized switch value; leaving off");
        }
        mode
    })
}

/// Fast ExecuteIndirect and compute dispatch path (default OFF; `=verify` compares
/// signature, argument buffer/offset, count buffer, and pipeline metadata).
#[inline]
pub(crate) fn fast_indirect() -> SwitchMode {
    static MODE: OnceLock<SwitchMode> = OnceLock::new();
    env_switch_mode(&MODE, "XIAOHU_FAST_INDIRECT", "VICTORY_FAST_INDIRECT")
}

/// Fast placed-buffer SRV and CBV view-record creation path (default OFF;
/// `=verify` compares all 8 record words and shader-heap membership).
#[inline]
pub(crate) fn fast_placed_view() -> SwitchMode {
    static MODE: OnceLock<SwitchMode> = OnceLock::new();
    env_switch_mode(&MODE, "XIAOHU_FAST_PLACED_VIEW", "VICTORY_FAST_PLACED_VIEW")
}

/// Fast descriptor copy and title-slot mirror path skipping unchanged slots and
/// lock-free generation checks (default OFF; `=verify` compares slot bytes and host state).
#[inline]
pub(crate) fn fast_view_copy() -> SwitchMode {
    static MODE: OnceLock<SwitchMode> = OnceLock::new();
    env_switch_mode(&MODE, "XIAOHU_FAST_VIEW_COPY", "VICTORY_FAST_VIEW_COPY")
}

/// Fast per-thread list-ID refresh/hold cache for owned shadow copies (default OFF;
/// `=verify` checks `copies_held` membership against the old path).
#[inline]
pub(crate) fn fast_refresh() -> SwitchMode {
    static MODE: OnceLock<SwitchMode> = OnceLock::new();
    env_switch_mode(&MODE, "XIAOHU_FAST_REFRESH", "VICTORY_FAST_REFRESH")
}

/// Fast barrier-group path: lock-free `host_side` lookup, fused global widen/access,
/// and batched `list.stated` (default OFF; `=verify` compares global/texture barriers in order).
#[inline]
pub(crate) fn fast_barriers() -> SwitchMode {
    static MODE: OnceLock<SwitchMode> = OnceLock::new();
    env_switch_mode(&MODE, "XIAOHU_FAST_BARRIERS", "VICTORY_FAST_BARRIERS")
}

/// Reads and logs all five indirect/views/barriers switches once at startup in one line.
pub(crate) fn log_indirect_switches() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::info!(
            "cpu switches: XIAOHU_FAST_INDIRECT={} XIAOHU_FAST_PLACED_VIEW={} \
             XIAOHU_FAST_VIEW_COPY={} XIAOHU_FAST_REFRESH={} XIAOHU_FAST_BARRIERS={}",
            fast_indirect().as_str(),
            fast_placed_view().as_str(),
            fast_view_copy().as_str(),
            fast_refresh().as_str(),
            fast_barriers().as_str(),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::{OptMode, SwitchMode, flag_on, flag_on_default_off, parse_opt_mode, parse_switch_mode};
    use std::ffi::OsStr;

    #[test]
    fn opt_mode_parses_off_on_and_verify() {
        assert_eq!(parse_opt_mode(None, None), OptMode::Off);
        for v in ["", "0", "off", "OFF", "false", "no", "unknown"] {
            assert_eq!(parse_opt_mode(Some(OsStr::new(v)), None), OptMode::Off, "{v:?}");
        }
        for v in ["1", " 1 ", "on", "ON", "true", "yes\r\n"] {
            assert_eq!(parse_opt_mode(Some(OsStr::new(v)), None), OptMode::On, "{v:?}");
        }
        for v in ["verify", "VERIFY", " Verify\t"] {
            assert_eq!(parse_opt_mode(Some(OsStr::new(v)), None), OptMode::Verify, "{v:?}");
        }
    }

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

    #[test]
    fn opt_mode_defaults_off_and_accepts_alias_and_verify() {
        assert_eq!(parse_opt_mode(None, None), OptMode::Off);
        assert_eq!(parse_opt_mode(Some(OsStr::new("0")), Some(OsStr::new("1"))), OptMode::Off);
        assert_eq!(parse_opt_mode(None, Some(OsStr::new("1"))), OptMode::On);
        assert_eq!(parse_opt_mode(Some(OsStr::new("verify")), None), OptMode::Verify);
        assert_eq!(parse_opt_mode(None, Some(OsStr::new(" VERIFY "))), OptMode::Verify);
        assert_eq!(parse_opt_mode(Some(OsStr::new("on")), None), OptMode::On);
    }

    #[test]
    fn switch_mode_defaults_off_and_parses_on_verify_and_alias() {
        assert_eq!(parse_switch_mode(None, None), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some(""), Some("")), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some("0"), None), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some(" off "), None), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some("1"), None), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(Some(" ON "), None), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(Some("verify"), None), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(Some(" VERIFY "), None), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(None, Some("1")), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(None, Some("verify")), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(Some("0"), Some("1")), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some("verify"), Some("0")), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(Some("bogus"), None), (SwitchMode::Off, Some("bogus")));
    }
}
