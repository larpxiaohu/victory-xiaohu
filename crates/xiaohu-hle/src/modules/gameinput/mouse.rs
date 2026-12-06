//! Full Mouse & Keyboard support for Xiaohu (`VICTORY_MNK=off|1|foxhound|mapper`,
//! `VICTORY_MNK_BINDINGS`, `XIAOHU_CONTROLS=mnk|foxhound|mapper|pad`).
//!
//! Backends ([`MnkBackend`]):
//! - [`MnkBackend::Off`]: unset / `""` / `"0"` / `"off"` / `"pad"` (unless
//!   `XIAOHU_CONTROLS` explicitly enables M&K). Zero mouse capture, zero
//!   virtual pad override, zero `mapmouse` interference.
//! - [`MnkBackend::FoxHound`]: `VICTORY_MNK=foxhound` — runs real FoxHound
//!   `controls.txt` (`fox_input::sample`), ignoring `bindings.ini` completely.
//! - [`MnkBackend::Mapper`]: `VICTORY_MNK=mapper` — routes cleanly to FoxHound
//!   `controls.txt` in v2.5.1 (F4 profiles land in v3).
//! - [`MnkBackend::Standard`]: `VICTORY_MNK=1` / `on` / `mnk` — loads
//!   `bindings.ini` (auto-seeded at `%LOCALAPPDATA%\victory\bindings.ini` when
//!   unset) or `controls.ini`, honoring custom bindings without injecting
//!   unwanted hardcoded secondary binds.
//!
//! Shared window capture & raw input:
//! - Dedicated `victory-rawinput` `HWND_MESSAGE` thread (`RIDEV_INPUTSINK` +
//!   foreground check) with fallback to top-level window registration
//! - Auto-capture on start, `WM_ACTIVATE`, `WM_SETFOCUS`, `WM_MOVE`, `WM_SIZE`,
//!   `Alt+Enter`, and a 250 ms refresh timer; auto-release on focus loss,
//!   settings menu open, or world map open (`crate::mapmouse`)
//! - Borderless edge recentering (`cursor_near_edge(64) -> SetCursorPos(center)`)
//!   and `WM_SETCURSOR` cursor hiding
//! - Live mouse buttons (`GetAsyncKeyState` ORed with WndProc latches, including
//!   `WM_*BUTTONDBLCLK` so rapid clicks never drop)

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use super::{
    A, B, DOWN, KeyState, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

/// Default `bindings.ini` seeded into `%LOCALAPPDATA%\victory\bindings.ini`
/// (or `%VICTORY_HOME%\bindings.ini`) when `VICTORY_MNK=1` and
/// `VICTORY_MNK_BINDINGS` is unset.
const DEFAULT_BINDINGS_INI: &str = "\
# Xiaohu Mouse & Keyboard bindings
# Edit while the game is closed, or save for your next launch.
# Multiple keys for one button are separated by commas. Mouse1 = left, Mouse2 = right.
# A-Z, 0-9, named keys below, or Windows virtual key codes such as 0xA2.
# Sensitivity is stick deflection per cursor pixel over an 8 ms polling interval.
Sensitivity = 0.135
MoveUp = W
MoveDown = S
MoveLeft = A
MoveRight = D
RT = Mouse1
LT = Mouse2
A = Shift, Enter
B = R, Backspace
X = Space
Y = F
LB = Tab
RB = Q
LS = Ctrl
RS = Mouse3
Menu = Esc
View = V
DpadUp = Up
DpadDown = Down
DpadLeft = Left
DpadRight = Right
";

/// Conversion factor between `bindings.ini`'s 8 ms per-pixel deflection scale
/// (`0.008 / dt`) and the normalized `1.0` scale (`0.00125 / dt`), used only
/// when translating `bindings.ini` sensitivity for the direct camera hook.
const BINDINGS_TO_CAMERA_SCALE: f32 = 0.008 / 0.00125;

const VK_LBUTTON: u8 = 0x01;
const VK_RBUTTON: u8 = 0x02;
const VK_MBUTTON: u8 = 0x04;
const VK_XBUTTON1: u8 = 0x05;
const VK_XBUTTON2: u8 = 0x06;

/// Refresh timer ID for M&K mouse capture and borderless cursor recentering.
#[cfg(windows)]
const KBM_CAPTURE_TIMER: usize = 0x464F_584D;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MnkBackend {
    Off,
    Standard,
    FoxHound,
    Mapper,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlsMode {
    Auto,
    Mnk,
    Pad,
}

/// How [`lifecycle`](crate::modules::lifecycle) should finish handling a window message.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowAction {
    /// Forward to the title's original window procedure.
    PassThrough,
    /// Return this `LRESULT` immediately without forwarding.
    Handled(isize),
    /// Return `DefWindowProcW` without forwarding to the title's window procedure.
    DefProc,
}

fn is_standard_mnk(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "mnk" | "kbm" | "kb" | "mouse" | "keyboard" | "direct"
    )
}

fn is_mnk_falsy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "pad" | "controller" | "gamepad"
    )
}

fn resolve_mnk_backend(
    victory_mnk: Option<&str>,
    controls: Option<&str>,
    victory_bindings: Option<&OsStr>,
) -> MnkBackend {
    if let Some(v) = victory_mnk.map(str::trim).filter(|s| !s.is_empty()) {
        match v.to_ascii_lowercase().as_str() {
            "foxhound" => return MnkBackend::FoxHound,
            "mapper" => return MnkBackend::Mapper,
            s if is_standard_mnk(s) => return MnkBackend::Standard,
            s if is_mnk_falsy(s) => return MnkBackend::Off,
            _ => {}
        }
    }
    if let Some(v) = controls.map(str::trim).filter(|s| !s.is_empty()) {
        match v.to_ascii_lowercase().as_str() {
            "foxhound" => return MnkBackend::FoxHound,
            "mapper" => return MnkBackend::Mapper,
            s if is_standard_mnk(s) => return MnkBackend::Standard,
            s if is_mnk_falsy(s) || s == "auto" => return MnkBackend::Off,
            _ => {}
        }
    }
    if victory_bindings.is_some_and(|p| !p.is_empty()) {
        return MnkBackend::Standard;
    }
    MnkBackend::Off
}

pub fn mnk_backend() -> MnkBackend {
    static BACKEND: OnceLock<MnkBackend> = OnceLock::new();
    *BACKEND.get_or_init(|| {
        let victory_mnk = std::env::var("VICTORY_MNK").ok();
        let controls = std::env::var("VICTORY_CONTROLS")
            .or_else(|_| std::env::var("XIAOHU_CONTROLS"))
            .or_else(|_| std::env::var("DARNER_CONTROLS"))
            .ok();
        let bindings = std::env::var_os("VICTORY_MNK_BINDINGS");
        let backend = resolve_mnk_backend(
            victory_mnk.as_deref(),
            controls.as_deref(),
            bindings.as_deref(),
        );
        if backend == MnkBackend::Mapper {
            tracing::info!(
                "mapper F4 profiles land in v3; using FoxHound controls.txt backend for now"
            );
        }
        backend
    })
}

pub fn foxhound_active() -> bool {
    matches!(mnk_backend(), MnkBackend::FoxHound | MnkBackend::Mapper)
}

pub fn controls_mode() -> ControlsMode {
    if mnk_enabled() {
        ControlsMode::Mnk
    } else {
        ControlsMode::Pad
    }
}

pub fn mnk_enabled() -> bool {
    mnk_backend() != MnkBackend::Off
}

fn resolve_victory_bindings_path(
    explicit: Option<&OsStr>,
    mnk: Option<&str>,
    victory_home: Option<&OsStr>,
    local_appdata: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(v) = mnk.map(str::trim).filter(|s| !s.is_empty()) {
        let lc = v.to_ascii_lowercase();
        if lc == "foxhound" || lc == "mapper" || is_mnk_falsy(&lc) {
            return None;
        }
    }
    if let Some(file) = explicit.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(file));
    }
    if !mnk.is_some_and(is_standard_mnk) {
        return None;
    }
    let home = victory_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            local_appdata
                .filter(|v| !v.is_empty())
                .map(|d| PathBuf::from(d).join("victory"))
        })?;
    let file = home.join("bindings.ini");
    if !file.is_file() {
        let _ = std::fs::create_dir_all(&home);
        let _ = std::fs::write(&file, DEFAULT_BINDINGS_INI);
    }
    Some(file)
}

fn existing_victory_bindings_path(
    victory_home: Option<&OsStr>,
    local_appdata: Option<&OsStr>,
) -> Option<PathBuf> {
    let home = victory_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            local_appdata
                .filter(|v| !v.is_empty())
                .map(|d| PathBuf::from(d).join("victory"))
        })?;
    let file = home.join("bindings.ini");
    file.is_file().then_some(file)
}

