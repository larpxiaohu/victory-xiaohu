//! Full Mouse & Keyboard support for Xiaohu (`VICTORY_MNK=1`,
//! `VICTORY_MNK_BINDINGS`, `XIAOHU_CONTROLS=auto|mnk|pad`).
//!
//! - Raw Input (`WM_INPUT`) mouse look mapped smoothly to the right analog stick
//! - Mouse buttons: LMB = Right Trigger (Shoot/Gas), RMB = Left Trigger (Aim/Brake),
//!   MMB = Right Stick Click, XButton1 = LB, XButton2 = RB (all rebindable via
//!   `Mouse1`..`Mouse5` in `bindings.ini` / `controls.ini`)
//! - Scroll wheel (`WM_MOUSEWHEEL`) for weapon/radio cycling (`VICTORY_WHEEL_SCROLL_INVERT` / `XIAOHU_WHEEL_SCROLL_INVERT`)
//! - Auto-wires & seeds `%LOCALAPPDATA%\victory\bindings.ini` when `VICTORY_MNK=1`
//!   and `VICTORY_MNK_BINDINGS` is unset, alongside `controls.ini` support
//! - Auto cursor capture on window click (when in `mnk` mode or no controller used),
//!   auto release on focus loss, settings menu open, or `Alt+Tab`
//! - On the world map the mouse is let go and drives the map (`crate::mapmouse`:
//!   click = waypoint, drag = pan, wheel = zoom); it is taken back when the map closes

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::time::Instant;

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER, RIGHT_STICK,
    UP, VIEW, X, Y, KeyState,
};

/// Default Xiaohu `bindings.ini` seeded into `%LOCALAPPDATA%\victory\bindings.ini`
/// (or `%VICTORY_HOME%\bindings.ini`) when `VICTORY_MNK=1` and `VICTORY_MNK_BINDINGS`
/// is unset.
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

/// Conversion factor from Xiaohu `bindings.ini` sensitivity (`0.008 / dt`,
/// default `0.135`) to `smooth_mouse_stick`'s `0.00125 / dt` scale (`0.008 / 0.00125 = 6.4`).
const BINDINGS_INI_SENS_SCALE: f32 = 0.008 / 0.00125;

const VK_LBUTTON: u8 = 0x01;
const VK_RBUTTON: u8 = 0x02;
const VK_MBUTTON: u8 = 0x04;
const VK_XBUTTON1: u8 = 0x05;
const VK_XBUTTON2: u8 = 0x06;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlsMode {
    Auto,
    Mnk,
    Pad,
}

fn is_mnk_truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "mnk" | "kbm" | "kb" | "mouse" | "keyboard" | "direct" | "foxhound" | "mapper"
    )
}

fn is_mnk_falsy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "pad" | "controller" | "gamepad"
    )
}

fn resolve_controls_mode(
    victory_mnk: Option<&str>,
    controls: Option<&str>,
    victory_bindings: Option<&OsStr>,
) -> ControlsMode {
    if let Some(v) = victory_mnk.map(str::trim).filter(|s| !s.is_empty()) {
        if is_mnk_truthy(v) {
            return ControlsMode::Mnk;
        }
        if is_mnk_falsy(v) {
            return ControlsMode::Pad;
        }
    }
    if let Some(v) = controls.map(str::trim).filter(|s| !s.is_empty()) {
        match v.to_ascii_lowercase().as_str() {
            "mnk" | "kbm" | "kb" | "mouse" | "keyboard" => return ControlsMode::Mnk,
            "pad" | "controller" | "gamepad" => return ControlsMode::Pad,
            "auto" => return ControlsMode::Auto,
            _ => {}
        }
    }
    if victory_bindings.is_some_and(|p| !p.is_empty()) {
        return ControlsMode::Mnk;
    }
    ControlsMode::Auto
}

