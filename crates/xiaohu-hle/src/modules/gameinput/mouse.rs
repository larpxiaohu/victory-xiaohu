//! Full Mouse & Keyboard support for Xiaohu (`VICTORY_MNK=off|1|foxhound|mapper`,
//! `VICTORY_MNK_BINDINGS`, `XIAOHU_CONTROLS=mnk|foxhound|mapper|pad`).
//!
//! Backends ([`MnkBackend`]):
//! - [`MnkBackend::Off`]: unset / `""` / `"0"` / `"off"` / `"pad"` (unless
//!   `XIAOHU_CONTROLS` explicitly enables M&K). Zero mouse capture, zero
//!   virtual pad override, zero `mapmouse`/`mousehook`/`vehicle` interference.
//! - [`MnkBackend::FoxHound`]: `VICTORY_MNK=foxhound` — runs FoxHound
//!   `controls.txt` (`fox_input::sample`), ignoring `bindings.ini` completely.
//! - [`MnkBackend::Mapper`]: `VICTORY_MNK=mapper` — routes to FoxHound
//!   `controls.txt`.
//! - [`MnkBackend::Standard`]: `VICTORY_MNK=1` / `on` / `mnk` — loads
//!   `bindings.ini` (auto-seeded at `%LOCALAPPDATA%\victory\bindings.ini` when
//!   unset) or `controls.ini`, supporting live F1 -> Controls editing, profiles
//!   (`Modern PC` / `Classic PC` / `Custom`), keyboard driving, vehicle camera
//!   auto-center (`on` / `auto` 1.5 s / `off`), opt-in walk/unarmed melee/ADS
//!   sensitivity, 1-button focus (`LS+RS`), and `Alt` right-stick mouse mode.
//!
//! Shared window capture & raw input:
//! - Dedicated `victory-rawinput` `HWND_MESSAGE` thread (`RIDEV_INPUTSINK` +
//!   foreground check) with fallback to top-level window registration
//! - 1x1 centre-locked cursor (`ClipCursor` at client centre) while captured so
//!   relative Raw Input deltas never stall at window edges
//! - Auto-capture on start, `WM_ACTIVATE`, `WM_SETFOCUS`, `WM_MOVE`, `WM_SIZE`,
//!   `Alt+Enter`, and a 250 ms refresh timer; auto-release on focus loss,
//!   F1/F10 settings menu open, world map open (`crate::mapmouse`), or `F6` toggle
//! - Live mouse buttons (`GetAsyncKeyState` ORed with WndProc latches, including
//!   `WM_*BUTTONDBLCLK` so rapid clicks never drop)

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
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
# Edit while the game is closed, or live via F1 -> Controls.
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
/// (`0.008 / dt`) and the normalized `1.0` scale (`0.00125 / dt`), used when
/// translating `bindings.ini` sensitivity for the direct camera hook.
const BINDINGS_TO_CAMERA_SCALE: f32 = 0.008 / 0.00125;

const VK_LBUTTON: u8 = 0x01;
const VK_RBUTTON: u8 = 0x02;
const VK_MBUTTON: u8 = 0x04;
const VK_XBUTTON1: u8 = 0x05;
const VK_XBUTTON2: u8 = 0x06;

const MIN_SENS: f32 = 0.05;
const MIN_BINDINGS_SENS: f32 = 0.005;
const MAX_SENS: f32 = 10.0;
const DEFAULT_WALK_SCALE: f32 = 0.4;

/// Refresh timer ID for M&K mouse capture and centre-lock maintenance.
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

/// Vehicle camera auto-center mode (`vehicle_auto_center` / `XIAOHU_VEHICLE_AUTO_CENTER`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AutoCenterMode {
    /// Stock title behavior: auto-center vehicle camera normally.
    #[default]
    On = 0,
    /// Hold camera free for 1.5 s after mouse motion, then auto-center smoothly.
    Auto = 1,
    /// Never auto-center vehicle camera while in a vehicle.
    Off = 2,
}

impl AutoCenterMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }

    pub fn ini_value(self) -> &'static str {
        match self {
            Self::On => "1",
            Self::Auto => "auto",
            Self::Off => "0",
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Auto,
            2 => Self::Off,
            _ => Self::On,
        }
    }

    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "auto" | "delay" | "pc" => Some(Self::Auto),
            "0" | "off" | "false" | "no" => Some(Self::Off),
            "1" | "on" | "true" | "yes" => Some(Self::On),
            _ => None,
        }
    }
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
            .ok();
        let bindings = std::env::var_os("VICTORY_MNK_BINDINGS");
        let backend = resolve_mnk_backend(
            victory_mnk.as_deref(),
            controls.as_deref(),
            bindings.as_deref(),
        );
        if backend == MnkBackend::Mapper {
            tracing::info!("mapper mode routed to FoxHound controls.txt backend");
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

fn user_config_dir(
    victory_home: Option<&OsStr>,
    local_appdata: Option<&OsStr>,
) -> Option<PathBuf> {
    victory_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            local_appdata
                .filter(|v| !v.is_empty())
                .map(|d| PathBuf::from(d).join("victory"))
        })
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
    let home = user_config_dir(victory_home, local_appdata)?;
    let file = home.join("bindings.ini");
    if !file.is_file() {
        let _ = save_atomic(&file, DEFAULT_BINDINGS_INI);
    }
    Some(file)
}

fn existing_victory_bindings_path(
    victory_home: Option<&OsStr>,
    local_appdata: Option<&OsStr>,
) -> Option<PathBuf> {
    let home = user_config_dir(victory_home, local_appdata)?;
    let file = home.join("bindings.ini");
    file.is_file().then_some(file)
}

fn default_controls_save_path_for(
    explicit_bindings: Option<&OsStr>,
    explicit_controls: Option<&str>,
    victory_home: Option<&OsStr>,
    local_appdata: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit_bindings.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    if let Some(explicit) = explicit_controls.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    user_config_dir(victory_home, local_appdata).map(|dir| dir.join("controls.ini"))
}

fn default_controls_save_path() -> Option<PathBuf> {
    let explicit_bindings = std::env::var_os("VICTORY_MNK_BINDINGS");
    let explicit_controls = std::env::var("XIAOHU_CONTROLS_INI").ok();
    let victory_home = std::env::var_os("VICTORY_HOME");
    let local_appdata = std::env::var_os("LOCALAPPDATA");
    default_controls_save_path_for(
        explicit_bindings.as_deref(),
        explicit_controls.as_deref(),
        victory_home.as_deref(),
        local_appdata.as_deref(),
    )
}

static RAW_DX: AtomicI32 = AtomicI32::new(0);
static RAW_DY: AtomicI32 = AtomicI32::new(0);
static WHEEL_ACCUM: AtomicI32 = AtomicI32::new(0);
static MOUSE_BUTTONS: AtomicU32 = AtomicU32::new(0);
static CAPTURED: AtomicBool = AtomicBool::new(false);
static REGISTERED: AtomicBool = AtomicBool::new(false);
static MANUAL_UNCAPTURED: AtomicBool = AtomicBool::new(false);
static STORE_INIT: AtomicBool = AtomicBool::new(false);
static CONFIG_REV: AtomicU64 = AtomicU64::new(0);
static REBIND_CAPTURING: AtomicBool = AtomicBool::new(false);
static REBIND_MOUSE_VK: AtomicU8 = AtomicU8::new(0);
static SENS_BITS: AtomicU32 = AtomicU32::new(0);
static USE_BINDINGS_SCALE: AtomicBool = AtomicBool::new(false);
static INVERT_Y: AtomicBool = AtomicBool::new(false);
static WHEEL_INVERT: AtomicBool = AtomicBool::new(false);
static VEHICLE_AUTO_CENTER_MODE: AtomicU8 = AtomicU8::new(AutoCenterMode::On as u8);
static KEYBOARD_DRIVING: AtomicBool = AtomicBool::new(false);
/// `lmb_melee` / `XIAOHU_LMB_MELEE` (off by default): on foot and unarmed, LMB also presses X.
static LMB_MELEE: AtomicBool = AtomicBool::new(false);
/// `ads_sensitivity` / `XIAOHU_ADS_SENS` (1.0 by default): look sens multiplier while aiming.
static ADS_SENS_BITS: AtomicU32 = AtomicU32::new(0);
/// Aiming a weapon on foot now (set by `mnk_pad`, cleared by `clear_motion`).
static ARMED_AIMING: AtomicBool = AtomicBool::new(false);
/// `walk_scale` / `XIAOHU_WALK_SCALE`: left stick length while walk key is held.
static WALK_SCALE_BITS: AtomicU32 = AtomicU32::new(0);
/// The capture was let go because the world map opened; taken back when it closes.
static MAP_RELEASED: AtomicBool = AtomicBool::new(false);
/// Capture handoff across the F1/F10 settings menu open/close lifecycle (matching
/// `MAP_RELEASED`): 0 = idle, 1 = F1/F10 released capture before the 8 ms poll
/// thread opened the menu, 2 = menu observed open (re-capture once it closes).
const MENU_CAP_IDLE: u8 = 0;
const MENU_CAP_F10_PENDING: u8 = 1;
const MENU_CAP_OPEN: u8 = 2;
static MENU_CAPTURE: AtomicU8 = AtomicU8::new(MENU_CAP_IDLE);
/// True while holding `right_stick_mouse` (default Alt) under direct camera.
static RIGHT_STICK_MOUSE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// `F5` temporarily overrides `keyboard_driving` back to on-foot bindings.
static FORCE_ON_FOOT_MODE: AtomicBool = AtomicBool::new(false);
/// Cached map-open flag updated on the input poll to keep high-rate `WM_INPUT` cheap.
static MAP_OPEN_HINT: AtomicBool = AtomicBool::new(false);
static LAST_MAP_POLL_US: AtomicU64 = AtomicU64::new(0);
const MAP_HINT_MAX_AGE_US: u64 = 50_000;

pub fn right_stick_mouse_active() -> bool {
    RIGHT_STICK_MOUSE_ACTIVE.load(Ordering::Relaxed)
}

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

#[derive(Clone, Copy, Debug)]
pub(crate) struct ControlMeta {
    pub(crate) key: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) label: &'static str,
    pub(crate) about: &'static str,
    pub(crate) default_text: &'static str,
}

/// Ordered list of controls editable live in `F1 -> Controls`.
pub(crate) const CONTROLS: &[ControlMeta] = &[
    ControlMeta {
        key: "move_up",
        aliases: &["moveup"],
        label: "Move forward / Gas",
        about: "Move forward on foot, or accelerate in a vehicle (with keyboard driving).",
        default_text: "W",
    },
    ControlMeta {
        key: "move_down",
        aliases: &["movedown"],
        label: "Move backward / Brake",
        about: "Move backward on foot, or brake/reverse in a vehicle (with keyboard driving).",
        default_text: "S",
    },
    ControlMeta {
        key: "move_left",
        aliases: &["moveleft"],
        label: "Move left / Steer left",
        about: "Strafe left on foot, or steer left in a vehicle.",
        default_text: "A",
    },
    ControlMeta {
        key: "move_right",
        aliases: &["moveright"],
        label: "Move right / Steer right",
        about: "Strafe right on foot, or steer right in a vehicle.",
        default_text: "D",
    },
    ControlMeta {
        key: "sprint",
        aliases: &["a"],
        label: "Sprint / Handbrake (A)",
        about: "Xbox A: sprint/jump depending on pad layout, handbrake in vehicles, confirm in menus.",
        default_text: "Shift",
    },
    ControlMeta {
        key: "jump",
        aliases: &["x", "melee"],
        label: "Jump / Melee (X)",
        about: "Xbox X: jump/climb/melee on foot, switch weapon in vehicles.",
        default_text: "Space",
    },
    ControlMeta {
        key: "reload",
        aliases: &["b"],
        label: "Reload / Cancel (B)",
        about: "Xbox B: reload weapon, melee/cancel/crouch, back in menus.",
        default_text: "R",
    },
    ControlMeta {
        key: "enter_vehicle",
        aliases: &["y"],
        label: "Enter / Hijack (Y)",
        about: "Xbox Y: enter, hijack, or exit vehicles.",
        default_text: "F",
    },
    ControlMeta {
        key: "interact",
        aliases: &[],
        label: "Interact (D-pad Right)",
        about: "Context interact action (also drives D-pad Right).",
        default_text: "E",
    },
    ControlMeta {
        key: "weapon_wheel",
        aliases: &["lb"],
        label: "Weapon wheel (LB)",
        about: "Left bumper: hold to open the weapon/item wheel.",
        default_text: "Tab",
    },
    ControlMeta {
        key: "cover",
        aliases: &["rb"],
        label: "Cover / Car fire (RB)",
        about: "Right bumper: take cover on foot, fire weapon from vehicle.",
        default_text: "Q",
    },
    ControlMeta {
        key: "crouch",
        aliases: &["ls"],
        label: "Crouch / Horn (LS)",
        about: "Left stick click: crouch/stealth/run on foot, horn in vehicles.",
        default_text: "Ctrl",
    },
    ControlMeta {
        key: "look_behind",
        aliases: &["rs"],
        label: "Look behind (RS)",
        about: "Right stick click: look behind you (MMB also triggers RS unless bound elsewhere).",
        default_text: "C",
    },
    ControlMeta {
        key: "focus",
        aliases: &[],
        label: "Focus / Special (LS+RS)",
        about: "Presses LS + RS together in one button (CapsLock, Mouse4, Mouse5, or any key).",
        default_text: "CapsLock",
    },
    ControlMeta {
        key: "menu",
        aliases: &["start"],
        label: "Pause / Menu (Start)",
        about: "Open the pause menu.",
        default_text: "Esc",
    },
    ControlMeta {
        key: "view",
        aliases: &["back", "select"],
        label: "Camera / View (Back)",
        about: "Cycle camera distance or view mode.",
        default_text: "V",
    },
    ControlMeta {
        key: "dpad_up",
        aliases: &["dpadup"],
        label: "D-pad Up (Phone)",
        about: "D-pad Up: phone / menu up.",
        default_text: "Up",
    },
    ControlMeta {
        key: "dpad_down",
        aliases: &["dpaddown"],
        label: "D-pad Down",
        about: "D-pad Down: character switch / menu down.",
        default_text: "Down",
    },
    ControlMeta {
        key: "dpad_left",
        aliases: &["dpadleft"],
        label: "D-pad Left",
        about: "D-pad Left: context action / menu left.",
        default_text: "Left",
    },
    ControlMeta {
        key: "dpad_right",
        aliases: &["dpadright"],
        label: "D-pad Right",
        about: "D-pad Right: interact / menu right.",
        default_text: "Right",
    },
    ControlMeta {
        key: "shoot_key",
        aliases: &["rt"],
        label: "Shoot / Trigger (RT)",
        about: "Right Trigger key or mouse button (binding a mouse button frees LMB).",
        default_text: "X",
    },
    ControlMeta {
        key: "aim_key",
        aliases: &["lt"],
        label: "Aim / Trigger (LT)",
        about: "Left Trigger key or mouse button (binding a mouse button frees RMB).",
        default_text: "Z",
    },
    ControlMeta {
        key: "handbrake",
        aliases: &[],
        label: "Driving handbrake (A)",
        about: "Vehicle handbrake when keyboard driving is on (yields to X in Cinematic Camera for Auto Drive).",
        default_text: "Space",
    },
    ControlMeta {
        key: "right_stick_mouse",
        aliases: &["rightstickmouse"],
        label: "Mouse -> Right stick",
        about: "Hold under direct mouse camera to steer the 360-degree Right Stick with mouse (minigames).",
        default_text: "Alt",
    },
    ControlMeta {
        key: "walk",
        aliases: &[],
        label: "Walk (hold)",
        about: "Hold to walk slowly (shortens left stick to walk_scale / XIAOHU_WALK_SCALE, default 0.4).",
        default_text: "none",
    },
    ControlMeta {
        key: "horn",
        aliases: &[],
        label: "Horn (in vehicle)",
        about: "Hold to sound the horn while driving (presses LS; requires keyboard driving).",
        default_text: "none",
    },
    ControlMeta {
        key: "radio_wheel",
        aliases: &[],
        label: "Radio / vehicle menu",
        about: "While driving (keyboard driving): presses D-pad Left (radio / vehicle menu).",
        default_text: "none",
    },
    ControlMeta {
        key: "headlights",
        aliases: &[],
        label: "Headlights (in vehicle)",
        about: "While driving (keyboard driving): toggles headlights (presses B).",
        default_text: "none",
    },
    ControlMeta {
        key: "left_stick_drag",
        aliases: &[],
        label: "Puzzle drag: left stick (hold)",
        about: "Hold and move the mouse: the left stick follows the mouse and stays where you leave it (slide / drag / turn puzzles). Released: centered. The camera pauses meanwhile. Unbound by default (Classic PC profile: Mouse4).",
        default_text: "none",
    },
    ControlMeta {
        key: "right_stick_drag",
        aliases: &[],
        label: "Puzzle drag: right stick (hold)",
        about: "Hold and move the mouse: the right stick follows the mouse and stays where you leave it (dials, lock picks, rotate puzzles). Released: centered. The camera pauses meanwhile. Unbound by default (Classic PC profile: Mouse5).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_throttle_up",
        aliases: &[],
        label: "Aircraft: throttle up / climb",
        about: "Pilot seat only: plane throttle, helicopter climb (Right Trigger). Replaces the key's normal action while flying. Unbound by default (Classic PC profile: Num+).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_throttle_down",
        aliases: &[],
        label: "Aircraft: throttle down / descend",
        about: "Pilot seat only: plane brake / reverse, helicopter descend (Left Trigger). Unbound by default (Classic PC profile: Num-).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_yaw_left",
        aliases: &[],
        label: "Aircraft: yaw left (X)",
        about: "Pilot seat only: yaw / rudder left (sends X, the game's aircraft scheme). Unbound by default (Classic PC profile: Q, Num7).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_yaw_right",
        aliases: &[],
        label: "Aircraft: yaw right (B)",
        about: "Pilot seat only: yaw / rudder right (sends B, the game's aircraft scheme). Unbound by default (Classic PC profile: E, Num9).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_pitch_down",
        aliases: &[],
        label: "Aircraft: pitch forward (nose down)",
        about: "Pilot seat only: left stick forward. Unbound by default (Classic PC profile: W, Num8).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_pitch_up",
        aliases: &[],
        label: "Aircraft: pitch back (nose up)",
        about: "Pilot seat only: left stick back (lift off / climb). Unbound by default (Classic PC profile: S, Num5).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_roll_left",
        aliases: &[],
        label: "Aircraft: roll left",
        about: "Pilot seat only: left stick left. Unbound by default (Classic PC profile: A, Num4).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_roll_right",
        aliases: &[],
        label: "Aircraft: roll right",
        about: "Pilot seat only: left stick right. Unbound by default (Classic PC profile: D, Num6).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_fire",
        aliases: &[],
        label: "Aircraft: fire (RB)",
        about: "Pilot seat only: fire the aircraft's weapons (sends RB, the game's aircraft scheme). Unbound by default (Classic PC profile: Space, Num0).",
        default_text: "none",
    },
    ControlMeta {
        key: "flight_gear",
        aliases: &[],
        label: "Aircraft: landing gear (L3)",
        about: "Pilot seat only: landing gear (sends Left Stick click). Unbound by default (Classic PC profile: G).",
        default_text: "none",
    },
];

