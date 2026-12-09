//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding. Set `XIAOHU_CPU_FAST=0`
//! (alias `VICTORY_CPU_FAST=0`) to turn all 13 tri-state CPU fast-path
//! switches off at once unless overridden individually.

use std::sync::OnceLock;

/// Where a tri-state CPU fast-path switch got its effective value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuSwitchSource {
    Default,
    Switch,
    MasterOff,
}

impl CpuSwitchSource {
    pub const fn label(self) -> &'static str {
        match self {
            CpuSwitchSource::Default => "default",
            CpuSwitchSource::Switch => "switch",
            CpuSwitchSource::MasterOff => "master off",
        }
    }
}

/// Public tri-state value reported for each of the 13 CPU fast-path switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuFastMode {
    Off,
    On,
    Verify,
}

impl CpuFastMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            CpuFastMode::Off => "off",
            CpuFastMode::On => "on",
            CpuFastMode::Verify => "verify",
        }
    }
}

/// One of the 13 CPU fast-path switches, its effective mode, and where it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuFastSwitch {
    pub name: &'static str,
    pub alias: &'static str,
    pub mode: CpuFastMode,
    pub source: CpuSwitchSource,
}

/// Snapshot of the master `XIAOHU_CPU_FAST` switch and all 13 CPU fast-path switches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuFastReport {
    pub master_on: bool,
    pub switches: [CpuFastSwitch; 13],
}

/// Parses the master `XIAOHU_CPU_FAST` / `VICTORY_CPU_FAST` switch (default ON).
/// `XIAOHU_CPU_FAST` takes precedence over `VICTORY_CPU_FAST` when set and non-empty.
/// Returns `(master_on, unrecognized_raw)`.
pub(crate) fn parse_cpu_fast_master<'a>(
    xiaohu: Option<&'a str>,
    victory: Option<&'a str>,
) -> (bool, Option<&'a str>) {
    let raw = xiaohu
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| victory.map(str::trim).filter(|v| !v.is_empty()));
    let Some(v) = raw else {
        return (true, None);
    };
    if v == "0"
        || v.eq_ignore_ascii_case("off")
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no")
    {
        (false, None)
    } else if v == "1"
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
    {
        (true, None)
    } else {
        (true, Some(v))
    }
}

/// Effective value of the master `XIAOHU_CPU_FAST` / `VICTORY_CPU_FAST` switch (default ON).
#[inline]
pub(crate) fn cpu_fast_master() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let x = std::env::var("XIAOHU_CPU_FAST").ok();
        let v = std::env::var("VICTORY_CPU_FAST").ok();
        let (on, bad) = parse_cpu_fast_master(x.as_deref(), v.as_deref());
        if let Some(raw) = bad {
            tracing::warn!(
                var = "XIAOHU_CPU_FAST",
                value = raw,
                "unrecognized switch value; leaving on"
            );
        }
        on
    })
}

/// Tri-state mode for default-on performance switches with a side-by-side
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

    const fn into_public(self) -> CpuFastMode {
        match self {
            OptMode::Off => CpuFastMode::Off,
            OptMode::On => CpuFastMode::On,
            OptMode::Verify => CpuFastMode::Verify,
        }
    }
}

fn parse_opt_mode_with_master<'a>(
    primary: Option<&'a std::ffi::OsStr>,
    alias: Option<&'a std::ffi::OsStr>,
    master_on: bool,
) -> (OptMode, CpuSwitchSource, Option<&'a str>) {
    let default = if master_on {
        (OptMode::On, CpuSwitchSource::Default)
    } else {
        (OptMode::Off, CpuSwitchSource::MasterOff)
    };
    let raw = primary
        .and_then(|v| v.to_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            alias
                .and_then(|v| v.to_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
        });
    let Some(v) = raw else {
        return (default.0, default.1, None);
    };
    if v.eq_ignore_ascii_case("verify") {
        (OptMode::Verify, CpuSwitchSource::Switch, None)
    } else if v == "0"
        || v.eq_ignore_ascii_case("off")
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no")
    {
        (OptMode::Off, CpuSwitchSource::Switch, None)
    } else if v == "1"
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
    {
        (OptMode::On, CpuSwitchSource::Switch, None)
    } else {
        (default.0, default.1, Some(v))
    }
}

#[cfg(test)]
fn parse_opt_mode(primary: Option<&std::ffi::OsStr>, alias: Option<&std::ffi::OsStr>) -> OptMode {
    parse_opt_mode_with_master(primary, alias, true).0
}

