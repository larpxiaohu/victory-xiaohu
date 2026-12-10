//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`xiaohu run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - what can be placed in the PC's memory instead is placed there
//!   ([`may_place`], asked when a copy is made);
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), which the
//!   title then streams by its own level choice;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's.
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The launch names a budget of the card's memory (`xiaohu run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// Explicitly asked card memory budget in MiB (`--card-budget`), if any.
pub fn asked_budget_mb() -> Option<u64> {
    let b = ASKED.load(Relaxed);
    (b > 0).then_some(b >> 20)
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
}

impl Figures {
    /// What the layer aims to stay under:
    /// - On 12-24 GB cards (`budget >= 7.5 GiB`): the budget less a sixteenth
    ///   of it, at least [`MARGIN_LEAST`] (or `XIAOHU_CARD_MARGIN_MB` if set).
    /// - On small cards (`budget < 7.5 GiB`, i.e. 6-8 GB GPUs): accounts for
    ///   unaccounted DLSS/driver/swapchain overhead (~420-512 MiB) and active
    ///   frame-generation headroom without double-subtracting the two
    ///   (`min(small_card_target, full_minus_fg)`), and never capping an 8 GB
    ///   card to 50%.
    /// - Under shared-GPU (`>= 85%`) or OS-commit (`< 2 GiB`) pressure
    ///   ([`shared_or_commit_tight`]), trims tighten by [`TIGHT_TRIM_EXTRA`].
    pub(crate) fn target(&self) -> u64 {
        target_for_with_large_fg(
            self.budget,
            margin_least(),
            small_card_overhead(),
            fg_headroom_for(crate::dlssfg::generated_each()),
            shared_or_commit_tight(),
            fg_headroom_in_target_override().unwrap_or_else(card12_profile),
        )
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// DXGI local budget threshold below which small-card VRAM planning applies:
/// `7.5 GiB` (`7,680 MiB`), covering 6 GB (~4.8-5.2 GiB DXGI budget) and 8 GB
/// (~6.8-7.4 GiB DXGI budget) GPUs while leaving 12-24 GB GPUs untouched.
const SMALL_CARD_BUDGET: u64 = 7680 << 20;

/// Default unaccounted local VRAM overhead reserved on small cards (`< 7.5 GiB`)
/// for DLSS, D3D12 driver internals, and swapchain buffers (~420-436 MiB
/// measured), overridable via `VICTORY_SMALL_CARD_HEADROOM_MB` /
/// `XIAOHU_SMALL_CARD_HEADROOM_MB` (`0` disables).
const SMALL_CARD_OVERHEAD_DEFAULT_MB: u64 = 512;

/// Extra target tightening applied while [`shared_or_commit_tight`] is active
/// so trims shed kept textures cleanly on 16 GB RAM PCs before `0x8007000E`.
const TIGHT_TRIM_EXTRA: u64 = 256 << 20;

/// Shared GPU memory utilization threshold (`85%` of DXGI `NON_LOCAL` budget)
/// for [`shared_or_commit_tight`].
const SHARED_TIGHT_NUM: u64 = 85;
const SHARED_TIGHT_DEN: u64 = 100;

/// Available OS commit floor (`ullAvailPageFile < 2 GiB`) for
/// [`shared_or_commit_tight`].
const COMMIT_TIGHT_BYTES: u64 = 2 << 30;

/// Cadence for querying `GlobalMemoryStatusEx` inside [`look`].
const PRESSURE_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// Number of DXGI budget readings averaged by [`BudgetSmoother`] so 30-50 MiB
/// driver budget wobbles do not thrash texture trims.
const STEADY_WINDOW: usize = 32;

/// Rolling 32-sample mean smoother for DXGI local memory budgets (ignoring 0
/// samples).
struct BudgetSmoother {
    samples: [u64; STEADY_WINDOW],
    len: usize,
    next: usize,
    sum: u128,
}

impl BudgetSmoother {
    const fn new() -> Self {
        Self {
            samples: [0; STEADY_WINDOW],
            len: 0,
            next: 0,
            sum: 0,
        }
    }

    fn push(&mut self, sample: u64) -> u64 {
        if sample == 0 {
            return if self.len == 0 {
                0
            } else {
                (self.sum / self.len as u128) as u64
            };
        }
        if self.len < STEADY_WINDOW {
            self.samples[self.next] = sample;
            self.sum += u128::from(sample);
            self.len += 1;
            self.next = (self.next + 1) % STEADY_WINDOW;
        } else {
            let oldest = self.samples[self.next];
            self.sum = self.sum - u128::from(oldest) + u128::from(sample);
            self.samples[self.next] = sample;
            self.next = (self.next + 1) % STEADY_WINDOW;
        }
        (self.sum / self.len as u128) as u64
    }
}

/// Configured small-card unaccounted overhead (`VICTORY_SMALL_CARD_HEADROOM_MB`
/// / `XIAOHU_SMALL_CARD_HEADROOM_MB`, default `512 MiB`, `0` turns it off).
fn small_card_overhead() -> u64 {
    static OVERHEAD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *OVERHEAD.get_or_init(|| {
        let raw = std::env::var("VICTORY_SMALL_CARD_HEADROOM_MB")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("XIAOHU_SMALL_CARD_HEADROOM_MB")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        match raw.as_deref().and_then(|v| v.trim().parse::<u64>().ok()) {
            Some(mb) => {
                let bytes = mb.min(2048) << 20;
                tracing::info!(
                    "card memory: small-card headroom {} MB (VICTORY_SMALL_CARD_HEADROOM_MB / XIAOHU_SMALL_CARD_HEADROOM_MB)",
                    bytes >> 20
                );
                bytes
            }
            None => SMALL_CARD_OVERHEAD_DEFAULT_MB << 20,
        }
    })
}

/// Active frame-generation VRAM headroom on small cards: `0` when FG is off,
/// `512 MiB` for 2x FG (`generated_each == 1`), plus `128 MiB` per extra
/// generated frame (capped at `1,024 MiB`).
fn fg_headroom_for(generated_each: u32) -> u64 {
    if generated_each == 0 {
        return 0;
    }
    let extra = u64::from(generated_each.saturating_sub(1)) * (128 << 20);
    ((512 << 20) + extra).min(1024 << 20)
}

/// Lower DXGI local-VRAM budget bound (inclusive, in MiB) for the automatic
/// 12 GB Series X profile: `9,500 MiB` (~9.28 GiB). Covers 12 GB cards even
/// when a browser / second monitor trims Windows' budget down to ~9.5–10.8 GB
/// (e.g. 9,848 MB, 10,017 MB, 10,400 MB, 10,826 MB), while leaving 8 GB
/// (~6.8–7.4 GiB) and 10 GB (~8.5–9.2 GiB) cards to their existing tiers.
pub const CARD12_BUDGET_MIN_MB: u64 = 9_500;

/// Upper DXGI local-VRAM budget bound (inclusive, in MiB) for the automatic
/// 12 GB Series X profile: `13 GiB` (`13,312 MiB`). Covers clean 12 GB cards
/// (~11.0–12.0 GiB DXGI budget) while leaving 16 GB (~14.2–15.4 GiB) and
/// 24 GB (~21–23 GiB) cards completely untouched.
pub const CARD12_BUDGET_MAX_MB: u64 = 13_312;

/// Parses `XIAOHU_CARD12_PROFILE` / `VICTORY_CARD12_PROFILE`:
/// - `0`, `off`, `false`, `no` -> `Some(false)` (force off)
/// - `1`, `on`, `true`, `yes` -> `Some(true)` (force on)
/// - unset / `auto` / other -> `None` (decide automatically by budget & console)
pub fn parse_card12_env(raw: Option<&str>) -> Option<bool> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("0" | "off" | "false" | "no") => Some(false),
        Some("1" | "on" | "true" | "yes") => Some(true),
        _ => None,
    }
}