/// The keys that fly an aircraft from the pilot's seat (`flight_*`,
/// `flight_gear` in `controls.ini`). All unbound by default (the Modern PC
/// profile): mouse & keyboard then flies as before, through the on-foot keys.
#[derive(Clone, Debug, Default, PartialEq)]
struct FlightBinds {
    throttle_up: Vec<u8>,
    throttle_down: Vec<u8>,
    yaw_left: Vec<u8>,
    yaw_right: Vec<u8>,
    pitch_down: Vec<u8>,
    pitch_up: Vec<u8>,
    roll_left: Vec<u8>,
    roll_right: Vec<u8>,
    fire: Vec<u8>,
    gear: Vec<u8>,
}

impl FlightBinds {
    fn all(&self) -> impl Iterator<Item = u8> + '_ {
        [
            &self.throttle_up,
            &self.throttle_down,
            &self.yaw_left,
            &self.yaw_right,
            &self.pitch_down,
            &self.pitch_up,
            &self.roll_left,
            &self.roll_right,
            &self.fire,
            &self.gear,
        ]
        .into_iter()
        .flatten()
        .copied()
    }

    /// Any flight key is bound: only then is the pilot's seat read and flown.
    fn any(&self) -> bool {
        self.all().next().is_some()
    }

    fn claims(&self, vk: u8) -> bool {
        self.all().any(|k| k == vk)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Bindings {
    // Map of virtual key code (keyboard or mouse button 0x01..=0x06) -> button bit
    buttons: Vec<(u8, u32)>,
    /// Keys or mouse buttons that press LS + RS simultaneously (Focus / Special).
    focus_vks: Vec<u8>,
    left_trigger_vks: Vec<u8>,
    right_trigger_vks: Vec<u8>,
    move_up: Vec<u8>,
    move_down: Vec<u8>,
    move_left: Vec<u8>,
    move_right: Vec<u8>,
    /// Vehicle handbrake key when `keyboard_driving` is on (default Space -> A,
    /// yielding back to its on-foot binding in Cinematic Camera for Auto Drive).
    handbrake_vk: u8,
    /// Modifier held under direct mouse camera to steer the analog Right Stick
    /// with the mouse (default Alt).
    right_stick_mouse_vk: u8,
    /// Held: walk (left stick shortened to `walk_scale`). Unbound unless configured.
    walk_vks: Vec<u8>,
    /// Held while driving (`keyboard_driving`): horn (LS). Unbound by default.
    horn_vks: Vec<u8>,
    /// Held while driving: radio / vehicle menu (D-pad Left). Unbound by default.
    radio_vks: Vec<u8>,
    /// Held while driving: headlights (B). Unbound by default.
    headlights_vks: Vec<u8>,
    /// Held: the mouse places the left / right stick (puzzle drag). None by default.
    left_drag_vks: Vec<u8>,
    right_drag_vks: Vec<u8>,
    /// Pilot-seat keys. None by default.
    flight: FlightBinds,
    /// True when loaded as an explicit `bindings.ini` (no implicit secondary binds).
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
        "profile",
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
        "MOUSE1" | "LMB" | "LBUTTON" | "LEFTMOUSE" => Some(VK_LBUTTON),
        "MOUSE2" | "RMB" | "RBUTTON" | "RIGHTMOUSE" => Some(VK_RBUTTON),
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
        "NUMMULTIPLY" | "NUMPADMULTIPLY" | "NUM*" => Some(0x6A),
        "NUMADD" | "NUMPADADD" | "NUMPLUS" | "NUM+" => Some(0x6B),
        "NUMSUBTRACT" | "NUMPADSUBTRACT" | "NUMMINUS" | "NUM-" => Some(0x6D),
        "NUMDECIMAL" | "NUMPADDECIMAL" | "NUM." => Some(0x6E),
        "NUMDIVIDE" | "NUMPADDIVIDE" | "NUM/" => Some(0x6F),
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

pub(crate) fn vk_name(vk: u8) -> String {
    if vk.is_ascii_uppercase() || vk.is_ascii_digit() {
        return (vk as char).to_string();
    }
    match vk {
        0x01 => "Mouse1".to_owned(),
        0x02 => "Mouse2".to_owned(),
        0x04 => "Mouse3".to_owned(),
        0x05 => "Mouse4".to_owned(),
        0x06 => "Mouse5".to_owned(),
        0x20 => "Space".to_owned(),
        0x10 => "Shift".to_owned(),
        0xA0 => "LShift".to_owned(),
        0xA1 => "RShift".to_owned(),
        0x11 => "Ctrl".to_owned(),
        0xA2 => "LCtrl".to_owned(),
        0xA3 => "RCtrl".to_owned(),
        0x12 => "Alt".to_owned(),
        0xA4 => "LAlt".to_owned(),
        0xA5 => "RAlt".to_owned(),
        0x09 => "Tab".to_owned(),
        0x0D => "Enter".to_owned(),
        0x1B => "Esc".to_owned(),
        0x08 => "Backspace".to_owned(),
        0x26 => "Up".to_owned(),
        0x28 => "Down".to_owned(),
        0x25 => "Left".to_owned(),
        0x27 => "Right".to_owned(),
        0x14 => "CapsLock".to_owned(),
        0x2D => "Insert".to_owned(),
        0x2E => "Delete".to_owned(),
        0x24 => "Home".to_owned(),
        0x23 => "End".to_owned(),
        0x21 => "PageUp".to_owned(),
        0x22 => "PageDown".to_owned(),
        0x70..=0x7B => format!("F{}", vk - 0x70 + 1),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x6A => "NumMultiply".to_owned(),
        0x6B => "NumAdd".to_owned(),
        0x6D => "NumSubtract".to_owned(),
        0x6E => "NumDecimal".to_owned(),
        0x6F => "NumDivide".to_owned(),
        0xBD => "Minus".to_owned(),
        0xBB => "Equals".to_owned(),
        0xBC => "Comma".to_owned(),
        0xBE => "Period".to_owned(),
        0xBF => "Slash".to_owned(),
        0xBA => "Semicolon".to_owned(),
        0xDB => "LBracket".to_owned(),
        0xDD => "RBracket".to_owned(),
        0xDC => "Backslash".to_owned(),
        0xC0 => "Grave".to_owned(),
        0xDE => "Quote".to_owned(),
        other => format!("0x{other:02X}"),
    }
}

fn normalize_rebind_vk(vk: u8) -> u8 {
    match vk {
        0xA0 | 0xA1 => 0x10, // LShift / RShift -> Shift
        0xA2 | 0xA3 => 0x11, // LCtrl / RCtrl -> Ctrl
        0xA4 | 0xA5 => 0x12, // LAlt / RAlt -> Alt
        other => other,
    }
}

/// Decodes a controls/bindings file's raw bytes: UTF-16 LE/BE by BOM, else
/// UTF-8 with any non-UTF-8 bytes (e.g. ANSI code-page accented comments)
/// replaced so keys and values are never lost or wiped.
pub(crate) fn decode_controls(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], word: fn([u8; 2]) -> u16| {
        let words = rest.chunks_exact(2).map(|c| word([c[0], c[1]]));
        char::decode_utf16(words)
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn read_controls(path: &Path) -> Option<String> {
    std::fs::read(path)
        .ok()
        .map(|bytes| decode_controls(&bytes))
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

/// Updates `key = value` inside an INI text in place while preserving comments,
/// sections, and unrelated lines. Removes duplicate `aliases` so old alias keys
/// cannot shadow a newly edited value.
fn upsert_ini_key(text: &str, key: &str, aliases: &[&str], value: &str) -> String {
    let matches_target = |k: &str| -> bool {
        k.eq_ignore_ascii_case(key) || aliases.iter().any(|a| k.eq_ignore_ascii_case(a))
    };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out_lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for raw_line in text.trim_start_matches('\u{FEFF}').lines() {
        let trimmed = raw_line.trim();
        let code = trimmed.split([';', '#']).next().unwrap_or("").trim();
        if !code.is_empty()
            && !code.starts_with('[')
            && let Some((lhs, _)) = code.split_once('=')
            && matches_target(lhs.trim())
        {
            if !replaced {
                out_lines.push(format!("{key} = {value}"));
                replaced = true;
            }
            continue;
        }
        out_lines.push(raw_line.to_owned());
    }
    if !replaced {
        if out_lines.is_empty() {
            out_lines.push(
                "# Mouse & Keyboard controls for Xiaohu (editable live via F1 -> Controls)"
                    .to_owned(),
            );
        }
        out_lines.push(format!("{key} = {value}"));
    }
    let mut joined = out_lines.join(eol);
    joined.push_str(eol);
    joined
}

static SAVE_LOCK: Mutex<()> = Mutex::new(());
static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_save_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .unwrap_or_else(|| OsStr::new("controls.ini"))
        .to_os_string();
    let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}.{seq}.tmp", std::process::id()));
    path.with_file_name(name)
}

fn save_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = temp_save_path(path);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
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

/// The walk keys: `walk` in INI, else `XIAOHU_WALK_KEY` / `VICTORY_WALK_KEY`, else none.
fn walk_keys(custom: &HashMap<String, String>) -> Vec<u8> {
    let raw = custom
        .get("walk")
        .cloned()
        .or_else(|| {
            std::env::var("XIAOHU_WALK_KEY")
                .or_else(|_| std::env::var("VICTORY_WALK_KEY"))
                .ok()
        })
        .unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("unbound")
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        if let Some(vk) = parse_vk(part.trim())
            && !out.contains(&vk)
        {
            out.push(vk);
        }
    }
    out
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
        && v >= MIN_BINDINGS_SENS
    {
        sens = v.clamp(MIN_BINDINGS_SENS, MAX_SENS);
    }
    if let Some(v) = victory_sens_override {
        // Explicit `VICTORY_MOUSE_SENS` always uses the normalized 1.0 scale.
        sens = v.clamp(MIN_SENS, MAX_SENS);
        use_bindings_scale = false;
    }

    let parse_list = |names: &[&str]| -> Option<Vec<u8>> {
        for &name in names {
            if let Some(raw) = custom.get(name) {
                let trimmed = raw.trim();
                if trimmed.eq_ignore_ascii_case("none")
                    || trimmed.eq_ignore_ascii_case("unbound")
                {
                    return Some(Vec::new());
                }
                let parsed: Vec<u8> = trimmed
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

    let single_key = |names: &[&str], default: u8| -> u8 {
        match parse_list(names) {
            Some(list) => list.first().copied().unwrap_or(0),
            None => default,
        }
    };
    let optional_keys = |names: &[&str]| -> Vec<u8> { parse_list(names).unwrap_or_default() };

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
        push_explicit(&mut buttons, &["a", "sprint"], A);
        push_explicit(&mut buttons, &["b", "reload"], B);
        push_explicit(&mut buttons, &["x", "jump"], X);
        push_explicit(&mut buttons, &["melee"], X);
        push_explicit(&mut buttons, &["y", "enter_vehicle"], Y);
        push_explicit(&mut buttons, &["lb", "weapon_wheel"], LEFT_SHOULDER);
        push_explicit(&mut buttons, &["rb", "cover"], RIGHT_SHOULDER);
        push_explicit(&mut buttons, &["ls", "crouch"], LEFT_STICK);
        push_explicit(&mut buttons, &["rs", "look_behind"], RIGHT_STICK);
        push_explicit(&mut buttons, &["dpadup", "dpad_up"], UP);
        push_explicit(&mut buttons, &["dpaddown", "dpad_down"], DOWN);
        push_explicit(&mut buttons, &["dpadleft", "dpad_left"], LEFT);
        push_explicit(&mut buttons, &["dpadright", "dpad_right", "interact"], RIGHT);

        let bindings = Bindings {
            buttons,
            focus_vks: optional_keys(&["focus"]),
            left_trigger_vks: parse_list(&["lt", "aim_key"]).unwrap_or_default(),
            right_trigger_vks: parse_list(&["rt", "shoot_key"]).unwrap_or_default(),
            move_up: parse_list(&["moveup", "move_up"]).unwrap_or_default(),
            move_down: parse_list(&["movedown", "move_down"]).unwrap_or_default(),
            move_left: parse_list(&["moveleft", "move_left"]).unwrap_or_default(),
            move_right: parse_list(&["moveright", "move_right"]).unwrap_or_default(),
            handbrake_vk: single_key(&["handbrake"], 0x20),
            right_stick_mouse_vk: single_key(&["rightstickmouse", "right_stick_mouse"], 0x12),
            walk_vks: walk_keys(custom),
            horn_vks: optional_keys(&["horn"]),
            radio_vks: optional_keys(&["radio_wheel"]),
            headlights_vks: optional_keys(&["headlights"]),
            left_drag_vks: optional_keys(&["left_stick_drag"]),
            right_drag_vks: optional_keys(&["right_stick_drag"]),
            flight: FlightBinds {
                throttle_up: optional_keys(&["flight_throttle_up", "flightthrottleup"]),
                throttle_down: optional_keys(&["flight_throttle_down", "flightthrottledown"]),
                yaw_left: optional_keys(&["flight_yaw_left", "flightyawleft"]),
                yaw_right: optional_keys(&["flight_yaw_right", "flightyawright"]),
                pitch_down: optional_keys(&["flight_pitch_down", "flightpitchdown"]),
                pitch_up: optional_keys(&["flight_pitch_up", "flightpitchup"]),
                roll_left: optional_keys(&["flight_roll_left", "flightrollleft"]),
                roll_right: optional_keys(&["flight_roll_right", "flightrollright"]),
                fire: optional_keys(&["flight_fire", "flightfire"]),
                gear: optional_keys(&["flight_gear", "flightgear"]),
            },
            explicit_mouse_binds: true,
        };
        return (bindings, sens, use_bindings_scale);
    }

    // `controls.ini` (and default PC profile) path.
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
    // `melee`: more keys for X beside jump's, none by default.
    for vk in optional_keys(&["melee"]) {
        if vk != 0 {
            buttons.push((vk, X));
        }
    }
    for (vk, bit) in [(b'1', UP), (b'2', DOWN), (b'3', LEFT), (b'4', RIGHT)] {
        if !explicit_vks.contains(&vk) {
            buttons.push((vk, bit));
        }
    }

    let bindings = Bindings {
        buttons,
        focus_vks: key_for(&["focus"], 0x14),
        left_trigger_vks: key_for(&["lt", "aim_key"], b'Z'),
        right_trigger_vks: key_for(&["rt", "shoot_key"], b'X'),
        move_up: key_for(&["moveup", "move_up"], b'W'),
        move_down: key_for(&["movedown", "move_down"], b'S'),
        move_left: key_for(&["moveleft", "move_left"], b'A'),
        move_right: key_for(&["moveright", "move_right"], b'D'),
        handbrake_vk: single_key(&["handbrake"], 0x20),
        right_stick_mouse_vk: single_key(&["rightstickmouse", "right_stick_mouse"], 0x12),
        walk_vks: walk_keys(custom),
        horn_vks: optional_keys(&["horn"]),
        radio_vks: optional_keys(&["radio_wheel"]),
        headlights_vks: optional_keys(&["headlights"]),
        left_drag_vks: optional_keys(&["left_stick_drag"]),
        right_drag_vks: optional_keys(&["right_stick_drag"]),
        flight: FlightBinds {
            throttle_up: optional_keys(&["flight_throttle_up", "flightthrottleup"]),
            throttle_down: optional_keys(&["flight_throttle_down", "flightthrottledown"]),
            yaw_left: optional_keys(&["flight_yaw_left", "flightyawleft"]),
            yaw_right: optional_keys(&["flight_yaw_right", "flightyawright"]),
            pitch_down: optional_keys(&["flight_pitch_down", "flightpitchdown"]),
            pitch_up: optional_keys(&["flight_pitch_up", "flightpitchup"]),
            roll_left: optional_keys(&["flight_roll_left", "flightrollleft"]),
            roll_right: optional_keys(&["flight_roll_right", "flightrollright"]),
            fire: optional_keys(&["flight_fire", "flightfire"]),
            gear: optional_keys(&["flight_gear", "flightgear"]),
        },
        explicit_mouse_binds: false,
    };
    (bindings, sens, use_bindings_scale)
}

/// A set of key & mouse bindings the F1 Controls page can switch between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    Modern,
    Classic,
    Custom,
}

impl Profile {
    pub(crate) const ALL: [Profile; 3] = [Profile::Modern, Profile::Classic, Profile::Custom];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Profile::Modern => "modern",
            Profile::Classic => "classic",
            Profile::Custom => "custom",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Profile::Modern => "Modern PC (default)",
            Profile::Classic => "Classic PC",
            Profile::Custom => "Custom",
        }
    }

    fn parse(text: &str) -> Option<Profile> {
        match text.trim().to_ascii_lowercase().as_str() {
            "modern" | "default" => Some(Profile::Modern),
            "classic" => Some(Profile::Classic),
            "custom" => Some(Profile::Custom),
            _ => None,
        }
    }

    fn preset(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Profile::Classic => CLASSIC_PRESET,
            Profile::Modern | Profile::Custom => &[],
        }
    }
}