#[inline]
fn env_opt_mode_entry(
    cell: &OnceLock<(OptMode, CpuSwitchSource)>,
    var: &str,
    alias: &str,
) -> (OptMode, CpuSwitchSource) {
    *cell.get_or_init(|| {
        let master_on = cpu_fast_master();
        let x = std::env::var_os(var);
        let v = std::env::var_os(alias);
        let (mode, source, bad) = parse_opt_mode_with_master(x.as_deref(), v.as_deref(), master_on);
        if let Some(raw) = bad {
            let fallback = mode.into_public().as_str();
            tracing::warn!(
                var,
                value = raw,
                fallback,
                "unrecognized switch value; using default"
            );
        }
        (mode, source)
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

/// Whether to install the title's native fence wait detour on supported builds.
pub fn opt_fence_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "XIAOHU_OPT_FENCE_WAIT", "title fence wait")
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
fn opt_heap_pass_inc_watch_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_HEAP_PASS_INC_WATCH",
        "VICTORY_HEAP_PASS_INC_WATCH",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_inc_watch() -> OptMode {
    opt_heap_pass_inc_watch_entry().0
}

#[inline]
fn opt_heap_pass_min_par_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_HEAP_PASS_MIN_PAR",
        "VICTORY_HEAP_PASS_MIN_PAR",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_min_par() -> OptMode {
    opt_heap_pass_min_par_entry().0
}

#[inline]
fn opt_skip_fresh_state_clear_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_SKIP_FRESH_STATE_CLEAR",
        "VICTORY_SKIP_FRESH_STATE_CLEAR",
    )
}

#[inline]
pub(crate) fn opt_skip_fresh_state_clear() -> OptMode {
    opt_skip_fresh_state_clear_entry().0
}

#[inline]
fn opt_retire_com_batch_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_RETIRE_COM_BATCH",
        "VICTORY_RETIRE_COM_BATCH",
    )
}

#[inline]
pub(crate) fn opt_retire_com_batch() -> OptMode {
    opt_retire_com_batch_entry().0
}

#[inline]
fn bind_table_plan_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_BIND_TABLE_PLAN",
        "VICTORY_BIND_TABLE_PLAN",
    )
}

/// Precomputed stage/user-data plan, single-lookup `Built` access, reusable
/// byte-view/twin scratch, and 1-entry `list_views` cache in `draw::State::bind`.
#[inline]
pub(crate) fn bind_table_plan() -> OptMode {
    bind_table_plan_entry().0
}

#[inline]
fn bind_rebuild_fast_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_BIND_REBUILD_FAST",
        "VICTORY_BIND_REBUILD_FAST",
    )
}

/// Single seqlock record read per non-carried entry, combined kept-view probe,
/// single-pass owed-bitset rebuild, fast transient layout verification, and
/// zero-clone fed-heap constant resolution in `draw::State::stand`.
#[inline]
pub(crate) fn bind_rebuild_fast() -> OptMode {
    bind_rebuild_fast_entry().0
}

#[inline]
fn bind_setup_fast_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_BIND_SETUP_FAST",
        "VICTORY_BIND_SETUP_FAST",
    )
}

/// Per-list kept pipeline/root cache, `CAST_USE` dirty gate, cached `Shadow`
/// GPU base address, and zero-clone `Memo::find_ref` in `draw::State::bind`.
#[inline]
pub(crate) fn bind_setup_fast() -> OptMode {
    bind_setup_fast_entry().0
}

#[inline]
fn bind_stage_skip_entry() -> (OptMode, CpuSwitchSource) {
    static MODE: OnceLock<(OptMode, CpuSwitchSource)> = OnceLock::new();
    env_opt_mode_entry(
        &MODE,
        "XIAOHU_BIND_STAGE_SKIP",
        "VICTORY_BIND_STAGE_SKIP",
    )
}

/// Skip a whole stage inside `draw::State::bind` when its pipeline stage,
/// host list, root inputs, epochs, and persistent table versions are provably
/// unchanged and no per-draw work is owed.
#[inline]
pub(crate) fn bind_stage_skip() -> OptMode {
    bind_stage_skip_entry().0
}

/// Tri-state mode for default-on CPU optimization switches with a
/// side-by-side verification mode (`<switch>=verify`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitchMode {
    Off,
    On,
    Verify,
}

impl SwitchMode {
    const fn into_public(self) -> CpuFastMode {
        match self {
            SwitchMode::Off => CpuFastMode::Off,
            SwitchMode::On => CpuFastMode::On,
            SwitchMode::Verify => CpuFastMode::Verify,
        }
    }
}