/// Pure decision for the 12 GB Series X VRAM profile:
/// - Explicit `env_override` (`XIAOHU_CARD12_PROFILE=0|1` / `--no-card-12gb` /
///   `--card-12gb`) always wins.
/// - Otherwise active iff `console == Console::SeriesX` and `budget_bytes` lies
///   in `CARD12_BUDGET_MIN_MB..=CARD12_BUDGET_MAX_MB` (by budget, never by GPU
///   name). Leaves 8 GB, 10 GB, 16+ GB, and Series S untouched.
pub fn decide_card12_profile(
    env_override: Option<bool>,
    console: crate::console::Console,
    budget_bytes: Option<u64>,
) -> bool {
    if let Some(forced) = env_override {
        return forced;
    }
    if console != crate::console::Console::SeriesX {
        return false;
    }
    let Some(bytes) = budget_bytes else {
        return false;
    };
    let mb = bytes >> 20;
    (CARD12_BUDGET_MIN_MB..=CARD12_BUDGET_MAX_MB).contains(&mb)
}

fn card12_env_override() -> Option<bool> {
    let raw = std::env::var("XIAOHU_CARD12_PROFILE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("VICTORY_CARD12_PROFILE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
    parse_card12_env(raw.as_deref())
}

static CARD12_PROFILE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn latch_card12_profile(raw_system_budget: Option<u64>) -> bool {
    *CARD12_PROFILE.get_or_init(|| {
        let env_override = card12_env_override();
        let console = crate::console::current();
        let asked = ASKED.load(Relaxed);
        let effective_budget = match (raw_system_budget, asked) {
            (Some(sys), 0) => Some(sys),
            (Some(sys), cap) => Some(sys.min(cap)),
            (None, 0) => None,
            (None, cap) => Some(cap),
        };
        let on = decide_card12_profile(env_override, console, effective_budget);
        let budget_mb = effective_budget.map_or(0, |b| b >> 20);
        let c_name = match console {
            crate::console::Console::SeriesX => "Series X",
            crate::console::Console::SeriesS => "Series S",
        };
        if on {
            if env_override.is_none() && console == crate::console::Console::SeriesX {
                tracing::info!("12 GB profile: on (budget {budget_mb} MB, Series X)");
            } else {
                tracing::info!("12 GB profile: on (budget {budget_mb} MB, {c_name}, forced)");
            }
        } else if env_override == Some(false)
            && decide_card12_profile(None, console, effective_budget)
        {
            tracing::info!(
                "12 GB profile: off (budget {budget_mb} MB, Series X, XIAOHU_CARD12_PROFILE=0)"
            );
        } else if console == crate::console::Console::SeriesS
            && (CARD12_BUDGET_MIN_MB..=CARD12_BUDGET_MAX_MB).contains(&budget_mb)
        {
            tracing::info!("12 GB profile: off (budget {budget_mb} MB, Series S)");
        } else if asked > 0
            && raw_system_budget
                .is_some_and(|sys| (CARD12_BUDGET_MIN_MB..=CARD12_BUDGET_MAX_MB).contains(&(sys >> 20)))
        {
            tracing::info!("12 GB profile: off (budget {budget_mb} MB, {c_name}, --card-budget)");
        }
        on
    })
}

/// Latches the 12 GB Series X profile decision once right after the D3D12 host
/// initializes, using the live DXGI local budget (capped by `--card-budget`).
pub(crate) fn init_card12_profile(raw_system_budget: Option<u64>) -> bool {
    latch_card12_profile(raw_system_budget)
}

/// Whether the 12 GB Series X VRAM profile is active for this run (one latched
/// decision, logged once).
pub(crate) fn card12_profile() -> bool {
    if let Some(&on) = CARD12_PROFILE.get() {
        return on;
    }
    let env_override = card12_env_override();
    if env_override.is_some() || crate::console::current() != crate::console::Console::SeriesX {
        return latch_card12_profile(figures().map(|f| f.system));
    }
    if let Some(f) = figures() {
        return latch_card12_profile(Some(f.system));
    }
    false
}

/// Optional override (`XIAOHU_FG_HEADROOM_IN_TARGET=1|0`): whether to subtract
/// active FG headroom in [`Figures::target`] on `>= 7.5 GiB` budgets (defaults
/// to [`card12_profile`] when unset).
fn fg_headroom_in_target_override() -> Option<bool> {
    static ENABLED: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let raw = std::env::var("XIAOHU_FG_HEADROOM_IN_TARGET")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let parsed = match raw.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("1" | "on" | "true") => Some(true),
            Some("0" | "off" | "false") => Some(false),
            _ => None,
        };
        if let Some(on) = parsed {
            tracing::info!(
                on,
                "card memory: frame-generation headroom in target (XIAOHU_FG_HEADROOM_IN_TARGET)"
            );
        }
        parsed
    })
}