static RAW_DX: AtomicI32 = AtomicI32::new(0);
static RAW_DY: AtomicI32 = AtomicI32::new(0);
static WHEEL_ACCUM: AtomicI32 = AtomicI32::new(0);
static MOUSE_BUTTONS: AtomicU32 = AtomicU32::new(0);
static CAPTURED: AtomicBool = AtomicBool::new(false);
static REGISTERED: AtomicBool = AtomicBool::new(false);
static SENS_BITS: AtomicU32 = AtomicU32::new(0);
static USE_BINDINGS_SCALE: AtomicBool = AtomicBool::new(false);
static INVERT_Y: AtomicBool = AtomicBool::new(false);
static WHEEL_INVERT: AtomicBool = AtomicBool::new(false);
static VEHICLE_AUTO_CENTER: AtomicBool = AtomicBool::new(true);
/// The capture was let go because the world map opened; taken back when it closes.
static MAP_RELEASED: AtomicBool = AtomicBool::new(false);

const MB_LEFT: u32 = 1 << 0;
const MB_RIGHT: u32 = 1 << 1;
const MB_MIDDLE: u32 = 1 << 2;
const MB_X1: u32 = 1 << 3;
const MB_X2: u32 = 1 << 4;

#[cfg(windows)]
#[derive(Default)]
struct CaptureState {
    window: usize,
    center: (i32, i32),
    hidden: i32,
}

#[cfg(windows)]
static CAPTURE_STATE: Mutex<CaptureState> = Mutex::new(CaptureState {
    window: 0,
    center: (0, 0),
    hidden: 0,
});

struct Bindings {
    // Map of virtual key code (keyboard or mouse button 0x01..=0x06) -> button bit
    buttons: Vec<(u8, u32)>,
    left_trigger_vks: Vec<u8>,
    right_trigger_vks: Vec<u8>,
    move_up: Vec<u8>,
    move_down: Vec<u8>,
    move_left: Vec<u8>,
    move_right: Vec<u8>,
    /// True when the loaded INI is a `bindings.ini` profile (explicit key/mouse
    /// map without hardcoded secondary bindings).
    explicit_mouse_binds: bool,
}

fn is_mouse_vk(vk: u8) -> bool {
    matches!(
        vk,
        VK_LBUTTON | VK_RBUTTON | VK_MBUTTON | VK_XBUTTON1 | VK_XBUTTON2
    )
}

fn detect_bindings_ini(path: &Path, custom: &HashMap<String, String>) -> bool {
    let has_controls_only = [
        "sprint",
        "jump",
        "reload",
        "enter_vehicle",
        "weapon_wheel",
        "cover",
        "crouch",
        "look_behind",
        "aim_key",
        "shoot_key",
        "mouse_sensitivity",
    ]
    .iter()
    .any(|k| custom.contains_key(*k));
    if has_controls_only {
        return false;
    }
    let has_bindings_keys = [
        "moveup",
        "movedown",
        "moveleft",
        "moveright",
        "rt",
        "lt",
        "dpadup",
        "dpaddown",
        "dpadleft",
        "dpadright",
        "lb",
        "rb",
        "ls",
        "rs",
    ]
    .iter()
    .any(|k| custom.contains_key(*k));
    if has_bindings_keys {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("bindings.ini"))
}

fn parse_vk(name: &str) -> Option<u8> {
    let s = name.trim().to_ascii_uppercase();
    if s.len() == 1 {
        let b = s.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Some(b);
        }
    }
    if let Some(hex) = s.strip_prefix("0X")
        && let Ok(v) = u8::from_str_radix(hex, 16)
    {
        return Some(v);
    }
    match s.as_str() {
        "MOUSE1" | "LMB" | "LBUTTON" => Some(VK_LBUTTON),
        "MOUSE2" | "RMB" | "RBUTTON" => Some(VK_RBUTTON),
        "MOUSE3" | "MMB" | "MBUTTON" => Some(VK_MBUTTON),
        "MOUSE4" | "XBUTTON1" | "MB4" => Some(VK_XBUTTON1),
        "MOUSE5" | "XBUTTON2" | "MB5" => Some(VK_XBUTTON2),
        "SPACE" | "SPACEBAR" => Some(0x20),
        "SHIFT" => Some(0x10),
        "LSHIFT" | "LEFT_SHIFT" | "LEFTSHIFT" => Some(0xA0),
        "RSHIFT" | "RIGHT_SHIFT" | "RIGHTSHIFT" => Some(0xA1),
        "CTRL" | "CONTROL" => Some(0x11),
        "LCTRL" | "LCONTROL" | "LEFT_CTRL" | "LEFTCTRL" => Some(0xA2),
        "RCTRL" | "RCONTROL" | "RIGHT_CTRL" | "RIGHTCTRL" => Some(0xA3),
        "ALT" | "MENU" => Some(0x12),
        "LALT" | "LMENU" | "LEFT_ALT" | "LEFTALT" => Some(0xA4),
        "RALT" | "RMENU" | "RIGHT_ALT" | "RIGHTALT" => Some(0xA5),
        "TAB" => Some(0x09),
        "ENTER" | "RETURN" => Some(0x0D),
        "ESC" | "ESCAPE" => Some(0x1B),
        "BACKSPACE" | "BACK" => Some(0x08),
        "UP" | "ARROW_UP" => Some(0x26),
        "DOWN" | "ARROW_DOWN" => Some(0x28),
        "LEFT" | "ARROW_LEFT" => Some(0x25),
        "RIGHT" | "ARROW_RIGHT" => Some(0x27),
        "CAPSLOCK" | "CAPS" => Some(0x14),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PAGEUP" | "PGUP" => Some(0x21),
        "PAGEDOWN" | "PGDN" => Some(0x22),
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        "NUM0" | "NUMPAD0" => Some(0x60),
        "NUM1" | "NUMPAD1" => Some(0x61),
        "NUM2" | "NUMPAD2" => Some(0x62),
        "NUM3" | "NUMPAD3" => Some(0x63),
        "NUM4" | "NUMPAD4" => Some(0x64),
        "NUM5" | "NUMPAD5" => Some(0x65),
        "NUM6" | "NUMPAD6" => Some(0x66),
        "NUM7" | "NUMPAD7" => Some(0x67),
        "NUM8" | "NUMPAD8" => Some(0x68),
        "NUM9" | "NUMPAD9" => Some(0x69),
        "MINUS" | "-" => Some(0xBD),
        "EQUALS" | "PLUS" | "=" => Some(0xBB),
        "COMMA" | "," => Some(0xBC),
        "PERIOD" | "DOT" | "." => Some(0xBE),
        "SLASH" | "/" => Some(0xBF),
        "SEMICOLON" | ";" => Some(0xBA),
        "LBRACKET" | "[" => Some(0xDB),
        "RBRACKET" | "]" => Some(0xDD),
        "BACKSLASH" | "\\" => Some(0xDC),
        "GRAVE" | "TILDE" | "`" => Some(0xC0),
        "QUOTE" | "'" => Some(0xDE),
        _ => None,
    }
}

fn parse_ini_text(text: &str) -> HashMap<String, String> {
    let mut custom = HashMap::new();
    for line in text.trim_start_matches('\u{FEFF}').lines() {
        let t = line.split([';', '#']).next().unwrap_or("").trim();
        if t.is_empty() || t.starts_with('[') {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let key = k.trim().trim_start_matches('\u{FEFF}').to_ascii_lowercase();
            let val = v.trim().to_owned();
            if !key.is_empty() && !val.is_empty() {
                custom.insert(key, val);
            }
        }
    }
    custom
}

fn key_held(keys: &[KeyState], vk: u8) -> bool {
    // `gameinput::host::keys()` omits generic VK_SHIFT/CONTROL/MENU
    // (0x10..=0x12) and reports left/right virtual keys (0xA0..=0xA5) instead.
    match vk {
        0x10 => keys
            .iter()
            .any(|k| matches!(k.virtual_key, 0x10 | 0xA0 | 0xA1)),
        0x11 => keys
            .iter()
            .any(|k| matches!(k.virtual_key, 0x11 | 0xA2 | 0xA3)),
        0x12 => keys
            .iter()
            .any(|k| matches!(k.virtual_key, 0x12 | 0xA4 | 0xA5)),
        _ => keys.iter().any(|k| k.virtual_key == vk),
    }
}

fn input_held(keys: &[KeyState], mb: u32, vk: u8) -> bool {
    match vk {
        VK_LBUTTON => mb & MB_LEFT != 0,
        VK_RBUTTON => mb & MB_RIGHT != 0,
        VK_MBUTTON => mb & MB_MIDDLE != 0,
        VK_XBUTTON1 => mb & MB_X1 != 0,
        VK_XBUTTON2 => mb & MB_X2 != 0,
        _ => key_held(keys, vk),
    }
}