/// Parses a default-on `XIAOHU_*` / `VICTORY_*` switch (`off|0|false|no`,
/// `on|1|true|yes`, or `verify`) given the master `XIAOHU_CPU_FAST` state.
/// `XIAOHU_*` takes precedence over `VICTORY_*` when set and non-empty.
/// An individual switch always wins over `master_on = false`.
/// Returns `(mode, source, unrecognized_raw)`.
pub(crate) fn parse_switch_mode_with_master<'a>(
    xiaohu: Option<&'a str>,
    victory: Option<&'a str>,
    master_on: bool,
) -> (SwitchMode, CpuSwitchSource, Option<&'a str>) {
    let default = if master_on {
        (SwitchMode::On, CpuSwitchSource::Default)
    } else {
        (SwitchMode::Off, CpuSwitchSource::MasterOff)
    };
    let raw = xiaohu
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| victory.map(str::trim).filter(|v| !v.is_empty()));
    let Some(v) = raw else {
        return (default.0, default.1, None);
    };
    if v == "0"
        || v.eq_ignore_ascii_case("off")
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no")
    {
        (SwitchMode::Off, CpuSwitchSource::Switch, None)
    } else if v == "1"
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
    {
        (SwitchMode::On, CpuSwitchSource::Switch, None)
    } else if v.eq_ignore_ascii_case("verify") {
        (SwitchMode::Verify, CpuSwitchSource::Switch, None)
    } else {
        (default.0, default.1, Some(v))
    }
}

/// Parses a default-on `XIAOHU_*` / `VICTORY_*` switch assuming `XIAOHU_CPU_FAST`
/// is on (default). Returns `(mode, unrecognized_raw)`.
#[cfg(test)]
pub(crate) fn parse_switch_mode<'a>(
    xiaohu: Option<&'a str>,
    victory: Option<&'a str>,
) -> (SwitchMode, Option<&'a str>) {
    let (mode, _, bad) = parse_switch_mode_with_master(xiaohu, victory, true);
    (mode, bad)
}

#[inline]
fn env_switch_mode_entry(
    cell: &OnceLock<(SwitchMode, CpuSwitchSource)>,
    var: &str,
    alias: &str,
) -> (SwitchMode, CpuSwitchSource) {
    *cell.get_or_init(|| {
        let master_on = cpu_fast_master();
        let x = std::env::var(var).ok();
        let v = std::env::var(alias).ok();
        let (mode, source, bad) = parse_switch_mode_with_master(x.as_deref(), v.as_deref(), master_on);
        if let Some(raw) = bad {
            let fallback = mode.into_public().as_str();
            tracing::warn!(
                var,
                value = raw,
                fallback,
                "unrecognized switch value; using default"
            );
        }
        (mode, source)
    })
}

#[inline]
fn fast_indirect_entry() -> (SwitchMode, CpuSwitchSource) {
    static MODE: OnceLock<(SwitchMode, CpuSwitchSource)> = OnceLock::new();
    env_switch_mode_entry(&MODE, "XIAOHU_FAST_INDIRECT", "VICTORY_FAST_INDIRECT")
}

/// Fast ExecuteIndirect and compute dispatch path (default ON; `=verify` compares
/// signature, argument buffer/offset, count buffer, and pipeline metadata).
#[inline]
pub(crate) fn fast_indirect() -> SwitchMode {
    fast_indirect_entry().0
}

#[inline]
fn fast_placed_view_entry() -> (SwitchMode, CpuSwitchSource) {
    static MODE: OnceLock<(SwitchMode, CpuSwitchSource)> = OnceLock::new();
    env_switch_mode_entry(&MODE, "XIAOHU_FAST_PLACED_VIEW", "VICTORY_FAST_PLACED_VIEW")
}

/// Fast placed-buffer SRV and CBV view-record creation path (default ON;
/// `=verify` compares all 8 record words and shader-heap membership).
#[inline]
pub(crate) fn fast_placed_view() -> SwitchMode {
    fast_placed_view_entry().0
}

#[inline]
fn fast_view_copy_entry() -> (SwitchMode, CpuSwitchSource) {
    static MODE: OnceLock<(SwitchMode, CpuSwitchSource)> = OnceLock::new();
    env_switch_mode_entry(&MODE, "XIAOHU_FAST_VIEW_COPY", "VICTORY_FAST_VIEW_COPY")
}

/// Fast descriptor copy and title-slot mirror path skipping unchanged slots and
/// lock-free generation checks (default ON; `=verify` compares slot bytes and host state).
#[inline]
pub(crate) fn fast_view_copy() -> SwitchMode {
    fast_view_copy_entry().0
}

#[inline]
fn fast_refresh_entry() -> (SwitchMode, CpuSwitchSource) {
    static MODE: OnceLock<(SwitchMode, CpuSwitchSource)> = OnceLock::new();
    env_switch_mode_entry(&MODE, "XIAOHU_FAST_REFRESH", "VICTORY_FAST_REFRESH")
}

