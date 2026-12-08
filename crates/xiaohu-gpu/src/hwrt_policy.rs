//! Single source of truth for whether hardware ray tracing (DXR 1.1) is on or
//! off for a run, and why.
//!
//! Resolution order (strict):
//! 1. Explicit `XIAOHU_HW_RT` / `VICTORY_HW_RT` (from process environment or
//!    `victory-settings.txt`, excluding empty / `"default"` / `"auto"`).
//! 2. Explicit `ray_tracing = on | off` in `settings.ini` (excluding
//!    `"default"` / `"auto"` / absent).
//! 3. Card default when the player made no explicit choice:
//!    - Disabled when `XIAOHU_HW_RT_DEFAULT=0` (or `VICTORY_HW_RT_DEFAULT=0`).
//!    - Otherwise ON on NVIDIA RTX 50 (Blackwell) cards whose dedicated memory
//!      is at least [`RTX50_DEFAULT_MIN_VRAM_MB`] (or when the test switch
//!      `XIAOHU_HW_RT_FORCE_RTX50=1` / `VICTORY_HW_RT_FORCE_RTX50=1` forces the
//!      card check to say yes).
//!    - OFF everywhere else.
//!
//! Call [`init`] once at startup (before shader cache keying, replacement
//! loading, or BVH hooks) so `xiaohu_shader::emit::hw_rt()`, the shader cache,
//! `preload`, `shader-key`, `bvh`, `pipeline::host`, and the F1 settings menu
//! all agree on the exact same decision.

use std::sync::OnceLock;

/// PCI vendor ID for NVIDIA Corporation.
pub const NVIDIA_VENDOR_ID: u32 = 0x10de;

/// Minimum dedicated GPU memory (in MiB) required to default hardware ray
/// tracing ON on an NVIDIA RTX 50 (Blackwell) card.
///
/// `0` means every RTX 50 card (including 8 GB models: RTX 5050, 5060,
/// 5060 Ti 8 GB, 5070 Laptop) gets the default: measured capped to an 8 GB
/// card's budget (7,168 MB + 8 GB profile), RT ON peaked at 6,170 MB (+426 MB
/// vs RT OFF's 5,744 MB, 998 MB below budget), 60.9 fps uncapped, p99 29.05 ms,
/// max 44.39 ms, 0 hitches > 50 ms, 0 refused pipelines, 0 errors.
pub const RTX50_DEFAULT_MIN_VRAM_MB: u64 = 0;

/// Identifies NVIDIA Blackwell (RTX 50 / RTX PRO Blackwell) GPUs from the DXGI
/// adapter description, excluding Quadro RTX 5000 and Ada workstation SKUs.
pub fn is_nvidia_blackwell_description(description: &str) -> bool {
    let upper = description.to_ascii_uppercase();
    if upper.contains("BLACKWELL") {
        return true;
    }
    if upper.contains("QUADRO")
        || upper.contains("RTX 5000")
        || upper
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == "ADA")
    {
        return false;
    }
    upper.contains("RTX 50")
}

/// Identifies NVIDIA Blackwell GeForce/workstation GPUs (`GB202`/`GB203`/
/// `GB205`/`GB206`/`GB207`: `0x2B00..=0x2FFF`) by PCI vendor and device ID,
/// excluding Turing (`0x1E00..=0x21FF`), Ampere (`0x2200..=0x25FF`), and
/// Ada Lovelace (`0x2600..=0x28FF`).
pub fn is_nvidia_blackwell_device_id(vendor_id: u32, device_id: u32) -> bool {
    vendor_id == NVIDIA_VENDOR_ID && (0x2B00..=0x2FFF).contains(&device_id)
}

/// Whether an adapter is an NVIDIA Blackwell (RTX 50) GPU by PCI ID or adapter name.
pub fn is_nvidia_blackwell(vendor_id: u32, device_id: u32, description: Option<&str>) -> bool {
    if vendor_id != NVIDIA_VENDOR_ID {
        return false;
    }
    is_nvidia_blackwell_device_id(vendor_id, device_id)
        || description.is_some_and(is_nvidia_blackwell_description)
}