fn any_input_held(keys: &[KeyState], mb: u32, vks: &[u8]) -> bool {
    vks.iter().any(|&vk| input_held(keys, mb, vk))
}

/// Builds parsed bindings plus `(sensitivity, use_bindings_scale)`.
///
/// When `is_victory_bindings` is true (`bindings.ini`), the file's exact keys
/// and sensitivity (`0.008 / dt` unit, default `0.135`) are honored verbatim
/// without injecting unwanted hardcoded secondary bindings (`P`, `M`, `E`,
/// `1`-`4`, `Enter`, `Backspace`, or implicit `Mouse4`/`Mouse5`) and without
/// distorting `sensitivity` by a `6.4x` multiplier.
fn build_bindings(
    custom: &HashMap<String, String>,
    is_victory_bindings: bool,
    base_sens: f32,
    victory_sens_override: Option<f32>,
) -> (Bindings, f32, bool) {
    let mut use_bindings_scale = is_victory_bindings;
    let mut sens = if is_victory_bindings { 0.135 } else { base_sens };
    if let Some(v) = custom
        .get("sensitivity")
        .or_else(|| custom.get("mouse_sensitivity"))
        .and_then(|s| s.parse::<f32>().ok())
        && v.is_finite()
        && v >= 0.005
    {
        sens = v.clamp(0.005, 10.0);
    }
    if let Some(v) = victory_sens_override {
        // Explicit `VICTORY_MOUSE_SENS` always uses the normalized 1.0 scale.
        sens = v.clamp(0.05, 10.0);
        use_bindings_scale = false;
    }

    let parse_list = |names: &[&str]| -> Option<Vec<u8>> {
        for &name in names {
            if let Some(raw) = custom.get(name) {
                let parsed: Vec<u8> = raw
                    .split(',')
                    .filter_map(|part| parse_vk(part.trim()))
                    .collect();
                if !parsed.is_empty() {
                    return Some(parsed);
                }
            }
        }
        None
    };

    if is_victory_bindings && !custom.is_empty() {
        let mut buttons: Vec<(u8, u32)> = Vec::new();
        let push_explicit = |buttons: &mut Vec<(u8, u32)>, names: &[&str], bit: u32| {
            if let Some(vks) = parse_list(names) {
                for vk in vks {
                    buttons.push((vk, bit));
                }
            }
        };
        push_explicit(&mut buttons, &["menu", "start"], MENU);
        push_explicit(&mut buttons, &["view", "back", "select"], VIEW);
        push_explicit(&mut buttons, &["a"], A);
        push_explicit(&mut buttons, &["b"], B);
        push_explicit(&mut buttons, &["x"], X);
        push_explicit(&mut buttons, &["y"], Y);
        push_explicit(&mut buttons, &["lb"], LEFT_SHOULDER);
        push_explicit(&mut buttons, &["rb"], RIGHT_SHOULDER);
        push_explicit(&mut buttons, &["ls"], LEFT_STICK);
        push_explicit(&mut buttons, &["rs"], RIGHT_STICK);
        push_explicit(&mut buttons, &["dpadup", "dpad_up"], UP);
        push_explicit(&mut buttons, &["dpaddown", "dpad_down"], DOWN);
        push_explicit(&mut buttons, &["dpadleft", "dpad_left"], LEFT);
        push_explicit(&mut buttons, &["dpadright", "dpad_right"], RIGHT);

        let bindings = Bindings {
            buttons,
            left_trigger_vks: parse_list(&["lt", "aim_key"]).unwrap_or_default(),
            right_trigger_vks: parse_list(&["rt", "shoot_key"]).unwrap_or_default(),
            move_up: parse_list(&["moveup", "move_up"]).unwrap_or_default(),
            move_down: parse_list(&["movedown", "move_down"]).unwrap_or_default(),
            move_left: parse_list(&["moveleft", "move_left"]).unwrap_or_default(),
            move_right: parse_list(&["moveright", "move_right"]).unwrap_or_default(),
            explicit_mouse_binds: true,
        };
        return (bindings, sens, use_bindings_scale);
    }

    // Legacy `controls.ini` fallback when no `bindings.ini` is active.
    let mut explicit_vks: Vec<u8> = Vec::new();
    for raw in custom.values() {
        for part in raw.split(',') {
            if let Some(vk) = parse_vk(part.trim())
                && !explicit_vks.contains(&vk)
            {
                explicit_vks.push(vk);
            }
        }
    }
    let explicit_mouse_binds = explicit_vks.iter().copied().any(is_mouse_vk);

    let key_for = |names: &[&str], default: u8| -> Vec<u8> {
        parse_list(names).unwrap_or_else(|| vec![default])
    };

    let mut buttons: Vec<(u8, u32)> = Vec::new();
    let push_bind = |buttons: &mut Vec<(u8, u32)>, names: &[&str], default: u8, bit: u32| {
        for vk in key_for(names, default) {
            buttons.push((vk, bit));
        }
    };
    let push_secondary = |buttons: &mut Vec<(u8, u32)>, names: &[&str], default: u8, bit: u32| {
        if let Some(vks) = parse_list(names) {
            for vk in vks {
                buttons.push((vk, bit));
            }
        } else if !explicit_vks.contains(&default) {
            buttons.push((default, bit));
        }
    };

    push_bind(&mut buttons, &["menu", "start"], 0x1B, MENU);
    push_secondary(&mut buttons, &["pause"], b'P', MENU);
    push_bind(&mut buttons, &["view", "back", "select"], b'V', VIEW);
    push_secondary(&mut buttons, &["map"], b'M', MENU);
    push_bind(&mut buttons, &["a", "sprint"], 0x10, A);
    push_secondary(&mut buttons, &["confirm"], 0x0D, A);
    push_bind(&mut buttons, &["x", "jump"], 0x20, X);
    push_bind(&mut buttons, &["b", "reload"], b'R', B);
    push_secondary(&mut buttons, &["cancel"], 0x08, B);
    push_bind(&mut buttons, &["y", "enter_vehicle"], b'F', Y);
    push_secondary(&mut buttons, &["interact"], b'E', RIGHT);
    push_bind(&mut buttons, &["lb", "weapon_wheel"], 0x09, LEFT_SHOULDER);
    push_bind(&mut buttons, &["rb", "cover"], b'Q', RIGHT_SHOULDER);
    push_bind(&mut buttons, &["ls", "crouch"], 0x11, LEFT_STICK);
    push_bind(&mut buttons, &["rs", "look_behind"], b'C', RIGHT_STICK);
    push_bind(&mut buttons, &["dpadup", "dpad_up"], 0x26, UP);
    push_bind(&mut buttons, &["dpaddown", "dpad_down"], 0x28, DOWN);
    push_bind(&mut buttons, &["dpadleft", "dpad_left"], 0x25, LEFT);
    push_bind(&mut buttons, &["dpadright", "dpad_right"], 0x27, RIGHT);
    for (vk, bit) in [(b'1', UP), (b'2', DOWN), (b'3', LEFT), (b'4', RIGHT)] {
        if !explicit_vks.contains(&vk) {
            buttons.push((vk, bit));
        }
    }

    let bindings = Bindings {
        buttons,
        left_trigger_vks: key_for(&["lt", "aim_key"], b'Z'),
        right_trigger_vks: key_for(&["rt", "shoot_key"], b'X'),
        move_up: key_for(&["moveup", "move_up"], b'W'),
        move_down: key_for(&["movedown", "move_down"], b'S'),
        move_left: key_for(&["moveleft", "move_left"], b'A'),
        move_right: key_for(&["moveright", "move_right"], b'D'),
        explicit_mouse_binds,
    };
    (bindings, sens, use_bindings_scale)
}