/// Fast per-thread list-ID refresh/hold cache for owned shadow copies (default ON;
/// `=verify` checks `copies_held` membership against the old path).
#[inline]
pub(crate) fn fast_refresh() -> SwitchMode {
    fast_refresh_entry().0
}

#[inline]
fn fast_barriers_entry() -> (SwitchMode, CpuSwitchSource) {
    static MODE: OnceLock<(SwitchMode, CpuSwitchSource)> = OnceLock::new();
    env_switch_mode_entry(&MODE, "XIAOHU_FAST_BARRIERS", "VICTORY_FAST_BARRIERS")
}

/// Fast barrier-group path: lock-free `host_side` lookup, fused global widen/access,
/// and batched `list.stated` (default ON; `=verify` compares global/texture barriers in order).
#[inline]
pub(crate) fn fast_barriers() -> SwitchMode {
    fast_barriers_entry().0
}

/// Returns the cached effective state and source of the master switch and all 13
/// default-on CPU fast-path switches (each switch read once via its `OnceLock`).
pub fn cpu_fast_report() -> CpuFastReport {
    let opt = |name: &'static str,
               alias: &'static str,
               (mode, source): (OptMode, CpuSwitchSource)| CpuFastSwitch {
        name,
        alias,
        mode: mode.into_public(),
        source,
    };
    let sw = |name: &'static str,
              alias: &'static str,
              (mode, source): (SwitchMode, CpuSwitchSource)| CpuFastSwitch {
        name,
        alias,
        mode: mode.into_public(),
        source,
    };
    CpuFastReport {
        master_on: cpu_fast_master(),
        switches: [
            opt(
                "XIAOHU_HEAP_PASS_INC_WATCH",
                "VICTORY_HEAP_PASS_INC_WATCH",
                opt_heap_pass_inc_watch_entry(),
            ),
            opt(
                "XIAOHU_HEAP_PASS_MIN_PAR",
                "VICTORY_HEAP_PASS_MIN_PAR",
                opt_heap_pass_min_par_entry(),
            ),
            opt(
                "XIAOHU_SKIP_FRESH_STATE_CLEAR",
                "VICTORY_SKIP_FRESH_STATE_CLEAR",
                opt_skip_fresh_state_clear_entry(),
            ),
            opt(
                "XIAOHU_RETIRE_COM_BATCH",
                "VICTORY_RETIRE_COM_BATCH",
                opt_retire_com_batch_entry(),
            ),
            opt(
                "XIAOHU_BIND_TABLE_PLAN",
                "VICTORY_BIND_TABLE_PLAN",
                bind_table_plan_entry(),
            ),
            opt(
                "XIAOHU_BIND_REBUILD_FAST",
                "VICTORY_BIND_REBUILD_FAST",
                bind_rebuild_fast_entry(),
            ),
            opt(
                "XIAOHU_BIND_SETUP_FAST",
                "VICTORY_BIND_SETUP_FAST",
                bind_setup_fast_entry(),
            ),
            opt(
                "XIAOHU_BIND_STAGE_SKIP",
                "VICTORY_BIND_STAGE_SKIP",
                bind_stage_skip_entry(),
            ),
            sw(
                "XIAOHU_FAST_INDIRECT",
                "VICTORY_FAST_INDIRECT",
                fast_indirect_entry(),
            ),
            sw(
                "XIAOHU_FAST_PLACED_VIEW",
                "VICTORY_FAST_PLACED_VIEW",
                fast_placed_view_entry(),
            ),
            sw(
                "XIAOHU_FAST_VIEW_COPY",
                "VICTORY_FAST_VIEW_COPY",
                fast_view_copy_entry(),
            ),
            sw(
                "XIAOHU_FAST_REFRESH",
                "VICTORY_FAST_REFRESH",
                fast_refresh_entry(),
            ),
            sw(
                "XIAOHU_FAST_BARRIERS",
                "VICTORY_FAST_BARRIERS",
                fast_barriers_entry(),
            ),
        ],
    }
}

/// Formats all 13 CPU fast-path switches and their sources into one start-log line.
pub fn format_cpu_fast_start_line(report: &CpuFastReport) -> String {
    let mut out = format!(
        "cpu fast switches (master={}):",
        if report.master_on { "on" } else { "off" }
    );
    for sw in &report.switches {
        out.push(' ');
        out.push_str(sw.name);
        out.push('=');
        out.push_str(sw.mode.as_str());
        out.push_str(" (");
        out.push_str(sw.source.label());
        out.push(')');
    }
    out
}