/// Why hardware ray tracing took its active state for this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwRtSource {
    /// Explicit `XIAOHU_HW_RT` / `VICTORY_HW_RT` (process env or `victory-settings.txt`).
    ExplicitEnv,
    /// Explicit `ray_tracing = on | off` in `settings.ini`.
    ExplicitIni,
    /// On by default on an eligible NVIDIA RTX 50 (Blackwell) card.
    DefaultOnRtx50,
    /// Automatic RTX 50 default turned off by `XIAOHU_HW_RT_DEFAULT=0`.
    DefaultDisabledBySwitch,
    /// NVIDIA RTX 50 card whose VRAM is below [`RTX50_DEFAULT_MIN_VRAM_MB`].
    DefaultOffLowVram,
    /// Non-RTX 50 card (or adapter could not be identified): off by default.
    DefaultOff,
}

impl HwRtSource {
    /// Short machine-readable tag for structured tracing fields.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitEnv => "explicit_env",
            Self::ExplicitIni => "explicit_ini",
            Self::DefaultOnRtx50 => "default_on_rtx50",
            Self::DefaultDisabledBySwitch => "default_disabled_by_switch",
            Self::DefaultOffLowVram => "default_off_low_vram",
            Self::DefaultOff => "default_off",
        }
    }
}

/// Resolved hardware ray tracing decision for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwRtDecision {
    /// Whether hardware ray tracing is enabled for this run.
    pub enabled: bool,
    /// Why [`Self::enabled`] has its value.
    pub source: HwRtSource,
    /// What the card's automatic default would be when no explicit choice is set
    /// (still respecting `XIAOHU_HW_RT_DEFAULT=0` and `XIAOHU_HW_RT_FORCE_RTX50=1`).
    pub card_default_on: bool,
    /// Whether the test switch `XIAOHU_HW_RT_FORCE_RTX50=1` forced the card check.
    pub forced_rtx50_test: bool,
}

impl HwRtDecision {
    /// True when hardware ray tracing is on solely because of the RTX 50 default.
    pub const fn is_default_on(self) -> bool {
        self.enabled && matches!(self.source, HwRtSource::DefaultOnRtx50)
    }

    /// True when the player (or launcher/env) explicitly chose on or off.
    pub const fn is_chosen(self) -> bool {
        matches!(self.source, HwRtSource::ExplicitEnv | HwRtSource::ExplicitIni)
    }

    /// Plain-English explanation for logs and the F1 settings menu.
    pub const fn reason_short(self) -> &'static str {
        match self.source {
            HwRtSource::ExplicitEnv | HwRtSource::ExplicitIni => "chosen",
            HwRtSource::DefaultOnRtx50 => "on by default on this card",
            HwRtSource::DefaultDisabledBySwitch => "off by default (XIAOHU_HW_RT_DEFAULT=0)",
            HwRtSource::DefaultOffLowVram => "off by default on this card (memory below default threshold)",
            HwRtSource::DefaultOff => "off by default on this card",
        }
    }
}

/// Pure inputs to [`decide`] (easy to unit-test without touching process env or DXGI).
#[derive(Debug, Default, Clone, Copy)]
pub struct HwRtInputs<'a> {
    pub xiaohu_hw_rt: Option<&'a str>,
    pub victory_hw_rt: Option<&'a str>,
    pub ini_ray_tracing: Option<&'a str>,
    pub default_switch: Option<&'a str>,
    pub force_rtx50_test: Option<&'a str>,
    pub vendor_id: Option<u32>,
    pub device_id: Option<u32>,
    pub adapter_name: Option<&'a str>,
    pub vram_mb: Option<u64>,
    pub min_vram_mb: u64,
}

