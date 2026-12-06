//! Xiaohu v3.0 Corner Performance Overlay ([`super::show_in_corner`]).
//!
//! Two modes share the top-left corner:
//! 1. **Compact 1 Hz FPS + FG Pill** (default ON unless `VICTORY_FPS_LINE=0` /
//!    `XIAOHU_FPS_LINE=0`): lock-free frame counter on the hot path, refreshed
//!    strictly once per second (`1 Hz`), copied via direct `CopyTextureRegion`
//!    (`0.000 ms` GPU cost while the settings menu is closed).
//! 2. **Full Xiaohu Performance Panel** (toggled with F9 or the settings menu,
//!    or started open with `XIAOHU_PERF_OVERLAY=1` / `VICTORY_PANEL=1`): live
//!    FPS & FG rate, frame-time graph, 1% / 0.1% lows, GPU busy %, RAM, VRAM
//!    pool breakdown, and pipeline compilation counts, refreshed at 4 Hz.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Toggles of the full stats panel so far, odd while it shows; [`UNREAD`]
/// until the environment was read.
static TOGGLES: AtomicU32 = AtomicU32::new(UNREAD);
const UNREAD: u32 = u32::MAX;

fn env_truthy(name: &str) -> Option<bool> {
    let v = std::env::var(name).ok()?;
    Some(!matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false" | "off" | "no"))
}

/// [`TOGGLES`], read from `XIAOHU_PERF_OVERLAY` or `VICTORY_PANEL` the first time.
fn toggles() -> u32 {
    let t = TOGGLES.load(Ordering::Acquire);
    if t != UNREAD {
        return t;
    }
    let on = env_truthy("XIAOHU_PERF_OVERLAY")
        .or_else(|| env_truthy("VICTORY_PANEL"))
        .unwrap_or(false);
    let _ = TOGGLES.compare_exchange(UNREAD, u32::from(on), Ordering::AcqRel, Ordering::Acquire);
    TOGGLES.load(Ordering::Acquire)
}

fn pill_flag() -> &'static AtomicBool {
    static PILL_ON: OnceLock<AtomicBool> = OnceLock::new();
    PILL_ON.get_or_init(|| {
        // Default ON matching Xiaohu v2.3.1 (`VICTORY_FPS_LINE=0` disables it).
        let on = env_truthy("VICTORY_FPS_LINE")
            .or_else(|| env_truthy("XIAOHU_FPS_LINE"))
            .or_else(|| env_truthy("XIAOHU_FPS_LINE"))
            .unwrap_or(true);
        AtomicBool::new(on)
    })
}

/// Whether the compact 1 Hz corner FPS + FG pill is enabled.
pub fn pill_enabled() -> bool {
    pill_flag().load(Ordering::Acquire)
}

/// Enables or disables the compact 1 Hz corner FPS + FG pill at once.
pub fn set_pill_enabled(on: bool) {
    let was = pill_flag().swap(on, Ordering::AcqRel);
    if was == on {
        return;
    }
    let _sampler = sampler::lock();
    if toggles() % 2 == 0 {
        if !on {
            super::hide_corner();
        } else {
            sampler::reset_pill();
        }
    }
}

/// Whether the full performance stats panel (F9) is currently shown.
pub fn stats_open() -> bool {
    toggles() % 2 == 1
}

/// Shows or hides the full performance stats panel at once.
pub fn set_stats_open(on: bool) {
    toggles();
    let _sampler = sampler::lock();
    let cur = TOGGLES.load(Ordering::Acquire);
    if (cur % 2 == 1) == on {
        return;
    }
    TOGGLES.fetch_add(1, Ordering::AcqRel);
    if !on {
        if !pill_enabled() {
            super::hide_corner();
        } else {
            sampler::reset_pill();
        }
    }
}

/// Toggles the full performance stats panel (F9).
pub fn toggle() {
    set_stats_open(!stats_open());
}

/// Swap chain presents so far, on either path (the title's frames, and
/// frame generation's own with them).
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// A swap chain present was made.
pub(crate) fn presented() {
    PRESENTS.fetch_add(1, Ordering::Relaxed);
}