/// Formats the compact `in effect: cpu fast: ...` value: `"on (default)"`,
/// `"off (master off)"`, or the exceptions.
pub fn format_cpu_fast_in_effect(report: &CpuFastReport) -> String {
    let base = if report.master_on {
        CpuFastMode::On
    } else {
        CpuFastMode::Off
    };
    let exceptions: Vec<String> = report
        .switches
        .iter()
        .filter(|sw| sw.mode != base)
        .map(|sw| format!("{}={} ({})", sw.name, sw.mode.as_str(), sw.source.label()))
        .collect();
    if exceptions.is_empty() {
        if report.master_on {
            "on (default)".to_owned()
        } else {
            "off (master off)".to_owned()
        }
    } else if report.master_on && exceptions.len() == report.switches.len() {
        if report.switches.iter().all(|sw| sw.mode == CpuFastMode::Off) {
            "off (all 13 by switch)".to_owned()
        } else if report
            .switches
            .iter()
            .all(|sw| sw.mode == CpuFastMode::Verify)
        {
            "verify (all 13 by switch)".to_owned()
        } else {
            format!("on (default); exceptions: {}", exceptions.join(", "))
        }
    } else if report.master_on {
        format!("on (default); exceptions: {}", exceptions.join(", "))
    } else {
        format!("off (master off); exceptions: {}", exceptions.join(", "))
    }
}

/// Parses a default-off boolean `XIAOHU_*` / `VICTORY_*` switch (`off|0|false|no`
/// vs `on|1|true|yes`). `XIAOHU_*` takes precedence over `VICTORY_*` when set and
/// non-empty. Returns `(enabled, unrecognized_raw)`.
pub(crate) fn parse_default_off_bool<'a>(
    xiaohu: Option<&'a str>,
    victory: Option<&'a str>,
) -> (bool, Option<&'a str>) {
    let raw = xiaohu
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| victory.map(str::trim).filter(|v| !v.is_empty()));
    let Some(v) = raw else {
        return (false, None);
    };
    if v == "0"
        || v.eq_ignore_ascii_case("off")
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no")
    {
        (false, None)
    } else if v == "1"
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
    {
        (true, None)
    } else {
        (false, Some(v))
    }
}

/// A default-ON boolean switch: unset or empty means on, `0|off|false|no` turns
/// it off, an unrecognized value is warned about and leaves it on.
#[inline]
fn env_default_on_bool(cell: &OnceLock<bool>, var: &str, alias: &str) -> bool {
    *cell.get_or_init(|| {
        let x = std::env::var(var).ok();
        let v = std::env::var(alias).ok();
        default_on_bool(x.as_deref(), v.as_deref(), var)
    })
}

/// The pure part of [`env_default_on_bool`].
pub(crate) fn default_on_bool(xiaohu: Option<&str>, victory: Option<&str>, var: &str) -> bool {
    let set = |s: Option<&str>| s.map(str::trim).is_some_and(|t| !t.is_empty());
    if !set(xiaohu) && !set(victory) {
        return true;
    }
    let (on, bad) = parse_default_off_bool(xiaohu, victory);
    if let Some(raw) = bad {
        tracing::warn!(var, value = raw, "unrecognized switch value; leaving on");
        return true;
    }
    on
}

/// Worker-side first-use warm-up for mesh-shader pipelines made in play
/// (`XIAOHU_MESH_WARM` / `VICTORY_MESH_WARM`, default OFF; `1` turns it on).
/// Off by default: together with `XIAOHU_TEX_AHEAD` it measured about 4 % fewer
/// frames in steady play (three runs of three), while either one alone did not.
#[inline]
pub(crate) fn mesh_warm() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let x = std::env::var("XIAOHU_MESH_WARM").ok();
        let v = std::env::var("VICTORY_MESH_WARM").ok();
        let (on, bad) = parse_default_off_bool(x.as_deref(), v.as_deref());
        if let Some(raw) = bad {
            tracing::warn!(
                var = "XIAOHU_MESH_WARM",
                value = raw,
                "unrecognized switch value; leaving off"
            );
        }
        on
    })
}

/// Pre-allocates streamed mip host textures on the storage landing thread
/// after detiling and outside the state lock (`XIAOHU_TEX_AHEAD` /
/// `VICTORY_TEX_AHEAD`, default ON; `0` turns it off).
#[inline]
pub(crate) fn tex_ahead() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_default_on_bool(&ON, "XIAOHU_TEX_AHEAD", "VICTORY_TEX_AHEAD")
}