/// Parses an explicit on/off choice; returns `None` for unset, empty, `"default"`,
/// `"auto"`, or unrecognized tokens so the card default applies.
pub fn parse_explicit_choice(raw: Option<&str>) -> Option<bool> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    match s.to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        "default" | "auto" => None,
        _ => None,
    }
}

/// Whether `XIAOHU_HW_RT_DEFAULT` / `VICTORY_HW_RT_DEFAULT` explicitly disables
/// the RTX 50 automatic default (`0` / `off` / `false` / `no`).
pub fn is_default_disabled(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether `XIAOHU_HW_RT_FORCE_RTX50` / `VICTORY_HW_RT_FORCE_RTX50` forces the
/// RTX 50 card predicate to true (test switch, off by default).
pub fn is_rtx50_test_forced(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
}

/// Pure, single-source-of-truth decision function for hardware ray tracing.
pub fn decide(input: &HwRtInputs<'_>) -> HwRtDecision {
    let forced_rtx50_test = is_rtx50_test_forced(input.force_rtx50_test);
    let is_rtx50 = forced_rtx50_test
        || input
            .vendor_id
            .is_some_and(|v| is_nvidia_blackwell(v, input.device_id.unwrap_or(0), input.adapter_name));

    let (card_default_on, default_source) = if is_default_disabled(input.default_switch) {
        (false, HwRtSource::DefaultDisabledBySwitch)
    } else if is_rtx50 {
        let vram_ok = input.min_vram_mb == 0
            || input.vram_mb.is_some_and(|mb| mb >= input.min_vram_mb);
        if vram_ok {
            (true, HwRtSource::DefaultOnRtx50)
        } else {
            (false, HwRtSource::DefaultOffLowVram)
        }
    } else {
        (false, HwRtSource::DefaultOff)
    };

    if let Some(on) =
        parse_explicit_choice(input.xiaohu_hw_rt).or_else(|| parse_explicit_choice(input.victory_hw_rt))
    {
        return HwRtDecision {
            enabled: on,
            source: HwRtSource::ExplicitEnv,
            card_default_on,
            forced_rtx50_test,
        };
    }

    if let Some(on) = parse_explicit_choice(input.ini_ray_tracing) {
        return HwRtDecision {
            enabled: on,
            source: HwRtSource::ExplicitIni,
            card_default_on,
            forced_rtx50_test,
        };
    }

    HwRtDecision {
        enabled: card_default_on,
        source: default_source,
        card_default_on,
        forced_rtx50_test,
    }
}

fn env_non_empty(primary: &str, alias: &str) -> Option<String> {
    std::env::var(primary)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var(alias).ok().filter(|v| !v.trim().is_empty()))
}

/// Evaluates [`decide`] for the live host adapter with explicit overrides
/// supplied by the caller (used by `preload` / `shader-key` when inspecting an
/// external `victory-settings.txt` file without mutating global state).
pub fn resolve_with_overrides(
    xiaohu_hw_rt: Option<&str>,
    victory_hw_rt: Option<&str>,
    ini_ray_tracing: Option<&str>,
) -> HwRtDecision {
    let default_switch = env_non_empty("XIAOHU_HW_RT_DEFAULT", "VICTORY_HW_RT_DEFAULT");
    let force_rtx50_test = env_non_empty("XIAOHU_HW_RT_FORCE_RTX50", "VICTORY_HW_RT_FORCE_RTX50");
    let adapter = crate::dxgi::selected_adapter();
    decide(&HwRtInputs {
        xiaohu_hw_rt,
        victory_hw_rt,
        ini_ray_tracing,
        default_switch: default_switch.as_deref(),
        force_rtx50_test: force_rtx50_test.as_deref(),
        vendor_id: adapter.map(|a| a.vendor_id),
        device_id: adapter.map(|a| a.device_id),
        adapter_name: adapter.map(|a| a.name.as_str()),
        vram_mb: adapter.map(|a| a.effective_vram_mb),
        min_vram_mb: RTX50_DEFAULT_MIN_VRAM_MB,
    })
}