/// The frame line's figures of its last second, as f32 bits (NaN before
/// the first): the card's busy share in percent, and the megabytes of title
/// memory a frame copied.
static BUSY: AtomicU32 = AtomicU32::new(u32::MAX);
static COPIED: AtomicU32 = AtomicU32::new(u32::MAX);

/// The frame line's figures of the second just counted (`host`'s meter).
pub(crate) fn second(busy_percent: f64, copied_mb: f64) {
    BUSY.store((busy_percent as f32).to_bits(), Ordering::Relaxed);
    COPIED.store((copied_mb as f32).to_bits(), Ordering::Relaxed);
}

pub(crate) use sampler::frame;

mod sampler {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant};

    use super::super::{Band, Panel, Row, Span, Tone};
    use super::{BUSY, COPIED, PRESENTS, TOGGLES, pill_enabled, toggles};
    use crate::hostmem::{Place, Pool};

    /// The full stats panel's width in characters.
    const COLUMNS: u16 = 30;
    const GRAPH: usize = COLUMNS as usize * 4;
    /// Full telemetry panel refresh interval (4 Hz).
    const REFRESH: Duration = Duration::from_millis(250);
    /// Compact corner FPS + FG pill refresh interval (strictly 1 Hz).
    const PILL_REFRESH_MS: u64 = 1000;
    const RATE_OVER_MS: f32 = 1000.0;
    const LOWS_OVER_MS: f32 = 60_000.0;
    const LOWS_LEAST: usize = 100;
    const PRESENT_SAMPLES: usize = 5;

    fn epoch() -> Instant {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        *EPOCH.get_or_init(Instant::now)
    }

    // Lock-free 1 Hz pill counters: 59 out of 60 frames never touch a mutex.
    static PILL_FRAMES: AtomicU64 = AtomicU64::new(0);
    static PILL_LAST_MS: AtomicU64 = AtomicU64::new(0);
    static PILL_LAST_PRESENTS: AtomicU64 = AtomicU64::new(0);

    pub(super) fn reset_pill() {
        PILL_FRAMES.store(0, Ordering::Relaxed);
        PILL_LAST_MS.store(0, Ordering::Relaxed);
        PILL_LAST_PRESENTS.store(PRESENTS.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Builds the sleek Xiaohu 1 Hz corner FPS + FG pill panel.
    fn pill_panel(fps: f64, fg_fps: Option<f64>) -> Panel {
        let fps_val = format!("{fps:.1}");
        let mut spans = vec![
            span(0, "FPS:", Tone::Dim),
            span(5, fps_val.clone(), Tone::Heading),
        ];
        let mut col = 5 + fps_val.len() as u16;
        if let Some(fg) = fg_fps {
            col += 3; // vertical separator gap drawn by Band::Pill before "FG:"
            let fg_val = format!("{fg:.1}");
            spans.push(span(col, "FG:", Tone::Rgb([246, 174, 42])));
            col += 4;
            spans.push(span(col, fg_val.clone(), Tone::Rgb([255, 214, 88])));
            col += fg_val.len() as u16;
        }
        Panel {
            columns: col.max(10),
            rows: vec![Row { band: Band::Pill, spans }],
        }
    }

    /// What the full stats panel is made from, kept while it shows.
    pub(super) struct Sampler {
        toggles: u32,
        last: Instant,
        times: VecDeque<f32>,
        minute: VecDeque<f32>,
        minute_ms: f32,
        refreshed: Option<Instant>,
        presents: VecDeque<(Instant, u64)>,
    }

    static SAMPLER: Mutex<Option<Sampler>> = Mutex::new(None);

    pub(super) fn lock() -> MutexGuard<'static, Option<Sampler>> {
        SAMPLER.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One of the title's frames reached the host's present.
    pub(crate) fn frame() {
        let full_on = toggles() % 2 == 1;
        if !full_on {
            if !pill_enabled() {
                return;
            }
            // Fast 1 Hz corner FPS + FG pill path (lock-free until 1 s elapses).
            let now_ms = epoch().elapsed().as_millis() as u64;
            let frames = PILL_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
            let last_ms = PILL_LAST_MS.load(Ordering::Relaxed);
            if last_ms == 0 {
                let _ = PILL_LAST_MS.compare_exchange(0, now_ms.max(1), Ordering::AcqRel, Ordering::Relaxed);
                PILL_LAST_PRESENTS.store(PRESENTS.load(Ordering::Relaxed), Ordering::Relaxed);
                PILL_FRAMES.store(0, Ordering::Relaxed);
                return;
            }
            let elapsed_ms = now_ms.saturating_sub(last_ms);
            if elapsed_ms < PILL_REFRESH_MS {
                return;
            }
            if PILL_LAST_MS
                .compare_exchange(last_ms, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
            {
                return;
            }
            let _held = lock();
            if TOGGLES.load(Ordering::Acquire) % 2 == 1 || !pill_enabled() {
                return;
            }
            let counted = PILL_FRAMES.swap(0, Ordering::Relaxed).max(frames);
            let dt = elapsed_ms as f64 / 1000.0;
            let fps = counted as f64 / dt;
            let now_presents = PRESENTS.load(Ordering::Relaxed);
            let prev_presents = PILL_LAST_PRESENTS.swap(now_presents, Ordering::Relaxed);
            let each = crate::dlssfg::generated_each();
            let fg_fps = if each > 0 {
                let dp = now_presents.saturating_sub(prev_presents);
                let shown = if dp > 0 { dp as f64 / dt } else { fps * f64::from(each + 1) };
                Some(shown)
            } else {
                None
            };
            super::super::show_in_corner(pill_panel(fps, fg_fps));
            return;
        }

        let mut held = lock();
        let t = TOGGLES.load(Ordering::Acquire);
        if t % 2 == 0 {
            return;
        }
        let now = Instant::now();
        if held.as_ref().is_none_or(|s| s.toggles != t) {
            *held = Some(Sampler {
                toggles: t,
                last: now,
                times: VecDeque::with_capacity(GRAPH + 1),
                minute: VecDeque::new(),
                minute_ms: 0.0,
                refreshed: None,
                presents: VecDeque::with_capacity(PRESENT_SAMPLES + 1),
            });
        }
        let s = held.as_mut().expect("made above");
        if s.refreshed.is_some() {
            let ms = now.duration_since(s.last).as_secs_f32() * 1000.0;
            s.times.push_back(ms);
            if s.times.len() > GRAPH {
                s.times.pop_front();
            }
            s.minute.push_back(ms);
            s.minute_ms += ms;
            while s.minute.len() > 1 && s.minute_ms - s.minute[0] >= LOWS_OVER_MS {
                s.minute_ms -= s.minute.pop_front().unwrap_or(0.0);
            }
        }
        s.last = now;
        if s.refreshed.is_some_and(|at| now.duration_since(at) < REFRESH) {
            return;
        }
        s.refreshed = Some(now);
        s.presents.push_back((now, PRESENTS.load(Ordering::Relaxed)));
        if s.presents.len() > PRESENT_SAMPLES {
            s.presents.pop_front();
        }
        super::super::show_in_corner(s.panel());
    }

    fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
        Span {
            column,
            text: text.into(),
            tone,
        }
    }

    fn right(text: impl Into<String>, tone: Tone) -> Span {
        let text = text.into();
        span(COLUMNS.saturating_sub(xiaohu_core::i18n::display_width(&text) as u16), text, tone)
    }

    fn line(label: &str, value: impl Into<String>, tone: Tone) -> Row {
        Row {
            band: Band::Plain,
            spans: vec![span(0, label, Tone::Dim), right(value, tone)],
        }
    }

    fn rate_and_time(ms: f32) -> String {
        let time = if ms < 99.95 { format!("{ms:.1}") } else { format!("{ms:.0}") };
        format!("{:>3.0} fps {time:>6} ms", 1000.0 / ms.max(0.001))
    }

    fn gb(bytes: u64) -> f64 {
        bytes as f64 / f64::from(1u32 << 30)
    }

    fn size(bytes: u64) -> String {
        if bytes >= 1 << 30 { format!("{:.1} GB", gb(bytes)) } else { format!("{} MB", bytes >> 20) }
    }

    fn colour(pool: Pool) -> [u8; 3] {
        match pool {
            Pool::Streamed => [96, 168, 255],
            Pool::Textures => [255, 168, 66],
            Pool::Copies => [78, 224, 132],
            Pool::FedHeap => [246, 206, 72],
            Pool::Geometry => [190, 134, 255],
            Pool::RayTracing => [255, 104, 132],
            Pool::Bind => [84, 218, 218],
            Pool::FrameGen => [248, 132, 212],
            Pool::Sharpen => [140, 232, 176],
            Pool::Upload => [174, 204, 96],
            Pool::ReadBack => [212, 170, 128],
            Pool::Diagnostics => [168, 168, 204],
            Pool::AliasPool => [232, 236, 124],
        }
    }

    const GENERATED: [u8; 3] = [72, 228, 134];
    const FREE: [u8; 3] = [112, 132, 162];
    const OTHER: [u8; 3] = [136, 140, 150];
    const UNNAMED: [u8; 3] = [84, 92, 110];
    const ROW_LEAST: u64 = 64 << 20;

    fn memory(rows: &mut Vec<Row>, budget: u64, used: u64) {
        let a = crate::hostmem::now();
        let mut parts: Vec<(&str, u64, [u8; 3])> =
            a.largest(Place::Card).into_iter().map(|(p, bytes)| (p.name(), bytes, colour(p))).collect();
        if a.free[Place::Card as usize] > 0 {
            parts.push((xiaohu_core::i18n::text("perf.heaps_free"), a.free[Place::Card as usize], FREE));
        }
        parts.sort_by_key(|&(_, bytes, _)| std::cmp::Reverse(bytes));
        let named = a.total(Place::Card);
        let unnamed = used.saturating_sub(named);
        let scale = budget.max(used).max(named).max(1);
        let share = |bytes: u64| (u128::from(bytes) * u128::from(u16::MAX) / u128::from(scale)) as u16;
        let meter = |parts: Vec<(u16, [u8; 3])>, mark: Option<u16>, thick: u8| Row {
            band: Band::Meter { parts, mark, thick },
            spans: Vec::new(),
        };
        let stacked = parts.iter().map(|&(_, bytes, c)| (share(bytes), c)).chain([(share(unnamed), UNNAMED)]).collect();
        rows.push(meter(stacked, Some(share(budget)), 4));
        if unnamed > 0 {
            let at = parts.iter().position(|p| p.1 < unnamed).unwrap_or(parts.len());
            parts.insert(at, (xiaohu_core::i18n::text("perf.unnamed_vram"), unnamed, UNNAMED));
        }
        let small: u64 = parts.iter().filter(|p| p.1 < ROW_LEAST).map(|p| p.1).sum();
        parts.retain(|p| p.1 >= ROW_LEAST);
        if small > 0 {
            parts.push((xiaohu_core::i18n::text("perf.smaller_pools"), small, OTHER));
        }
        for (name, bytes, c) in parts {
            let tone = if c == UNNAMED { Tone::Dim } else { Tone::Rgb(c) };
            let spans = vec![span(0, name, tone), right(size(bytes), Tone::Text)];
            rows.push(Row { band: Band::Plain, spans });
            rows.push(meter(vec![(share(bytes), c)], None, 2));
        }
    }

    impl Sampler {
        fn panel(&self) -> Panel {
            let mut rows = vec![Row {
                band: Band::Section,
                spans: vec![
                    span(1, "XIAOHU // PERF", Tone::Value),
                    right("v3.0", Tone::Dim),
                ],
            }];

            let each = crate::dlssfg::generated_each();
            let shown = match (self.presents.front(), self.presents.back()) {
                (Some(&(t0, c0)), Some(&(t1, c1))) if each > 0 && t1 > t0 => {
                    Some((c1 - c0) as f64 / t1.duration_since(t0).as_secs_f64())
                }
                _ => None,
            };
            let (mut n, mut sum) = (0u32, 0.0f32);
            for &ms in self.times.iter().rev() {
                if sum >= RATE_OVER_MS {
                    break;
                }
                (n, sum) = (n + 1, sum + ms);
            }
            let longest = self.times.iter().copied().fold(0.0f32, f32::max);
            let mut head = Vec::new();
            if n > 0 {
                let rate = format!("{:.0}", n as f32 * 1000.0 / sum);
                let mut after = rate.chars().count() as u16 * 2 + 1;
                head.push(span(0, rate, Tone::Heading));
                if let Some(shown) = shown {
                    let shown = format!("({shown:.0})");
                    let width = shown.chars().count() as u16;
                    head.push(span(after, shown, Tone::Rgb(GENERATED)));
                    after += width + 1;
                }
                head.push(span(after, "fps", Tone::Dim));
                head.push(right(format!("{:.1} ms", sum / n as f32), Tone::Value));
            } else {
                head.push(span(0, "-", Tone::Dim));
                head.push(span(3, "fps", Tone::Dim));
            }
            rows.push(Row { band: Band::Head, spans: head });

            let mut sorted: Vec<f32> = self.times.iter().copied().collect();
            sorted.sort_by(f32::total_cmp);
            let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
            let top = longest.max(1000.0 / 30.0);
            let bars = self
                .times
                .iter()
                .map(|&ms| {
                    let tone = if ms > 1.5 * median { Tone::Fixed } else { Tone::Value };
                    ((ms / top * 255.0).clamp(0.0, 255.0) as u8, tone)
                })
                .collect();
            rows.push(Row {
                band: Band::Bars(bars),
                spans: Vec::new(),
            });

            let mut slowest: Vec<f32> = self.minute.iter().copied().collect();
            slowest.sort_by(|a, b| b.total_cmp(a));
            let low = |share: f32| {
                let k = ((slowest.len() as f32 * share).ceil() as usize).max(1);
                slowest[..k].iter().sum::<f32>() / k as f32
            };
            if slowest.len() >= LOWS_LEAST {
                rows.push(line(xiaohu_core::i18n::text("perf.1pct_low"), rate_and_time(low(0.01)), Tone::Value));
                rows.push(line(xiaohu_core::i18n::text("perf.01pct_low"), rate_and_time(low(0.001)), Tone::Value));
                rows.push(line(xiaohu_core::i18n::text("perf.longest"), rate_and_time(slowest[0]), Tone::Dim));
            } else {
                for key in ["perf.1pct_low", "perf.01pct_low", "perf.longest"] {
                    rows.push(line(xiaohu_core::i18n::text(key), "-", Tone::Dim));
                }
            }

            let [busy, copied] = [&BUSY, &COPIED].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
            if !busy.is_nan() {
                rows.push(line("GPU", format!("{busy:.0}%  {copied:.0} MB/frame"), Tone::Value));
            }

            rows.push(line("RAM", format!("{:.1} GB", gb(crate::host::private_resident())), Tone::Value));
            if let Some(g) = crate::host::host().and_then(|h| h.video_memory_groups()) {
                let over = |group: [u64; 4]| if group[1] > group[0] { Tone::Fixed } else { Tone::Value };
                let target = crate::cardmem::figures().map_or(g[0][0], |f| f.target());
                rows.push(line("VRAM", format!("{:.1} / {:.1} / {:.1} GB", gb(g[0][1]), gb(target), gb(g[0][0])), over(g[0])));
                memory(&mut rows, g[0][0], g[0][1]);
                if g[1][1] >= 1 << 29 {
                    rows.push(line(
                        xiaohu_core::i18n::text("perf.shared"),
                        format!("{:.1} / {:.1} GB", gb(g[1][1]), gb(g[1][0])),
                        over(g[1]),
                    ));
                }
            }

            let [made, loaded, making, waiting] = crate::pipeline::host_counts();
            rows.push(line(xiaohu_core::i18n::text("perf.pipelines"), format!("{}", made + loaded), Tone::Value));
            if waiting > 0 {
                let queued = waiting.saturating_sub(making);
                rows.push(line(
                    xiaohu_core::i18n::text("perf.compiling"),
                    xiaohu_core::i18n::format("perf.compiling_detail", &[&making, &queued]),
                    Tone::Fixed,
                ));
            }
            Panel { columns: COLUMNS, rows }
        }
    }
}