/// Optional override (`XIAOHU_PLACE_LIMIT_PCT`, 0..=100) for the copy-placement
/// ceiling percentage of budget in [`may_place`].
fn place_limit_pct_override() -> Option<u64> {
    static PCT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *PCT.get_or_init(|| {
        let pct = std::env::var("XIAOHU_PLACE_LIMIT_PCT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())?;
        let clamped = pct.min(100);
        tracing::info!("card memory: copy-placement ceiling {clamped}% of budget (XIAOHU_PLACE_LIMIT_PCT)");
        Some(clamped)
    })
}

/// Pure target calculation for a smoothed DXGI budget `budget`:
/// - `budget >= 7.5 GiB` (12-24 GB cards): unchanged `budget - max(budget/16, margin_floor)`
///   (unless `fg_in_large` is set, which also reserves `fg_headroom`).
/// - `budget < 7.5 GiB` (6-8 GB cards): `min(small_card_target, full_minus_fg)`
///   so unaccounted DLSS/driver/swapchain overhead and FG headroom are never
///   double-subtracted, and an 8 GB card is never capped to 50%.
/// - When `tight` is true (shared GPU `>= 85%` or OS commit `< 2 GiB`), trims
///   tighten by [`TIGHT_TRIM_EXTRA`].
fn target_for_with_large_fg(
    budget: u64,
    margin_floor: u64,
    small_overhead: u64,
    fg_headroom: u64,
    tight: bool,
    fg_in_large: bool,
) -> u64 {
    if budget == 0 {
        return 0;
    }
    let base_margin = (budget / 16).max(margin_floor);
    let full = budget.saturating_sub(base_margin);
    let target = if budget < SMALL_CARD_BUDGET {
        let small_card_target = if small_overhead > 0 {
            budget.saturating_sub(small_overhead).min(full)
        } else {
            full
        };
        let combined = if fg_headroom > 0 {
            let full_minus_fg = full.saturating_sub(fg_headroom);
            small_card_target.min(full_minus_fg)
        } else {
            small_card_target
        };
        let floor = (budget / 2).max(1024 << 20).min(budget);
        combined.max(floor)
    } else if fg_in_large && fg_headroom > 0 {
        let floor = (budget / 2).max(1024 << 20).min(budget);
        full.saturating_sub(fg_headroom).max(floor)
    } else {
        full
    };
    if tight {
        let floor = (budget / 2).min(target);
        target.saturating_sub(TIGHT_TRIM_EXTRA).max(floor)
    } else {
        target
    }
}

#[cfg(test)]
fn target_for(
    budget: u64,
    margin_floor: u64,
    small_overhead: u64,
    fg_headroom: u64,
    tight: bool,
) -> u64 {
    target_for_with_large_fg(budget, margin_floor, small_overhead, fg_headroom, tight, false)
}

/// Pure copy-placement ceiling for [`may_place`]:
/// - On 12-24 GB cards without shared/commit pressure: unchanged `budget * 8 / 10`.
/// - On small cards (`< 7.5 GiB`) or under shared/commit pressure: respects
///   [`target_for`] and active FG headroom minus `reserve()`, preventing host
///   copies from crowding out streamed textures and frame generation.
fn place_limit_for_with_card12(
    f: Figures,
    margin_floor: u64,
    small_overhead: u64,
    fg_headroom: u64,
    tight: bool,
    card12: bool,
) -> u64 {
    if f.budget < SMALL_CARD_BUDGET || tight || card12 {
        let target = target_for_with_large_fg(
            f.budget,
            margin_floor,
            small_overhead,
            fg_headroom,
            tight,
            card12,
        );
        (target / 10 * 8).min(target.saturating_sub(f.reserve()))
    } else {
        f.budget / 10 * 8
    }
}

#[cfg(test)]
fn place_limit_for(
    f: Figures,
    margin_floor: u64,
    small_overhead: u64,
    fg_headroom: u64,
    tight: bool,
) -> u64 {
    place_limit_for_with_card12(f, margin_floor, small_overhead, fg_headroom, tight, false)
}

/// Pure pressure predicate: true when DXGI `NON_LOCAL` shared GPU usage is at
/// least 85% of `shared_budget`, OR available OS commit (`ullAvailPageFile`)
/// drops below `2 GiB`.
fn is_shared_or_commit_tight(
    shared_budget: u64,
    shared_used: u64,
    avail_page_file: Option<u64>,
) -> bool {
    let shared_tight = shared_budget > 0
        && u128::from(shared_used) * u128::from(SHARED_TIGHT_DEN)
            >= u128::from(shared_budget) * u128::from(SHARED_TIGHT_NUM);
    let commit_tight = avail_page_file.is_some_and(|avail| avail < COMMIT_TIGHT_BYTES);
    shared_tight || commit_tight
}

fn query_avail_page_file() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: zero-initialized Win32 struct with `dwLength` set.
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid sized `MEMORYSTATUSEX` output pointer.
    (unsafe { GlobalMemoryStatusEx(&mut ms) } != 0).then_some(ms.ullAvailPageFile)
}