fn load_config() -> &'static Bindings {
    static CONFIG: OnceLock<Bindings> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let victory_sens_override = std::env::var("VICTORY_MOUSE_SENS")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.05);
        let base_sens = victory_sens_override
            .or_else(|| {
                std::env::var("XIAOHU_MOUSE_SENS")
                    .or_else(|_| std::env::var("DARNER_MOUSE_SENS"))
                    .ok()
                    .and_then(|s| s.trim().parse::<f32>().ok())
                    .filter(|v| v.is_finite() && *v > 0.05)
            })
            .unwrap_or(1.0);
        let mut invert_y = std::env::var("VICTORY_MOUSE_INVERT_Y")
            .or_else(|_| std::env::var("XIAOHU_MOUSE_INVERT_Y"))
            .or_else(|_| std::env::var("DARNER_MOUSE_INVERT_Y"))
            .is_ok_and(|v| v.trim() == "1");
        let mut wheel_inv = std::env::var("VICTORY_WHEEL_SCROLL_INVERT")
            .or_else(|_| std::env::var("XIAOHU_WHEEL_SCROLL_INVERT"))
            .or_else(|_| std::env::var("DARNER_WHEEL_SCROLL_INVERT"))
            .is_ok_and(|v| v.trim() == "1");
        let mut auto_center = std::env::var("VICTORY_VEHICLE_AUTO_CENTER")
            .or_else(|_| std::env::var("XIAOHU_VEHICLE_AUTO_CENTER"))
            .or_else(|_| std::env::var("DARNER_VEHICLE_AUTO_CENTER"))
            .map_or(true, |v| v.trim() != "0");

        let explicit_victory = std::env::var_os("VICTORY_MNK_BINDINGS");
        let mnk_env = std::env::var("VICTORY_MNK").ok();
        let victory_home = std::env::var_os("VICTORY_HOME");
        let local_appdata = std::env::var_os("LOCALAPPDATA");

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(p) = resolve_victory_bindings_path(
            explicit_victory.as_deref(),
            mnk_env.as_deref(),
            victory_home.as_deref(),
            local_appdata.as_deref(),
        ) {
            candidates.push(p);
        }
        if let Ok(explicit) = std::env::var("XIAOHU_CONTROLS_INI") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                candidates.push(PathBuf::from(trimmed));
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(root) = exe.parent().and_then(|p| p.parent()) {
                candidates.push(root.join("controls.ini"));
                candidates.push(root.join("data").join("7952987A").join("controls.ini"));
            }
            if let Some(bin) = exe.parent() {
                candidates.push(bin.join("controls.ini"));
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join("controls.ini"));
        }
        if let Some(existing) =
            existing_victory_bindings_path(victory_home.as_deref(), local_appdata.as_deref())
            && !candidates.contains(&existing)
        {
            candidates.push(existing);
        }

        let mut custom: HashMap<String, String> = HashMap::new();
        let mut is_victory_bindings = false;
        for path in candidates {
            if let Ok(text) = std::fs::read_to_string(&path) {
                custom = parse_ini_text(&text);
                is_victory_bindings = detect_bindings_ini(&path, &custom);
                tracing::info!(
                    path = %path.display(),
                    entries = custom.len(),
                    format = if is_victory_bindings { "bindings.ini" } else { "controls.ini" },
                    "loaded custom mouse & keyboard bindings"
                );
                break;
            }
        }

        if let Some(v) = custom.get("invert_y") {
            invert_y = v == "1" || v.eq_ignore_ascii_case("true");
        }
        if let Some(v) = custom.get("wheel_invert") {
            wheel_inv = v == "1" || v.eq_ignore_ascii_case("true");
        }
        if let Some(v) = custom.get("vehicle_auto_center") {
            auto_center = !(v == "0" || v.eq_ignore_ascii_case("false"));
        }

        let (bindings, sens, use_bindings_scale) = build_bindings(
            &custom,
            is_victory_bindings,
            base_sens,
            victory_sens_override,
        );

        SENS_BITS.store(sens.to_bits(), Ordering::Relaxed);
        USE_BINDINGS_SCALE.store(use_bindings_scale, Ordering::Relaxed);
        INVERT_Y.store(invert_y, Ordering::Relaxed);
        WHEEL_INVERT.store(wheel_inv, Ordering::Relaxed);
        VEHICLE_AUTO_CENTER.store(auto_center, Ordering::Relaxed);

        tracing::info!(
            sensitivity = sens,
            bindings_scale = use_bindings_scale,
            invert_y,
            wheel_invert = wheel_inv,
            binds = bindings.buttons.len(),
            explicit_mouse_binds = bindings.explicit_mouse_binds,
            "mouse & keyboard config ready"
        );

        bindings
    })
}

/// The keys mouse & keyboard binds to each gamepad control (`controls.txt` when
/// FoxHound is active, else `bindings.ini` / `controls.ini`), first choice
/// first: what the key-cap prompts show (`xiaohu_game::prompts::use_bound_keys`).
pub fn bound_keys() -> Vec<(xiaohu_core::pad::PadControl, Vec<u8>)> {
    if foxhound_active() {
        return super::foxhound::bound_keys();
    }
    bound_keys_of(load_config())
}

fn bound_keys_of(cfg: &Bindings) -> Vec<(xiaohu_core::pad::PadControl, Vec<u8>)> {
    use xiaohu_core::pad::PadControl as C;

    let keys = |bit: u32| -> Vec<u8> {
        let mut found: Vec<u8> = Vec::new();
        for &(vk, bound) in &cfg.buttons {
            if bound == bit && !found.contains(&vk) {
                found.push(vk);
            }
        }
        found
    };
    let then = |mut first: Vec<u8>, more: &[u8]| -> Vec<u8> {
        for &vk in more {
            if !first.contains(&vk) {
                first.push(vk);
            }
        }
        first
    };
    let (ls_keys, rs_keys, rstick_keys, lt_keys, rt_keys) = if cfg.explicit_mouse_binds {
        (
            keys(LEFT_SHOULDER),
            keys(RIGHT_SHOULDER),
            keys(RIGHT_STICK),
            then(Vec::new(), &cfg.left_trigger_vks),
            then(Vec::new(), &cfg.right_trigger_vks),
        )
    } else {
        (
            then(keys(LEFT_SHOULDER), &[VK_XBUTTON1]),
            then(keys(RIGHT_SHOULDER), &[VK_XBUTTON2]),
            then(keys(RIGHT_STICK), &[VK_MBUTTON]),
            then(vec![VK_RBUTTON], &cfg.left_trigger_vks),
            then(vec![VK_LBUTTON], &cfg.right_trigger_vks),
        )
    };
    vec![
        (C::Menu, keys(MENU)),
        (C::View, keys(VIEW)),
        (C::A, keys(A)),
        (C::B, keys(B)),
        (C::X, keys(X)),
        (C::Y, keys(Y)),
        (C::Up, keys(UP)),
        (C::Down, keys(DOWN)),
        (C::Left, keys(LEFT)),
        (C::Right, keys(RIGHT)),
        (C::LeftShoulder, ls_keys),
        (C::RightShoulder, rs_keys),
        (C::LeftStick, keys(LEFT_STICK)),
        (C::RightStick, rstick_keys),
        (C::LeftTrigger, lt_keys),
        (C::RightTrigger, rt_keys),
        (C::LeftStickUp, cfg.move_up.clone()),
        (C::LeftStickDown, cfg.move_down.clone()),
        (C::LeftStickLeft, cfg.move_left.clone()),
        (C::LeftStickRight, cfg.move_right.clone()),
    ]
}

pub fn mouse_captured() -> bool {
    CAPTURED.load(Ordering::Relaxed)
}

/// The look sensitivity multiplier (1.0 nominal), also read by the direct
/// camera hook (`crate::mousehook`).
pub fn look_sensitivity() -> f32 {
    if foxhound_active() {
        return super::fox_input::current_controls().sensitivity.max(0.05);
    }
    let _ = load_config();
    let sens = f32::from_bits(SENS_BITS.load(Ordering::Relaxed)).max(0.005);
    if USE_BINDINGS_SCALE.load(Ordering::Relaxed) {
        (sens * BINDINGS_TO_CAMERA_SCALE).clamp(0.05, 10.0)
    } else {
        sens
    }
}

/// Whether vertical mouse look is inverted.
pub fn look_invert_y() -> bool {
    if foxhound_active() {
        return super::fox_input::current_controls().invert_y;
    }
    let _ = load_config();
    INVERT_Y.load(Ordering::Relaxed)
}

pub(super) fn foreground_is_ours() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        let mut pid = 0;
        // SAFETY: plain Win32 foreground query.
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) };
        pid == std::process::id()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Live mouse button bitmask: hardware `GetAsyncKeyState` ORed with WndProc
/// latches, cleared whenever focus is lost, the F1 menu is open, or the world
/// map is active.
pub(super) fn live_mouse_buttons() -> u32 {
    if !foreground_is_ours() || crate::settings::is_open() || crate::mapmouse::is_map_active() {
        return 0;
    }
    let mut mb = MOUSE_BUTTONS.load(Ordering::Relaxed);
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        // SAFETY: plain synchronous hardware key-state queries.
        unsafe {
            if GetAsyncKeyState(i32::from(VK_LBUTTON)) < 0 {
                mb |= MB_LEFT;
            }
            if GetAsyncKeyState(i32::from(VK_RBUTTON)) < 0 {
                mb |= MB_RIGHT;
            }
            if GetAsyncKeyState(i32::from(VK_MBUTTON)) < 0 {
                mb |= MB_MIDDLE;
            }
            if GetAsyncKeyState(i32::from(VK_XBUTTON1)) < 0 {
                mb |= MB_X1;
            }
            if GetAsyncKeyState(i32::from(VK_XBUTTON2)) < 0 {
                mb |= MB_X2;
            }
        }
    }
    mb
}