/// The Classic PC layout mapped onto the title's Default pad scheme:
/// Space jumps (A), Shift runs (LS), Ctrl crouches (B), Mouse3/B melee (X),
/// F/E interact or enter (Y), G walks on foot / horn in vehicle, Q radio in
/// vehicle, H headlights in vehicle.
const CLASSIC_PRESET: &[(&str, &str)] = &[
    ("move_up", "W"),
    ("move_down", "S"),
    ("move_left", "A"),
    ("move_right", "D"),
    ("walk", "G"),
    ("sprint", "SPACE"),
    ("jump", "MOUSE3, B"),
    ("crouch", "SHIFT"),
    ("reload", "CTRL"),
    ("enter_vehicle", "F, E"),
    ("interact", "none"),
    ("weapon_wheel", "TAB"),
    ("cover", "Q"),
    ("look_behind", "C"),
    ("focus", "CAPSLOCK"),
    ("confirm", "ENTER"),
    ("cancel", "BACKSPACE"),
    ("view", "V, M"),
    ("menu", "ESC"),
    ("pause", "P"),
    ("map", "none"),
    ("dpad_up", "UP, T"),
    ("dpad_down", "DOWN"),
    ("dpad_left", "LEFT"),
    ("dpad_right", "RIGHT"),
    ("aim_key", "Z"),
    ("shoot_key", "X"),
    ("handbrake", "SPACE"),
    ("right_stick_mouse", "ALT"),
    ("horn", "G"),
    ("radio_wheel", "Q"),
    ("headlights", "H"),
    // Added after the profile shipped (see `PRESET_ADDITIONS`): puzzle drag
    // on the mouse's side buttons, and pilot-seat flight keys.
    ("left_stick_drag", "MOUSE4"),
    ("right_stick_drag", "MOUSE5"),
    ("flight_throttle_up", "NUMADD"),
    ("flight_throttle_down", "NUMSUBTRACT"),
    ("flight_yaw_left", "Q, NUM7"),
    ("flight_yaw_right", "E, NUM9"),
    ("flight_pitch_down", "W, NUM8"),
    ("flight_pitch_up", "S, NUM5"),
    ("flight_roll_left", "A, NUM4"),
    ("flight_roll_right", "D, NUM6"),
    ("flight_fire", "SPACE, NUM0"),
    ("flight_gear", "G"),
];

/// Preset keys added after `profile = classic` files were already written. A
/// file that names the profile but not these keys is still that profile:
/// the missing keys take the preset's value (filled in at load, so the
/// Classic PC profile picks up new bindings without turning Custom).
const PRESET_ADDITIONS: &[&str] = &[
    "left_stick_drag",
    "right_stick_drag",
    "flight_throttle_up",
    "flight_throttle_down",
    "flight_yaw_left",
    "flight_yaw_right",
    "flight_pitch_down",
    "flight_pitch_up",
    "flight_roll_left",
    "flight_roll_right",
    "flight_fire",
    "flight_gear",
];

/// `entries` with every [`PRESET_ADDITIONS`] key it lacks set to `p`'s value.
fn with_preset_additions(entries: &HashMap<String, String>, p: Profile) -> HashMap<String, String> {
    let mut filled = entries.clone();
    for &(k, v) in p.preset() {
        if PRESET_ADDITIONS.contains(&k) && !filled.contains_key(k) {
            filled.insert(k.to_owned(), v.to_owned());
        }
    }
    filled
}

fn binding_key_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for m in CONTROLS {
        names.push(m.key);
        names.extend(m.aliases.iter().copied());
    }
    names.extend(["melee", "confirm", "cancel", "pause", "map"]);
    names
}

fn remove_ini_keys(text: &str, names: &[&str]) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let kept: Vec<&str> = text
        .trim_start_matches('\u{FEFF}')
        .lines()
        .filter(|raw_line| {
            let code = raw_line.split([';', '#']).next().unwrap_or("").trim();
            if code.is_empty() || code.starts_with('[') {
                return true;
            }
            match code.split_once('=') {
                Some((lhs, _)) => !names.iter().any(|n| lhs.trim().eq_ignore_ascii_case(n)),
                None => true,
            }
        })
        .collect();
    let mut joined = kept.join(eol);
    if !joined.is_empty() {
        joined.push_str(eol);
    }
    joined
}

fn infer_profile(entries: &HashMap<String, String>, is_victory_bindings: bool) -> Profile {
    if is_victory_bindings {
        return Profile::Custom;
    }
    let matches = |p: Profile| {
        let preset: HashMap<String, String> = p
            .preset()
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        build_bindings(&preset, false, 1.0, None).0
            == build_bindings(&with_preset_additions(entries, p), false, 1.0, None).0
    };
    match entries.get("profile").and_then(|v| Profile::parse(v)) {
        Some(Profile::Custom) => Profile::Custom,
        Some(p) => {
            if matches(p) {
                p
            } else {
                Profile::Custom
            }
        }
        None => [Profile::Modern, Profile::Classic]
            .into_iter()
            .find(|&p| matches(p))
            .unwrap_or(Profile::Custom),
    }
}

fn apply_profile_to(raw_text: &mut String, entries: &mut HashMap<String, String>, p: Profile) {
    if p != Profile::Custom {
        let names = binding_key_names();
        *raw_text = remove_ini_keys(raw_text, &names);
        entries.retain(|k, _| !names.contains(&k.as_str()));
        for &(k, v) in p.preset() {
            entries.insert(k.to_owned(), v.to_owned());
            *raw_text = upsert_ini_key(raw_text, k, &[], v);
        }
    }
    entries.insert("profile".to_owned(), p.as_str().to_owned());
    *raw_text = upsert_ini_key(raw_text, "profile", &[], p.as_str());
}

struct LiveStore {
    path: Option<PathBuf>,
    raw_text: String,
    entries: HashMap<String, String>,
    is_victory_bindings: bool,
    use_bindings_scale: bool,
    base_sens: f32,
    victory_sens_override: Option<f32>,
    bindings: Arc<Bindings>,
    sens: f32,
    invert_y: bool,
    wheel_invert: bool,
    vehicle_auto_center: AutoCenterMode,
    keyboard_driving: bool,
    lmb_melee: bool,
    ads_sens: f32,
    walk_scale: f32,
    profile: Profile,
}

fn sync_atomics(s: &LiveStore) {
    SENS_BITS.store(s.sens.to_bits(), Ordering::Relaxed);
    USE_BINDINGS_SCALE.store(s.use_bindings_scale, Ordering::Relaxed);
    INVERT_Y.store(s.invert_y, Ordering::Relaxed);
    WHEEL_INVERT.store(s.wheel_invert, Ordering::Relaxed);
    VEHICLE_AUTO_CENTER_MODE.store(s.vehicle_auto_center as u8, Ordering::Relaxed);
    crate::vehicle::set_auto_center_mode(s.vehicle_auto_center);
    KEYBOARD_DRIVING.store(s.keyboard_driving, Ordering::Relaxed);
    LMB_MELEE.store(s.lmb_melee, Ordering::Relaxed);
    ADS_SENS_BITS.store(s.ads_sens.to_bits(), Ordering::Relaxed);
    WALK_SCALE_BITS.store(s.walk_scale.to_bits(), Ordering::Relaxed);
    CONFIG_REV.fetch_add(1, Ordering::Release);
    STORE_INIT.store(true, Ordering::Release);
}

fn store() -> &'static Mutex<LiveStore> {
    static STORE: OnceLock<Mutex<LiveStore>> = OnceLock::new();
    STORE.get_or_init(|| {
        let on_off = |v: &str| {
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
        };
        let env_f32 = |names: &[&str]| {
            names.iter().find_map(|name| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| v.trim().parse::<f32>().ok())
                    .filter(|v| v.is_finite())
            })
        };

        let victory_sens_override = std::env::var("VICTORY_MOUSE_SENS")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > MIN_SENS);
        let base_sens = victory_sens_override
            .or_else(|| env_f32(&["XIAOHU_MOUSE_SENS"]).filter(|v| *v > MIN_SENS))
            .unwrap_or(1.0);
        let mut invert_y = std::env::var("VICTORY_MOUSE_INVERT_Y")
            .or_else(|_| std::env::var("XIAOHU_MOUSE_INVERT_Y"))
            .is_ok_and(|v| on_off(v.trim()));
        let mut wheel_inv = std::env::var("VICTORY_WHEEL_SCROLL_INVERT")
            .or_else(|_| std::env::var("XIAOHU_WHEEL_SCROLL_INVERT"))
            .is_ok_and(|v| on_off(v.trim()));
        let mut auto_center = std::env::var("VICTORY_VEHICLE_AUTO_CENTER")
            .or_else(|_| std::env::var("XIAOHU_VEHICLE_AUTO_CENTER"))
            .ok()
            .and_then(|v| AutoCenterMode::parse(&v))
            .unwrap_or(AutoCenterMode::On);
        let mut keyboard_driving = std::env::var("XIAOHU_KEYBOARD_DRIVING")
            .or_else(|_| std::env::var("VICTORY_KEYBOARD_DRIVING"))
            .is_ok_and(|v| on_off(v.trim()));

        let explicit_victory = std::env::var_os("VICTORY_MNK_BINDINGS");
        let mnk_env = std::env::var("VICTORY_MNK").ok();
        let victory_home = std::env::var_os("VICTORY_HOME");
        let local_appdata = std::env::var_os("LOCALAPPDATA");

        // Each candidate carries whether edits may be written back in place.
        // User-config paths and explicit env overrides are writable; legacy
        // exe/install/cwd paths are read-only (edits redirect to user config).
        let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
        let push_unique = |list: &mut Vec<(PathBuf, bool)>, path: PathBuf, writable: bool| {
            if !list.iter().any(|(p, _)| p == &path) {
                list.push((path, writable));
            }
        };
        if let Some(p) = resolve_victory_bindings_path(
            explicit_victory.as_deref(),
            mnk_env.as_deref(),
            victory_home.as_deref(),
            local_appdata.as_deref(),
        ) {
            push_unique(&mut candidates, p, true);
        }
        if let Ok(explicit) = std::env::var("XIAOHU_CONTROLS_INI") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                push_unique(&mut candidates, PathBuf::from(trimmed), true);
            }
        }
        if let Some(dir) = user_config_dir(victory_home.as_deref(), local_appdata.as_deref()) {
            push_unique(&mut candidates, dir.join("controls.ini"), true);
        }
        if let Some(existing) =
            existing_victory_bindings_path(victory_home.as_deref(), local_appdata.as_deref())
        {
            push_unique(&mut candidates, existing, true);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(root) = exe.parent().and_then(|p| p.parent()) {
                push_unique(&mut candidates, root.join("controls.ini"), false);
                push_unique(
                    &mut candidates,
                    root.join("data").join("7952987A").join("controls.ini"),
                    false,
                );
            }
            if let Some(bin) = exe.parent() {
                push_unique(&mut candidates, bin.join("controls.ini"), false);
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            push_unique(&mut candidates, cwd.join("controls.ini"), false);
        }

        let mut custom: HashMap<String, String> = HashMap::new();
        let mut raw_text = String::new();
        let mut save_path: Option<PathBuf> = None;
        let mut is_victory_bindings = false;
        let mut tried: Vec<String> = Vec::new();
        for (path, writable) in &candidates {
            tried.push(path.display().to_string());
            if let Some(text) = read_controls(path) {
                custom = parse_ini_text(&text);
                raw_text = text;
                save_path = if *writable {
                    Some(path.clone())
                } else {
                    default_controls_save_path()
                };
                is_victory_bindings = detect_bindings_ini(path, &custom);
                tracing::info!(
                    path = %path.display(),
                    entries = custom.len(),
                    format = if is_victory_bindings { "bindings.ini" } else { "controls.ini" },
                    "loaded custom mouse & keyboard bindings"
                );
                break;
            }
        }
        if custom.is_empty() {
            tracing::warn!(
                searched = %tried.join("; "),
                "no controls.ini / bindings.ini found (default keybinds in use); edit live via F1 -> Controls or set XIAOHU_CONTROLS_INI / VICTORY_MNK_BINDINGS"
            );
        }

        if let Some(v) = custom.get("invert_y") {
            invert_y = on_off(v);
        }
        if let Some(v) = custom.get("wheel_invert") {
            wheel_inv = on_off(v);
        }
        if let Some(v) = custom.get("vehicle_auto_center")
            && let Some(mode) = AutoCenterMode::parse(v)
        {
            auto_center = mode;
        }
        if let Some(v) = custom.get("keyboard_driving") {
            keyboard_driving = on_off(v);
        }
        let lmb_melee = custom
            .get("lmb_melee")
            .map(|v| on_off(v))
            .unwrap_or_else(|| {
                std::env::var("XIAOHU_LMB_MELEE")
                    .or_else(|_| std::env::var("VICTORY_LMB_MELEE"))
                    .is_ok_and(|v| on_off(v.trim()))
            });
        let ads_sens = custom
            .get("ads_sensitivity")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .or_else(|| env_f32(&["XIAOHU_ADS_SENS", "VICTORY_ADS_SENS"]))
            .unwrap_or(1.0)
            .clamp(0.1, 2.0);
        let walk_scale = custom
            .get("walk_scale")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .or_else(|| env_f32(&["XIAOHU_WALK_SCALE", "VICTORY_WALK_SCALE"]))
            .unwrap_or(DEFAULT_WALK_SCALE)
            .clamp(0.1, 0.95);
        let flight_mouse = custom
            .get("flight_mouse")
            .map(|v| on_off(v))
            .unwrap_or_else(|| {
                std::env::var("XIAOHU_FLIGHT_MOUSE")
                    .or_else(|_| std::env::var("VICTORY_FLIGHT_MOUSE"))
                    .is_ok_and(|v| on_off(v.trim()))
            });
        let drag_range = custom
            .get("stick_drag_range")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .or_else(|| env_f32(&["XIAOHU_STICK_DRAG_RANGE", "VICTORY_STICK_DRAG_RANGE"]))
            .unwrap_or(DEFAULT_DRAG_RANGE)
            .clamp(50.0, 5000.0);
        FLIGHT_MOUSE.store(flight_mouse, Ordering::Relaxed);
        DRAG_RANGE_BITS.store(drag_range.to_bits(), Ordering::Relaxed);

        let profile = infer_profile(&custom, is_victory_bindings);
        // A profile file from before a preset gained keys: take the new ones
        // (in memory, and in the text written on the next save).
        if !is_victory_bindings {
            let filled = with_preset_additions(&custom, profile);
            if filled.len() != custom.len() {
                for &k in PRESET_ADDITIONS {
                    if !custom.contains_key(k)
                        && let Some(v) = filled.get(k)
                    {
                        raw_text = upsert_ini_key(&raw_text, k, &[], v);
                    }
                }
                tracing::info!(
                    profile = profile.as_str(),
                    added = filled.len() - custom.len(),
                    "controls profile: new preset bindings taken (puzzle drag, flight keys)"
                );
                custom = filled;
            }
        }
        let (bindings, sens, use_bindings_scale) = build_bindings(
            &custom,
            is_victory_bindings,
            base_sens,
            victory_sens_override,
        );
        if lmb_melee || ads_sens != 1.0 || !bindings.walk_vks.is_empty() {
            tracing::info!(
                lmb_melee,
                ads_sensitivity = ads_sens,
                walk_keys = ?bindings.walk_vks.iter().map(|&vk| vk_name(vk)).collect::<Vec<_>>(),
                walk_scale,
                "mouse & keyboard extras active"
            );
        }
        if bindings.flight.any() || !bindings.left_drag_vks.is_empty() || !bindings.right_drag_vks.is_empty() {
            let names = |vks: &[u8]| vks.iter().map(|&vk| vk_name(vk)).collect::<Vec<_>>();
            tracing::info!(
                left_stick_drag = ?names(&bindings.left_drag_vks),
                right_stick_drag = ?names(&bindings.right_drag_vks),
                stick_drag_range = drag_range,
                flight_keys = bindings.flight.any(),
                flight_mouse,
                "mouse & keyboard: puzzle drag / pilot-seat flight keys"
            );
        }
        tracing::info!(
            sensitivity = sens,
            bindings_scale = use_bindings_scale,
            invert_y,
            wheel_invert = wheel_inv,
            vehicle_auto_center = auto_center.as_str(),
            keyboard_driving,
            binds = bindings.buttons.len(),
            profile = profile.as_str(),
            explicit_mouse_binds = bindings.explicit_mouse_binds,
            "mouse & keyboard config ready"
        );

        let live = LiveStore {
            path: save_path.or_else(default_controls_save_path),
            raw_text,
            entries: custom,
            is_victory_bindings,
            use_bindings_scale,
            base_sens,
            victory_sens_override,
            bindings: Arc::new(bindings),
            sens,
            invert_y,
            wheel_invert: wheel_inv,
            vehicle_auto_center: auto_center,
            keyboard_driving,
            lmb_melee,
            ads_sens,
            walk_scale,
            profile,
        };
        sync_atomics(&live);
        Mutex::new(live)
    })
}