/// Cached process-wide decision initialized once at startup.
static DECISION: OnceLock<HwRtDecision> = OnceLock::new();

fn resolve_from_process(ini_ray_tracing: Option<&str>) -> HwRtDecision {
    let x = std::env::var("XIAOHU_HW_RT").ok();
    let v = std::env::var("VICTORY_HW_RT").ok();
    resolve_with_overrides(x.as_deref(), v.as_deref(), ini_ray_tracing)
}

/// Resolves and locks the hardware ray tracing decision for this run, pushes it
/// into `xiaohu_shader::emit::configure_hw_rt`, and logs one clear INFO line
/// stating what is in force and why.
pub fn init(ini_ray_tracing: Option<&str>) -> HwRtDecision {
    let d = *DECISION.get_or_init(|| {
        let resolved = resolve_from_process(ini_ray_tracing);
        xiaohu_shader::emit::configure_hw_rt(resolved.enabled);
        let adapter = crate::dxgi::selected_adapter();
        let adapter_name = adapter.map_or("unknown", |a| a.name.as_str());
        let vram_mb = adapter.map_or(0, |a| a.effective_vram_mb);
        tracing::info!(
            enabled = resolved.enabled,
            source = resolved.source.as_str(),
            reason = resolved.reason_short(),
            card_default_on = resolved.card_default_on,
            forced_rtx50_test = resolved.forced_rtx50_test,
            adapter = adapter_name,
            vram_mb,
            min_vram_mb = RTX50_DEFAULT_MIN_VRAM_MB,
            "ray tracing: {} ({}; adapter={}, vram_mb={}{})",
            if resolved.enabled { "on" } else { "off" },
            resolved.reason_short(),
            adapter_name,
            vram_mb,
            if resolved.forced_rtx50_test {
                ", XIAOHU_HW_RT_FORCE_RTX50=1"
            } else {
                ""
            },
        );
        resolved
    });
    xiaohu_shader::emit::configure_hw_rt(d.enabled);
    d
}