/// Cached shared-GPU / OS-commit pressure signal updated at low cadence in
/// [`look`], readable lock-free from [`Figures::target`] and trim paths.
static TIGHT: AtomicBool = AtomicBool::new(false);

/// Whether DXGI shared GPU memory (`>= 85%` of budget) or Windows OS commit
/// headroom (`ullAvailPageFile < 2 GiB`) is currently tight.
pub(crate) fn shared_or_commit_tight() -> bool {
    TIGHT.load(Relaxed)
}

/// The least margin between the budget and the target: 256 MiB by default
/// (larger cards scale automatically via `budget / 16` in [`Figures::target`],
/// while <= 12 GiB cards keep extra texture residency before eviction).
const MARGIN_LEAST: u64 = 256 << 20;

/// Configured margin floor (`XIAOHU_CARD_MARGIN_MB`, default [`MARGIN_LEAST`]).
fn margin_least() -> u64 {
    static MARGIN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MARGIN.get_or_init(|| {
        match std::env::var("XIAOHU_CARD_MARGIN_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            Some(mb) => {
                let bytes = mb.min(4096) << 20;
                tracing::info!("card memory: margin floor {} MB (XIAOHU_CARD_MARGIN_MB)", bytes >> 20);
                bytes
            }
            None => MARGIN_LEAST,
        }
    })
}
/// The bounds of [`Figures::reserve`].
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1 << 30;

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The last look at the system: the frame and the time of it, what it
/// gave, the rolling budget smoother, low-cadence OS commit cache, and the
/// bytes of the streamed textures' heaps then.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    heaps: u64,
    smoother: BudgetSmoother,
    avail_page_file: Option<u64>,
    pressure_checked: Option<Instant>,
}