pub fn controls_mode() -> ControlsMode {
    static MODE: OnceLock<ControlsMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let victory_mnk = std::env::var("VICTORY_MNK").ok();
        let controls = std::env::var("VICTORY_CONTROLS")
            .or_else(|_| std::env::var("XIAOHU_CONTROLS"))
            .or_else(|_| std::env::var("DARNER_CONTROLS"))
            .ok();
        let bindings = std::env::var_os("VICTORY_MNK_BINDINGS");
        resolve_controls_mode(
            victory_mnk.as_deref(),
            controls.as_deref(),
            bindings.as_deref(),
        )
    })
}

pub fn mnk_enabled() -> bool {
    controls_mode() != ControlsMode::Pad
}

fn resolve_victory_bindings_path(
    explicit: Option<&OsStr>,
    mnk: Option<&str>,
    victory_home: Option<&OsStr>,
    local_appdata: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(file) = explicit.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(file));
    }
    if !mnk.is_some_and(is_mnk_truthy) {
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

struct Bindings {
    // Map of virtual key code (keyboard or mouse button 0x01..=0x06) -> button bit
    buttons: Vec<(u8, u32)>,
    left_trigger_vks: Vec<u8>,
    right_trigger_vks: Vec<u8>,
    move_up: Vec<u8>,
    move_down: Vec<u8>,
    move_left: Vec<u8>,
    move_right: Vec<u8>,
    /// True when the loaded INI explicitly mapped mouse buttons (`Mouse1`..`Mouse5`),
    /// such as Xiaohu's `bindings.ini`.
    explicit_mouse_binds: bool,
}

fn is_mouse_vk(vk: u8) -> bool {
    matches!(vk, VK_LBUTTON | VK_RBUTTON | VK_MBUTTON | VK_XBUTTON1 | VK_XBUTTON2)
}

fn parse_vk(name: &str) -> Option<u8> {
    let s = name.trim().to_ascii_uppercase();
    if s.len() == 1 {
        let b = s.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Some(b);
        }
    }
    if let Some(hex) = s.strip_prefix("0X") {
        if let Ok(v) = u8::from_str_radix(hex, 16) {
            return Some(v);
        }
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
    // `gameinput::host::keys()` intentionally omits generic VK_SHIFT/CONTROL/MENU
    // (0x10..=0x12) and reports left/right virtual keys (0xA0..=0xA5) instead.
    match vk {
        0x10 => keys.iter().any(|k| matches!(k.virtual_key, 0x10 | 0xA0 | 0xA1)),
        0x11 => keys.iter().any(|k| matches!(k.virtual_key, 0x11 | 0xA2 | 0xA3)),
        0x12 => keys.iter().any(|k| matches!(k.virtual_key, 0x12 | 0xA4 | 0xA5)),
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

fn build_bindings(
    custom: &HashMap<String, String>,
    is_victory_bindings: bool,
    base_sens: f32,
    victory_sens_override: Option<f32>,
) -> (Bindings, f32) {
    let mut sens = base_sens;
    if let Some(v) = custom
        .get("sensitivity")
        .or_else(|| custom.get("mouse_sensitivity"))
        .and_then(|s| s.parse::<f32>().ok())
    {
        if v.is_finite() && v >= 0.01 {
            sens = if is_victory_bindings {
                (v * BINDINGS_INI_SENS_SCALE).clamp(0.05, 10.0)
            } else {
                v
            };
        }
    }
    if let Some(v) = victory_sens_override {
        sens = v;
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

    // Collect every VK explicitly named by the user so secondary convenience
    // defaults (P, M, E, 1-4) never collide with a custom binding.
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

    // Supports both controls.ini names (sprint, jump, enter_vehicle, ...)
    // and Xiaohu bindings.ini names (A, X, Y, B, LB, RB, LS, RS, Menu, View, DpadUp, MoveUp, ...),
    // including comma-separated multi-key binds (e.g. `A = Shift, Enter`) and mouse buttons (`Mouse1`..`Mouse5`).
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
    (bindings, sens)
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

        let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
        if let Some(p) = resolve_victory_bindings_path(
            explicit_victory.as_deref(),
            mnk_env.as_deref(),
            victory_home.as_deref(),
            local_appdata.as_deref(),
        ) {
            candidates.push((p, true));
        }
        if let Ok(explicit) = std::env::var("XIAOHU_CONTROLS_INI") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                candidates.push((PathBuf::from(trimmed), false));
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(root) = exe.parent().and_then(|p| p.parent()) {
                candidates.push((root.join("controls.ini"), false));
                candidates.push((root.join("data").join("7952987A").join("controls.ini"), false));
            }
            if let Some(bin) = exe.parent() {
                candidates.push((bin.join("controls.ini"), false));
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push((cwd.join("controls.ini"), false));
        }
        if let Some(existing) = existing_victory_bindings_path(
            victory_home.as_deref(),
            local_appdata.as_deref(),
        ) && !candidates.iter().any(|(p, _)| p == &existing)
        {
            candidates.push((existing, true));
        }

        let mut custom: HashMap<String, String> = HashMap::new();
        let mut is_victory_bindings = false;
        for (path, is_bindings) in candidates {
            if let Ok(text) = std::fs::read_to_string(&path) {
                custom = parse_ini_text(&text);
                is_victory_bindings = is_bindings;
                tracing::info!(
                    path = %path.display(),
                    entries = custom.len(),
                    format = if is_bindings { "bindings.ini" } else { "controls.ini" },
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

        let (bindings, sens) = build_bindings(
            &custom,
            is_victory_bindings,
            base_sens,
            victory_sens_override,
        );

        SENS_BITS.store(sens.to_bits(), Ordering::Relaxed);
        INVERT_Y.store(invert_y, Ordering::Relaxed);
        WHEEL_INVERT.store(wheel_inv, Ordering::Relaxed);
        VEHICLE_AUTO_CENTER.store(auto_center, Ordering::Relaxed);

        tracing::info!(
            sensitivity = sens,
            invert_y,
            wheel_invert = wheel_inv,
            binds = bindings.buttons.len(),
            explicit_mouse_binds = bindings.explicit_mouse_binds,
            "mouse & keyboard config ready"
        );

        bindings
    })
}

/// The keys mouse & keyboard binds to each gamepad control (`controls.ini`,
/// or the defaults), first choice first: what the key-cap prompts show
/// (`xiaohu_game::prompts::use_bound_keys`). The right stick's directions are
/// the mouse and are left out, so their prompts keep the stick's picture.
pub fn bound_keys() -> Vec<(xiaohu_core::pad::PadControl, Vec<u8>)> {
    bound_keys_of(load_config())
}

fn bound_keys_of(cfg: &Bindings) -> Vec<(xiaohu_core::pad::PadControl, Vec<u8>)> {
    use xiaohu_core::pad::PadControl as C;

    // In the order `load_config` binds them, which puts a control's named
    // action (sprint, enter_vehicle, interact, ...) before its extra keys.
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
            // The mouse buttons are the triggers first (`mnk_pad`): aim and shoot.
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

/// The look sensitivity (`controls.ini` `sensitivity`, `XIAOHU_MOUSE_SENS`; 1.0 by default),
/// also the direct camera's multiplier (`mousehook`).
pub fn look_sensitivity() -> f32 {
    let _ = load_config();
    f32::from_bits(SENS_BITS.load(Ordering::Relaxed)).max(0.01)
}

/// Whether the mouse's vertical look is inverted (`invert_y`).
pub fn look_invert_y() -> bool {
    let _ = load_config();
    INVERT_Y.load(Ordering::Relaxed)
}

#[cfg(windows)]
pub fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    if !mnk_enabled() || REGISTERED.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = load_config();
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
        usUsage: 0x02,     // HID_USAGE_GENERIC_MOUSE
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    let ok = unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if ok == 0 {
        tracing::warn!("mouse: RegisterRawInputDevices failed");
    } else {
        tracing::info!("mouse: Raw Input registered for KB+M camera control");
    }
}

#[cfg(windows)]
pub fn set_capture(hwnd: windows_sys::Win32::Foundation::HWND, capture: bool) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClientRect, ShowCursor};
    let prev = CAPTURED.swap(capture, Ordering::Relaxed);
    if prev == capture {
        return;
    }
    unsafe {
        if capture {
            let mut rc = RECT::default();
            if GetClientRect(hwnd, &mut rc) != 0 {
                let mut tl = windows_sys::Win32::Foundation::POINT { x: rc.left, y: rc.top };
                let mut br = windows_sys::Win32::Foundation::POINT { x: rc.right, y: rc.bottom };
                ClientToScreen(hwnd, &mut tl);
                ClientToScreen(hwnd, &mut br);
                let clip = RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y };
                ClipCursor(&clip);
            }
            while ShowCursor(0) >= 0 {}
            tracing::debug!("mouse: captured for camera look");
        } else {
            ClipCursor(std::ptr::null());
            while ShowCursor(1) < 0 {}
            MOUSE_BUTTONS.store(0, Ordering::Relaxed);
            RAW_DX.store(0, Ordering::Relaxed);
            RAW_DY.store(0, Ordering::Relaxed);
            crate::mousehook::clear_motion();
            if let Ok(mut f) = LOOK_FILTER.lock() {
                f.vx = 0.0;
                f.vy = 0.0;
                f.last = None;
                f.last_motion = None;
            }
            tracing::debug!("mouse: released");
        }
    }
}

#[cfg(windows)]
pub fn handle_window_message(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> bool {
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    if !mnk_enabled() {
        return false;
    }
    if !REGISTERED.load(Ordering::Relaxed) {
        register_raw_mouse(hwnd);
    }

    // Release mouse capture cleanly whenever the overlay settings menu opens.
    if crate::settings::is_open() {
        if CAPTURED.load(Ordering::Relaxed) {
            set_capture(hwnd, false);
        }
        return false;
    }

    // The world map (`crate::mapmouse`, build 1.0.2.1): while it is open the
    // mouse is let go and its messages drive the map; the capture comes back
    // with the first mouse move after the map closes.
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
                | wm::WM_LBUTTONUP
                | wm::WM_RBUTTONDOWN
                | wm::WM_RBUTTONUP
                | wm::WM_MBUTTONDOWN
                | wm::WM_MBUTTONUP
                | wm::WM_XBUTTONDOWN
                | wm::WM_MOUSEWHEEL
        ) {
            crate::mapmouse::on_message(hwnd, message, wparam, lparam);
            return false;
        }
    } else if MAP_RELEASED.load(Ordering::Relaxed)
        && matches!(message, wm::WM_MOUSEMOVE | wm::WM_INPUT)
        && !crate::settings::is_open()
    {
        MAP_RELEASED.store(false, Ordering::Relaxed);
        set_capture(hwnd, true);
    }

    match message {
        wm::WM_KILLFOCUS => {
            MAP_RELEASED.store(false, Ordering::Relaxed);
            crate::mapmouse::on_focus_lost();
            set_capture(hwnd, false);
            false
        }
        wm::WM_ACTIVATE => {
            if (wparam & 0xFFFF) == 0 {
                MAP_RELEASED.store(false, Ordering::Relaxed);
                crate::mapmouse::on_focus_lost();
                set_capture(hwnd, false);
            }
            false
        }
        wm::WM_LBUTTONDOWN => {
            if !CAPTURED.load(Ordering::Relaxed)
                && (controls_mode() == ControlsMode::Mnk
                    || !super::HOST_PAD_USED.load(Ordering::Relaxed))
            {
                set_capture(hwnd, true);
                return true;
            }
            MOUSE_BUTTONS.fetch_or(MB_LEFT, Ordering::Relaxed);
            false
        }
        wm::WM_LBUTTONUP => {
            MOUSE_BUTTONS.fetch_and(!MB_LEFT, Ordering::Relaxed);
            false
        }
        wm::WM_RBUTTONDOWN => {
            MOUSE_BUTTONS.fetch_or(MB_RIGHT, Ordering::Relaxed);
            false
        }
        wm::WM_RBUTTONUP => {
            MOUSE_BUTTONS.fetch_and(!MB_RIGHT, Ordering::Relaxed);
            false
        }
        wm::WM_MBUTTONDOWN => {
            MOUSE_BUTTONS.fetch_or(MB_MIDDLE, Ordering::Relaxed);
            false
        }
        wm::WM_MBUTTONUP => {
            MOUSE_BUTTONS.fetch_and(!MB_MIDDLE, Ordering::Relaxed);
            false
        }
        wm::WM_XBUTTONDOWN => {
            let hi = (wparam >> 16) as u16;
            if hi == 1 {
                MOUSE_BUTTONS.fetch_or(MB_X1, Ordering::Relaxed);
            } else if hi == 2 {
                MOUSE_BUTTONS.fetch_or(MB_X2, Ordering::Relaxed);
            }
            false
        }
        wm::WM_XBUTTONUP => {
            let hi = (wparam >> 16) as u16;
            if hi == 1 {
                MOUSE_BUTTONS.fetch_and(!MB_X1, Ordering::Relaxed);
            } else if hi == 2 {
                MOUSE_BUTTONS.fetch_and(!MB_X2, Ordering::Relaxed);
            }
            false
        }
        wm::WM_MOUSEWHEEL => {
            if CAPTURED.load(Ordering::Relaxed) {
                let delta = ((wparam >> 16) as u16) as i16;
                let signed = if WHEEL_INVERT.load(Ordering::Relaxed) {
                    -i32::from(delta)
                } else {
                    i32::from(delta)
                };
                WHEEL_ACCUM.fetch_add(signed, Ordering::Relaxed);
            }
            false
        }
        wm::WM_KEYDOWN => {
            // F1 or F10 releases mouse capture cleanly when opening the settings menu
            if wparam == 0x70 /* VK_F1 */ || wparam == 0x79 /* VK_F10 */ {
                set_capture(hwnd, false);
            }
            false
        }
        wm::WM_INPUT => {
            if !CAPTURED.load(Ordering::Relaxed) {
                return false;
            }
            let mut raw = std::mem::MaybeUninit::<RAWINPUT>::zeroed();
            let mut size = size_of::<RAWINPUT>() as u32;
            let got = unsafe {
                GetRawInputData(
                    lparam as HRAWINPUT,
                    RID_INPUT,
                    raw.as_mut_ptr().cast(),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                )
            };
            if got != u32::MAX {
                let raw = unsafe { raw.assume_init() };
                if raw.header.dwType == RIM_TYPEMOUSE as u32 {
                    let m = unsafe { raw.data.mouse };
                    if (m.usFlags & 1) == 0 {
                        // Relative motion
                        RAW_DX.fetch_add(m.lLastX, Ordering::Relaxed);
                        RAW_DY.fetch_add(m.lLastY, Ordering::Relaxed);
                        // The direct camera's share (XIAOHU_MOUSE_CAMERA=direct; nothing otherwise).
                        crate::mousehook::add_motion(m.lLastX, m.lLastY);
                    }
                }
            }
            false
        }
        _ => false,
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
/// velocity-filtered radial deadzone-clear curve (`0.24 + 0.76 * len.min(1.0)`,
/// ported from Darner contributors, GPL-3.0-or-later).
/// Clearing the game's ~0.24 right-stick deadzone radially preserves exact aim
/// direction while keeping slow and fast mouse sweeps responsive (Issues #11, #30).
fn smooth_mouse_stick(dx: f32, dy: f32, sens: f32, invert_y: bool) -> (f32, f32) {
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
        // Exponential smoothing (~20 ms tau).
        let weight = 1.0 - (-dt / 0.020).exp();
        // Scale so `sensitivity = 1.0` maps ~800 counts/sec to full stick deflection
        // (responsive PC-like feel; scales linearly with `sensitivity` in controls.ini / bindings.ini).
        let scale = sens * 0.00125 / dt;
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
    // Radial deadzone clear (0.24 floor, linear to 1.0) preserving exact angle.
    let gain = (0.24 + 0.76 * length.min(1.0)) / length;
    ((vx * gain).clamp(-1.0, 1.0), (vy * gain).clamp(-1.0, 1.0))
}

/// Builds a `PadState` from PC Mouse & Keyboard when `VICTORY_MNK=1`,
/// `XIAOHU_CONTROLS=mnk`, or mouse is captured in `auto` mode.
pub(super) fn mnk_pad(keys: &[KeyState]) -> PadState {
    let cfg = load_config();
    let mb = if CAPTURED.load(Ordering::Relaxed) {
        MOUSE_BUTTONS.load(Ordering::Relaxed)
    } else {
        0
    };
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
    } else {
        // Keep side buttons convenient for LB/RB unless the user rebound them explicitly.
        if mb & MB_X1 != 0 && !cfg.buttons.iter().any(|&(vk, _)| vk == VK_XBUTTON1) {
            buttons |= LEFT_SHOULDER;
        }
        if mb & MB_X2 != 0 && !cfg.buttons.iter().any(|&(vk, _)| vk == VK_XBUTTON2) {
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

    // The world map's clicks (`crate::mapmouse`): short presses of A, B, X,
    // LB, RB and the triggers.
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
    let sens = f32::from_bits(SENS_BITS.load(Ordering::Relaxed)).max(0.01);
    // With the direct camera (VICTORY_MOUSE_CAMERA=direct / XIAOHU_MOUSE_CAMERA=direct) live,
    // the mouse turns the camera itself (`mousehook`), not the stick; in menus, the map and
    // the weapon wheel it stays here.
    let (mut rx, mut ry) = if crate::mousehook::camera_live() {
        (0.0, 0.0)
    } else {
        smooth_mouse_stick(dx, dy, sens, INVERT_Y.load(Ordering::Relaxed))
    };

    // If vehicle auto-center is disabled, keep tiny deadzone-breaking nudge only when moving
    if !VEHICLE_AUTO_CENTER.load(Ordering::Relaxed) && rx.abs() < 0.02 && ry.abs() < 0.02 {
        // Leave stick neutral
    }

    // Keyboard arrow-style fallback for right stick (I/J/K/L) if mouse isn't moving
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
        // Host reports VK_LSHIFT (0xA0), VK_RCONTROL (0xA3), VK_LMENU (0xA4)
        let keys = [ks(0xA0), ks(0xA3), ks(0xA4)];
        assert!(key_held(&keys, 0x10), "generic SHIFT must match VK_LSHIFT");
        assert!(key_held(&keys, 0xA0), "explicit LSHIFT must match VK_LSHIFT");
        assert!(!key_held(&keys, 0xA1), "explicit RSHIFT must not match VK_LSHIFT");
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
        // Issue #62: the prompts named the stand-in pad's keys (Y, X, C, F, ...)
        // while mouse & keyboard reads these.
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
        // The mouse is the right stick: no keys, so its prompts stay a stick.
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
        assert_eq!(resolve_controls_mode(Some("1"), None, None), ControlsMode::Mnk);
        assert_eq!(resolve_controls_mode(Some("0"), None, None), ControlsMode::Pad);
        assert_eq!(
            resolve_controls_mode(None, None, Some(OsStr::new("bindings.ini"))),
            ControlsMode::Mnk
        );
        assert_eq!(resolve_controls_mode(None, Some("pad"), None), ControlsMode::Pad);
        assert_eq!(resolve_controls_mode(None, None, None), ControlsMode::Auto);

        let dir = std::env::temp_dir().join(format!("xiaohu-mnk-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            resolve_victory_bindings_path(None, None, Some(dir.as_os_str()), None),
            None
        );
        let seeded = resolve_victory_bindings_path(None, Some("1"), Some(dir.as_os_str()), None)
            .expect("VICTORY_MNK=1 must resolve and seed bindings.ini");
        assert_eq!(seeded, dir.join("bindings.ini"));
        assert!(seeded.is_file());

        let parsed = parse_ini_text(&std::fs::read_to_string(&seeded).unwrap());
        let (cfg, sens) = build_bindings(&parsed, true, 1.0, None);
        assert!(cfg.explicit_mouse_binds);
        assert_eq!(cfg.right_trigger_vks, vec![VK_LBUTTON]);
        assert_eq!(cfg.left_trigger_vks, vec![VK_RBUTTON]);
        assert!(cfg.buttons.contains(&(VK_MBUTTON, RIGHT_STICK)));
        assert!(cfg.buttons.contains(&(b'F', Y)));
        assert!((sens - (0.135 * BINDINGS_INI_SENS_SCALE)).abs() < 1e-4);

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
}