/// Returns the active bindings snapshot (cached per thread via `CONFIG_REV` so
/// the poll loop never contends on `store()` unless settings were edited).
fn load_config() -> Arc<Bindings> {
    if !STORE_INIT.load(Ordering::Acquire) {
        let _ = store();
    }
    thread_local! {
        static CACHE: std::cell::RefCell<Option<(u64, Arc<Bindings>)>> = const { std::cell::RefCell::new(None) };
    }
    let rev = CONFIG_REV.load(Ordering::Acquire);
    CACHE.with(|cell| {
        if let Some((cached_rev, ref b)) = *cell.borrow()
            && cached_rev == rev
        {
            return Arc::clone(b);
        }
        let guard = store().lock().unwrap_or_else(|e| e.into_inner());
        let b = Arc::clone(&guard.bindings);
        let cur_rev = CONFIG_REV.load(Ordering::Acquire);
        drop(guard);
        *cell.borrow_mut() = Some((cur_rev, Arc::clone(&b)));
        b
    })
}

fn mutate_and_save(f: impl FnOnce(&mut LiveStore)) -> Result<PathBuf, String> {
    // Lock order: `SAVE_LOCK` -> `STORE` (released before disk I/O).
    // Serialises disk writes across the window thread (`[`/`]`/`F8`) and the
    // input-poll thread (`F1 -> Controls`) so concurrent saves never race.
    let _save_guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (path, text) = {
        let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard);
        let (bindings, _, _) = build_bindings(
            &guard.entries,
            guard.is_victory_bindings,
            guard.base_sens,
            guard.victory_sens_override,
        );
        guard.bindings = Arc::new(bindings);
        sync_atomics(&guard);
        (guard.path.clone(), guard.raw_text.clone())
    };
    let Some(path) = path else {
        return Err("no user config folder (LOCALAPPDATA / VICTORY_HOME unset)".to_owned());
    };
    save_atomic(&path, &text)
        .map(|()| path)
        .map_err(|e| e.to_string())
}

pub(crate) fn controls_path() -> Option<PathBuf> {
    store().lock().unwrap_or_else(|e| e.into_inner()).path.clone()
}

pub(crate) fn set_capturing_rebind(capturing: bool) {
    REBIND_CAPTURING.store(capturing, Ordering::Relaxed);
    REBIND_MOUSE_VK.store(0, Ordering::Relaxed);
}

pub(crate) fn take_rebind_mouse_vk() -> Option<u8> {
    match REBIND_MOUSE_VK.swap(0, Ordering::Relaxed) {
        0 => None,
        vk => Some(vk),
    }
}

/// The saved sensitivity value in the active file's units (`0.135` nominal for
/// `bindings.ini`, `1.00` nominal for `controls.ini`).
pub(crate) fn saved_sensitivity() -> f32 {
    let _ = load_config();
    f32::from_bits(SENS_BITS.load(Ordering::Relaxed)).max(MIN_BINDINGS_SENS)
}

pub(crate) fn set_sensitivity(sens: f32) -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        let min = if s.use_bindings_scale {
            MIN_BINDINGS_SENS
        } else {
            MIN_SENS
        };
        let clamped = sens.clamp(min, MAX_SENS);
        s.sens = clamped;
        let val = if s.use_bindings_scale {
            format!("{clamped:.3}")
        } else {
            format!("{clamped:.2}")
        };
        let key = if s.is_victory_bindings {
            "Sensitivity"
        } else {
            "sensitivity"
        };
        s.entries.insert("sensitivity".to_owned(), val.clone());
        s.entries.remove("mouse_sensitivity");
        s.raw_text = upsert_ini_key(&s.raw_text, key, &["sensitivity", "mouse_sensitivity"], &val);
    })
}

pub(crate) fn adjust_sensitivity(factor: f32) -> f32 {
    let cur = saved_sensitivity();
    let min = if USE_BINDINGS_SCALE.load(Ordering::Relaxed) {
        MIN_BINDINGS_SENS
    } else {
        MIN_SENS
    };
    let next = (cur * factor).clamp(min, MAX_SENS);
    let _ = set_sensitivity(next);
    next
}

pub(crate) fn set_invert_y(on: bool) -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        s.invert_y = on;
        let val = if on { "1" } else { "0" };
        s.entries.insert("invert_y".to_owned(), val.to_owned());
        s.raw_text = upsert_ini_key(&s.raw_text, "invert_y", &[], val);
    })
}

pub(crate) fn wheel_invert() -> bool {
    let _ = load_config();
    WHEEL_INVERT.load(Ordering::Relaxed)
}

pub(crate) fn set_wheel_invert(on: bool) -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        s.wheel_invert = on;
        let val = if on { "1" } else { "0" };
        s.entries.insert("wheel_invert".to_owned(), val.to_owned());
        s.raw_text = upsert_ini_key(&s.raw_text, "wheel_invert", &[], val);
    })
}

pub(crate) fn set_vehicle_auto_center_mode(mode: AutoCenterMode) -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        s.vehicle_auto_center = mode;
        let val = mode.ini_value();
        s.entries
            .insert("vehicle_auto_center".to_owned(), val.to_owned());
        s.raw_text = upsert_ini_key(&s.raw_text, "vehicle_auto_center", &[], val);
    })
}

pub(crate) fn set_keyboard_driving(on: bool) -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        s.keyboard_driving = on;
        let val = if on { "1" } else { "0" };
        s.entries
            .insert("keyboard_driving".to_owned(), val.to_owned());
        s.raw_text = upsert_ini_key(&s.raw_text, "keyboard_driving", &[], val);
    })
}

pub(crate) fn lmb_melee() -> bool {
    let _ = load_config();
    LMB_MELEE.load(Ordering::Relaxed)
}

pub(crate) fn set_lmb_melee(on: bool) -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        s.lmb_melee = on;
        let val = if on { "1" } else { "0" };
        s.entries.insert("lmb_melee".to_owned(), val.to_owned());
        s.raw_text = upsert_ini_key(&s.raw_text, "lmb_melee", &[], val);
    })
}

pub(crate) fn ads_sensitivity() -> f32 {
    let _ = load_config();
    ads_multiplier()
}

pub(crate) fn set_ads_sensitivity(mult: f32) -> Result<PathBuf, String> {
    let clamped = mult.clamp(0.1, 2.0);
    mutate_and_save(|s| {
        s.ads_sens = clamped;
        let val = format!("{clamped:.2}");
        s.entries.insert("ads_sensitivity".to_owned(), val.clone());
        s.raw_text = upsert_ini_key(&s.raw_text, "ads_sensitivity", &[], &val);
    })
}

pub(crate) fn format_binding(control_key: &str) -> String {
    let guard = store().lock().unwrap_or_else(|e| e.into_inner());
    let Some(meta) = CONTROLS.iter().find(|m| m.key == control_key) else {
        return "(unknown)".to_owned();
    };
    let lookup = std::iter::once(meta.key)
        .chain(meta.aliases.iter().copied())
        .find_map(|k| guard.entries.get(k));
    match lookup {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("unbound") {
                "(unbound)".to_owned()
            } else {
                let names: Vec<String> = trimmed
                    .split(',')
                    .filter_map(|p| parse_vk(p.trim()).map(vk_name))
                    .collect();
                if names.is_empty() {
                    meta.default_text.to_owned()
                } else {
                    names.join(", ")
                }
            }
        }
        None if meta.key == "walk" => {
            let names: Vec<String> = guard.bindings.walk_vks.iter().map(|&vk| vk_name(vk)).collect();
            if names.is_empty() {
                "(unbound)".to_owned()
            } else {
                names.join(", ")
            }
        }
        None if guard.is_victory_bindings && meta.key == "focus" => "(unbound)".to_owned(),
        None if meta.default_text == "none" => "(unbound)".to_owned(),
        None => meta.default_text.to_owned(),
    }
}

fn mark_custom(s: &mut LiveStore) {
    s.profile = Profile::Custom;
    if !s.is_victory_bindings {
        s.entries
            .insert("profile".to_owned(), Profile::Custom.as_str().to_owned());
        s.raw_text = upsert_ini_key(&s.raw_text, "profile", &[], Profile::Custom.as_str());
    }
}

/// For `bindings.ini`, pick the canonical `bindings.ini` key name when one exists
/// so editing a key in place does not flip the file's format detection.
fn write_key_for(meta: &ControlMeta, is_victory_bindings: bool) -> &'static str {
    if is_victory_bindings {
        match meta.key {
            "move_up" => "MoveUp",
            "move_down" => "MoveDown",
            "move_left" => "MoveLeft",
            "move_right" => "MoveRight",
            "sprint" => "A",
            "jump" => "X",
            "reload" => "B",
            "enter_vehicle" => "Y",
            "weapon_wheel" => "LB",
            "cover" => "RB",
            "crouch" => "LS",
            "look_behind" => "RS",
            "menu" => "Menu",
            "view" => "View",
            "dpad_up" => "DpadUp",
            "dpad_down" => "DpadDown",
            "dpad_left" => "DpadLeft",
            "dpad_right" => "DpadRight",
            "shoot_key" => "RT",
            "aim_key" => "LT",
            _ => meta.key,
        }
    } else {
        meta.key
    }
}

pub(crate) fn rebind_control(control_key: &str, raw_vk: u8) -> Result<(String, PathBuf), String> {
    let meta = CONTROLS
        .iter()
        .find(|m| m.key == control_key)
        .ok_or_else(|| format!("unknown control: {control_key}"))?;
    let vk = normalize_rebind_vk(raw_vk);
    let name = vk_name(vk);
    let path = mutate_and_save(|s| {
        let write_key = write_key_for(meta, s.is_victory_bindings);
        s.entries.remove(meta.key);
        for &alias in meta.aliases {
            s.entries.remove(alias);
        }
        s.entries.insert(write_key.to_ascii_lowercase(), name.clone());
        let mut all_aliases: Vec<&str> = Vec::with_capacity(meta.aliases.len() + 1);
        all_aliases.push(meta.key);
        all_aliases.extend_from_slice(meta.aliases);
        s.raw_text = upsert_ini_key(&s.raw_text, write_key, &all_aliases, &name);
        mark_custom(s);
    })?;
    Ok((name, path))
}

pub(crate) fn clear_control(control_key: &str) -> Result<PathBuf, String> {
    let meta = CONTROLS
        .iter()
        .find(|m| m.key == control_key)
        .ok_or_else(|| format!("unknown control: {control_key}"))?;
    mutate_and_save(|s| {
        let write_key = write_key_for(meta, s.is_victory_bindings);
        s.entries.remove(meta.key);
        for &alias in meta.aliases {
            s.entries.remove(alias);
        }
        s.entries
            .insert(write_key.to_ascii_lowercase(), "none".to_owned());
        let mut all_aliases: Vec<&str> = Vec::with_capacity(meta.aliases.len() + 1);
        all_aliases.push(meta.key);
        all_aliases.extend_from_slice(meta.aliases);
        s.raw_text = upsert_ini_key(&s.raw_text, write_key, &all_aliases, "none");
        mark_custom(s);
    })
}

/// The active profile.
pub(crate) fn profile() -> Profile {
    store().lock().unwrap_or_else(|e| e.into_inner()).profile
}

pub(crate) fn set_profile(p: Profile) -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        if p != Profile::Custom {
            s.is_victory_bindings = false;
            if s.use_bindings_scale {
                let converted = (s.sens * BINDINGS_TO_CAMERA_SCALE).clamp(MIN_SENS, MAX_SENS);
                s.sens = converted;
                s.use_bindings_scale = false;
                let val = format!("{converted:.2}");
                s.entries.insert("sensitivity".to_owned(), val.clone());
                s.entries.remove("mouse_sensitivity");
                s.raw_text = upsert_ini_key(
                    &s.raw_text,
                    "sensitivity",
                    &["sensitivity", "mouse_sensitivity"],
                    &val,
                );
            }
        }
        apply_profile_to(&mut s.raw_text, &mut s.entries, p);
        s.profile = p;
    })
}