/// True when mouse button virtual key `vk` (`0x01`/`0x02`/`0x04`/`0x05`/`0x06`)
/// is currently held.
pub(super) fn mouse_button_held(vk: u8) -> bool {
    let mb = live_mouse_buttons();
    match vk {
        VK_LBUTTON => mb & MB_LEFT != 0,
        VK_RBUTTON => mb & MB_RIGHT != 0,
        VK_MBUTTON => mb & MB_MIDDLE != 0,
        VK_XBUTTON1 => mb & MB_X1 != 0,
        VK_XBUTTON2 => mb & MB_X2 != 0,
        _ => false,
    }
}

/// Drops all pending mouse look deltas and velocity filter state across both
/// Standard and FoxHound backends.
pub(super) fn clear_motion() {
    RAW_DX.store(0, Ordering::Relaxed);
    RAW_DY.store(0, Ordering::Relaxed);
    WHEEL_ACCUM.store(0, Ordering::Relaxed);
    crate::mousehook::clear_motion();
    super::fox_input::clear_motion();
    if let Ok(mut f) = LOOK_FILTER.lock() {
        f.vx = 0.0;
        f.vy = 0.0;
        f.last = None;
        f.last_motion = None;
    }
}

/// True when `point` is within `margin` pixels of any edge of `area` (or outside it).
#[cfg(windows)]
fn cursor_near_edge(
    area: &windows_sys::Win32::Foundation::RECT,
    point: windows_sys::Win32::Foundation::POINT,
    margin: i32,
) -> bool {
    let w = area.right - area.left;
    let h = area.bottom - area.top;
    if w <= 0 || h <= 0 {
        return false;
    }
    let mx = margin.min(w / 4);
    let my = margin.min(h / 4);
    point.x <= area.left + mx
        || point.x >= area.right - mx
        || point.y <= area.top + my
        || point.y >= area.bottom - my
}

fn should_capture_now() -> bool {
    if !mnk_enabled() || crate::settings::is_open() || crate::mapmouse::is_map_active() {
        return false;
    }
    if foxhound_active() {
        return super::fox_input::fox_capture();
    }
    true
}

/// Dedicated raw-input pump: receives `WM_INPUT` on a `HWND_MESSAGE` window
/// owned by its own `victory-rawinput` thread (`RIDEV_INPUTSINK` + foreground
/// check) so raw mouse deltas are never stalled behind title present waits.
#[cfg(windows)]
fn ensure_raw_input_thread() -> bool {
    use std::time::Duration;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    use windows_sys::core::{PCWSTR, w};

    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let spawned = std::thread::Builder::new()
            .name("victory-rawinput".into())
            .spawn(move || {
                use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
                use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
                const CLASS_NAME: PCWSTR = w!("victory.rawinput");
                const HWND_MESSAGE: HWND = (-3isize) as HWND;
                const RIDEV_INPUTSINK: u32 = 0x0000_0100;
                // SAFETY: message-only window and raw-input registration live on this thread.
                unsafe {
                    let hinst = GetModuleHandleW(std::ptr::null());
                    let wc = wm::WNDCLASSEXW {
                        cbSize: size_of::<wm::WNDCLASSEXW>() as u32,
                        style: 0,
                        lpfnWndProc: Some(raw_input_window_proc),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: hinst,
                        hIcon: std::ptr::null_mut(),
                        hCursor: std::ptr::null_mut(),
                        hbrBackground: std::ptr::null_mut(),
                        lpszMenuName: std::ptr::null(),
                        lpszClassName: CLASS_NAME,
                        hIconSm: std::ptr::null_mut(),
                    };
                    let _ = wm::RegisterClassExW(&wc);
                    let hwnd = wm::CreateWindowExW(
                        0,
                        CLASS_NAME,
                        w!(""),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        std::ptr::null_mut(),
                        hinst,
                        std::ptr::null(),
                    );
                    if hwnd.is_null() {
                        let _ = tx.send(false);
                        return;
                    }
                    let device = RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x02,
                        dwFlags: RIDEV_INPUTSINK,
                        hwndTarget: hwnd,
                    };
                    let ok =
                        RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32)
                            != 0;
                    if !ok {
                        wm::DestroyWindow(hwnd);
                        let _ = tx.send(false);
                        return;
                    }
                    tracing::info!("mouse: dedicated victory-rawinput thread started");
                    let _ = tx.send(true);
                    let mut msg = std::mem::zeroed::<wm::MSG>();
                    while wm::GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        wm::TranslateMessage(&msg);
                        wm::DispatchMessageW(&msg);
                    }
                }
            });
        match spawned {
            Ok(_) => rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false),
            Err(error) => {
                tracing::warn!(%error, "mouse: could not spawn victory-rawinput thread; falling back to title window");
                false
            }
        }
    })
}

#[cfg(windows)]
extern "system" fn raw_input_window_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    if message == wm::WM_INPUT {
        handle_raw_input_lparam(lparam, true);
    }
    // SAFETY: standard default processing (also performs required WM_INPUT cleanup).
    unsafe { wm::DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[cfg(windows)]
fn handle_raw_input_lparam(lparam: isize, check_foreground: bool) {
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE,
    };
    if !mnk_enabled() || crate::settings::is_open() || crate::mapmouse::is_map_active() {
        return;
    }
    if check_foreground && !foreground_is_ours() {
        return;
    }
    if !foxhound_active() && !CAPTURED.load(Ordering::Relaxed) {
        return;
    }
    let mut raw = std::mem::MaybeUninit::<RAWINPUT>::zeroed();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: valid `HRAWINPUT` from `WM_INPUT` and properly sized output struct.
    let got = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            raw.as_mut_ptr().cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if got == u32::MAX {
        return;
    }
    // SAFETY: `GetRawInputData` filled `raw`.
    let raw = unsafe { raw.assume_init() };
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: `dwType == RIM_TYPEMOUSE` selects the mouse union arm.
    let m = unsafe { raw.data.mouse };
    // Ignore absolute coordinates (tablets / remote desktop).
    if (m.usFlags & 1) != 0 {
        return;
    }
    if foxhound_active() {
        super::fox_input::mouse_moved(m.lLastX, m.lLastY);
    } else {
        RAW_DX.fetch_add(m.lLastX, Ordering::Relaxed);
        RAW_DY.fetch_add(m.lLastY, Ordering::Relaxed);
    }
    crate::mousehook::add_motion(m.lLastX, m.lLastY);
}

#[cfg(windows)]
pub fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    if !mnk_enabled() || REGISTERED.load(Ordering::Relaxed) {
        return;
    }
    if foxhound_active() {
        let _ = super::fox_input::current_controls();
    } else {
        let _ = load_config();
    }
    if super::fast_input() && ensure_raw_input_thread() {
        REGISTERED.store(true, Ordering::Relaxed);
        return;
    }
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
        usUsage: 0x02,     // HID_USAGE_GENERIC_MOUSE
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: one device description of the size given.
    let ok = unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if ok == 0 {
        tracing::warn!("mouse: RegisterRawInputDevices failed (will retry on next activation)");
    } else {
        REGISTERED.store(true, Ordering::Relaxed);
        tracing::info!("mouse: Raw Input registered on title window for KB+M camera control");
    }
}

#[cfg(windows)]
pub(crate) fn on_window_created(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    if !mnk_enabled() {
        return;
    }
    // SAFETY: top-level title window just created on this thread.
    unsafe {
        if !wm::GetParent(hwnd).is_null() {
            return;
        }
        register_raw_mouse(hwnd);
        wm::SetTimer(hwnd, KBM_CAPTURE_TIMER, 250, None);
    }
    set_capture(hwnd, true);
}

#[cfg(windows)]
pub(crate) fn on_alt_enter(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    if !mnk_enabled() {
        return;
    }
    // SAFETY: plain parent check on this window thread.
    if !unsafe { wm::GetParent(hwnd) }.is_null() {
        return;
    }
    set_capture(hwnd, true);
}