/// Returns the active run's hardware ray tracing decision (computing from
/// process environment and selected adapter if [`init`] was not called first).
pub fn decision() -> HwRtDecision {
    *DECISION.get_or_init(|| {
        let resolved = resolve_from_process(None);
        xiaohu_shader::emit::configure_hw_rt(resolved.enabled);
        resolved
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_rtx50_12gb() -> HwRtInputs<'static> {
        HwRtInputs {
            vendor_id: Some(NVIDIA_VENDOR_ID),
            device_id: Some(0x2F04),
            adapter_name: Some("NVIDIA GeForce RTX 5070"),
            vram_mb: Some(12_010),
            min_vram_mb: RTX50_DEFAULT_MIN_VRAM_MB,
            ..Default::default()
        }
    }

    #[test]
    fn rtx50_with_no_choice_defaults_on_when_vram_meets_threshold() {
        for (dev, name, vram) in [
            (0x2B85, "NVIDIA GeForce RTX 5090", 32_607),
            (0x2C58, "NVIDIA GeForce RTX 5090 Laptop GPU", 24_564),
            (0x2C02, "NVIDIA GeForce RTX 5080", 16_303),
            (0x2C05, "NVIDIA GeForce RTX 5070 Ti", 16_303),
            (0x2F04, "NVIDIA GeForce RTX 5070", 12_010),
            (0x2D04, "NVIDIA GeForce RTX 5060", 8_151),
            (0x2D18, "NVIDIA GeForce RTX 5050", 8_151),
            (0x2D58, "NVIDIA GeForce RTX 5070 Laptop GPU", 8_151),
            (0x2BB1, "NVIDIA RTX PRO 6000 Blackwell Workstation Edition", 97_887),
        ] {
            let d = decide(&HwRtInputs {
                vendor_id: Some(NVIDIA_VENDOR_ID),
                device_id: Some(dev),
                adapter_name: Some(name),
                vram_mb: Some(vram),
                min_vram_mb: RTX50_DEFAULT_MIN_VRAM_MB,
                ..Default::default()
            });
            assert!(d.enabled, "{name} ({vram} MB) should default ON");
            assert_eq!(d.source, HwRtSource::DefaultOnRtx50);
            assert!(d.is_default_on());
            assert!(d.card_default_on);
            assert_eq!(d.reason_short(), "on by default on this card");
        }
    }

    #[test]
    fn non_rtx50_cards_default_off() {
        for (vendor, dev, name, vram) in [
            (NVIDIA_VENDOR_ID, 0x2684, "NVIDIA GeForce RTX 4090", 24_564),
            (NVIDIA_VENDOR_ID, 0x2786, "NVIDIA GeForce RTX 4070", 12_010),
            (NVIDIA_VENDOR_ID, 0x2206, "NVIDIA GeForce RTX 3080", 10_076),
            (NVIDIA_VENDOR_ID, 0x1E30, "Quadro RTX 5000", 16_384),
            (NVIDIA_VENDOR_ID, 0x26B2, "NVIDIA RTX 5000 Ada Generation", 32_768),
            (0x1002, 0x7550, "AMD Radeon RX 9070 XT", 16_384),
            (0x8086, 0xE20B, "Intel(R) Arc(TM) B580 Graphics", 12_288),
        ] {
            let d = decide(&HwRtInputs {
                vendor_id: Some(vendor),
                device_id: Some(dev),
                adapter_name: Some(name),
                vram_mb: Some(vram),
                min_vram_mb: RTX50_DEFAULT_MIN_VRAM_MB,
                ..Default::default()
            });
            assert!(!d.enabled, "{name} should default OFF");
            assert_eq!(d.source, HwRtSource::DefaultOff);
            assert!(!d.card_default_on);
        }
    }

    #[test]
    fn memory_threshold_gates_small_rtx50_cards_when_min_vram_nonzero() {
        let mut small = HwRtInputs {
            vendor_id: Some(NVIDIA_VENDOR_ID),
            device_id: Some(0x2D04),
            adapter_name: Some("NVIDIA GeForce RTX 5060"),
            vram_mb: Some(8_151),
            min_vram_mb: 10_500,
            ..Default::default()
        };
        let d_small = decide(&small);
        assert!(!d_small.enabled);
        assert_eq!(d_small.source, HwRtSource::DefaultOffLowVram);
        assert!(!d_small.card_default_on);

        // Explicit choice still turns it ON on an 8 GB RTX 50.
        small.xiaohu_hw_rt = Some("1");
        let d_chosen = decide(&small);
        assert!(d_chosen.enabled);
        assert_eq!(d_chosen.source, HwRtSource::ExplicitEnv);
        assert!(d_chosen.is_chosen());

        // With threshold == 0 (all RTX 50 cards), 8 GB defaults ON.
        small.xiaohu_hw_rt = None;
        small.min_vram_mb = 0;
        let d_all = decide(&small);
        assert!(d_all.enabled);
        assert_eq!(d_all.source, HwRtSource::DefaultOnRtx50);
    }

    #[test]
    fn every_form_of_explicit_choice_wins_over_card_default() {
        // Explicit XIAOHU_HW_RT=0 / off turns it off on RTX 50.
        for off in ["0", "off", "false", "no", " OFF "] {
            let mut i = base_rtx50_12gb();
            i.xiaohu_hw_rt = Some(off);
            let d = decide(&i);
            assert!(!d.enabled, "XIAOHU_HW_RT={off}");
            assert_eq!(d.source, HwRtSource::ExplicitEnv);
            assert!(d.is_chosen());
            assert!(d.card_default_on);
        }

        // Explicit VICTORY_HW_RT=0 turns it off on RTX 50.
        let mut i = base_rtx50_12gb();
        i.victory_hw_rt = Some("0");
        let d = decide(&i);
        assert!(!d.enabled);
        assert_eq!(d.source, HwRtSource::ExplicitEnv);

        // XIAOHU_HW_RT beats VICTORY_HW_RT when both are set.
        let mut i = base_rtx50_12gb();
        i.xiaohu_hw_rt = Some("0");
        i.victory_hw_rt = Some("1");
        assert!(!decide(&i).enabled);
        i.xiaohu_hw_rt = Some("1");
        i.victory_hw_rt = Some("0");
        assert!(decide(&i).enabled);

        // Explicit settings.ini `ray_tracing = off` turns it off on RTX 50 when env is unset/default.
        let mut i = base_rtx50_12gb();
        i.ini_ray_tracing = Some("off");
        let d = decide(&i);
        assert!(!d.enabled);
        assert_eq!(d.source, HwRtSource::ExplicitIni);
        assert!(d.is_chosen());

        // `ray_tracing = default` or empty env leaves the RTX 50 default ON.
        let mut i = base_rtx50_12gb();
        i.xiaohu_hw_rt = Some("");
        i.victory_hw_rt = Some("default");
        i.ini_ray_tracing = Some("default");
        let d = decide(&i);
        assert!(d.enabled);
        assert_eq!(d.source, HwRtSource::DefaultOnRtx50);

        // Explicit `ray_tracing = on` turns it on even on RTX 4070.
        let d = decide(&HwRtInputs {
            vendor_id: Some(NVIDIA_VENDOR_ID),
            device_id: Some(0x2786),
            adapter_name: Some("NVIDIA GeForce RTX 4070"),
            vram_mb: Some(12_010),
            ini_ray_tracing: Some("on"),
            min_vram_mb: RTX50_DEFAULT_MIN_VRAM_MB,
            ..Default::default()
        });
        assert!(d.enabled);
        assert_eq!(d.source, HwRtSource::ExplicitIni);
    }

    #[test]
    fn default_kill_switch_disables_auto_default_without_blocking_explicit_on() {
        let mut i = base_rtx50_12gb();
        i.default_switch = Some("0");
        let d = decide(&i);
        assert!(!d.enabled);
        assert_eq!(d.source, HwRtSource::DefaultDisabledBySwitch);
        assert!(!d.card_default_on);

        // Explicit choice still turns it on when default switch is 0.
        i.ini_ray_tracing = Some("on");
        let d_on = decide(&i);
        assert!(d_on.enabled);
        assert_eq!(d_on.source, HwRtSource::ExplicitIni);
    }

    #[test]
    fn force_rtx50_test_switch_enables_default_on_non_blackwell_card() {
        let mut i = HwRtInputs {
            vendor_id: Some(NVIDIA_VENDOR_ID),
            device_id: Some(0x2786),
            adapter_name: Some("NVIDIA GeForce RTX 4070"),
            vram_mb: Some(12_010),
            force_rtx50_test: Some("1"),
            min_vram_mb: RTX50_DEFAULT_MIN_VRAM_MB,
            ..Default::default()
        };
        let d = decide(&i);
        assert!(d.enabled);
        assert_eq!(d.source, HwRtSource::DefaultOnRtx50);
        assert!(d.forced_rtx50_test);

        // Explicit off still wins even with force_rtx50_test=1.
        i.xiaohu_hw_rt = Some("0");
        let d_off = decide(&i);
        assert!(!d_off.enabled);
        assert_eq!(d_off.source, HwRtSource::ExplicitEnv);

        // Kill switch still wins over force_rtx50_test=1.
        i.xiaohu_hw_rt = None;
        i.default_switch = Some("0");
        let d_kill = decide(&i);
        assert!(!d_kill.enabled);
        assert_eq!(d_kill.source, HwRtSource::DefaultDisabledBySwitch);
    }
}