fn default_controls_ini_text(keyboard_driving: bool) -> String {
    let mut lines = vec![
        "# Mouse & Keyboard controls for Xiaohu (editable live via F1 -> Controls)".to_owned(),
        "sensitivity = 1.00".to_owned(),
        "invert_y = 0".to_owned(),
        "wheel_invert = 0".to_owned(),
        "vehicle_auto_center = 1".to_owned(),
        format!(
            "keyboard_driving = {}",
            if keyboard_driving { "1" } else { "0" }
        ),
    ];
    for m in CONTROLS.iter().filter(|m| m.default_text != "none") {
        lines.push(format!("{} = {}", m.key, m.default_text));
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

pub(crate) fn reset_defaults() -> Result<PathBuf, String> {
    mutate_and_save(|s| {
        s.is_victory_bindings = false;
        s.use_bindings_scale = false;
        s.raw_text = default_controls_ini_text(s.keyboard_driving);
        s.entries = parse_ini_text(&s.raw_text);
        s.sens = 1.0;
        s.invert_y = false;
        s.wheel_invert = false;
        s.vehicle_auto_center = AutoCenterMode::On;
        s.lmb_melee = false;
        s.ads_sens = 1.0;
        s.profile = Profile::Modern;
        s.entries
            .insert("profile".to_owned(), Profile::Modern.as_str().to_owned());
        s.raw_text = upsert_ini_key(&s.raw_text, "profile", &[], Profile::Modern.as_str());
    })
}

/// The keys mouse & keyboard binds to each gamepad control (`controls.txt` when
/// FoxHound is active, else `bindings.ini` / `controls.ini`), first choice
/// first: what the key-cap prompts show (`xiaohu_game::prompts::use_bound_keys`).
pub fn bound_keys() -> Vec<(xiaohu_core::pad::PadControl, Vec<u8>)> {
    if foxhound_active() {
        return super::foxhound::bound_keys();
    }
    let cfg = load_config();
    bound_keys_of(&cfg)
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
            if vk != 0 && !first.contains(&vk) {
                first.push(vk);
            }
        }
        first
    };
    let mouse_claimed = |vk: u8| {
        cfg.buttons.iter().any(|&(k, _)| k == vk)
            || cfg.focus_vks.contains(&vk)
            || cfg.walk_vks.contains(&vk)
            || cfg.left_trigger_vks.contains(&vk)
            || cfg.right_trigger_vks.contains(&vk)
            || cfg.left_drag_vks.contains(&vk)
            || cfg.right_drag_vks.contains(&vk)
    };
    let then_mouse = |first: Vec<u8>, vk: u8| -> Vec<u8> {
        if mouse_claimed(vk) {
            first
        } else {
            then(first, &[vk])
        }
    };
    let lt_has_mouse = cfg.left_trigger_vks.iter().copied().any(is_mouse_vk);
    let rt_has_mouse = cfg.right_trigger_vks.iter().copied().any(is_mouse_vk);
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
            then_mouse(keys(LEFT_SHOULDER), VK_XBUTTON1),
            then_mouse(keys(RIGHT_SHOULDER), VK_XBUTTON2),
            then_mouse(keys(RIGHT_STICK), VK_MBUTTON),
            if lt_has_mouse {
                then(Vec::new(), &cfg.left_trigger_vks)
            } else {
                then(vec![VK_RBUTTON], &cfg.left_trigger_vks)
            },
            if rt_has_mouse {
                then(Vec::new(), &cfg.right_trigger_vks)
            } else {
                then(vec![VK_LBUTTON], &cfg.right_trigger_vks)
            },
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

#[inline]
fn ensure_store_init() {
    if !STORE_INIT.load(Ordering::Acquire) {
        let _ = store();
    }
}

/// The base look sensitivity multiplier (1.0 nominal), unscaled by ADS.
/// Lock-free once initialised so `mousehook::look_returned` never locks or touches disk.
pub fn look_sensitivity() -> f32 {
    if foxhound_active() {
        return super::fox_input::look_sensitivity();
    }
    ensure_store_init();
    let sens = f32::from_bits(SENS_BITS.load(Ordering::Relaxed)).max(MIN_BINDINGS_SENS);
    if USE_BINDINGS_SCALE.load(Ordering::Relaxed) {
        (sens * BINDINGS_TO_CAMERA_SCALE).clamp(MIN_SENS, MAX_SENS)
    } else {
        sens
    }
}

/// Runtime camera look sensitivity: `look_sensitivity()` scaled by
/// `ads_sensitivity` while aiming a weapon on foot.
pub fn camera_look_sensitivity() -> f32 {
    effective_look_sensitivity(
        look_sensitivity(),
        ads_multiplier(),
        ARMED_AIMING.load(Ordering::Relaxed),
    )
}

fn effective_look_sensitivity(base: f32, ads_mult: f32, armed_aiming: bool) -> f32 {
    if armed_aiming {
        (base * ads_mult).max(0.01)
    } else {
        base.max(0.01)
    }
}

fn ads_multiplier() -> f32 {
    match ADS_SENS_BITS.load(Ordering::Relaxed) {
        0 => 1.0,
        bits => f32::from_bits(bits).clamp(0.1, 2.0),
    }
}

/// Whether weapon-aware extras (`lmb_melee` or `ads_sensitivity != 1.0`) need
/// the equipped weapon hash read (`crate::vehicle::install`).
pub fn weapon_read_wanted() -> bool {
    if foxhound_active() {
        return false;
    }
    let _ = load_config();
    LMB_MELEE.load(Ordering::Relaxed) || ads_multiplier() != 1.0
}

/// Vehicle camera auto-center mode (`vehicle_auto_center` / `XIAOHU_VEHICLE_AUTO_CENTER`).
pub fn vehicle_auto_center_mode() -> AutoCenterMode {
    if foxhound_active() {
        return std::env::var("VICTORY_VEHICLE_AUTO_CENTER")
            .or_else(|_| std::env::var("XIAOHU_VEHICLE_AUTO_CENTER"))
            .ok()
            .and_then(|v| AutoCenterMode::parse(&v))
            .unwrap_or(AutoCenterMode::On);
    }
    let _ = load_config();
    AutoCenterMode::from_u8(VEHICLE_AUTO_CENTER_MODE.load(Ordering::Relaxed))
}

/// Whether keyboard driving is requested (`keyboard_driving = 1` or `XIAOHU_KEYBOARD_DRIVING=1`).
pub fn keyboard_driving_wanted() -> bool {
    if foxhound_active() {
        return false;
    }
    let _ = load_config();
    KEYBOARD_DRIVING.load(Ordering::Relaxed)
}

/// Whether any pilot-seat flight key is bound (`flight_*` / `flight_gear`):
/// `crate::vehicle` then reads where the player sits.
pub fn flight_keys_wanted() -> bool {
    !foxhound_active() && mnk_enabled() && load_config().flight.any()
}

/// Whether vertical mouse look is inverted.
/// Lock-free once initialised so `mousehook::look_returned` never locks or touches disk.
pub fn look_invert_y() -> bool {
    if foxhound_active() {
        return super::fox_input::look_invert_y();
    }
    ensure_store_init();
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
    if !foxhound_active() && !CAPTURED.load(Ordering::Relaxed) {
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

/// Drops all pending mouse look deltas, aiming flag, and velocity filter state
/// across both Standard and FoxHound backends.
pub(super) fn clear_motion() {
    RAW_DX.store(0, Ordering::Relaxed);
    RAW_DY.store(0, Ordering::Relaxed);
    WHEEL_ACCUM.store(0, Ordering::Relaxed);
    ARMED_AIMING.store(false, Ordering::Relaxed);
    RIGHT_STICK_MOUSE_ACTIVE.store(false, Ordering::Relaxed);
    crate::mousehook::clear_motion();
    super::fox_input::clear_motion();
    if let Ok(mut f) = LOOK_FILTER.lock() {
        f.vx = 0.0;
        f.vy = 0.0;
        f.last = None;
        f.last_motion = None;
    }
}

fn should_capture_now() -> bool {
    if !mnk_enabled() {
        return false;
    }
    should_capture_when_mnk_enabled()
}

fn should_capture_when_mnk_enabled() -> bool {
    if MANUAL_UNCAPTURED.load(Ordering::Relaxed)
        || crate::settings::is_open()
        || MENU_CAPTURE.load(Ordering::Relaxed) == MENU_CAP_F10_PENDING
        || (crate::mapmouse::is_map_active() && !crate::mapmouse::wheel_only())
    {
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
fn is_map_open_fast() -> bool {
    let last = LAST_MAP_POLL_US.load(Ordering::Acquire);
    let fresh = last != 0 && super::now().saturating_sub(last) <= MAP_HINT_MAX_AGE_US;
    if CAPTURED.load(Ordering::Relaxed)
        && !MAP_RELEASED.load(Ordering::Relaxed)
        && fresh
        && !MAP_OPEN_HINT.load(Ordering::Relaxed)
    {
        false
    } else {
        crate::mapmouse::is_map_active()
    }
}

#[cfg(windows)]
fn handle_raw_input_lparam(lparam: isize, check_foreground: bool) {
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE,
    };
    if !mnk_enabled() || crate::settings::is_open() || is_map_open_fast() {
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
    if m.lLastX != 0 || m.lLastY != 0 {
        crate::vehicle::note_mouse_motion();
    }
    if foxhound_active() {
        super::fox_input::mouse_moved(m.lLastX, m.lLastY);
    } else {
        RAW_DX.fetch_add(m.lLastX, Ordering::Relaxed);
        RAW_DY.fetch_add(m.lLastY, Ordering::Relaxed);
    }
    if !RIGHT_STICK_MOUSE_ACTIVE.load(Ordering::Relaxed) {
        crate::mousehook::add_motion(m.lLastX, m.lLastY);
    }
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

/// Pins the OS cursor to a 1x1 clip at the client centre while captured.
/// Full-client `ClipCursor` lets the pointer ride window edges and can stall
/// relative Raw Input deltas; a 1x1 centre-lock matches relative-mouse FPS games.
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
        let clip = RECT {
            left: center.0,
            top: center.1,
            right: center.0 + 1,
            bottom: center.1 + 1,
        };
        let _ = wm::SetCursorPos(center.0, center.1);
        if wm::ClipCursor(&clip) == 0 {
            return;
        }
        let newly_captured = state.window == 0;
        if newly_captured {
            state.hidden = 1 + (wm::ShowCursor(0) + 1).max(0);
            for _ in 1..state.hidden {
                wm::ShowCursor(0);
            }
            CAPTURED.store(true, Ordering::Relaxed);
            tracing::debug!("mouse: captured for camera look (centre-locked)");
        }
        state.window = hwnd as usize;
        state.center = center;
    }
}

/// What the open world map does with a window message: whether the mouse is
/// let go for it (and taken back once the map closes), and whether the
/// message goes to the map (`crate::mapmouse`) instead of the play handling.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MapRoute {
    let_go: bool,
    to_map: bool,
}

/// [`MapRoute`] of `message` while the map is open. With
/// `XIAOHU_MAP_MOUSE=wheel` (`wheel_only`) the mouse is never let go and the
/// map gets the wheel alone: moves, raw input and the buttons stay on the
/// captured path, as in play.
#[cfg(windows)]
fn map_route(wheel_only: bool, message: u32) -> MapRoute {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    if wheel_only {
        return MapRoute {
            let_go: false,
            to_map: message == wm::WM_MOUSEWHEEL,
        };
    }
    let to_map = matches!(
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
    );
    MapRoute { let_go: true, to_map }
}

#[cfg(windows)]
fn should_hide_pad_cursor(message: u32, lparam: isize, foreground: bool) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    message == wm::WM_SETCURSOR && foreground && (lparam as u16) == wm::HTCLIENT as u16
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
        // SAFETY: plain foreground check on the window thread.
        let foreground = unsafe { wm::GetForegroundWindow() == hwnd };
        if should_hide_pad_cursor(message, lparam, foreground) {
            // SAFETY: window thread cursor update; null hides cursor over client area.
            unsafe { wm::SetCursor(std::ptr::null_mut()) };
            return WindowAction::Handled(1);
        }
        return WindowAction::PassThrough;
    }

    handle_mnk_window_message(hwnd, message, wparam, lparam)
}

#[cfg(windows)]
fn handle_mnk_window_message(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> WindowAction {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    if message == wm::WM_TIMER && wparam == KBM_CAPTURE_TIMER {
        if !crate::settings::is_open() && MENU_CAPTURE.load(Ordering::Relaxed) == MENU_CAP_OPEN {
            MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
        }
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
            MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
            crate::mapmouse::on_focus_lost();
            set_capture(hwnd, false);
            return WindowAction::PassThrough;
        }
        wm::WM_KILLFOCUS => {
            MAP_RELEASED.store(false, Ordering::Relaxed);
            MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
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
                MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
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

    // While F1 -> Controls is capturing a live key/mouse rebind, catch mouse buttons.
    if REBIND_CAPTURING.load(Ordering::Relaxed) {
        match message {
            wm::WM_LBUTTONDOWN | wm::WM_LBUTTONDBLCLK => {
                REBIND_MOUSE_VK.store(VK_LBUTTON, Ordering::Relaxed);
                return WindowAction::Handled(0);
            }
            wm::WM_RBUTTONDOWN | wm::WM_RBUTTONDBLCLK => {
                REBIND_MOUSE_VK.store(VK_RBUTTON, Ordering::Relaxed);
                return WindowAction::Handled(0);
            }
            wm::WM_MBUTTONDOWN | wm::WM_MBUTTONDBLCLK => {
                REBIND_MOUSE_VK.store(VK_MBUTTON, Ordering::Relaxed);
                return WindowAction::Handled(0);
            }
            wm::WM_XBUTTONDOWN | wm::WM_XBUTTONDBLCLK => {
                let hi = (wparam >> 16) as u16;
                if hi & 1 != 0 {
                    REBIND_MOUSE_VK.store(VK_XBUTTON1, Ordering::Relaxed);
                    return WindowAction::Handled(0);
                } else if hi & 2 != 0 {
                    REBIND_MOUSE_VK.store(VK_XBUTTON2, Ordering::Relaxed);
                    return WindowAction::Handled(0);
                }
            }
            _ => {}
        }
    }

    // Release mouse capture cleanly whenever the overlay settings menu is open,
    // and track the open/close handoff so capture restores cleanly on close.
    let menu_open = crate::settings::is_open();
    if menu_open {
        if CAPTURED.load(Ordering::Relaxed) {
            set_capture(hwnd, false);
            MENU_CAPTURE.store(MENU_CAP_OPEN, Ordering::Relaxed);
        } else if MENU_CAPTURE.load(Ordering::Relaxed) == MENU_CAP_F10_PENDING {
            MENU_CAPTURE.store(MENU_CAP_OPEN, Ordering::Relaxed);
        }
        return WindowAction::PassThrough;
    }

    // World map (`crate::mapmouse`): release cursor while map is open and let
    // `mapmouse` drive waypoint clicks, panning, and zoom; re-capture on close.
    let on_map = if message == wm::WM_INPUT {
        is_map_open_fast()
    } else {
        crate::mapmouse::is_map_active()
    };
    if on_map {
        let route = map_route(crate::mapmouse::wheel_only(), message);
        if route.let_go && CAPTURED.load(Ordering::Relaxed) {
            set_capture(hwnd, false);
            MAP_RELEASED.store(true, Ordering::Relaxed);
        }
        if route.to_map {
            crate::mapmouse::on_message(hwnd, message, wparam, lparam);
            return WindowAction::PassThrough;
        }
        if route.let_go {
            return WindowAction::PassThrough;
        }
    } else if MAP_RELEASED.swap(false, Ordering::Relaxed) {
        MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
        set_capture(hwnd, true);
    } else if MENU_CAPTURE.load(Ordering::Relaxed) == MENU_CAP_OPEN
        && matches!(message, wm::WM_MOUSEMOVE | wm::WM_INPUT)
    {
        MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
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
            MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
            if MANUAL_UNCAPTURED.swap(false, Ordering::Relaxed) {
                set_capture(hwnd, true);
                return WindowAction::Handled(0);
            }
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
            let is_repeat = (lparam & (1 << 30)) != 0;
            if wparam == 0x70 /* VK_F1 */ || wparam == 0x79 /* VK_F10 */ {
                if CAPTURED.load(Ordering::Relaxed) && !menu_open {
                    set_capture(hwnd, false);
                    MENU_CAPTURE.store(MENU_CAP_F10_PENDING, Ordering::Relaxed);
                }
            } else if message == wm::WM_KEYDOWN
                && !is_repeat
                && !menu_open
                && !REBIND_CAPTURING.load(Ordering::Relaxed)
            {
                if wparam == 0x74 /* VK_F5 */
                    && !foxhound_active()
                    && crate::vehicle::keyboard_driving()
                {
                    let next = !FORCE_ON_FOOT_MODE.fetch_xor(true, Ordering::SeqCst);
                    tracing::info!(active = next, "mouse: force on-foot mode toggled (F5)");
                    return WindowAction::Handled(0);
                } else if wparam == 0x75 /* VK_F6 */ {
                    MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
                    let next_capture = !CAPTURED.load(Ordering::Relaxed);
                    MANUAL_UNCAPTURED.store(!next_capture, Ordering::Relaxed);
                    set_capture(hwnd, next_capture);
                    tracing::info!(captured = next_capture, "mouse: cursor capture toggled (F6)");
                    return WindowAction::Handled(0);
                } else if wparam == 0x77 /* VK_F8 */
                    && crate::vehicle::auto_center_hook_active()
                    && !f8_used_by_passrec()
                {
                    let next = crate::vehicle::cycle_auto_center();
                    if !foxhound_active() {
                        let _ = set_vehicle_auto_center_mode(next);
                    }
                    return WindowAction::Handled(0);
                } else if !foxhound_active() && CAPTURED.load(Ordering::Relaxed) {
                    if wparam == 0xDB /* '[' */ {
                        let next = adjust_sensitivity(1.0 / 1.15);
                        tracing::info!(sensitivity = next, "mouse sensitivity decreased ([)");
                        return WindowAction::Handled(0);
                    } else if wparam == 0xDD /* ']' */ {
                        let next = adjust_sensitivity(1.15);
                        tracing::info!(sensitivity = next, "mouse sensitivity increased (])");
                        return WindowAction::Handled(0);
                    }
                }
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

#[cfg(windows)]
fn f8_used_by_passrec() -> bool {
    #[cfg(feature = "diagnostics")]
    {
        xiaohu_gpu::passrec::on()
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        false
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

fn normalize_unit_circle(x: f32, y: f32) -> (f32, f32) {
    let len = x.hypot(y);
    if len > 1.0 { (x / len, y / len) } else { (x, y) }
}

/// On foot and unarmed, LMB also presses X (melee) when `lmb_melee` is on.
fn apply_lmb_melee(
    on_foot: bool,
    wheel_open: bool,
    mb: u32,
    enabled: bool,
    unarmed: Option<bool>,
    buttons: &mut u32,
) {
    if enabled && on_foot && !wheel_open && mb & MB_LEFT != 0 && unarmed == Some(true) {
        *buttons |= X;
    }
}

/// The left stick shortened to `scale` (its direction kept) while walking.
fn walk_stick(x: f32, y: f32, scale: f32) -> (f32, f32) {
    let len = x.hypot(y);
    if len <= 0.001 {
        return (x, y);
    }
    (x / len * scale, y / len * scale)
}

fn eval_buttons(
    cfg: &Bindings,
    keys: &[KeyState],
    mb: u32,
    driving: bool,
    cinematic: bool,
    direct_active: bool,
) -> u32 {
    let in_vehicle = driving;
    let lean_key = |vk: u8| matches!(vk, 0x10 | 0x11 | 0xA0..=0xA3);
    let handbrake_active = driving && !cinematic && cfg.handbrake_vk != 0;
    let mut buttons = cfg
        .buttons
        .iter()
        .filter(|&&(vk, _)| {
            !(driving && lean_key(vk))
                && !(handbrake_active && vk == cfg.handbrake_vk)
                && !(in_vehicle
                    && (cfg.horn_vks.contains(&vk)
                        || cfg.radio_vks.contains(&vk)
                        || cfg.headlights_vks.contains(&vk)))
                && input_held(keys, mb, vk)
        })
        .fold(0u32, |all, &(_, bit)| all | bit);

    if in_vehicle {
        if any_input_held(keys, mb, &cfg.horn_vks) {
            buttons |= LEFT_STICK;
        }
        if any_input_held(keys, mb, &cfg.radio_vks) {
            buttons |= LEFT;
        }
        if any_input_held(keys, mb, &cfg.headlights_vks) {
            buttons |= B;
        }
    }
    if handbrake_active && input_held(keys, mb, cfg.handbrake_vk) {
        buttons |= A;
    }
    if any_input_held(keys, mb, &cfg.focus_vks) {
        buttons |= LEFT_STICK | RIGHT_STICK;
    }

    if !cfg.explicit_mouse_binds {
        let mouse_claimed = |vk: u8| {
            cfg.buttons.iter().any(|&(k, _)| k == vk)
                || cfg.focus_vks.contains(&vk)
                || (handbrake_active && cfg.handbrake_vk == vk)
                || (direct_active && cfg.right_stick_mouse_vk == vk)
                || cfg.left_trigger_vks.contains(&vk)
                || cfg.right_trigger_vks.contains(&vk)
                || cfg.walk_vks.contains(&vk)
                || cfg.left_drag_vks.contains(&vk)
                || cfg.right_drag_vks.contains(&vk)
                || (in_vehicle
                    && (cfg.horn_vks.contains(&vk)
                        || cfg.radio_vks.contains(&vk)
                        || cfg.headlights_vks.contains(&vk)))
        };
        if mb & MB_MIDDLE != 0 && !mouse_claimed(VK_MBUTTON) {
            buttons |= RIGHT_STICK;
        }
        if mb & MB_X1 != 0 && !mouse_claimed(VK_XBUTTON1) {
            buttons |= LEFT_SHOULDER;
        }
        if mb & MB_X2 != 0 && !mouse_claimed(VK_XBUTTON2) {
            buttons |= RIGHT_SHOULDER;
        }
    }
    buttons
}

#[allow(clippy::too_many_arguments)]
fn apply_driving_overrides(
    cfg: &Bindings,
    keys: &[KeyState],
    mb: u32,
    radial_wheel_active: bool,
    cinematic: bool,
    buttons: &mut u32,
    left_trigger: &mut f32,
    right_trigger: &mut f32,
    left_y: &mut f32,
) {
    let on = |vk: u8| -> f32 { if key_held(keys, vk) { 1.0 } else { 0.0 } };
    let on_any = |vks: &[u8]| -> f32 {
        if any_input_held(keys, mb, vks) {
            1.0
        } else {
            0.0
        }
    };
    let on_any_key = |vks: &[u8]| -> f32 {
        if vks.iter().any(|&vk| !is_mouse_vk(vk) && key_held(keys, vk)) {
            1.0
        } else {
            0.0
        }
    };
    if cinematic {
        *left_trigger = (*left_trigger).max(on_any(&cfg.move_down));
        *right_trigger = (*right_trigger).max(on_any(&cfg.move_up));
    } else {
        *left_trigger = on_any_key(&cfg.left_trigger_vks).max(on_any(&cfg.move_down));
        *right_trigger = on_any_key(&cfg.right_trigger_vks).max(on_any(&cfg.move_up));
        if !radial_wheel_active && (mb & MB_LEFT) != 0 {
            *buttons |= RIGHT_SHOULDER;
        }
    }
    *left_y = on(0x10) - on(0x11);
}

/// The game's stick dead zone, cleared radially for the puzzle drag (as the
/// mouse-look curve does) so a small drag already registers its direction.
const DRAG_DEAD_ZONE: f32 = 0.24;
/// Drags shorter than this (stick units) stay centered.
const DRAG_REST: f32 = 0.02;
const DEFAULT_DRAG_RANGE: f32 = 400.0;

/// `stick_drag_range` / `XIAOHU_STICK_DRAG_RANGE`: mouse counts from the center
/// to a full stick (400 by default: about half an inch at 800 DPI).
static DRAG_RANGE_BITS: AtomicU32 = AtomicU32::new(0);
/// `flight_mouse` / `XIAOHU_FLIGHT_MOUSE` (off by default): in the pilot's seat
/// (with flight keys bound) the mouse flies (pitch / roll on the left stick)
/// instead of turning the camera.
static FLIGHT_MOUSE: AtomicBool = AtomicBool::new(false);

/// Where the puzzle drag has put each stick (raw, before the dead-zone clear).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct DragSticks {
    left: Option<(f32, f32)>,
    right: Option<(f32, f32)>,
}

static DRAG: Mutex<DragSticks> = Mutex::new(DragSticks { left: None, right: None });

/// The stick's place after `dx`, `dy` mouse counts: `range` counts make a
/// full stick, mouse up is stick up (unless `invert_y`), and it stays inside
/// the unit circle, so circling the mouse turns the stick round its rim.
fn drag_step(pos: (f32, f32), dx: f32, dy: f32, range: f32, invert_y: bool) -> (f32, f32) {
    let y_sign = if invert_y { 1.0 } else { -1.0 };
    normalize_unit_circle(pos.0 + dx / range, pos.1 + dy * y_sign / range)
}

/// The stick a drag place gives the game: centered while short, else its
/// direction kept and its length lifted past the dead zone.
fn drag_output(pos: (f32, f32)) -> (f32, f32) {
    let len = pos.0.hypot(pos.1);
    if len < DRAG_REST {
        return (0.0, 0.0);
    }
    let out = DRAG_DEAD_ZONE + (1.0 - DRAG_DEAD_ZONE) * len.min(1.0);
    (pos.0 / len * out, pos.1 / len * out)
}

/// Advances one stick's drag: held, it starts at the center and follows the
/// mouse; released, it is gone (the stick recenters).
fn advance_drag(slot: &mut Option<(f32, f32)>, held: bool, dx: f32, dy: f32, range: f32, invert_y: bool) -> Option<(f32, f32)> {
    if !held {
        *slot = None;
        return None;
    }
    let pos = drag_step(slot.unwrap_or((0.0, 0.0)), dx, dy, range, invert_y);
    *slot = Some(pos);
    Some(drag_output(pos))
}

fn drag_range() -> f32 {
    match DRAG_RANGE_BITS.load(Ordering::Relaxed) {
        0 => DEFAULT_DRAG_RANGE,
        bits => f32::from_bits(bits),
    }
}

/// `eval_buttons` in the pilot's seat: keys bound to flying do that only.
fn eval_flight_buttons(cfg: &Bindings, keys: &[KeyState], mb: u32, direct_active: bool) -> u32 {
    let mut free = Bindings {
        buttons: cfg.buttons.iter().copied().filter(|&(vk, _)| !cfg.flight.claims(vk)).collect(),
        focus_vks: cfg.focus_vks.iter().copied().filter(|&vk| !cfg.flight.claims(vk)).collect(),
        ..cfg.clone()
    };
    // A mouse button bound to flying does not also press its stand-in pad button.
    let mut mb_free = mb;
    for (vk, bit) in [(0x04, MB_MIDDLE), (0x05, MB_X1), (0x06, MB_X2)] {
        if cfg.flight.claims(vk) {
            mb_free &= !bit;
        }
    }
    free.walk_vks.clear();
    eval_buttons(&free, keys, mb_free, false, false, direct_active)
}

/// The pilot's-seat keys on the pad the title's aircraft read (RT / LT throttle
/// or climb / descend, X / B yaw, the left stick pitch and roll, RB fire, L3
/// the landing gear). Move keys that are not flight keys still move the left
/// stick; LMB / RMB stay RT / LT.
#[allow(clippy::too_many_arguments)]
fn apply_flight_overrides(
    cfg: &Bindings,
    keys: &[KeyState],
    mb: u32,
    buttons: &mut u32,
    left_trigger: &mut f32,
    right_trigger: &mut f32,
    left_x: &mut f32,
    left_y: &mut f32,
) {
    let f = &cfg.flight;
    let held = |vks: &[u8]| -> f32 { if any_input_held(keys, mb, vks) { 1.0 } else { 0.0 } };
    let free = |vks: &[u8]| -> f32 {
        if vks.iter().any(|&vk| !f.claims(vk) && input_held(keys, mb, vk)) { 1.0 } else { 0.0 }
    };
    *left_x = (held(&f.roll_right) - held(&f.roll_left) + free(&cfg.move_right) - free(&cfg.move_left)).clamp(-1.0, 1.0);
    *left_y = (held(&f.pitch_down) - held(&f.pitch_up) + free(&cfg.move_up) - free(&cfg.move_down)).clamp(-1.0, 1.0);
    *right_trigger = right_trigger.max(held(&f.throttle_up));
    *left_trigger = left_trigger.max(held(&f.throttle_down));
    if held(&f.yaw_left) > 0.0 {
        *buttons |= X;
    }
    if held(&f.yaw_right) > 0.0 {
        *buttons |= B;
    }
    if held(&f.fire) > 0.0 {
        *buttons |= RIGHT_SHOULDER;
    }
    if held(&f.gear) > 0.0 {
        *buttons |= LEFT_STICK;
    }
}

/// Of a key axis and a mouse axis, the one pushed further.
fn stronger(key: f32, mouse: f32) -> f32 {
    if mouse.abs() > key.abs() { mouse } else { key }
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
    let on = |vk: u8| -> f32 { if input_held(keys, mb, vk) { 1.0 } else { 0.0 } };
    let on_any = |vks: &[u8]| -> f32 {
        if any_input_held(keys, mb, vks) {
            1.0
        } else {
            0.0
        }
    };

    let direct_active = crate::mousehook::active();
    let captured = CAPTURED.load(Ordering::Relaxed);
    let map_open = crate::mapmouse::is_map_active();
    MAP_OPEN_HINT.store(map_open, Ordering::Relaxed);
    LAST_MAP_POLL_US.store(super::now(), Ordering::Release);
    let wheel_open = crate::mousehook::refresh_radial_wheel_cache();

    // Where the player sits, read only when a seat feature is on.
    let force_on_foot = FORCE_ON_FOOT_MODE.load(Ordering::Relaxed);
    let seat = if !force_on_foot && (crate::vehicle::keyboard_driving() || cfg.flight.any()) {
        crate::vehicle::seat()
    } else {
        crate::vehicle::Seat::None
    };
    let driving = crate::vehicle::keyboard_driving() && seat == crate::vehicle::Seat::Driver;
    let flying = cfg.flight.any() && seat == crate::vehicle::Seat::AircraftPilot;
    let flight_mouse = flying && captured && !map_open && FLIGHT_MOUSE.load(Ordering::Relaxed);

    // Right-Stick mouse hold (default Alt) under direct camera: temporarily pauses
    // direct camera look and steers the 360-degree analog right stick with mouse.
    let rs_mouse_held = direct_active
        && captured
        && !map_open
        && cfg.right_stick_mouse_vk != 0
        && input_held(keys, mb, cfg.right_stick_mouse_vk)
        && !key_held(keys, 0x0D) // don't collide with Alt+Enter
        && !key_held(keys, 0x09); // don't collide with Alt+Tab
    // Puzzle drag (`left_stick_drag` / `right_stick_drag`): while held the
    // mouse places that stick, and it stays where the mouse leaves it.
    let drag_ok = captured && !map_open;
    let left_drag_held = drag_ok && any_input_held(keys, mb, &cfg.left_drag_vks);
    let right_drag_held = drag_ok && any_input_held(keys, mb, &cfg.right_drag_vks);
    // The mouse is on a stick now, not the direct camera.
    let mouse_on_pad = rs_mouse_held || left_drag_held || right_drag_held || flight_mouse;
    let was_on_pad = RIGHT_STICK_MOUSE_ACTIVE.swap(mouse_on_pad, Ordering::Relaxed);
    if mouse_on_pad && !was_on_pad {
        crate::mousehook::clear_motion();
    }

    let cinematic = driving && crate::vehicle::is_cinematic_camera_active();
    let mut buttons = if flying {
        eval_flight_buttons(&cfg, keys, mb, direct_active)
    } else {
        eval_buttons(&cfg, keys, mb, driving, cinematic, direct_active)
    };

    let wheel = WHEEL_ACCUM.swap(0, Ordering::Relaxed);
    if wheel > 0 {
        buttons |= LEFT;
    } else if wheel < 0 {
        buttons |= RIGHT;
    }

    // Triggers: in `bindings.ini` mode honor explicit trigger VKs only; in
    // `controls.ini` mode, hard LMB/RMB claims stand only when that trigger is
    // not itself bound to a mouse button (so rebinding frees LMB/RMB).
    let bound_trigger = |vks: &[u8], hard_bit: u32| -> f32 {
        if any_input_held(keys, mb, vks) {
            1.0
        } else if !cfg.explicit_mouse_binds
            && !vks.iter().copied().any(is_mouse_vk)
            && (mb & hard_bit) != 0
        {
            1.0
        } else {
            0.0
        }
    };
    let mut left_trigger = bound_trigger(&cfg.left_trigger_vks, MB_RIGHT);
    let mut right_trigger = bound_trigger(&cfg.right_trigger_vks, MB_LEFT);
    let mut left_y = on_any(&cfg.move_up) - on_any(&cfg.move_down);
    let mut left_x = on_any(&cfg.move_right) - on_any(&cfg.move_left);
    if driving {
        apply_driving_overrides(
            &cfg,
            keys,
            mb,
            wheel_open,
            cinematic,
            &mut buttons,
            &mut left_trigger,
            &mut right_trigger,
            &mut left_y,
        );
    } else if flying {
        apply_flight_overrides(
            &cfg,
            keys,
            mb,
            &mut buttons,
            &mut left_trigger,
            &mut right_trigger,
            &mut left_x,
            &mut left_y,
        );
    }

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

    // Weapon-aware extras (opt-in): unarmed LMB melee & ADS sensitivity multiplier.
    let weapon_extras = LMB_MELEE.load(Ordering::Relaxed) || ads_multiplier() != 1.0;
    let on_foot = weapon_extras && crate::vehicle::seat() == crate::vehicle::Seat::None;
    let unarmed = if weapon_extras && on_foot {
        crate::vehicle::is_unarmed()
    } else {
        None
    };
    apply_lmb_melee(
        on_foot,
        wheel_open,
        mb,
        LMB_MELEE.load(Ordering::Relaxed),
        unarmed,
        &mut buttons,
    );
    let armed_aiming = on_foot && !wheel_open && unarmed == Some(false) && left_trigger > 0.5;
    ARMED_AIMING.store(armed_aiming, Ordering::Relaxed);

    let dx = RAW_DX.swap(0, Ordering::Relaxed) as f32;
    let dy = RAW_DY.swap(0, Ordering::Relaxed) as f32;
    let use_bindings_scale = USE_BINDINGS_SCALE.load(Ordering::Relaxed);
    let raw_sens = f32::from_bits(SENS_BITS.load(Ordering::Relaxed)).max(MIN_BINDINGS_SENS);
    let sens = effective_look_sensitivity(raw_sens, ads_multiplier(), armed_aiming);
    let invert_y = INVERT_Y.load(Ordering::Relaxed);
    let (left_drag, right_drag) = {
        let mut d = DRAG.lock().unwrap_or_else(|e| e.into_inner());
        let range = drag_range();
        (
            advance_drag(&mut d.left, left_drag_held, dx, dy, range, invert_y),
            advance_drag(&mut d.right, right_drag_held, dx, dy, range, invert_y),
        )
    };
    // With the direct camera (XIAOHU_MOUSE_CAMERA=direct) live, the mouse turns the camera
    // itself (`mousehook`), not the stick; in menus, the map, the weapon wheel, and while
    // holding `right_stick_mouse` (Alt) for minigames it stays here.
    let (mut rx, mut ry) = if let Some(r) = right_drag {
        r
    } else if left_drag.is_some() {
        (0.0, 0.0)
    } else if flight_mouse {
        let (mx, my) = smooth_mouse_stick(dx, dy, sens, use_bindings_scale, invert_y);
        left_x = stronger(left_x, mx);
        left_y = stronger(left_y, my);
        (0.0, 0.0)
    } else if !rs_mouse_held && (crate::mousehook::camera_live() || map_open) {
        (0.0, 0.0)
    } else if crate::mapmouse::wheel_only() && MAP_OPEN_HINT.load(Ordering::Relaxed) {
        // On the map with `XIAOHU_MAP_MOUSE=wheel` the mouse moves nothing.
        (0.0, 0.0)
    } else {
        smooth_mouse_stick(dx, dy, sens, use_bindings_scale, invert_y)
    };

    if rx == 0.0 && ry == 0.0 {
        (rx, ry) = normalize_unit_circle(on(b'L') - on(b'J'), on(b'I') - on(b'K'));
    }

    if !driving && !flying && any_input_held(keys, mb, &cfg.walk_vks) {
        let scale = match WALK_SCALE_BITS.load(Ordering::Relaxed) {
            0 => DEFAULT_WALK_SCALE,
            bits => f32::from_bits(bits),
        };
        (left_x, left_y) = walk_stick(left_x, left_y, scale);
    }
    if let Some(l) = left_drag {
        (left_x, left_y) = l;
    }

    PadState {
        buttons,
        left_trigger,
        right_trigger,
        left_x,
        left_y,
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
    fn a_controls_ini_that_is_not_utf8_is_read() {
        let dir = std::env::temp_dir().join(format!("xiaohu-controls-enc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let text = "jump = E\r\nsensitivity = 2\r\n";
        let mut le = vec![0xFF, 0xFE];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let mut be = vec![0xFE, 0xFF];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        let ansi = b"; touche \xE9\r\njump = E\r\nsensitivity = 2\r\n".to_vec();
        for (name, bytes) in [("le.ini", le), ("be.ini", be), ("ansi.ini", ansi)] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).expect("file written");
            let map = parse_ini_text(&read_controls(&path).unwrap_or_default());
            assert_eq!(map.get("jump").map(String::as_str), Some("E"), "{name}");
            assert_eq!(
                map.get("sensitivity").map(String::as_str),
                Some("2"),
                "{name}"
            );
        }
        assert_eq!(read_controls(&dir.join("missing.ini")), None);
        let _ = std::fs::remove_dir_all(&dir);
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
            focus_vks: vec![0x14],
            left_trigger_vks: vec![b'Z'],
            right_trigger_vks: vec![b'X'],
            move_up: vec![b'W'],
            move_down: vec![b'S'],
            move_left: vec![b'A'],
            move_right: vec![b'D'],
            handbrake_vk: 0x20,
            right_stick_mouse_vk: 0x12,
            walk_vks: Vec::new(),
            horn_vks: Vec::new(),
            radio_vks: Vec::new(),
            headlights_vks: Vec::new(),
            left_drag_vks: Vec::new(),
            right_drag_vks: Vec::new(),
            flight: FlightBinds::default(),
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

    #[cfg(windows)]
    #[test]
    fn on_the_map_the_wheel_mode_keeps_the_mouse_and_gives_the_map_the_wheel_alone() {
        use windows_sys::Win32::UI::WindowsAndMessaging as wm;
        let buttons = [
            wm::WM_LBUTTONDOWN,
            wm::WM_LBUTTONUP,
            wm::WM_RBUTTONDOWN,
            wm::WM_RBUTTONUP,
            wm::WM_MBUTTONDOWN,
            wm::WM_MBUTTONUP,
            wm::WM_XBUTTONDOWN,
            wm::WM_XBUTTONUP,
        ];
        // `XIAOHU_MAP_MOUSE=wheel`: the wheel goes to the map and only there
        // (the play handling, which makes D-pad presses of it, never sees it).
        assert_eq!(map_route(true, wm::WM_MOUSEWHEEL), MapRoute { let_go: false, to_map: true });
        // Moves, raw input, the buttons and the focus stay on the captured
        // path, as in play. The mouse is never let go, so nothing is taken
        // back when the map closes.
        for m in [wm::WM_MOUSEMOVE, wm::WM_INPUT, wm::WM_KILLFOCUS, wm::WM_SETFOCUS, wm::WM_ACTIVATE]
            .into_iter()
            .chain(buttons)
        {
            assert_eq!(map_route(true, m), MapRoute { let_go: false, to_map: false }, "message {m:#x}");
        }
        // The full map mouse, as before: let go, and the map takes the moves,
        // the buttons (not an X button's up) and the wheel.
        for m in [wm::WM_MOUSEMOVE, wm::WM_MOUSEWHEEL].into_iter().chain(buttons) {
            let to_map = m != wm::WM_XBUTTONUP;
            assert_eq!(map_route(false, m), MapRoute { let_go: true, to_map }, "message {m:#x}");
        }
        assert_eq!(map_route(false, wm::WM_INPUT), MapRoute { let_go: true, to_map: false });
    }

    #[test]
    #[cfg(windows)]
    fn gamepad_cursor_hides_only_over_foreground_client_area() {
        use windows_sys::Win32::UI::WindowsAndMessaging as wm;
        assert!(should_hide_pad_cursor(wm::WM_SETCURSOR, wm::HTCLIENT as isize, true));
        assert!(!should_hide_pad_cursor(wm::WM_SETCURSOR, wm::HTCAPTION as isize, true));
        assert!(!should_hide_pad_cursor(wm::WM_SETCURSOR, wm::HTLEFT as isize, true));
        assert!(!should_hide_pad_cursor(wm::WM_SETCURSOR, wm::HTCLIENT as isize, false));
        assert!(!should_hide_pad_cursor(wm::WM_MOUSEMOVE, wm::HTCLIENT as isize, true));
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

    fn preset_map(p: Profile) -> HashMap<String, String> {
        p.preset()
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    #[test]
    fn vk_name_round_trips_with_parse_vk() {
        for vk in [
            b'W', b'E', b'0', b'9', 0x20, 0x10, 0x11, 0x12, 0x09, 0x0D, 0x1B, 0x08, 0x25, 0x26,
            0x27, 0x28, 0x14, 0x2D, 0x2E, 0x24, 0x23, 0x21, 0x22, 0x70, 0x7B, 0x60, 0x69, 0x6A,
            0x6B, 0x6D, 0x6E, 0x6F, 0xBD, 0xBB, 0xBC, 0xBE, 0xBF, 0xBA, 0xDB, 0xDD, 0xDC, 0xC0,
            0xDE,
        ] {
            let name = vk_name(vk);
            assert_eq!(
                parse_vk(&name),
                Some(vk),
                "round-trip failed for {vk:#x} ({name})"
            );
        }
    }

    #[test]
    fn profiles_roundtrip_and_preserve_options() {
        assert_eq!(
            infer_profile(&parse_ini_text("sensitivity = 2.0\n"), false),
            Profile::Modern
        );
        assert_eq!(
            infer_profile(&parse_ini_text("sprint = Ctrl\n"), false),
            Profile::Custom
        );
        assert_eq!(
            infer_profile(&preset_map(Profile::Classic), false),
            Profile::Classic
        );

        let mut text = "# custom\nsensitivity = 2.5\nsprint = Ctrl\nA = Shift\n".to_owned();
        let mut entries = parse_ini_text(&text);
        apply_profile_to(&mut text, &mut entries, Profile::Classic);
        let parsed = parse_ini_text(&text);
        assert_eq!(parsed.get("sensitivity").map(String::as_str), Some("2.5"));
        assert_eq!(parsed.get("sprint").map(String::as_str), Some("SPACE"));
        assert_eq!(parsed.get("crouch").map(String::as_str), Some("SHIFT"));
        assert_eq!(parsed.get("profile").map(String::as_str), Some("classic"));
        assert!(text.contains("# custom"));
        assert_eq!(infer_profile(&parsed, false), Profile::Classic);
    }

    #[test]
    fn classic_preset_and_driving_controls_emit_expected_buttons() {
        let (b, _, _) = build_bindings(&preset_map(Profile::Classic), false, 1.0, None);
        let press = |vk: u8| eval_buttons(&b, &[ks(vk)], 0, false, false, false);
        assert_eq!(press(0x10), LEFT_STICK);
        assert_eq!(press(0x20), A);
        assert_eq!(press(0x11), B);
        assert_eq!(press(b'F'), Y);
        assert_eq!(press(b'E'), Y);
        assert_eq!(press(b'Q'), RIGHT_SHOULDER);
        assert_eq!(press(0x14), LEFT_STICK | RIGHT_STICK);
        assert_eq!(eval_buttons(&b, &[], MB_MIDDLE, false, false, false), X);
        // In vehicle: Space handbrake = A, G horn = LS, Q radio = D-pad Left, H headlights = B.
        assert_eq!(eval_buttons(&b, &[ks(0x20)], 0, true, false, false), A);
        assert_eq!(
            eval_buttons(&b, &[ks(b'G')], 0, true, false, false),
            LEFT_STICK
        );
        assert_eq!(eval_buttons(&b, &[ks(b'Q')], 0, true, false, false), LEFT);
        assert_eq!(eval_buttons(&b, &[ks(b'H')], 0, true, false, false), B);
        // Cinematic camera: Space yields handbrake back to on-foot binding.
        let def = default_bindings();
        assert_eq!(eval_buttons(&def, &[ks(0x20)], 0, true, false, false), A);
        assert_eq!(eval_buttons(&def, &[ks(0x20)], 0, true, true, false), X);
    }

    #[test]
    fn walk_ads_lmb_melee_and_circle_normalization() {
        let (x, y) = walk_stick(1.0, 1.0, 0.4);
        assert!((x.hypot(y) - 0.4).abs() < 1e-5);
        assert!((effective_look_sensitivity(0.8, 0.5, false) - 0.8).abs() < 1e-6);
        assert!((effective_look_sensitivity(0.8, 0.5, true) - 0.4).abs() < 1e-6);
        let (nx, ny) = normalize_unit_circle(1.0, 1.0);
        assert!((nx.hypot(ny) - 1.0).abs() < 1e-5);

        let mut b = 0;
        apply_lmb_melee(true, false, MB_LEFT, true, Some(true), &mut b);
        assert_eq!(b, X);
        let mut b2 = 0;
        apply_lmb_melee(true, false, MB_LEFT, true, Some(false), &mut b2);
        assert_eq!(b2, 0);
    }

    #[test]
    fn melee_adds_a_key_for_x_beside_jump() {
        let mouse4 = |b: &Bindings| eval_buttons(b, &[], MB_X1, false, false, false);
        let space = |b: &Bindings| eval_buttons(b, &[ks(0x20)], 0, false, false, false);
        // controls.example.ini has `jump = SPACE` and suggests `melee = Mouse4`.
        let b = build_bindings(&parse_ini_text("jump = SPACE\nmelee = Mouse4\n"), false, 1.0, None).0;
        assert_eq!(mouse4(&b), X, "Mouse4 presses X, not LB");
        assert_eq!(space(&b), X, "Space still jumps");
        // Melee alone keeps jump's default key.
        let b = build_bindings(&parse_ini_text("melee = Mouse4\n"), false, 1.0, None).0;
        assert_eq!(space(&b), X, "Space still jumps");
        // Each is cleared on its own.
        let b = build_bindings(&parse_ini_text("jump = none\nmelee = Mouse4\n"), false, 1.0, None).0;
        assert_eq!(mouse4(&b), X);
        assert_eq!(space(&b), 0);
        let b = build_bindings(&parse_ini_text("jump = SPACE\nmelee = none\n"), false, 1.0, None).0;
        assert_eq!(space(&b), X);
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
        assert!((sens - 0.135).abs() < 1e-4);
        assert!(!cfg.buttons.iter().any(|&(vk, _)| matches!(
            vk,
            b'P' | b'M' | b'E' | b'1' | b'2' | b'3' | b'4'
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_save_path_stays_inside_user_config_folder() {
        assert_eq!(default_controls_save_path_for(None, None, None, None), None);
        assert_eq!(
            default_controls_save_path_for(None, None, None, Some(OsStr::new(r"E:\AppData"))),
            Some(PathBuf::from(r"E:\AppData\victory\controls.ini"))
        );
        assert_eq!(
            default_controls_save_path_for(
                None,
                None,
                Some(OsStr::new(r"E:\CustomHome")),
                Some(OsStr::new(r"E:\AppData")),
            ),
            Some(PathBuf::from(r"E:\CustomHome\controls.ini"))
        );
        assert_eq!(
            default_controls_save_path_for(
                Some(OsStr::new(r"E:\explicit\bindings.ini")),
                None,
                None,
                None,
            ),
            Some(PathBuf::from(r"E:\explicit\bindings.ini"))
        );
    }

    #[test]
    fn save_atomic_uses_unique_temp_and_preserves_existing_file_on_error() {
        let dir = std::env::temp_dir().join(format!("xiaohu-atomic-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bindings.ini.new");
        let t1 = temp_save_path(&path);
        let t2 = temp_save_path(&path);
        assert_ne!(t1, path);
        assert_ne!(t1, t2);
        save_atomic(&path, "Sensitivity = 0.135\n").expect("first save");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Sensitivity = 0.135\n"
        );
        save_atomic(&path, "Sensitivity = 0.200\n").expect("second save");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Sensitivity = 0.200\n"
        );
        // Attempting to save over a directory must fail cleanly without leaving a stray .tmp.
        let bad = dir.join("blocked");
        std::fs::create_dir_all(&bad).unwrap();
        assert!(save_atomic(&bad, "x = 1\n").is_err());
        let stray_tmps = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(stray_tmps, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn modern_default_binds_no_flight_or_drag_keys() {
        let b = build_bindings(&HashMap::new(), false, 1.0, None).0;
        assert!(!b.flight.any());
        assert!(b.left_drag_vks.is_empty() && b.right_drag_vks.is_empty());
        // The Modern PC profile is still a file that binds nothing.
        assert_eq!(infer_profile(&HashMap::new(), false), Profile::Modern);
        let mut modern = HashMap::new();
        modern.insert("profile".to_owned(), "modern".to_owned());
        assert_eq!(with_preset_additions(&modern, Profile::Modern), modern);
    }

    #[test]
    fn classic_preset_flies_with_aircraft_keys_and_the_numpad() {
        let b = build_bindings(&preset_map(Profile::Classic), false, 1.0, None).0;
        let f = &b.flight;
        // Throttle: Num+ / Num- (LMB / RMB are the throttle triggers themselves).
        assert_eq!(f.throttle_up, vec![0x6B]);
        assert_eq!(f.throttle_down, vec![0x6D]);
        assert_eq!(f.yaw_left, vec![b'Q', 0x67]);
        assert_eq!(f.yaw_right, vec![b'E', 0x69]);
        assert_eq!(f.pitch_down, vec![b'W', 0x68], "W / Num8: nose down");
        assert_eq!(f.pitch_up, vec![b'S', 0x65], "S / Num5: nose up");
        assert_eq!(f.roll_left, vec![b'A', 0x64]);
        assert_eq!(f.roll_right, vec![b'D', 0x66]);
        assert_eq!(f.fire, vec![0x20, 0x60]);
        assert_eq!(f.gear, vec![b'G']);
        // No key does two flight actions.
        let all: Vec<u8> = f.all().collect();
        let mut unique = all.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(all.len(), unique.len(), "a key is bound to two flight actions: {all:?}");
        assert_eq!(b.left_drag_vks, vec![0x05]);
        assert_eq!(b.right_drag_vks, vec![0x06]);
        for k in PRESET_ADDITIONS {
            assert!(CLASSIC_PRESET.iter().any(|&(n, _)| n == *k), "{k} is not in the preset");
            assert!(CONTROLS.iter().any(|m| m.key == *k && m.default_text == "none"), "{k}: unbound by default");
        }
    }

    #[test]
    fn a_classic_file_from_before_the_flight_keys_stays_classic_and_takes_them() {
        // The user's file: profile = classic with the layout as it shipped.
        let mut old = preset_map(Profile::Classic);
        for k in PRESET_ADDITIONS {
            old.remove(*k);
        }
        old.insert("profile".to_owned(), "classic".to_owned());
        assert_eq!(infer_profile(&old, false), Profile::Classic);
        let filled = with_preset_additions(&old, Profile::Classic);
        assert_eq!(filled.get("flight_pitch_down").map(String::as_str), Some("W, NUM8"));
        assert_eq!(filled.get("left_stick_drag").map(String::as_str), Some("MOUSE4"));
        // Without the profile line, the old exact layout is Classic PC too.
        old.remove("profile");
        assert_eq!(infer_profile(&old, false), Profile::Classic);
        // An edited old binding is still Custom; additions are not forced on Custom.
        old.insert("jump".to_owned(), "J".to_owned());
        assert_eq!(infer_profile(&old, false), Profile::Custom);
        assert!(
            !build_bindings(&with_preset_additions(&old, Profile::Custom), false, 1.0, None)
                .0
                .flight
                .any()
        );
        // A flight key the user cleared is respected (not refilled): Custom.
        let mut cleared = preset_map(Profile::Classic);
        cleared.insert("profile".to_owned(), "classic".to_owned());
        cleared.insert("flight_pitch_down".to_owned(), "none".to_owned());
        assert_eq!(infer_profile(&cleared, false), Profile::Custom);
    }

    #[test]
    fn switching_to_modern_removes_flight_and_drag_keys() {
        let mut text = "sensitivity = 2.0\nflight_pitch_down = NUM8\nleft_stick_drag = MOUSE4\nprofile = classic\n".to_owned();
        let mut entries = parse_ini_text(&text);
        apply_profile_to(&mut text, &mut entries, Profile::Modern);
        let parsed = parse_ini_text(&text);
        assert!(!parsed.contains_key("flight_pitch_down"));
        assert!(!parsed.contains_key("left_stick_drag"));
        assert_eq!(parsed.get("sensitivity").map(String::as_str), Some("2.0"));
        apply_profile_to(&mut text, &mut entries, Profile::Classic);
        let parsed = parse_ini_text(&text);
        assert_eq!(parsed.get("flight_roll_right").map(String::as_str), Some("D, NUM6"));
        assert_eq!(infer_profile(&parsed, false), Profile::Classic);
    }

    fn fly(b: &Bindings, keys: &[KeyState], mb: u32) -> (u32, f32, f32, f32, f32) {
        let mut buttons = eval_flight_buttons(b, keys, mb, true);
        let (mut lt, mut rt) = (0.0, 0.0);
        let mut lx = 0.0;
        let mut ly = 0.0;
        apply_flight_overrides(b, keys, mb, &mut buttons, &mut lt, &mut rt, &mut lx, &mut ly);
        (buttons, lt, rt, lx, ly)
    }

    #[test]
    fn pilot_seat_keys_map_to_pad_flight_controls() {
        let b = build_bindings(&preset_map(Profile::Classic), false, 1.0, None).0;
        // W / Num8 nose down (stick forward), S / Num5 nose up (stick back): no throttle.
        for vk in [b'W', 0x68] {
            assert_eq!(fly(&b, &[ks(vk)], 0), (0, 0.0, 0.0, 0.0, 1.0));
        }
        for vk in [b'S', 0x65] {
            assert_eq!(fly(&b, &[ks(vk)], 0), (0, 0.0, 0.0, 0.0, -1.0));
        }
        // A / Num4 roll left, D / Num6 roll right (left stick), not yaw.
        for vk in [b'A', 0x64] {
            assert_eq!(fly(&b, &[ks(vk)], 0), (0, 0.0, 0.0, -1.0, 0.0));
        }
        for vk in [b'D', 0x66] {
            assert_eq!(fly(&b, &[ks(vk)], 0), (0, 0.0, 0.0, 1.0, 0.0));
        }
        // Q / Num7 yaw left (X), E / Num9 yaw right (B): not cover (RB), not LB / RB.
        for vk in [b'Q', 0x67] {
            assert_eq!(fly(&b, &[ks(vk)], 0), (X, 0.0, 0.0, 0.0, 0.0));
        }
        for vk in [b'E', 0x69] {
            assert_eq!(fly(&b, &[ks(vk)], 0), (B, 0.0, 0.0, 0.0, 0.0));
        }
        // Num+ throttle up (RT), Num- throttle down (LT).
        assert_eq!(fly(&b, &[ks(0x6B)], 0), (0, 0.0, 1.0, 0.0, 0.0));
        assert_eq!(fly(&b, &[ks(0x6D)], 0), (0, 1.0, 0.0, 0.0, 0.0));
        // Space / Num0 fire (RB), it does not jump / handbrake (A).
        for vk in [0x20, 0x60] {
            assert_eq!(fly(&b, &[ks(vk)], 0).0, RIGHT_SHOULDER);
        }
        // G landing gear (L3), not walk.
        assert_eq!(fly(&b, &[ks(b'G')], 0).0, LEFT_STICK);
        // LMB / RMB keep RT / LT (the triggers mnk_pad sets are not cleared).
        let (mut buttons, mut lt, mut rt, mut lx, mut ly) = (0, 1.0, 1.0, 0.0, 0.0);
        apply_flight_overrides(&b, &[], MB_LEFT | MB_RIGHT, &mut buttons, &mut lt, &mut rt, &mut lx, &mut ly);
        assert_eq!((lt, rt), (1.0, 1.0));
        // Diagonals: nose up + roll right together.
        let (_, _, _, lx, ly) = fly(&b, &[ks(0x65), ks(0x66)], 0);
        assert_eq!((lx, ly), (1.0, -1.0));
        // The key and its numpad twin together do not double the stick.
        assert_eq!(fly(&b, &[ks(b'W'), ks(0x68)], 0).4, 1.0);
    }

    #[test]
    fn flight_keys_win_over_their_on_foot_button_and_free_move_keys_still_steer() {
        // Custom: Num8 also bound to D-pad Up, W left as a move key only.
        let b = build_bindings(
            &parse_ini_text("dpad_up = NUM8\nflight_pitch_down = NUM8\nflight_yaw_left = Q\n"),
            false,
            1.0,
            None,
        )
        .0;
        let (buttons, _, rt, _, ly) = fly(&b, &[ks(0x68)], 0);
        assert_eq!(buttons & UP, 0, "Num8 flies, it does not press D-pad Up");
        assert_eq!(ly, 1.0);
        assert_eq!(rt, 0.0);
        // Q is yaw (X), not cover (RB); W still pushes the left stick.
        assert_eq!(fly(&b, &[ks(b'Q')], 0).0, X);
        assert_eq!(fly(&b, &[ks(b'W')], 0).4, 1.0);
        // Off the pilot seat nothing changes: Num8 is D-pad Up, Q is cover.
        assert_eq!(eval_buttons(&b, &[ks(0x68)], 0, false, false, false), UP);
        assert_eq!(eval_buttons(&b, &[ks(b'Q')], 0, false, false, false), RIGHT_SHOULDER);
    }

    #[test]
    fn flight_keys_accept_compact_spelling() {
        let b = build_bindings(
            &parse_ini_text(
                "FlightPitchDown = Num8\nflightyawleft = Q\nFlightFire = Mouse4, Space\nflightgear = G\n",
            ),
            false,
            1.0,
            None,
        )
        .0;
        assert_eq!(b.flight.pitch_down, vec![0x68]);
        assert_eq!(b.flight.yaw_left, vec![b'Q']);
        assert_eq!(parse_vk("NumAdd"), Some(0x6B));
        assert_eq!(vk_name(0x6D), "NumSubtract");
        assert_eq!(b.flight.fire, vec![0x05, 0x20]);
        assert_eq!(b.flight.gear, vec![b'G']);
        // Flying with a fire key: Space does not also jump, and Mouse4 is not LB.
        assert_eq!(fly(&b, &[ks(0x20)], 0).0, RIGHT_SHOULDER);
        assert_eq!(fly(&b, &[], MB_X1).0, RIGHT_SHOULDER);
    }

    #[test]
    fn puzzle_drag_holds_its_place_and_turns_round_the_rim() {
        let range = 400.0;
        // 200 counts right: half a stick, held while the mouse rests.
        let p = drag_step((0.0, 0.0), 200.0, 0.0, range, false);
        assert!((p.0 - 0.5).abs() < 1e-6 && p.1 == 0.0);
        assert_eq!(drag_step(p, 0.0, 0.0, range, false), p);
        // Mouse up (negative counts) is stick up; invert_y flips it.
        assert!(drag_step((0.0, 0.0), 0.0, -400.0, range, false).1 > 0.99);
        assert!(drag_step((0.0, 0.0), 0.0, -400.0, range, true).1 < -0.99);
        // Pushed past the rim it stays on the unit circle and turns with the mouse.
        let rim = drag_step((0.0, 0.0), 4000.0, 0.0, range, false);
        assert!((rim.0 - 1.0).abs() < 1e-6);
        let turned = drag_step(rim, 0.0, -400.0, range, false);
        assert!((turned.0.hypot(turned.1) - 1.0).abs() < 1e-5);
        assert!(turned.1 > 0.5, "moving up at the right rim turns it upward");
        // Output: tiny drags rest, others clear the dead zone keeping the angle.
        assert_eq!(drag_output((0.01, 0.0)), (0.0, 0.0));
        let o = drag_output((0.1, 0.1));
        assert!((o.0 - o.1).abs() < 1e-6 && o.0.hypot(o.1) > DRAG_DEAD_ZONE);
        let full = drag_output((1.0, 0.0));
        assert!((full.0 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn puzzle_drag_recenters_on_release_and_starts_from_the_center() {
        let mut slot = None;
        assert!(advance_drag(&mut slot, true, 400.0, 0.0, 400.0, false).is_some());
        let held = advance_drag(&mut slot, true, 0.0, 0.0, 400.0, false).unwrap();
        assert!((held.0 - 1.0).abs() < 1e-5 && held.1 == 0.0, "held where the mouse left it");
        assert_eq!(advance_drag(&mut slot, false, 50.0, 0.0, 400.0, false), None);
        assert_eq!(slot, None);
        let again = advance_drag(&mut slot, true, 0.0, 0.0, 400.0, false);
        assert_eq!(again, Some((0.0, 0.0)), "a new hold starts centered");
    }

    #[test]
    fn side_buttons_bound_to_a_drag_do_not_press_lb_rb_or_show_in_prompts() {
        let b = build_bindings(&preset_map(Profile::Classic), false, 1.0, None).0;
        assert_eq!(eval_buttons(&b, &[], MB_X1, false, false, true), 0);
        assert_eq!(eval_buttons(&b, &[], MB_X2, false, false, true), 0);
        use xiaohu_core::pad::PadControl as C;
        let bound = bound_keys_of(&b);
        assert!(!keys_of(&bound, C::LeftShoulder).contains(&0x05));
        assert!(!keys_of(&bound, C::RightShoulder).contains(&0x06));
        // Modern PC default: the side buttons are still LB / RB.
        let d = default_bindings();
        assert_eq!(eval_buttons(&d, &[], MB_X1, false, false, true), LEFT_SHOULDER);
        assert_eq!(eval_buttons(&d, &[], MB_X2, false, false, true), RIGHT_SHOULDER);
    }

    #[cfg(windows)]
    #[test]
    fn syskeydown_f10_releases_mouse_capture_without_releasing_on_other_syskeys() {
        use std::sync::Mutex;
        use windows_sys::Win32::UI::WindowsAndMessaging as wm;

        static CAPTURE_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _guard = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct Reset {
            captured: bool,
            registered: bool,
            manual_uncaptured: bool,
            menu_open: bool,
            menu_capture: u8,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                CAPTURED.store(self.captured, Ordering::Relaxed);
                REGISTERED.store(self.registered, Ordering::Relaxed);
                MANUAL_UNCAPTURED.store(self.manual_uncaptured, Ordering::Relaxed);
                crate::settings::set_menu_open_for_test(self.menu_open);
                MENU_CAPTURE.store(self.menu_capture, Ordering::Relaxed);
                MOUSE_BUTTONS.store(0, Ordering::Relaxed);
                RIGHT_STICK_MOUSE_ACTIVE.store(false, Ordering::Relaxed);
            }
        }
        let _reset = Reset {
            captured: CAPTURED.load(Ordering::Relaxed),
            registered: REGISTERED.load(Ordering::Relaxed),
            manual_uncaptured: MANUAL_UNCAPTURED.load(Ordering::Relaxed),
            menu_open: crate::settings::is_open(),
            menu_capture: MENU_CAPTURE.load(Ordering::Relaxed),
        };

        // Mark Raw Input already registered so handle_window_message exercises
        // the WM_SYSKEYDOWN / WM_KEYDOWN / re-capture handoff with a null HWND.
        REGISTERED.store(true, Ordering::Relaxed);
        MANUAL_UNCAPTURED.store(false, Ordering::Relaxed);
        crate::settings::set_menu_open_for_test(false);
        MENU_CAPTURE.store(MENU_CAP_IDLE, Ordering::Relaxed);
        CAPTURED.store(true, Ordering::Relaxed);
        let hwnd = std::ptr::null_mut();

        // Non-menu system key (VK_MENU / Alt) must leave capture intact.
        let _ = handle_mnk_window_message(hwnd, wm::WM_SYSKEYDOWN, 0x12, 0);
        assert!(mouse_captured());
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_IDLE);

        // Windows delivers F10 via WM_SYSKEYDOWN: releases capture and arms handoff.
        let _ = handle_mnk_window_message(hwnd, wm::WM_SYSKEYDOWN, 0x79, 0);
        assert!(!mouse_captured());
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_F10_PENDING);
        assert!(!should_capture_when_mnk_enabled());

        // Mouse motion before the 8 ms poll thread opens the menu must not re-capture early.
        let _ = handle_mnk_window_message(hwnd, wm::WM_MOUSEMOVE, 0, 0);
        assert!(!mouse_captured());
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_F10_PENDING);

        // Once the menu opens, the handoff promotes to MENU_CAP_OPEN while staying released.
        crate::settings::set_menu_open_for_test(true);
        let _ = handle_mnk_window_message(hwnd, wm::WM_MOUSEMOVE, 0, 0);
        assert!(!mouse_captured());
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_OPEN);

        // Closing the menu clears MENU_CAPTURE on the next mouse event and allows re-capture.
        crate::settings::set_menu_open_for_test(false);
        let _ = handle_mnk_window_message(hwnd, wm::WM_MOUSEMOVE, 0, 0);
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_IDLE);
        assert!(should_capture_when_mnk_enabled());

        // If capture was already off before F1/F10 (e.g. F6), opening/closing does not arm handoff.
        CAPTURED.store(false, Ordering::Relaxed);
        let _ = handle_mnk_window_message(hwnd, wm::WM_KEYDOWN, 0x79, 0);
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_IDLE);
        crate::settings::set_menu_open_for_test(true);
        let _ = handle_mnk_window_message(hwnd, wm::WM_MOUSEMOVE, 0, 0);
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_IDLE);
        crate::settings::set_menu_open_for_test(false);
        let _ = handle_mnk_window_message(hwnd, wm::WM_MOUSEMOVE, 0, 0);
        assert!(!mouse_captured());

        // Losing focus while the menu is open cancels pending re-capture.
        CAPTURED.store(true, Ordering::Relaxed);
        let _ = handle_mnk_window_message(hwnd, wm::WM_SYSKEYDOWN, 0x79, 0);
        crate::settings::set_menu_open_for_test(true);
        let _ = handle_mnk_window_message(hwnd, wm::WM_MOUSEMOVE, 0, 0);
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_OPEN);
        let _ = handle_mnk_window_message(hwnd, wm::WM_KILLFOCUS, 0, 0);
        assert_eq!(MENU_CAPTURE.load(Ordering::Relaxed), MENU_CAP_IDLE);
        crate::settings::set_menu_open_for_test(false);
        let _ = handle_mnk_window_message(hwnd, wm::WM_MOUSEMOVE, 0, 0);
        assert!(!mouse_captured());
    }

}