/// Reads and logs both first-use warm-up switches once at startup in one line.
pub(crate) fn log_warm_switches() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::info!(
            "warm switches: XIAOHU_MESH_WARM={} XIAOHU_TEX_AHEAD={}",
            if mesh_warm() { "on" } else { "off" },
            if tex_ahead() { "on" } else { "off" },
        );
    });
}

/// Reads and logs all 13 CPU fast-path switches and their sources once at startup in one line.
pub fn log_cpu_fast_switches() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let report = cpu_fast_report();
        tracing::info!("{}", format_cpu_fast_start_line(&report));
    });
}

#[cfg(test)]
mod tests {
    use super::{
        CpuFastMode, CpuFastReport, CpuFastSwitch, CpuSwitchSource, OptMode, SwitchMode,
        default_on_bool, flag_on, flag_on_default_off, format_cpu_fast_in_effect,
        format_cpu_fast_start_line, parse_cpu_fast_master, parse_default_off_bool, parse_opt_mode,
        parse_opt_mode_with_master, parse_switch_mode, parse_switch_mode_with_master,
    };
    use std::ffi::OsStr;

    fn sample_report(master_on: bool) -> CpuFastReport {
        const NAMES: [(&str, &str); 13] = [
            ("XIAOHU_HEAP_PASS_INC_WATCH", "VICTORY_HEAP_PASS_INC_WATCH"),
            ("XIAOHU_HEAP_PASS_MIN_PAR", "VICTORY_HEAP_PASS_MIN_PAR"),
            ("XIAOHU_SKIP_FRESH_STATE_CLEAR", "VICTORY_SKIP_FRESH_STATE_CLEAR"),
            ("XIAOHU_RETIRE_COM_BATCH", "VICTORY_RETIRE_COM_BATCH"),
            ("XIAOHU_BIND_TABLE_PLAN", "VICTORY_BIND_TABLE_PLAN"),
            ("XIAOHU_BIND_REBUILD_FAST", "VICTORY_BIND_REBUILD_FAST"),
            ("XIAOHU_BIND_SETUP_FAST", "VICTORY_BIND_SETUP_FAST"),
            ("XIAOHU_BIND_STAGE_SKIP", "VICTORY_BIND_STAGE_SKIP"),
            ("XIAOHU_FAST_INDIRECT", "VICTORY_FAST_INDIRECT"),
            ("XIAOHU_FAST_PLACED_VIEW", "VICTORY_FAST_PLACED_VIEW"),
            ("XIAOHU_FAST_VIEW_COPY", "VICTORY_FAST_VIEW_COPY"),
            ("XIAOHU_FAST_REFRESH", "VICTORY_FAST_REFRESH"),
            ("XIAOHU_FAST_BARRIERS", "VICTORY_FAST_BARRIERS"),
        ];
        let (mode, source) = if master_on {
            (CpuFastMode::On, CpuSwitchSource::Default)
        } else {
            (CpuFastMode::Off, CpuSwitchSource::MasterOff)
        };
        CpuFastReport {
            master_on,
            switches: NAMES.map(|(name, alias)| CpuFastSwitch {
                name,
                alias,
                mode,
                source,
            }),
        }
    }