static LOOK: Mutex<Look> = Mutex::new(Look {
    frame: 0,
    at: None,
    figures: None,
    heaps: 0,
    smoother: BudgetSmoother::new(),
    avail_page_file: None,
    pressure_checked: None,
});

/// The figures of this frame and the streamed textures' heaps' bytes at the
/// look that gave them; the system is asked at the first call of a frame
/// (and after [`HELD`] where none begins). `None`: the system reports none,
/// or no host is made yet (the frame line's telemetry asks too, and must
/// not make one).
fn look() -> (Option<Figures>, u64) {
    // Before the look is kept: a later caller with a host gets its own.
    let Some(host) = crate::host::host_if_initialized() else {
        return (None, 0);
    };
    let frame = crate::frame::current();
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
        return (l.figures, l.heaps);
    }
    let _zone = xiaohu_tracy::zone!("cardmem: look");
    let asked = ASKED.load(Relaxed);
    let now = Instant::now();
    if l.pressure_checked
        .is_none_or(|at| now.saturating_duration_since(at) >= PRESSURE_CHECK_INTERVAL)
    {
        l.avail_page_file = query_avail_page_file();
        l.pressure_checked = Some(now);
    }
    let raw = host.video_memory();
    crate::pager::sample_local_budget(raw);
    let (shared_budget, shared_used) = match raw {
        Some([raw_system, used, sb, su]) => {
            let system = l.smoother.push(raw_system);
            l.figures = Some(Figures {
                budget: if asked == 0 { system } else { system.min(asked) },
                system,
                used,
            });
            (sb, su)
        }
        None => {
            l.figures = None;
            (0, 0)
        }
    };
    let tight = is_shared_or_commit_tight(shared_budget, shared_used, l.avail_page_file);
    let was_tight = TIGHT.swap(tight, Relaxed);
    if tight && !was_tight {
        tracing::warn!(
            shared_used_mb = shared_used >> 20,
            shared_budget_mb = shared_budget >> 20,
            avail_commit_mb = l.avail_page_file.unwrap_or(0) >> 20,
            "card memory: shared GPU or OS commit tight; tightening VRAM trims before 0x8007000E"
        );
    } else if !tight && was_tight {
        tracing::info!(
            shared_used_mb = shared_used >> 20,
            shared_budget_mb = shared_budget >> 20,
            avail_commit_mb = l.avail_page_file.unwrap_or(0) >> 20,
            "card memory: shared GPU and OS commit pressure cleared"
        );
    }
    l.heaps = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    PLACED_SINCE.store(0, Relaxed);
    (l.frame, l.at) = (frame, Some(now));
    add(LOOKS, 1);
    if l.figures.is_some_and(|f| f.used > f.target()) {
        add(LOOKS_OVER, 1);
    }
    (l.figures, l.heaps)
}

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// Last available sample for logging. Calling look here could refresh the
/// budget and reset the allocation counters just to produce a report.
pub(crate) fn last_figures() -> Option<Figures> {
    LOOK.try_lock().ok()?.figures
}

/// The texture detail the player asked for (`xiaohu_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/xiaohu` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    let levels = levels.min(MOST_TEXTURE_DROP);
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        xiaohu_core::i18n::text("status.texture_drop_inactive").to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: the use, with
/// what those heaps grew by since the frame's look, stays at or under the
/// target. With no figures, they may.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let (Some(f), at_look) = look() else { return true };
    let grown = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps.saturating_sub(at_look));
    f.used + grown + bytes <= f.target()
}