#[cfg(windows)]
pub fn set_capture(hwnd: windows_sys::Win32::Foundation::HWND, capture: bool) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    let want = capture && should_capture_now();
    let mut state = CAPTURE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: runs on the window thread; local geometry, balanced ShowCursor count.
    unsafe {
        if want && !wm::GetParent(hwnd).is_null() {
            return;
        }
        let active = want && wm::GetForegroundWindow() == hwnd && wm::IsIconic(hwnd) == 0;
        if !active {
            if state.window == hwnd as usize {
                wm::ClipCursor(std::ptr::null());
                for _ in 0..state.hidden {
                    wm::ShowCursor(1);
                }
                *state = CaptureState::default();
                CAPTURED.store(false, Ordering::Relaxed);
                MOUSE_BUTTONS.store(0, Ordering::Relaxed);
                clear_motion();
                tracing::debug!("mouse: released");
            }
            return;
        }
        if state.window != 0 && state.window != hwnd as usize {
            return;
        }
        let mut area = RECT::default();
        let mut origin = POINT::default();
        if wm::GetClientRect(hwnd, &mut area) == 0
            || ClientToScreen(hwnd, &mut origin) == 0
            || area.right <= 0
            || area.bottom <= 0
        {
            return;
        }
        let center = (origin.x + area.right / 2, origin.y + area.bottom / 2);
        area.left += origin.x;
        area.right += origin.x;
        area.top += origin.y;
        area.bottom += origin.y;
        if wm::ClipCursor(&area) == 0 {
            return;
        }
        let newly_captured = state.window == 0;
        if newly_captured {
            state.hidden = 1 + (wm::ShowCursor(0) + 1).max(0);
            for _ in 1..state.hidden {
                wm::ShowCursor(0);
            }
            CAPTURED.store(true, Ordering::Relaxed);
            tracing::debug!("mouse: captured for camera look");
        }
        let center_changed = state.center != center;
        state.window = hwnd as usize;
        state.center = center;
        // Keep the hidden cursor centered inside borderless windows so it never
        // pins against edges, auto-hide taskbars, or multi-monitor seams.
        // `SetCursorPos` never emits `WM_INPUT`, so raw deltas stay untouched.
        let mut pt = POINT::default();
        if newly_captured
            || center_changed
            || (wm::GetCursorPos(&mut pt) != 0 && cursor_near_edge(&area, pt, 64))
        {
            let _ = wm::SetCursorPos(center.0, center.1);
        }
    }
}

#[cfg(windows)]
pub(crate) fn handle_window_message(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> WindowAction {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    if !mnk_enabled() {
        return WindowAction::PassThrough;
    }

    if message == wm::WM_TIMER && wparam == KBM_CAPTURE_TIMER {
        set_capture(hwnd, true);
        return WindowAction::Handled(0);
    }

    // SAFETY: plain foreground check on the window thread.
    if message == wm::WM_SETCURSOR
        && (lparam as u16) == wm::HTCLIENT as u16
        && unsafe { wm::GetForegroundWindow() } == hwnd
    {
        let hide = should_capture_now();
        // SAFETY: window thread cursor update; null hides cursor, IDC_ARROW restores it.
        unsafe {
            wm::SetCursor(if hide {
                std::ptr::null_mut()
            } else {
                wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW)
            });
        }
        return WindowAction::Handled(1);
    }

    match message {
        wm::WM_NCDESTROY => {
            // SAFETY: window being destroyed on its owning thread.
            unsafe {
                wm::KillTimer(hwnd, KBM_CAPTURE_TIMER);
            }
            MAP_RELEASED.store(false, Ordering::Relaxed);
            crate::mapmouse::on_focus_lost();
            set_capture(hwnd, false);
            return WindowAction::PassThrough;
        }
        wm::WM_KILLFOCUS => {
            MAP_RELEASED.store(false, Ordering::Relaxed);
            crate::mapmouse::on_focus_lost();
            set_capture(hwnd, false);
            return WindowAction::PassThrough;
        }
        wm::WM_ACTIVATE => {
            let active = (wparam & 0xFFFF) != 0;
            if active {
                if !REGISTERED.load(Ordering::Relaxed) {
                    register_raw_mouse(hwnd);
                }
                // SAFETY: arm refresh timer on top-level window.
                unsafe {
                    if wm::GetParent(hwnd).is_null() {
                        wm::SetTimer(hwnd, KBM_CAPTURE_TIMER, 250, None);
                    }
                }
                set_capture(hwnd, true);
            } else {
                // SAFETY: stop refresh timer while inactive.
                unsafe {
                    wm::KillTimer(hwnd, KBM_CAPTURE_TIMER);
                }
                MAP_RELEASED.store(false, Ordering::Relaxed);
                crate::mapmouse::on_focus_lost();
                set_capture(hwnd, false);
            }
            return WindowAction::PassThrough;
        }
        wm::WM_SETFOCUS | wm::WM_MOVE | wm::WM_SIZE => {
            set_capture(hwnd, true);
            return WindowAction::PassThrough;
        }
        _ => {}
    }

    // Release mouse capture cleanly whenever the overlay settings menu is open.
    if crate::settings::is_open() {
        if CAPTURED.load(Ordering::Relaxed) {
            set_capture(hwnd, false);
        }
        return WindowAction::PassThrough;
    }

    // World map (`crate::mapmouse`): release cursor while map is open and let
    // `mapmouse` drive waypoint clicks, panning, and zoom; re-capture on close.
    let on_map = crate::mapmouse::is_map_active();
    if on_map {
        if CAPTURED.load(Ordering::Relaxed) {
            set_capture(hwnd, false);
            MAP_RELEASED.store(true, Ordering::Relaxed);
        }
        if matches!(
            message,
            wm::WM_MOUSEMOVE
                | wm::WM_LBUTTONDOWN
                | wm::WM_LBUTTONDBLCLK
                | wm::WM_LBUTTONUP
                | wm::WM_RBUTTONDOWN
                | wm::WM_RBUTTONDBLCLK
                | wm::WM_RBUTTONUP
                | wm::WM_MBUTTONDOWN
                | wm::WM_MBUTTONDBLCLK
                | wm::WM_MBUTTONUP
                | wm::WM_XBUTTONDOWN
                | wm::WM_XBUTTONDBLCLK
                | wm::WM_XBUTTONUP
                | wm::WM_MOUSEWHEEL
        ) {
            crate::mapmouse::on_message(hwnd, message, wparam, lparam);
        }
        return WindowAction::PassThrough;
    } else if MAP_RELEASED.swap(false, Ordering::Relaxed) {
        set_capture(hwnd, true);
    }

    if !REGISTERED.load(Ordering::Relaxed) {
        register_raw_mouse(hwnd);
    }

    match message {
        wm::WM_MOUSEMOVE => {
            set_capture(hwnd, true);
            WindowAction::DefProc
        }
        wm::WM_LBUTTONDOWN | wm::WM_LBUTTONDBLCLK => {
            if !CAPTURED.load(Ordering::Relaxed) {
                set_capture(hwnd, true);
            }
            MOUSE_BUTTONS.fetch_or(MB_LEFT, Ordering::Relaxed);
            WindowAction::DefProc
        }
        wm::WM_LBUTTONUP => {
            MOUSE_BUTTONS.fetch_and(!MB_LEFT, Ordering::Relaxed);
            WindowAction::DefProc
        }
        wm::WM_RBUTTONDOWN | wm::WM_RBUTTONDBLCLK => {
            MOUSE_BUTTONS.fetch_or(MB_RIGHT, Ordering::Relaxed);
            WindowAction::DefProc
        }
        wm::WM_RBUTTONUP => {
            MOUSE_BUTTONS.fetch_and(!MB_RIGHT, Ordering::Relaxed);
            WindowAction::DefProc
        }
        wm::WM_MBUTTONDOWN | wm::WM_MBUTTONDBLCLK => {
            MOUSE_BUTTONS.fetch_or(MB_MIDDLE, Ordering::Relaxed);
            WindowAction::DefProc
        }
        wm::WM_MBUTTONUP => {
            MOUSE_BUTTONS.fetch_and(!MB_MIDDLE, Ordering::Relaxed);
            WindowAction::DefProc
        }
        wm::WM_XBUTTONDOWN | wm::WM_XBUTTONDBLCLK => {
            let hi = (wparam >> 16) as u16;
            if hi & 1 != 0 {
                MOUSE_BUTTONS.fetch_or(MB_X1, Ordering::Relaxed);
            }
            if hi & 2 != 0 {
                MOUSE_BUTTONS.fetch_or(MB_X2, Ordering::Relaxed);
            }
            WindowAction::DefProc
        }
        wm::WM_XBUTTONUP => {
            let hi = (wparam >> 16) as u16;
            if hi & 1 != 0 {
                MOUSE_BUTTONS.fetch_and(!MB_X1, Ordering::Relaxed);
            }
            if hi & 2 != 0 {
                MOUSE_BUTTONS.fetch_and(!MB_X2, Ordering::Relaxed);
            }
            WindowAction::DefProc
        }
        wm::WM_MOUSEWHEEL => {
            if !foxhound_active() && CAPTURED.load(Ordering::Relaxed) {
                let delta = ((wparam >> 16) as u16) as i16;
                let signed = if WHEEL_INVERT.load(Ordering::Relaxed) {
                    -i32::from(delta)
                } else {
                    i32::from(delta)
                };
                WHEEL_ACCUM.fetch_add(signed, Ordering::Relaxed);
            }
            WindowAction::DefProc
        }
        wm::WM_MOUSEHWHEEL => WindowAction::DefProc,
        wm::WM_INPUT => {
            handle_raw_input_lparam(lparam, false);
            WindowAction::DefProc
        }
        wm::WM_KEYDOWN | wm::WM_SYSKEYDOWN => {
            if wparam == 0x70 /* VK_F1 */ || wparam == 0x79 /* VK_F10 */ {
                set_capture(hwnd, false);
            }
            WindowAction::DefProc
        }
        wm::WM_KEYUP
        | wm::WM_CHAR
        | wm::WM_DEADCHAR
        | wm::WM_SYSKEYUP
        | wm::WM_SYSCHAR
        | wm::WM_SYSDEADCHAR => WindowAction::DefProc,
        _ => WindowAction::PassThrough,
    }
}