    #[test]
    fn opt_mode_defaults_on_and_parses_off_on_and_verify() {
        assert_eq!(parse_opt_mode(None, None), OptMode::On);
        assert_eq!(parse_opt_mode(Some(OsStr::new("")), None), OptMode::On);
        assert_eq!(parse_opt_mode(Some(OsStr::new("  ")), None), OptMode::On);
        assert_eq!(parse_opt_mode(Some(OsStr::new("unknown")), None), OptMode::On);
        for v in ["0", " 0 ", "off", "OFF", "false", "no", "no\r\n"] {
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
    fn opt_mode_defaults_on_and_accepts_alias_and_verify() {
        assert_eq!(parse_opt_mode(None, None), OptMode::On);
        assert_eq!(parse_opt_mode(Some(OsStr::new("0")), Some(OsStr::new("1"))), OptMode::Off);
        assert_eq!(parse_opt_mode(Some(OsStr::new("1")), Some(OsStr::new("0"))), OptMode::On);
        assert_eq!(parse_opt_mode(None, Some(OsStr::new("0"))), OptMode::Off);
        assert_eq!(parse_opt_mode(Some(OsStr::new("")), Some(OsStr::new("0"))), OptMode::Off);
        assert_eq!(parse_opt_mode(None, Some(OsStr::new("1"))), OptMode::On);
        assert_eq!(parse_opt_mode(Some(OsStr::new("verify")), None), OptMode::Verify);
        assert_eq!(parse_opt_mode(None, Some(OsStr::new(" VERIFY "))), OptMode::Verify);
        assert_eq!(parse_opt_mode(Some(OsStr::new("on")), None), OptMode::On);
    }

    #[test]
    fn switch_mode_defaults_on_and_parses_off_on_verify_and_alias() {
        assert_eq!(parse_switch_mode(None, None), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(Some(""), Some("")), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(Some("0"), None), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some(" off "), None), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some("false"), None), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some("no"), None), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some("1"), None), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(Some(" ON "), None), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(Some("verify"), None), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(Some(" VERIFY "), None), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(None, Some("0")), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(None, Some("1")), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(None, Some("verify")), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(Some("0"), Some("1")), (SwitchMode::Off, None));
        assert_eq!(parse_switch_mode(Some("1"), Some("0")), (SwitchMode::On, None));
        assert_eq!(parse_switch_mode(Some("verify"), Some("0")), (SwitchMode::Verify, None));
        assert_eq!(parse_switch_mode(Some("bogus"), None), (SwitchMode::On, Some("bogus")));
    }

    #[test]
    fn cpu_fast_master_defaults_on_and_parses_alias() {
        assert_eq!(parse_cpu_fast_master(None, None), (true, None));
        assert_eq!(parse_cpu_fast_master(Some(""), Some("")), (true, None));
        for v in ["0", " 0 ", "off", "OFF", "false", "no"] {
            assert_eq!(parse_cpu_fast_master(Some(v), None), (false, None), "{v:?}");
            assert_eq!(parse_cpu_fast_master(None, Some(v)), (false, None), "alias {v:?}");
        }
        for v in ["1", " 1 ", "on", "ON", "true", "yes"] {
            assert_eq!(parse_cpu_fast_master(Some(v), None), (true, None), "{v:?}");
            assert_eq!(parse_cpu_fast_master(None, Some(v)), (true, None), "alias {v:?}");
        }
        // Primary overrides alias.
        assert_eq!(parse_cpu_fast_master(Some("0"), Some("1")), (false, None));
        assert_eq!(parse_cpu_fast_master(Some("1"), Some("0")), (true, None));
        assert_eq!(parse_cpu_fast_master(Some(""), Some("0")), (false, None));
        // Unrecognized falls back to default ON and reports the raw token.
        assert_eq!(parse_cpu_fast_master(Some("bogus"), None), (true, Some("bogus")));
    }

    #[test]
    fn master_off_disables_unset_switches_while_individual_switches_always_win() {
        // OptMode parser
        assert_eq!(
            parse_opt_mode_with_master(None, None, true),
            (OptMode::On, CpuSwitchSource::Default, None)
        );
        assert_eq!(
            parse_opt_mode_with_master(None, None, false),
            (OptMode::Off, CpuSwitchSource::MasterOff, None)
        );
        assert_eq!(
            parse_opt_mode_with_master(Some(OsStr::new("")), None, false),
            (OptMode::Off, CpuSwitchSource::MasterOff, None)
        );
        assert_eq!(
            parse_opt_mode_with_master(Some(OsStr::new("1")), None, false),
            (OptMode::On, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_opt_mode_with_master(None, Some(OsStr::new("on")), false),
            (OptMode::On, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_opt_mode_with_master(Some(OsStr::new("verify")), None, false),
            (OptMode::Verify, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_opt_mode_with_master(Some(OsStr::new("0")), None, false),
            (OptMode::Off, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_opt_mode_with_master(Some(OsStr::new("bogus")), None, false),
            (OptMode::Off, CpuSwitchSource::MasterOff, Some("bogus"))
        );

        // SwitchMode parser
        assert_eq!(
            parse_switch_mode_with_master(None, None, true),
            (SwitchMode::On, CpuSwitchSource::Default, None)
        );
        assert_eq!(
            parse_switch_mode_with_master(None, None, false),
            (SwitchMode::Off, CpuSwitchSource::MasterOff, None)
        );
        assert_eq!(
            parse_switch_mode_with_master(Some("  "), None, false),
            (SwitchMode::Off, CpuSwitchSource::MasterOff, None)
        );
        assert_eq!(
            parse_switch_mode_with_master(Some("1"), None, false),
            (SwitchMode::On, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_switch_mode_with_master(None, Some("on"), false),
            (SwitchMode::On, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_switch_mode_with_master(Some("verify"), None, false),
            (SwitchMode::Verify, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_switch_mode_with_master(Some("0"), None, false),
            (SwitchMode::Off, CpuSwitchSource::Switch, None)
        );
        assert_eq!(
            parse_switch_mode_with_master(Some("bogus"), None, false),
            (SwitchMode::Off, CpuSwitchSource::MasterOff, Some("bogus"))
        );
    }

    #[test]
    fn cpu_fast_start_log_and_in_effect_formatting() {
        let def = sample_report(true);
        let start = format_cpu_fast_start_line(&def);
        assert!(!start.contains('\n'));
        assert!(start.starts_with("cpu fast switches (master=on): "));
        assert!(start.contains("XIAOHU_HEAP_PASS_INC_WATCH=on (default)"));
        assert!(start.contains("XIAOHU_FAST_BARRIERS=on (default)"));
        assert_eq!(format_cpu_fast_in_effect(&def), "on (default)");

        let mut with_exc = sample_report(true);
        with_exc.switches[12].mode = CpuFastMode::Off;
        with_exc.switches[12].source = CpuSwitchSource::Switch;
        with_exc.switches[8].mode = CpuFastMode::Verify;
        with_exc.switches[8].source = CpuSwitchSource::Switch;
        assert_eq!(
            format_cpu_fast_in_effect(&with_exc),
            "on (default); exceptions: XIAOHU_FAST_INDIRECT=verify (switch), XIAOHU_FAST_BARRIERS=off (switch)"
        );

        let master_off = sample_report(false);
        let start_off = format_cpu_fast_start_line(&master_off);
        assert!(start_off.starts_with("cpu fast switches (master=off): "));
        assert!(start_off.contains("XIAOHU_FAST_BARRIERS=off (master off)"));
        assert_eq!(format_cpu_fast_in_effect(&master_off), "off (master off)");

        let mut master_off_exc = sample_report(false);
        master_off_exc.switches[12].mode = CpuFastMode::On;
        master_off_exc.switches[12].source = CpuSwitchSource::Switch;
        assert_eq!(
            format_cpu_fast_in_effect(&master_off_exc),
            "off (master off); exceptions: XIAOHU_FAST_BARRIERS=on (switch)"
        );
        assert!(format_cpu_fast_start_line(&master_off_exc).contains("XIAOHU_FAST_BARRIERS=on (switch)"));

        let mut all_verify = sample_report(true);
        for sw in &mut all_verify.switches {
            sw.mode = CpuFastMode::Verify;
            sw.source = CpuSwitchSource::Switch;
        }
        assert_eq!(format_cpu_fast_in_effect(&all_verify), "verify (all 13 by switch)");

        let mut all_off = sample_report(true);
        for sw in &mut all_off.switches {
            sw.mode = CpuFastMode::Off;
            sw.source = CpuSwitchSource::Switch;
        }
        assert_eq!(format_cpu_fast_in_effect(&all_off), "off (all 13 by switch)");
    }

    #[test]
    fn default_off_bool_parses_values_and_alias_precedence() {
        assert_eq!(parse_default_off_bool(None, None), (false, None));
        assert_eq!(parse_default_off_bool(Some(""), Some("")), (false, None));
        assert_eq!(parse_default_off_bool(Some("0"), None), (false, None));
        assert_eq!(parse_default_off_bool(Some(" off "), None), (false, None));
        assert_eq!(parse_default_off_bool(Some("false"), None), (false, None));
        assert_eq!(parse_default_off_bool(Some("no"), None), (false, None));
        assert_eq!(parse_default_off_bool(Some("1"), None), (true, None));
        assert_eq!(parse_default_off_bool(Some(" ON "), None), (true, None));
        assert_eq!(parse_default_off_bool(Some("true"), None), (true, None));
        assert_eq!(parse_default_off_bool(Some("yes"), None), (true, None));
        assert_eq!(parse_default_off_bool(None, Some("1")), (true, None));
        assert_eq!(parse_default_off_bool(Some("0"), Some("1")), (false, None));
        assert_eq!(parse_default_off_bool(Some(""), Some("1")), (true, None));
        assert_eq!(parse_default_off_bool(Some("1"), Some("0")), (true, None));
        assert_eq!(parse_default_off_bool(Some("bogus"), None), (false, Some("bogus")));
    }

    #[test]
    fn default_on_bool_is_on_unless_turned_off() {
        assert!(default_on_bool(None, None, "X"));
        assert!(default_on_bool(Some(""), Some("  "), "X"));
        assert!(default_on_bool(Some("1"), None, "X"));
        assert!(default_on_bool(Some("bogus"), None, "X"));
        assert!(!default_on_bool(Some("0"), None, "X"));
        assert!(!default_on_bool(Some(" off "), None, "X"));
        assert!(!default_on_bool(None, Some("no"), "X"));
        assert!(default_on_bool(Some("1"), Some("0"), "X"));
        assert!(!default_on_bool(Some("0"), Some("1"), "X"));
    }
}