/// Whether a copy of title memory of `bytes` may be made in the card's
/// memory instead of the PC's (`crate::shadow`): on 12-24 GB cards stays
/// under four fifths of the budget; on small cards (`< 7.5 GiB`) or under
/// shared-GPU/commit pressure, respects [`Figures::target`] and active FG
/// headroom. With no figures, it may. What was allowed since the frame's look
/// is counted with the use: a load makes many copies between two looks.
pub(crate) fn may_place(bytes: u64) -> bool {
    let Some(f) = figures() else { return true };
    let limit = match place_limit_pct_override() {
        Some(pct) => (u128::from(f.budget) * u128::from(pct) / 100) as u64,
        None => place_limit_for_with_card12(
            f,
            margin_least(),
            small_card_overhead(),
            fg_headroom_for(crate::dlssfg::generated_each()),
            shared_or_commit_tight(),
            card12_profile(),
        ),
    };
    let may = f
        .used
        .saturating_add(PLACED_SINCE.load(Relaxed))
        .saturating_add(bytes)
        <= limit;
    if may {
        PLACED_SINCE.fetch_add(bytes, Relaxed);
    }
    may
}

/// Whether the host copies of the title's alias pool share memory as the
/// title's resources share pages (`crate::poolheap`): on a card whose
/// budget is under [`SHARE_UNDER`]. Sharing saves memory and nothing else,
/// so a card with room keeps a host copy of its own for each resource.
/// `VICTORY_ALIAS_SHARE=1`/`0` or `XIAOHU_ALIAS_SHARE=1`/`0` overrides it
/// for the run, whatever the card.
pub(crate) fn share_pool() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> = std::sync::LazyLock::new(|| {
        let raw = std::env::var("VICTORY_ALIAS_SHARE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("XIAOHU_ALIAS_SHARE")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        match raw.as_deref().map(str::trim) {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        }
    });
    // By the first figures there are, and then for the run: the budget
    // moves while the title runs, and a pool laid out is not taken apart.
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| {
        if card12_profile() {
            return true;
        }
        match BY_BUDGET.get() {
            Some(&share) => share,
            None => figures().is_some_and(|f| *BY_BUDGET.get_or_init(|| f.budget < SHARE_UNDER)),
        }
    })
}

/// The budget under which the alias pool's host copies share memory
/// ([`share_pool`]): covers 6 / 8 / 10 / 12 GB cards (< 12 GiB DXGI budget,
/// including 12 GB cards in Series S mode where the 12 GB Series X profile is
/// off), while leaving 16 GB (~14.2-15.4 GiB) and 24 GB (~21-23 GiB) cards
/// untouched.
const SHARE_UNDER: u64 = 12 << 30;