struct LookFilter {
    vx: f32,
    vy: f32,
    last: Option<Instant>,
    last_motion: Option<Instant>,
}

static LOOK_FILTER: Mutex<LookFilter> = Mutex::new(LookFilter {
    vx: 0.0,
    vy: 0.0,
    last: None,
    last_motion: None,
});

/// Converts raw mouse counts into a responsive right-stick vector using the
/// velocity-filtered radial deadzone-clear curve (`0.24 + 0.76 * len.min(1.0)`).
fn smooth_mouse_stick(
    dx: f32,
    dy: f32,
    sens: f32,
    use_bindings_scale: bool,
    invert_y: bool,
) -> (f32, f32) {
    let now = Instant::now();
    let (vx, vy) = {
        let mut f = LOOK_FILTER.lock().unwrap_or_else(|e| e.into_inner());
        let dt = f
            .last
            .replace(now)
            .map(|t| now.duration_since(t).as_secs_f32())
            .unwrap_or(0.004)
            .clamp(0.001, 0.05);
        if dx != 0.0 || dy != 0.0 {
            f.last_motion = Some(now);
        }
        if f.last_motion
            .is_none_or(|t| now.duration_since(t).as_millis() >= 40)
        {
            f.vx = 0.0;
            f.vy = 0.0;
            return (0.0, 0.0);
        }
        let weight = 1.0 - (-dt / 0.020).exp();
        // `bindings.ini` defines Sensitivity as stick deflection per cursor pixel
        // over an 8 ms interval (`sens * 0.008 / dt`); `controls.ini` and
        // `VICTORY_MOUSE_SENS` use normalized `1.0` = full stick at 800 counts/sec
        // (`sens * 0.00125 / dt`).
        let scale = if use_bindings_scale {
            sens * 0.008 / dt
        } else {
            sens * 0.00125 / dt
        };
        let y_sign = if invert_y { 1.0 } else { -1.0 };
        let target_x = dx * scale;
        let target_y = dy * y_sign * scale;
        f.vx += weight * (target_x - f.vx);
        f.vy += weight * (target_y - f.vy);
        (f.vx, f.vy)
    };

    let length = vx.hypot(vy);
    if length <= 0.001 {
        return (0.0, 0.0);
    }
    let gain = (0.24 + 0.76 * length.min(1.0)) / length;
    ((vx * gain).clamp(-1.0, 1.0), (vy * gain).clamp(-1.0, 1.0))
}