/// The bytes [`may_place`] allowed since the last look at the system.
static PLACED_SINCE: AtomicU64 = AtomicU64::new(0);

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed on 4 KiB, and the bytes
/// that took less than the default alignment would have
/// (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all]| {
        format!(
            "; the streamed textures' heaps: {blocks} of {} MB, {} MB in heaps of one texture",
            mb(pooled.checked_div(blocks).unwrap_or(0)),
            mb(all.saturating_sub(pooled))
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} on 4 KiB, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        if f.budget < f.system { " (--card-budget)" } else { "" },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    #[test]
    fn share_under_protects_up_to_12gb_and_avoids_16gb_plus() {
        assert_eq!(SHARE_UNDER, 12 * GIB);
        // 6 GB / 8 GB / 10 GB / 12 GB DXGI budgets (< 12 GiB) share the alias pool.
        assert!(5 * GIB < SHARE_UNDER);
        assert!(7 * GIB < SHARE_UNDER);
        assert!(9 * GIB < SHARE_UNDER);
        assert!(11_242 * MIB < SHARE_UNDER);
        assert!(11_349 * MIB < SHARE_UNDER);
        // 16 GB / 24 GB DXGI budgets (>= 12 GiB) skip sharing overhead.
        assert!(!(14_500 * MIB < SHARE_UNDER));
        assert!(!(15 * GIB < SHARE_UNDER));
        assert!(!(22 * GIB < SHARE_UNDER));
    }

    #[test]
    fn budget_smoother_averages_32_samples_and_ignores_zeros() {
        let mut s = BudgetSmoother::new();
        assert_eq!(s.push(0), 0);
        // 40 MiB driver wobble between 5120 and 5080 MiB averages cleanly.
        assert_eq!(s.push(5120 * MIB), 5120 * MIB);
        assert_eq!(s.push(5080 * MIB), 5100 * MIB);
        // Transient 0 reading does not drag down the rolling mean.
        assert_eq!(s.push(0), 5100 * MIB);

        // Fill full 32-sample window with 5000 MiB, then feed 32 samples of 5064 MiB.
        let mut s2 = BudgetSmoother::new();
        for _ in 0..STEADY_WINDOW {
            assert_eq!(s2.push(5000 * MIB), 5000 * MIB);
        }
        // Single 32 MiB drop barely moves the 32-sample mean (by 1 MiB, not 32 MiB).
        assert_eq!(s2.push(4968 * MIB), 4999 * MIB);
        // After 32 samples at 5064 MiB, the old samples have rolled out completely.
        let mut last = 0;
        for _ in 0..STEADY_WINDOW {
            last = s2.push(5064 * MIB);
        }
        assert_eq!(last, 5064 * MIB);
    }

    #[test]
    fn small_card_targets_do_not_double_subtract_fg_and_leave_12gb_24gb_untouched() {
        let margin = MARGIN_LEAST;
        let overhead = SMALL_CARD_OVERHEAD_DEFAULT_MB * MIB;
        let fg_2x = fg_headroom_for(1);
        assert_eq!(fg_headroom_for(0), 0);
        assert_eq!(fg_2x, 512 * MIB);

        // 12 GB (~11,000 MiB budget) and 24 GB (~23,000 MiB budget): 100% untouched, FG off or on.
        let b12 = 11_000 * MIB;
        let expected_12 = b12 - (b12 / 16).max(margin);
        assert_eq!(target_for(b12, margin, overhead, 0, false), expected_12);
        assert_eq!(target_for(b12, margin, overhead, fg_2x, false), expected_12);

        let b24 = 23_000 * MIB;
        let expected_24 = b24 - (b24 / 16).max(margin);
        assert_eq!(target_for(b24, margin, overhead, 0, false), expected_24);
        assert_eq!(target_for(b24, margin, overhead, fg_2x, false), expected_24);

        // 6 GB (~5,116 MiB DXGI budget): accounts for ~420-512 MiB DLSS/driver/swapchain overhead.
        let b6 = 5_116 * MIB;
        let full_6 = b6 - (b6 / 16).max(margin);
        let t6_off = target_for(b6, margin, overhead, 0, false);
        assert_eq!(t6_off, b6 - overhead);
        assert!(b6 - t6_off >= 420 * MIB, "6 GB card must leave >= 420 MiB unaccounted headroom");

        // 6 GB with FG on: min(small_card_target, full - fg), NOT (small_card_target - fg)!
        let t6_fg = target_for(b6, margin, overhead, fg_2x, false);
        assert_eq!(t6_fg, (b6 - overhead).min(full_6 - fg_2x));
        assert!(t6_fg > t6_off - fg_2x, "FG headroom must not double-subtract small-card overhead");

        // Large custom small-card overhead + FG on: still takes min, never double-subtracts.
        let big_oh = 1024 * MIB;
        assert_eq!(target_for(b6, margin, big_oh, fg_2x, false), b6 - big_oh);

        // 8 GB (~7,200 MiB DXGI budget): leaves 512 MiB overhead, NEVER capped to 50% (3,600 MiB).
        let b8 = 7_200 * MIB;
        let full_8 = b8 - (b8 / 16).max(margin);
        let t8_off = target_for(b8, margin, overhead, 0, false);
        assert_eq!(t8_off, b8 - overhead);
        assert!(t8_off > b8 * 85 / 100, "8 GB card must never be capped near 50%");

        let t8_fg = target_for(b8, margin, overhead, fg_2x, false);
        assert_eq!(t8_fg, (b8 - overhead).min(full_8 - fg_2x));
        assert!(t8_fg > b8 * 80 / 100);

        // Tight shared/commit pressure lowers target cleanly by TIGHT_TRIM_EXTRA.
        assert_eq!(target_for(b6, margin, overhead, 0, true), t6_off - TIGHT_TRIM_EXTRA);
    }

    #[test]
    fn may_place_and_shared_commit_pressure_signal() {
        let margin = MARGIN_LEAST;
        let overhead = SMALL_CARD_OVERHEAD_DEFAULT_MB * MIB;
        let fg_2x = fg_headroom_for(1);

        // 12 GB & 24 GB stay at classic 80% ceiling when not tight.
        let f12 = Figures { budget: 11_000 * MIB, system: 11_000 * MIB, used: 0 };
        assert_eq!(place_limit_for(f12, margin, overhead, 0, false), f12.budget / 10 * 8);
        assert_eq!(place_limit_for(f12, margin, overhead, fg_2x, false), f12.budget / 10 * 8);

        // 6 GB & 8 GB respect target() and tighten further when FG or shared/commit pressure is active.
        let f6 = Figures { budget: 5_116 * MIB, system: 5_116 * MIB, used: 0 };
        let lim6_off = place_limit_for(f6, margin, overhead, 0, false);
        let lim6_fg = place_limit_for(f6, margin, overhead, fg_2x, false);
        let lim6_tight = place_limit_for(f6, margin, overhead, 0, true);
        assert!(lim6_off < f6.budget / 10 * 8);
        assert!(lim6_fg < lim6_off);
        assert!(lim6_tight < lim6_off);

        // Shared >= 85% or OS commit < 2 GiB triggers pressure signal.
        let shared_budget = 8_000 * MIB;
        assert!(!is_shared_or_commit_tight(shared_budget, shared_budget * 84 / 100, Some(4 * GIB)));
        assert!(is_shared_or_commit_tight(shared_budget, shared_budget * 85 / 100, Some(4 * GIB)));
        assert!(is_shared_or_commit_tight(shared_budget, 0, Some(2 * GIB - 1)));
        assert!(!is_shared_or_commit_tight(shared_budget, 0, Some(2 * GIB)));
        assert!(!is_shared_or_commit_tight(0, 0, None));
    }

    #[test]
    fn card12_profile_decision_respects_budget_console_and_overrides() {
        use crate::console::Console;

        // 8 GB and 10 GB DXGI budgets stay on their own tiers, never triggering 12 GB profile.
        assert!(!decide_card12_profile(None, Console::SeriesX, Some(7_200 * MIB)));
        assert!(!decide_card12_profile(None, Console::SeriesX, Some(9_000 * MIB)));
        assert!(!decide_card12_profile(None, Console::SeriesX, Some(9_499 * MIB)));

        // 12 GB DXGI budgets (browser load 9,500-10,826 MB through clean 11,242-13,312 MB) on Series X turn ON.
        assert!(decide_card12_profile(None, Console::SeriesX, Some(9_500 * MIB)));
        assert!(decide_card12_profile(None, Console::SeriesX, Some(10_017 * MIB)));
        assert!(decide_card12_profile(None, Console::SeriesX, Some(10_400 * MIB)));
        assert!(decide_card12_profile(None, Console::SeriesX, Some(10_826 * MIB)));
        assert!(decide_card12_profile(None, Console::SeriesX, Some(11_242 * MIB)));
        assert!(decide_card12_profile(None, Console::SeriesX, Some(13_312 * MIB)));

        // 16 GB and 24 GB DXGI budgets (> 13 GiB) get nothing.
        assert!(!decide_card12_profile(None, Console::SeriesX, Some(13_313 * MIB)));
        assert!(!decide_card12_profile(None, Console::SeriesX, Some(14_800 * MIB)));
        assert!(!decide_card12_profile(None, Console::SeriesX, Some(22_500 * MIB)));

        // Series S stays untouched even on a 12 GB card.
        assert!(!decide_card12_profile(None, Console::SeriesS, Some(10_826 * MIB)));
        assert!(!decide_card12_profile(None, Console::SeriesS, Some(11_242 * MIB)));

        // Unknown budget stays off.
        assert!(!decide_card12_profile(None, Console::SeriesX, None));

        // Explicit off/on overrides always win.
        assert!(!decide_card12_profile(Some(false), Console::SeriesX, Some(10_400 * MIB)));
        assert!(decide_card12_profile(Some(true), Console::SeriesX, Some(15_000 * MIB)));
        assert!(decide_card12_profile(Some(true), Console::SeriesS, Some(10_400 * MIB)));

        // Env parser handles 0/off/false/no and 1/on/true/yes cleanly.
        for off in ["0", "off", "false", "no", " OFF "] {
            assert_eq!(parse_card12_env(Some(off)), Some(false));
        }
        for on in ["1", "on", "true", "yes", " ON "] {
            assert_eq!(parse_card12_env(Some(on)), Some(true));
        }
        for auto in [None, Some(""), Some("auto"), Some("other")] {
            assert_eq!(parse_card12_env(auto), None);
        }

        // Under 12 GB profile with 2x FG on a 10,400 MiB budget, target reserves FG headroom (~9,238 MiB, < 95%).
        let b10400 = 10_400 * MIB;
        let fg_2x = fg_headroom_for(1);
        let t_off = target_for_with_large_fg(b10400, MARGIN_LEAST, SMALL_CARD_OVERHEAD_DEFAULT_MB * MIB, fg_2x, false, false);
        let t_on = target_for_with_large_fg(b10400, MARGIN_LEAST, SMALL_CARD_OVERHEAD_DEFAULT_MB * MIB, fg_2x, false, true);
        assert_eq!(t_on, t_off - fg_2x);
        assert!(t_on < b10400 * 95 / 100);
        let f10400 = Figures { budget: b10400, system: 11_242 * MIB, used: 0 };
        let pl_off = place_limit_for_with_card12(f10400, MARGIN_LEAST, SMALL_CARD_OVERHEAD_DEFAULT_MB * MIB, fg_2x, false, false);
        let pl_on = place_limit_for_with_card12(f10400, MARGIN_LEAST, SMALL_CARD_OVERHEAD_DEFAULT_MB * MIB, fg_2x, false, true);
        assert!(pl_on < pl_off);
    }
}