/// Builds a `PadState` from Standard Mouse & Keyboard (`VICTORY_MNK=1` /
/// `bindings.ini` / `controls.ini`).
pub(super) fn mnk_pad(keys: &[KeyState]) -> PadState {
    if !foreground_is_ours() || crate::settings::is_open() {
        clear_motion();
        return PadState::default();
    }
    let cfg = load_config();
    let mb = live_mouse_buttons();
    let on = |vk: u8| -> f32 {
        if input_held(keys, mb, vk) {
            1.0
        } else {
            0.0
        }
    };
    let on_any = |vks: &[u8]| -> f32 {
        if any_input_held(keys, mb, vks) {
            1.0
        } else {
            0.0
        }
    };

    let mut buttons = cfg
        .buttons
        .iter()
        .filter(|(vk, _)| on(*vk) != 0.0)
        .fold(0u32, |all, (_, bit)| all | bit);

    if !cfg.explicit_mouse_binds {
        if mb & MB_MIDDLE != 0 {
            buttons |= RIGHT_STICK;
        }
        if mb & MB_X1 != 0 {
            buttons |= LEFT_SHOULDER;
        }
        if mb & MB_X2 != 0 {
            buttons |= RIGHT_SHOULDER;
        }
    }

    let wheel = WHEEL_ACCUM.swap(0, Ordering::Relaxed);
    if wheel > 0 {
        buttons |= LEFT;
    } else if wheel < 0 {
        buttons |= RIGHT;
    }

    let mut left_trigger = if cfg.explicit_mouse_binds {
        on_any(&cfg.left_trigger_vks)
    } else if mb & MB_RIGHT != 0 {
        1.0
    } else {
        on_any(&cfg.left_trigger_vks)
    };
    let mut right_trigger = if cfg.explicit_mouse_binds {
        on_any(&cfg.right_trigger_vks)
    } else if mb & MB_LEFT != 0 {
        1.0
    } else {
        on_any(&cfg.right_trigger_vks)
    };

    let map = crate::mapmouse::pad();
    for (pressed, bit) in [
        (map.a, A),
        (map.b, B),
        (map.x, X),
        (map.left_shoulder, LEFT_SHOULDER),
        (map.right_shoulder, RIGHT_SHOULDER),
    ] {
        if pressed {
            buttons |= bit;
        }
    }
    if map.left_trigger {
        left_trigger = 1.0;
    }
    if map.right_trigger {
        right_trigger = 1.0;
    }

    let dx = RAW_DX.swap(0, Ordering::Relaxed) as f32;
    let dy = RAW_DY.swap(0, Ordering::Relaxed) as f32;
    let sens = f32::from_bits(SENS_BITS.load(Ordering::Relaxed)).max(0.005);
    let use_bindings_scale = USE_BINDINGS_SCALE.load(Ordering::Relaxed);
    let (mut rx, mut ry) =
        if crate::mousehook::camera_live() || crate::mapmouse::is_map_active() {
            (0.0, 0.0)
        } else {
            smooth_mouse_stick(dx, dy, sens, use_bindings_scale, INVERT_Y.load(Ordering::Relaxed))
        };

    if !VEHICLE_AUTO_CENTER.load(Ordering::Relaxed) && rx.abs() < 0.02 && ry.abs() < 0.02 {
        // Leave stick neutral
    }

    if rx == 0.0 {
        rx = on(b'L') - on(b'J');
    }
    if ry == 0.0 {
        ry = on(b'I') - on(b'K');
    }

    PadState {
        buttons,
        left_trigger,
        right_trigger,
        left_x: on_any(&cfg.move_right) - on_any(&cfg.move_left),
        left_y: on_any(&cfg.move_up) - on_any(&cfg.move_down),
        right_x: rx,
        right_y: ry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ks(vk: u8) -> KeyState {
        KeyState {
            virtual_key: vk,
            ..Default::default()
        }
    }

    #[test]
    fn ini_parses_with_utf8_bom_comments_and_sections() {
        let raw = "\u{FEFF}sensitivity = 2.5 ; fast\r\n[Controls]\r\njump = E # remap jump\r\nsprint = LSHIFT\r\n";
        let map = parse_ini_text(raw);
        assert_eq!(map.get("sensitivity").map(String::as_str), Some("2.5"));
        assert_eq!(map.get("jump").map(String::as_str), Some("E"));
        assert_eq!(map.get("sprint").map(String::as_str), Some("LSHIFT"));
    }

    #[test]
    fn modifier_vks_match_left_and_right_host_keys() {
        let keys = [ks(0xA0), ks(0xA3), ks(0xA4)];
        assert!(key_held(&keys, 0x10), "generic SHIFT must match VK_LSHIFT");
        assert!(key_held(&keys, 0xA0), "explicit LSHIFT must match VK_LSHIFT");
        assert!(
            !key_held(&keys, 0xA1),
            "explicit RSHIFT must not match VK_LSHIFT"
        );
        assert!(key_held(&keys, 0x11), "generic CTRL must match VK_RCONTROL");
        assert!(key_held(&keys, 0x12), "generic ALT must match VK_LMENU");
    }

    fn default_bindings() -> Bindings {
        Bindings {
            buttons: vec![
                (0x1B, MENU),
                (b'V', VIEW),
                (0x10, A),
                (0x0D, A),
                (0x20, X),
                (b'R', B),
                (0x08, B),
                (b'F', Y),
                (b'E', RIGHT),
                (0x27, RIGHT),
                (0x09, LEFT_SHOULDER),
                (b'Q', RIGHT_SHOULDER),
                (0x11, LEFT_STICK),
                (b'C', RIGHT_STICK),
            ],
            left_trigger_vks: vec![b'Z'],
            right_trigger_vks: vec![b'X'],
            move_up: vec![b'W'],
            move_down: vec![b'S'],
            move_left: vec![b'A'],
            move_right: vec![b'D'],
            explicit_mouse_binds: false,
        }
    }

    fn keys_of(
        bound: &[(xiaohu_core::pad::PadControl, Vec<u8>)],
        control: xiaohu_core::pad::PadControl,
    ) -> Vec<u8> {
        bound
            .iter()
            .find(|(c, _)| *c == control)
            .map(|(_, keys)| keys.clone())
            .unwrap_or_default()
    }

    #[test]
    fn prompts_get_the_keys_that_drive_each_control() {
        use xiaohu_core::pad::PadControl as C;
        let bound = bound_keys_of(&default_bindings());
        assert_eq!(keys_of(&bound, C::Y), vec![b'F']);
        assert_eq!(keys_of(&bound, C::X), vec![0x20]);
        assert_eq!(keys_of(&bound, C::A), vec![0x10, 0x0D]);
        assert_eq!(keys_of(&bound, C::Right), vec![b'E', 0x27]);
        assert_eq!(keys_of(&bound, C::LeftStick), vec![0x11]);
        assert_eq!(keys_of(&bound, C::RightStick), vec![b'C', 0x04]);
        assert_eq!(keys_of(&bound, C::LeftShoulder), vec![0x09, 0x05]);
        assert_eq!(keys_of(&bound, C::RightTrigger), vec![0x01, b'X']);
        assert_eq!(keys_of(&bound, C::LeftTrigger), vec![0x02, b'Z']);
        assert_eq!(keys_of(&bound, C::LeftStickUp), vec![b'W']);
        assert!(keys_of(&bound, C::RightStickUp).is_empty());
    }

    #[test]
    fn a_key_bound_twice_to_one_control_is_listed_once() {
        use xiaohu_core::pad::PadControl as C;
        let mut cfg = default_bindings();
        cfg.buttons.push((b'F', Y));
        cfg.right_trigger_vks = vec![0x01];
        let bound = bound_keys_of(&cfg);
        assert_eq!(keys_of(&bound, C::Y), vec![b'F']);
        assert_eq!(keys_of(&bound, C::RightTrigger), vec![0x01]);
    }

    #[test]
    fn parse_vk_supports_extended_keys_and_mouse_buttons() {
        assert_eq!(parse_vk("SHIFT"), Some(0x10));
        assert_eq!(parse_vk("LSHIFT"), Some(0xA0));
        assert_eq!(parse_vk("RCTRL"), Some(0xA3));
        assert_eq!(parse_vk("F5"), Some(0x74));
        assert_eq!(parse_vk("NUM0"), Some(0x60));
        assert_eq!(parse_vk("0x45"), Some(0x45));
        assert_eq!(parse_vk("Mouse1"), Some(VK_LBUTTON));
        assert_eq!(parse_vk("Mouse2"), Some(VK_RBUTTON));
        assert_eq!(parse_vk("Mouse3"), Some(VK_MBUTTON));
        assert_eq!(parse_vk("Mouse4"), Some(VK_XBUTTON1));
        assert_eq!(parse_vk("Mouse5"), Some(VK_XBUTTON2));
        assert!(input_held(&[], MB_LEFT, VK_LBUTTON));
        assert!(input_held(&[], MB_RIGHT, VK_RBUTTON));
        assert!(input_held(&[], MB_MIDDLE, VK_MBUTTON));
    }

    #[test]
    fn victory_mnk_resolves_mode_and_seeds_default_bindings() {
        assert_eq!(
            resolve_mnk_backend(Some("1"), None, None),
            MnkBackend::Standard
        );
        assert_eq!(
            resolve_mnk_backend(Some("foxhound"), None, None),
            MnkBackend::FoxHound
        );
        assert_eq!(
            resolve_mnk_backend(Some("mapper"), None, None),
            MnkBackend::Mapper
        );
        assert_eq!(resolve_mnk_backend(Some("0"), None, None), MnkBackend::Off);
        assert_eq!(
            resolve_mnk_backend(Some("off"), None, None),
            MnkBackend::Off
        );
        assert_eq!(
            resolve_mnk_backend(Some("pad"), None, None),
            MnkBackend::Off
        );
        assert_eq!(resolve_mnk_backend(Some(""), None, None), MnkBackend::Off);
        assert_eq!(resolve_mnk_backend(None, None, None), MnkBackend::Off);
        assert_eq!(
            resolve_mnk_backend(None, Some("mnk"), None),
            MnkBackend::Standard
        );
        assert_eq!(
            resolve_mnk_backend(None, Some("foxhound"), None),
            MnkBackend::FoxHound
        );
        assert_eq!(
            resolve_mnk_backend(None, Some("pad"), None),
            MnkBackend::Off
        );
        assert_eq!(
            resolve_mnk_backend(None, None, Some(OsStr::new("bindings.ini"))),
            MnkBackend::Standard
        );
        // Explicit Off or FoxHound ignores stray bindings.ini env vars.
        assert_eq!(
            resolve_mnk_backend(Some("0"), None, Some(OsStr::new("bindings.ini"))),
            MnkBackend::Off
        );
        assert_eq!(
            resolve_mnk_backend(Some("foxhound"), None, Some(OsStr::new("bindings.ini"))),
            MnkBackend::FoxHound
        );

        let dir = std::env::temp_dir().join(format!("xiaohu-mnk-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            resolve_victory_bindings_path(None, None, Some(dir.as_os_str()), None),
            None
        );
        assert_eq!(
            resolve_victory_bindings_path(None, Some("foxhound"), Some(dir.as_os_str()), None),
            None
        );
        assert_eq!(
            resolve_victory_bindings_path(None, Some("mapper"), Some(dir.as_os_str()), None),
            None
        );
        let seeded = resolve_victory_bindings_path(None, Some("1"), Some(dir.as_os_str()), None)
            .expect("VICTORY_MNK=1 must resolve and seed bindings.ini");
        assert_eq!(seeded, dir.join("bindings.ini"));
        assert!(seeded.is_file());

        let parsed = parse_ini_text(&std::fs::read_to_string(&seeded).unwrap());
        let (cfg, sens, use_bindings_scale) = build_bindings(&parsed, true, 1.0, None);
        assert!(cfg.explicit_mouse_binds);
        assert!(use_bindings_scale);
        assert_eq!(cfg.right_trigger_vks, vec![VK_LBUTTON]);
        assert_eq!(cfg.left_trigger_vks, vec![VK_RBUTTON]);
        assert!(cfg.buttons.contains(&(VK_MBUTTON, RIGHT_STICK)));
        assert!(cfg.buttons.contains(&(b'F', Y)));
        // Sensitivity keeps its exact bindings.ini value (0.135) without 6.4x distortion.
        assert!((sens - 0.135).abs() < 1e-4);
        // Custom bindings.ini must not silently inject hardcoded secondary binds (P, M, E, 1-4).
        assert!(!cfg.buttons.iter().any(|&(vk, _)| matches!(vk, b'P' | b'M' | b'E' | b'1' | b'2' | b'3' | b'4')));

        let local = dir.join("local");
        let local_file =
            resolve_victory_bindings_path(None, Some("1"), None, Some(local.as_os_str()))
                .expect("LOCALAPPDATA fallback");
        assert_eq!(local_file, local.join("victory").join("bindings.ini"));
        assert!(local_file.is_file());

        let explicit = OsStr::new(r"C:\custom\bindings.ini");
        assert_eq!(
            resolve_victory_bindings_path(Some(explicit), Some("1"), Some(dir.as_os_str()), None),
            Some(PathBuf::from(explicit))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn borderless_edge_detection_handles_primary_and_secondary_monitors() {
        use windows_sys::Win32::Foundation::{POINT, RECT};
        let main = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        assert!(!cursor_near_edge(&main, POINT { x: 1280, y: 720 }, 64));
        assert!(cursor_near_edge(&main, POINT { x: 2559, y: 720 }, 64));
        assert!(cursor_near_edge(&main, POINT { x: 1280, y: 1439 }, 64));
        assert!(cursor_near_edge(&main, POINT { x: 10, y: 720 }, 64));
        let left_mon = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert!(!cursor_near_edge(&left_mon, POINT { x: -960, y: 540 }, 64));
        assert!(cursor_near_edge(&left_mon, POINT { x: -10, y: 540 }, 64));
        assert!(cursor_near_edge(&left_mon, POINT { x: -1910, y: 540 }, 64));
    }
}
