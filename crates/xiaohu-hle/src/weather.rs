//! Story-chapter weather fix (`XIAOHU_WEATHER=story`, build 1.0.2.1 only).
//!
//! The title selects each in-game day's weather from the active cycle of the
//! active season set (winter, spring, summer, autumn; two cycles each). Three
//! title behaviours can leave that schedule stuck:
//!
//! 1. A timed weather hold is only cleared once its end time passes along the
//!    path of `CWeather::UpdateDynamic` that runs with no forced weather
//!    (`title+0x2371038`: expiry test `+0x23710a0`, clear `+0x2371055`). The
//!    update returns early while a type is forced or weather is frozen, so an
//!    expired hold stays.
//! 2. Scripts force a weather type during missions, activities, or menus, and
//!    some leave it forced afterwards.
//! 3. The active season stays on the first chapter's winter regardless of story
//!    progress, and saves persist that season, so later seasons' storms and
//!    heavy rain never appear.
//!
//! With `XIAOHU_WEATHER=story`, one verified entry hook is placed at
//! `CWeather::UpdateDynamic` (`+0x2370f50`), running strictly on the title's
//! own weather-update thread. Roughly every three seconds it:
//!
//! - clears a timed hold that the title's own expiry test (`+0x23710a0`)
//!   reports as past;
//! - releases a stale script-forced weather that remains active ten in-game
//!   minutes after a save commit (the title does not save inside missions) or
//!   after a full in-game day, through the title's own release (`+0x2370e70`)
//!   under its weather lock, never while a timed transition or hold runs;
//! - advances the season forward-only to the furthest story chapter reached
//!   through the title's own `set_cycle_by_hash` (`+0x2370890`) under its
//!   weather lock, only on first sight, after a load / time skip, or on a new
//!   chapter, and never while a script holds/freezes weather or has chosen a
//!   season itself.
//!
//! Before placing the hook, every target address is verified against the
//! RIP-relative operand of a title instruction that references it, and each
//! hooked/called function is verified against its opening bytes. Any mismatch
//! or another build leaves the image untouched. Heap tables behind pointers
//! (story flags, season sets, cycles) are copied safely via `ReadProcessMemory`
//! of our own process with strict size caps so unmapped/reallocated pages never
//! fault.
//!
//! Credits: story flag and season mapping after ZiZc3's VI-Patch 3.3 (ZiZc3,
//! TaPiOn-, idarius); expired-hold, stale-lock, and forward-only season state
//! machine ported from `lowbit/ps5-gta6-weather` (GPL-3.0-only).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use xiaohu_game::weather::{STORY_HOOK_PROLOGUE, STORY_HOOK_RVA};
use xiaohu_loader::callhook::{self, Regs};

/// Retail build 1.0.2.1 BLAKE3 digest these offsets belong to.
const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// How often the weather-update hook inspects state.
const POLL: Duration = Duration::from_secs(3);
/// In-game minutes between consecutive looks indicating a load or time skip.
const JUMP_MINUTES: i64 = 15;
/// In-game minutes a forced weather may remain before being treated as stale.
const STALE_PIN_MINUTES: i64 = 24 * 60;
/// In-game minutes after a save commit to allow mission cleanup to finish.
const SAVE_GRACE_MINUTES: i64 = 10;
/// Maximum failed season-set attempts before stopping retries for that chapter.
const MOST_ASKS: u32 = 8;

/// `hold_expired(clock: *const Clock) -> bool`:
/// `push rsi ; sub rsp, 0x40 ; vmovups ymm0, [rcx]`.
const HOLD_EXPIRED: usize = 0x237_10A0;
const HOLD_EXPIRED_ENTRY: [u8; 9] = [0x56, 0x48, 0x83, 0xEC, 0x40, 0xC5, 0xFC, 0x10, 0x01];
/// `clear_forced_weather()`:
/// `sub rsp, 0x28 ; vxorps xmm1, xmm1, xmm1 ; mov ecx, -1 ; mov r8b, 1 ; mov [forced], -1 ...`
const CLEAR_FORCED: usize = 0x237_0E70;
const CLEAR_FORCED_ENTRY: [u8; 18] = [
    0x48, 0x83, 0xEC, 0x28, 0xC5, 0xF0, 0x57, 0xC9, 0xB9, 0xFF, 0xFF, 0xFF, 0xFF, 0x41, 0xB0,
    0x01, 0xC7, 0x05,
];
/// `set_cycle_by_hash(set: u32, cycle: u32)`:
/// `push rsi ; movzx r9d, word [set_count]`.
const SET_CYCLE_BY_HASH: usize = 0x237_0890;
const SET_CYCLE_BY_HASH_ENTRY: [u8; 5] = [0x56, 0x44, 0x0F, 0xB7, 0x0D];

/// The title's recursive weather lock and its acquire/release routines.
const WEATHER_LOCK: usize = 0xAB4_5E60;
const LOCK: usize = 0x4B40;
const UNLOCK: usize = 0x4D9_DAB0;

/// Timed transition target weather type (`-1` = none).
const OVER_TYPE: usize = 0xAB4_61B0;
/// Timed hold expiry in game-clock seconds since 1970 (`0` = none).
const HOLD_UNTIL: usize = 0xAB4_61C8;
/// Script-forced weather type (`-1` = none).
const FORCED_TYPE: usize = 0xAB4_61CC;
/// Non-zero while a script has frozen weather.
const FROZEN: usize = 0xAB4_61D0;
/// Scripted transition origin type (`-1` = none).
const TRANSITION_FROM: usize = 0xAB4_61E8;
/// Loaded season sets (24 B each: hash, cycles ptr at `+8`, count at `+0x10`;
/// each cycle is 40 B with its hash first), count, and active `[set, cycle]`.
const SETS: usize = 0xAB4_6538;
const SET_COUNT: usize = 0xAB4_6540;
const ACTIVE_SET: usize = 0xAB4_6548;
const ACTIVE_CYCLE: usize = 0xAB4_654C;
/// In-game clock: eight `i32` fields (`weekday..ms`).
const CLOCK: usize = 0xAB5_CDC0;
/// Story-flag open-addressed hash table (12-byte slots, power-of-two capacity,
/// 0 = empty; lookup at `+0x1ac6620`).
const FLAGS_CAPACITY: usize = 0x9DF_7A28;
const FLAGS_USED: usize = 0x9DF_7A2C;
const FLAGS_ENTRIES: usize = 0x9DF_7A30;

const SET_BYTES: usize = 0x18;
const CYCLE_BYTES: usize = 0x28;
const FLAG_BYTES: usize = 12;
const SEASONS: usize = 4;
const MAX_CYCLES: usize = 8;
/// Maximum story-flag table slots copied in one poll (512 observed in game).
const MAX_FLAG_SLOTS: u32 = 65_536;

/// Season set hashes in year order: winter, spring, summer, autumn.
const SEASON_HASHES: [u32; SEASONS] = [0x3EAC_282A, 0x6A4F_DBC9, 0x91F6_D955, 0x6C51_F409];

/// Story chapters, furthest first: `(flag_hash, set_hash, cycle_hash, label)`
/// (ZiZc3's VI-Patch 3.3 mapping).
const STORY: [(u32, u32, u32, &str); 5] = [
    (0x9817_5B29, 0x6C51_F409, 0xB0F3_4E0C, "autumn, cycle 0"),
    (0x47B0_3A5C, 0x91F6_D955, 0xE402_EEEA, "summer, cycle 0"),
    (0x35C1_167E, 0x6A4F_DBC9, 0x6F9D_6D8A, "spring, cycle 1"),
    (0x63F7_F2EB, 0x6A4F_DBC9, 0x011C_FBC6, "spring, cycle 0"),
    (0x0161_2DBB, 0x3EAC_282A, 0xD74C_17E3, "winter, cycle 1"),
];

static ACTIVE: AtomicBool = AtomicBool::new(false);
static BASE: AtomicUsize = AtomicUsize::new(0);
/// Count of game save slots (`SARC*`) committed during this run (`modules::xgamesave`).
static SAVES: AtomicU64 = AtomicU64::new(0);
static STATE: Mutex<State> = Mutex::new(State::new());

/// Outcome of attempting to install the `story` weather hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoryInstall {
    /// All checks passed and the entry hook was placed.
    Applied,
    /// Not retail build 1.0.2.1; nothing was read or written.
    UnsupportedBuild,
    /// One or more verified instructions or entry prologues differed; nothing written.
    Differs(String),
    /// Placing the entry hook failed; nothing written.
    Failed(String),
}

/// Records that the title committed a save container (`modules::xgamesave`).
/// Only actual game save slots (`SARC*`) count, not profile or settings slots.
pub fn saved(container: &str) {
    if container.starts_with("SARC") {
        SAVES.fetch_add(1, Relaxed);
    }
}

/// Verifies all 1.0.2.1 addresses and function prologues, then places the
/// single entry hook at `CWeather::UpdateDynamic` (`STORY_HOOK_RVA`).
///
/// On any build other than retail 1.0.2.1, nothing is read or written.
///
/// # Safety
/// `base..base + size` must be the mapped title image and no title thread may
/// be running yet.
pub unsafe fn install_story(blake3_hex: &str, base: usize, size: usize) -> StoryInstall {
    if !blake3_hex.eq_ignore_ascii_case(RETAIL_BUILD) {
        return StoryInstall::UnsupportedBuild;
    }
    // SAFETY: caller guarantees `base..base + size` is the readable mapped image.
    if let Err(why) = unsafe { checks(base, size) } {
        return StoryInstall::Differs(why);
    }
    BASE.store(base, Relaxed);
    // SAFETY: `STORY_HOOK_RVA`'s prologue was verified in `checks` (whole,
    // position-independent instructions) and no title thread is running yet.
    match unsafe { callhook::hook_entry(base + STORY_HOOK_RVA, &STORY_HOOK_PROLOGUE, on_update) } {
        Ok(()) => {
            ACTIVE.store(true, Relaxed);
            StoryInstall::Applied
        }
        Err(e) => {
            BASE.store(0, Relaxed);
            StoryInstall::Failed(e.to_string())
        }
    }
}

/// One title instruction verified before hooking:
/// `(rva, insn_len, disp_offset, opcode_prefix, expected_target, description)`.
type Use = (usize, usize, usize, &'static [u8], usize, &'static str);

const USES: [Use; 22] = [
    (0x237_0F62, 7, 2, &[0x80, 0x3D], FROZEN, "the update's frozen test"),
    (0x237_0F9B, 7, 2, &[0x83, 0x3D], FORCED_TYPE, "the update's forced type test"),
    (0x237_0976, 6, 2, &[0x8B, 0x05], TRANSITION_FROM, "the scripted transition read"),
    (0x237_0FA8, 6, 2, &[0x8B, 0x05], ACTIVE_SET, "the update's active set read"),
    (0x237_0FAE, 7, 3, &[0x48, 0x8B, 0x0D], SETS, "the update's season sets read"),
    (0x237_0FB5, 6, 2, &[0x8B, 0x15], ACTIVE_CYCLE, "the update's active cycle read"),
    (0x236_FB3C, 7, 3, &[0x0F, 0xB7, 0x15], SET_COUNT, "the season set count read"),
    (0x237_0891, 8, 4, &[0x44, 0x0F, 0xB7, 0x0D], SET_COUNT, "set-cycle-by-hash's set count read"),
    (0x237_089E, 7, 3, &[0x4C, 0x8B, 0x15], SETS, "set-cycle-by-hash's season sets read"),
    (0x237_1038, 8, 4, &[0xC5, 0xFC, 0x10, 0x05], CLOCK, "the update's clock read"),
    (0x237_104C, 5, 1, &[0xE8], HOLD_EXPIRED, "the update's expired hold test"),
    (0x237_1055, 10, 2, &[0xC7, 0x05], HOLD_UNTIL, "the update's expired hold clear"),
    (0x237_10DF, 6, 2, &[0x8B, 0x35], HOLD_UNTIL, "the expired hold test's read"),
    (0x237_0E80, 10, 2, &[0xC7, 0x05], FORCED_TYPE, "the release's forced type write"),
    (0x237_0E8F, 7, 2, &[0xC6, 0x05], FROZEN, "the release's frozen write"),
    (0x237_1B69, 6, 2, &[0x8B, 0x0D], OVER_TYPE, "the timed transition's type read"),
    (0x1AC_662F, 7, 3, &[0x44, 0x8B, 0x05], FLAGS_CAPACITY, "the flag lookup's capacity read"),
    (0x1AC_6642, 7, 3, &[0x48, 0x8B, 0x05], FLAGS_ENTRIES, "the flag lookup's entries read"),
    (0x3B2_6D10, 6, 2, &[0xFF, 0x05], FLAGS_USED, "the flag insert's count"),
    (0x4C3_9B00, 7, 3, &[0x48, 0x8D, 0x0D], WEATHER_LOCK, "the weather lock"),
    (0x4C3_9B07, 5, 1, &[0xE8], LOCK, "the lock call"),
    (0x4C3_9B46, 5, 1, &[0xE8], SET_CYCLE_BY_HASH, "the set-cycle-by-hash call"),
];

const ENTRIES: [(usize, &[u8], &str); 4] = [
    (STORY_HOOK_RVA, &STORY_HOOK_PROLOGUE, "the weather update"),
    (HOLD_EXPIRED, &HOLD_EXPIRED_ENTRY, "the expired hold test"),
    (CLEAR_FORCED, &CLEAR_FORCED_ENTRY, "the forced weather's release"),
    (SET_CYCLE_BY_HASH, &SET_CYCLE_BY_HASH_ENTRY, "set-cycle-by-hash"),
];

const UNLOCK_JUMP: Use = (0x4C3_9B59, 5, 1, &[0xE9], UNLOCK, "the unlock jump");

/// Verifies every RIP-relative reference and function opening byte before
/// placing the entry hook.
///
/// # Safety
/// `size` bytes are mapped and readable at `base`.
unsafe fn checks(base: usize, size: usize) -> Result<(), String> {
    let bytes = |at: usize, len: usize| -> Option<&[u8]> {
        // SAFETY: range verified inside `0..size` of the caller's mapped image.
        (at.checked_add(len)? <= size)
            .then(|| unsafe { std::slice::from_raw_parts((base + at) as *const u8, len) })
    };
    for (at, len, disp, op, want, what) in USES.into_iter().chain([UNLOCK_JUMP]) {
        let got = bytes(at, len).filter(|b| b.starts_with(op)).map(|b| {
            let d = i32::from_le_bytes([b[disp], b[disp + 1], b[disp + 2], b[disp + 3]]);
            (at as i64 + len as i64 + i64::from(d)) as usize
        });
        if got != Some(want) {
            return Err(format!(
                "{what} at title+{at:#x} does not reach title+{want:#x} ({got:x?})"
            ));
        }
    }
    for (at, entry, what) in ENTRIES {
        if bytes(at, entry.len()) != Some(entry) {
            return Err(format!("{what} at title+{at:#x} does not start as expected"));
        }
    }
    // Verify `clear_forced_weather` writes immediate `-1` and `0`.
    if bytes(0x237_0E86, 4) != Some(&[0xFF; 4]) || bytes(0x237_0E95, 1) != Some(&[0]) {
        return Err("the forced weather's release does not write what is expected".to_owned());
    }
    Ok(())
}

/// The in-game clock as stored by the title.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Clock {
    weekday: i32,
    day: i32,
    /// 0 to 11.
    month: i32,
    year: i32,
    hour: i32,
    minute: i32,
    second: i32,
    ms: i32,
}

const _: () = assert!(size_of::<Clock>() == 32);

fn clock_valid(c: &Clock) -> bool {
    (0..12).contains(&c.month)
        && (1..=31).contains(&c.day)
        && (0..24).contains(&c.hour)
        && (0..60).contains(&c.minute)
        && (1901..2600).contains(&c.year)
}

/// Monotonic minute key for comparing in-game clock timestamps (31-day months).
fn clock_minutes(c: &Clock) -> i64 {
    (((i64::from(c.year) * 12 + i64::from(c.month)) * 31 + i64::from(c.day)) * 1440)
        + i64::from(c.hour) * 60
        + i64::from(c.minute)
}

/// Safely copies `out.len()` bytes from `addr` in our own process through the
/// kernel; returns `false` without faulting if any page is unmapped.
#[cfg(windows)]
fn copy(addr: usize, out: &mut [u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if addr == 0 || out.is_empty() || addr.checked_add(out.len()).is_none() {
        return false;
    }
    let mut done = 0;
    // SAFETY: destination is valid slice `out`; kernel validates `addr`.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            addr as _,
            out.as_mut_ptr().cast(),
            out.len(),
            &mut done,
        )
    };
    ok != 0 && done == out.len()
}

#[cfg(not(windows))]
fn copy(_addr: usize, _out: &mut [u8]) -> bool {
    false
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

#[derive(Debug, PartialEq, Eq)]
enum Skip {
    /// Table not loaded yet, mid-replacement, or temporarily unreadable.
    NotNow,
    /// Table layout does not match build 1.0.2.1; stop touching weather.
    Differs(&'static str),
}

/// Probes the copied open-addressed story-flag table (`capacity` 12-byte slots).
fn flag_set(table: &[u8], capacity: u32, hash: u32) -> bool {
    let mask = capacity - 1;
    let mut slot = hash & mask;
    for _ in 0..capacity {
        let key = u32_at(table, slot as usize * FLAG_BYTES);
        if key == 0 {
            return false;
        }
        if key == hash {
            return true;
        }
        slot = (slot + 1) & mask;
    }
    false
}

/// Returns the index in [`STORY`] of the furthest reached chapter (`STORY.len()`
/// if none), copying the flag table safely via `read`.
fn story_step(
    capacity: u32,
    used: u32,
    entries: usize,
    buf: &mut Vec<u8>,
    read: &dyn Fn(usize, &mut [u8]) -> bool,
) -> Result<usize, Skip> {
    if capacity == 0 || entries == 0 {
        return Ok(STORY.len());
    }
    if !capacity.is_power_of_two() || capacity > MAX_FLAG_SLOTS || used > capacity {
        return Err(Skip::NotNow);
    }
    buf.resize(capacity as usize * FLAG_BYTES, 0);
    if !read(entries, buf) {
        return Err(Skip::NotNow);
    }
    Ok(STORY
        .iter()
        .position(|c| flag_set(buf, capacity, c.0))
        .unwrap_or(STORY.len()))
}

/// Snapshot of the title's loaded season sets and their cycle hashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seasons {
    sets: [(u32, [u32; MAX_CYCLES], usize); SEASONS],
}

impl Seasons {
    fn read(sets: usize, count: u16, read: &dyn Fn(usize, &mut [u8]) -> bool) -> Result<Self, Skip> {
        if count == 0 || sets == 0 {
            return Err(Skip::NotNow);
        }
        if usize::from(count) != SEASONS {
            return Err(Skip::Differs("the season sets are not four"));
        }
        let mut raw = [0u8; SEASONS * SET_BYTES];
        if !read(sets, &mut raw) {
            return Err(Skip::NotNow);
        }
        let mut out = Seasons {
            sets: [(0, [0; MAX_CYCLES], 0); SEASONS],
        };
        for (s, set) in raw.chunks_exact(SET_BYTES).enumerate() {
            let hash = u32_at(set, 0);
            let cycles = u64::from_le_bytes(set[8..16].try_into().unwrap_or_default()) as usize;
            let n = usize::from(u16::from_le_bytes([set[0x10], set[0x11]]));
            if !SEASON_HASHES.contains(&hash) {
                return Err(Skip::Differs("a season set is not one of the four known"));
            }
            if n == 0 || n > MAX_CYCLES {
                return Err(Skip::Differs("a season set's cycle count is not 1 to 8"));
            }
            let mut copied = [0u8; MAX_CYCLES * CYCLE_BYTES];
            let copied = &mut copied[..n * CYCLE_BYTES];
            if !read(cycles, copied) {
                return Err(Skip::NotNow);
            }
            out.sets[s].0 = hash;
            out.sets[s].2 = n;
            for (i, cycle) in copied.chunks_exact(CYCLE_BYTES).enumerate() {
                out.sets[s].1[i] = u32_at(cycle, 0);
            }
        }
        Ok(out)
    }

    fn has(&self, at: [u32; 2]) -> bool {
        self.sets
            .get(at[0] as usize)
            .is_some_and(|s| (at[1] as usize) < s.2)
    }

    fn find(&self, set: u32, cycle: u32) -> Option<[u32; 2]> {
        let s = self.sets.iter().position(|s| s.0 == set)?;
        let c = self.sets[s].1[..self.sets[s].2]
            .iter()
            .position(|&h| h == cycle)?;
        Some([s as u32, c as u32])
    }

    fn rank(&self, at: [u32; 2]) -> Option<usize> {
        if !self.has(at) {
            return None;
        }
        let season = SEASON_HASHES
            .iter()
            .position(|&h| h == self.sets[at[0] as usize].0)?;
        Some(season * MAX_CYCLES + at[1] as usize)
    }

    /// Returns the `[set, cycle]` for `step` only if it is strictly later in
    /// the year than `active`.
    fn ahead(&self, step: usize, active: [u32; 2]) -> Result<Option<[u32; 2]>, Skip> {
        let Some(&(_, set, cycle, _)) = STORY.get(step) else {
            return Ok(None);
        };
        let want = self
            .find(set, cycle)
            .ok_or(Skip::Differs("a chapter's season is not in the season sets"))?;
        let now = self.rank(active).ok_or(Skip::NotNow)?;
        Ok(self.rank(want).filter(|&r| r > now).map(|_| want))
    }
}

/// Pure decision state kept between polls.
#[derive(Debug)]
struct Session {
    have_last: bool,
    pending: bool,
    have_active: bool,
    step: usize,
    last_active: [u32; 2],
    written: [u32; 2],
    last_minutes: i64,
    pin_since: i64,
    saved_at: i64,
    last_save: i64,
    pin: i32,
}

#[derive(Debug, PartialEq, Eq)]
struct Decision {
    release_pin: Option<&'static str>,
    set_season: Option<([u32; 2], &'static str)>,
}

impl Session {
    const fn new() -> Self {
        Self {
            have_last: false,
            pending: false,
            have_active: false,
            step: usize::MAX,
            last_active: [0; 2],
            written: [u32::MAX; 2],
            last_minutes: 0,
            pin_since: 0,
            saved_at: -1,
            last_save: -1,
            pin: -1,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decide(
        &mut self,
        clock: &Clock,
        active: [u32; 2],
        want: Option<[u32; 2]>,
        step: usize,
        mut pin: i32,
        held: bool,
        frozen: bool,
        saves: i64,
    ) -> Decision {
        let minutes = clock_minutes(clock);
        let jumped = self.have_last
            && (minutes < self.last_minutes || minutes - self.last_minutes > JUMP_MINUTES);
        let changed = self.have_active && active != self.last_active;
        let ours = active == self.written;
        if !self.have_last || jumped || step != self.step {
            self.pending = true;
        } else if changed && !ours {
            // A script chose this season on purpose; leave it until load or new chapter.
            self.pending = false;
        }
        self.have_last = true;
        self.last_minutes = minutes;
        self.step = step;
        self.have_active = true;
        self.last_active = active;

        let saved = self.last_save >= 0 && saves > self.last_save;
        if saves > self.last_save {
            self.last_save = saves;
        }
        let mut release_pin = None;
        if pin < 0 || held {
            self.pin = -1;
        } else if pin != self.pin || jumped {
            self.pin = pin;
            self.pin_since = minutes;
            self.saved_at = if saved && !jumped { minutes } else { -1 };
        } else {
            if saved {
                self.saved_at = minutes;
            }
            let why = if self.saved_at >= 0 && minutes - self.saved_at >= SAVE_GRACE_MINUTES {
                Some("still on after a save")
            } else if minutes - self.pin_since >= STALE_PIN_MINUTES {
                Some("on for a whole in-game day")
            } else {
                None
            };
            if let Some(why) = why {
                release_pin = Some(why);
                self.pin = -1;
                pin = -1;
            }
        }

        let mut set_season = None;
        if self.pending {
            match want {
                None => self.pending = false,
                Some(w) if w == active => self.pending = false,
                Some(w) if pin < 0 && !held && !frozen => set_season = Some((w, STORY[step].3)),
                Some(_) => {}
            }
        }
        Decision {
            release_pin,
            set_season,
        }
    }
}

struct State {
    session: Session,
    next: Option<Instant>,
    idle: bool,
    failed: u32,
    flags: Vec<u8>,
}

impl State {
    const fn new() -> Self {
        Self {
            session: Session::new(),
            next: None,
            idle: false,
            failed: 0,
            flags: Vec::new(),
        }
    }
}

/// Reads a verified title global at `BASE + rva`.
///
/// # Safety
/// The hook is placed (`checks` passed and `BASE` set) and `rva` is one of the
/// verified globals.
unsafe fn at<T: Copy>(rva: usize) -> T {
    // SAFETY: caller guarantees `BASE + rva` is a valid aligned global.
    unsafe { std::ptr::read_volatile((BASE.load(Relaxed) + rva) as *const T) }
}

unsafe extern "C" fn on_update(_regs: *mut Regs) {
    if !ACTIVE.load(Relaxed) {
        return;
    }
    let Ok(mut state) = STATE.try_lock() else {
        return;
    };
    let now = Instant::now();
    if state.idle || state.next.is_some_and(|next| now < next) {
        return;
    }
    state.next = Some(now + POLL);
    // SAFETY: hook is active on the title's weather-update thread.
    unsafe { look(&mut state) };
}

/// # Safety
/// Hook is placed; invoked at `CWeather::UpdateDynamic` entry on its thread.
unsafe fn look(state: &mut State) {
    let base = BASE.load(Relaxed);
    // SAFETY: verified globals of the retail 1.0.2.1 image.
    let clock = unsafe { at::<Clock>(CLOCK) };
    if !clock_valid(&clock) {
        return;
    }
    let date = format!(
        "{}-{:02}-{:02} {:02}:{:02}",
        clock.year,
        clock.month + 1,
        clock.day,
        clock.hour,
        clock.minute
    );
    let mut hold = unsafe { at::<i32>(HOLD_UNTIL) };
    if hold > 0 {
        // SAFETY: `HOLD_EXPIRED` entry bytes verified in `checks`.
        let expired = unsafe {
            let hold_expired: unsafe extern "system" fn(*const Clock) -> u8 =
                std::mem::transmute(base + HOLD_EXPIRED);
            hold_expired(&clock) != 0
        };
        if expired {
            // SAFETY: mirrors the title's own write at `+0x2371055` on its thread.
            unsafe { std::ptr::write_volatile((base + HOLD_UNTIL) as *mut i32, 0) };
            hold = 0;
            tracing::info!(%date, "weather (story): cleared an expired weather hold");
        }
    }
    let (forced, frozen, over, from) = unsafe {
        (
            at::<i32>(FORCED_TYPE),
            at::<u8>(FROZEN) != 0,
            at::<i32>(OVER_TYPE),
            at::<i32>(TRANSITION_FROM),
        )
    };
    let active = unsafe { [at::<u32>(ACTIVE_SET), at::<u32>(ACTIVE_CYCLE)] };
    let (capacity, used, entries) = unsafe {
        (
            at::<u32>(FLAGS_CAPACITY),
            at::<u32>(FLAGS_USED),
            at::<usize>(FLAGS_ENTRIES),
        )
    };
    let (sets, set_count) = unsafe { (at::<usize>(SETS), at::<u16>(SET_COUNT)) };

    let tables = story_step(capacity, used, entries, &mut state.flags, &copy).and_then(|step| {
        let seasons = Seasons::read(sets, set_count, &copy)?;
        Ok((step, seasons.ahead(step, active)?))
    });
    let (step, want) = match tables {
        Ok(found) => found,
        Err(Skip::NotNow) => return,
        Err(Skip::Differs(why)) => {
            state.idle = true;
            tracing::warn!("weather (story): {why}; leaving the title's weather untouched");
            return;
        }
    };

    let held = over >= 0 || hold != 0 || from != -1;
    let saves = SAVES.load(Relaxed).min(i64::MAX as u64) as i64;
    let decision = state
        .session
        .decide(&clock, active, want, step, forced, held, frozen, saves);

    if let Some(why) = decision.release_pin {
        // SAFETY: weather lock and `CLEAR_FORCED` verified in `checks`.
        unsafe {
            locked(base, || {
                let clear: unsafe extern "system" fn() = std::mem::transmute(base + CLEAR_FORCED);
                clear();
            });
        }
        tracing::info!(
            %date,
            forced,
            frozen,
            why,
            "weather (story): released a stale script weather lock"
        );
    }
    if let Some((want, name)) = decision.set_season {
        let (set, cycle) = (STORY[step].1, STORY[step].2);
        // SAFETY: weather lock and `SET_CYCLE_BY_HASH` verified in `checks`.
        unsafe {
            locked(base, || {
                let set_by_hash: unsafe extern "system" fn(u32, u32) =
                    std::mem::transmute(base + SET_CYCLE_BY_HASH);
                set_by_hash(set, cycle);
            });
        }
        // SAFETY: verified globals.
        let now = unsafe { [at::<u32>(ACTIVE_SET), at::<u32>(ACTIVE_CYCLE)] };
        if now == want {
            state.failed = 0;
            state.session.pending = false;
            state.session.written = want;
            state.session.last_active = want;
            tracing::info!(
                %date,
                from_set = active[0],
                from_cycle = active[1],
                "weather (story): season set to {name} for current story chapter"
            );
        } else {
            state.failed += 1;
            if state.failed >= MOST_ASKS {
                state.failed = 0;
                state.session.pending = false;
                tracing::warn!(
                    "weather (story): title did not accept season {name}; leaving as is"
                );
            }
        }
    }
}

/// Runs `inside` while holding the title's recursive weather lock.
///
/// # Safety
/// `base` is the verified retail 1.0.2.1 image; called on a title thread.
unsafe fn locked(base: usize, inside: impl FnOnce()) {
    // SAFETY: `LOCK`, `UNLOCK`, and `WEATHER_LOCK` were verified in `checks`.
    unsafe {
        let lock: unsafe extern "system" fn(usize) = std::mem::transmute(base + LOCK);
        let unlock: unsafe extern "system" fn(usize) = std::mem::transmute(base + UNLOCK);
        lock(base + WEATHER_LOCK);
        inside();
        unlock(base + WEATHER_LOCK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_clock(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> Clock {
        Clock {
            weekday: 0,
            day,
            month,
            year,
            hour,
            minute,
            second: 0,
            ms: 0,
        }
    }

    fn flag_table(capacity: u32, keys: &[u32]) -> Vec<u8> {
        let mut table = vec![0u8; capacity as usize * FLAG_BYTES];
        for &key in keys {
            let mut slot = key & (capacity - 1);
            while u32_at(&table, slot as usize * FLAG_BYTES) != 0 {
                slot = (slot + 1) & (capacity - 1);
            }
            table[slot as usize * FLAG_BYTES..][..4].copy_from_slice(&key.to_le_bytes());
        }
        table
    }

    struct Memory(Vec<(usize, Vec<u8>)>);

    impl Memory {
        fn read(&self, addr: usize, out: &mut [u8]) -> bool {
            self.0.iter().any(|(at, bytes)| {
                let Some(from) = addr.checked_sub(*at) else {
                    return false;
                };
                let Some(src) = bytes.get(from..from + out.len()) else {
                    return false;
                };
                out.copy_from_slice(src);
                true
            })
        }
    }

    const SETS_AT: usize = 0x1000;

    fn title_sets() -> Memory {
        let cycles: [[u32; 2]; SEASONS] = [
            [0x1111_0000, 0xD74C_17E3],
            [0x011C_FBC6, 0x6F9D_6D8A],
            [0xE402_EEEA, 0x2222_0001],
            [0xB0F3_4E0C, 0x3333_0001],
        ];
        let mut sets = vec![0u8; SEASONS * SET_BYTES];
        let mut blocks = Vec::new();
        for (s, cycle_pair) in cycles.iter().enumerate() {
            let at = 0x2000 + s * 0x100;
            let set = &mut sets[s * SET_BYTES..][..SET_BYTES];
            set[..4].copy_from_slice(&SEASON_HASHES[s].to_le_bytes());
            set[8..16].copy_from_slice(&(at as u64).to_le_bytes());
            set[0x10..0x12].copy_from_slice(&2u16.to_le_bytes());
            let mut block = vec![0u8; 2 * CYCLE_BYTES];
            for (i, hash) in cycle_pair.iter().enumerate() {
                block[i * CYCLE_BYTES..][..4].copy_from_slice(&hash.to_le_bytes());
            }
            blocks.push((at, block));
        }
        blocks.push((SETS_AT, sets));
        Memory(blocks)
    }

    fn seasons() -> Seasons {
        let memory = title_sets();
        Seasons::read(SETS_AT, 4, &|a, o| memory.read(a, o)).expect("valid season sets")
    }

    #[test]
    fn a_flag_is_found_where_the_title_probes_for_it() {
        let table = flag_table(16, &[0x1000_000B, 0x0161_2DBB]);
        assert_eq!(u32_at(&table, 12 * FLAG_BYTES), 0x0161_2DBB);
        assert!(flag_set(&table, 16, 0x0161_2DBB));
        assert!(flag_set(&table, 16, 0x1000_000B));
        assert!(!flag_set(&table, 16, 0x9817_5B29));
        let full = flag_table(4, &[1, 2, 3, 4]);
        assert!(!flag_set(&full, 4, 0x9817_5B29));
    }

    #[test]
    fn the_furthest_chapter_whose_flag_is_set_is_the_step() {
        let table = flag_table(512, &[0x0161_2DBB, 0x63F7_F2EB, 0x47B0_3A5C, 0xDEAD_BEEF]);
        let memory = Memory(vec![(0x5000, table)]);
        let read = |a: usize, o: &mut [u8]| memory.read(a, o);
        let mut buf = Vec::new();
        assert_eq!(story_step(512, 4, 0x5000, &mut buf, &read), Ok(1));
        assert_eq!(story_step(0, 0, 0, &mut buf, &read), Ok(STORY.len()));
        assert_eq!(story_step(512, 0, 0, &mut buf, &read), Ok(STORY.len()));
    }

    #[test]
    fn invalid_flag_table_headers_are_not_read() {
        let memory = Memory(vec![(0x5000, flag_table(512, &[0x9817_5B29]))]);
        let reads = std::cell::Cell::new(0);
        let read = |a: usize, o: &mut [u8]| {
            reads.set(reads.get() + 1);
            memory.read(a, o)
        };
        let mut buf = Vec::new();
        assert_eq!(story_step(MAX_FLAG_SLOTS * 2, 4, 0x5000, &mut buf, &read), Err(Skip::NotNow));
        assert_eq!(story_step(u32::MAX, 4, 0x5000, &mut buf, &read), Err(Skip::NotNow));
        assert_eq!(story_step(500, 4, 0x5000, &mut buf, &read), Err(Skip::NotNow));
        assert_eq!(story_step(512, 513, 0x5000, &mut buf, &read), Err(Skip::NotNow));
        assert_eq!(reads.get(), 0, "invalid header must trigger zero reads");
        assert_eq!(story_step(1024, 4, 0x5000, &mut buf, &read), Err(Skip::NotNow));
        assert_eq!(story_step(512, 4, 0x9000, &mut buf, &read), Err(Skip::NotNow));
        assert_eq!(story_step(512, 4, 0x5000, &mut buf, &read), Ok(0));
    }

    #[test]
    fn season_sets_read_and_rank_chapters_monotonically() {
        let s = seasons();
        assert_eq!(s.find(0x3EAC_282A, 0xD74C_17E3), Some([0, 1]));
        assert_eq!(s.find(0x6C51_F409, 0xB0F3_4E0C), Some([3, 0]));
        assert_eq!(s.find(0x6C51_F409, 0xD74C_17E3), None);
        let ranks: Vec<usize> = STORY
            .iter()
            .map(|c| s.rank(s.find(c.1, c.2).expect("chapter season")).unwrap())
            .collect();
        assert!(ranks.windows(2).all(|w| w[0] > w[1]), "{ranks:?}");
    }

    #[test]
    fn malformed_season_sets_are_rejected() {
        let good = title_sets();
        let read_good = |a: usize, o: &mut [u8]| good.read(a, o);
        assert_eq!(Seasons::read(0, 4, &read_good), Err(Skip::NotNow));
        assert_eq!(Seasons::read(SETS_AT, 0, &read_good), Err(Skip::NotNow));
        assert!(matches!(Seasons::read(SETS_AT, 5, &read_good), Err(Skip::Differs(_))));
        assert_eq!(Seasons::read(0x7000, 4, &read_good), Err(Skip::NotNow));

        let patched = |at: usize, bytes: &[u8]| {
            let mut m = title_sets();
            let sets = &mut m.0.iter_mut().find(|(a, _)| *a == SETS_AT).unwrap().1;
            sets[at..at + bytes.len()].copy_from_slice(bytes);
            Seasons::read(SETS_AT, 4, &|a, o| m.read(a, o))
        };
        assert!(matches!(patched(SET_BYTES, &0xDEAD_BEEFu32.to_le_bytes()), Err(Skip::Differs(_))));
        assert!(matches!(patched(0x10, &0u16.to_le_bytes()), Err(Skip::Differs(_))));
        assert!(matches!(patched(0x10, &9u16.to_le_bytes()), Err(Skip::Differs(_))));
        assert_eq!(patched(8, &0u64.to_le_bytes()), Err(Skip::NotNow));
        assert_eq!(patched(8, &0x7000u64.to_le_bytes()), Err(Skip::NotNow));
        assert_eq!(patched(0x10, &8u16.to_le_bytes()), Err(Skip::NotNow));
    }

    #[test]
    fn season_only_advances_forward() {
        let s = seasons();
        assert_eq!(s.ahead(1, [0, 0]), Ok(Some([2, 0])));
        assert_eq!(s.ahead(1, [2, 0]), Ok(None));
        assert_eq!(s.ahead(1, [3, 0]), Ok(None));
        assert_eq!(s.ahead(1, [2, 1]), Ok(None));
        assert_eq!(s.ahead(STORY.len(), [0, 0]), Ok(None));
        assert_eq!(s.ahead(4, [0, 0]), Ok(Some([0, 1])));
        assert_eq!(s.ahead(1, [0, 2]), Err(Skip::NotNow));
        assert_eq!(s.ahead(1, [4, 0]), Err(Skip::NotNow));
        assert!(s.has([3, 1]) && !s.has([3, 2]) && !s.has([4, 0]));
    }

    #[test]
    fn script_season_is_respected_until_load_or_new_chapter() {
        let mut s = Session::new();
        let c0 = mk_clock(2026, 0, 10, 12, 0);
        let d = s.decide(&c0, [0, 0], Some([2, 0]), 1, -1, false, false, 0);
        assert_eq!(
            d,
            Decision {
                release_pin: None,
                set_season: Some(([2, 0], "summer, cycle 0")),
            }
        );
        s.pending = false;
        s.written = [2, 0];
        s.last_active = [2, 0];

        let c1 = mk_clock(2026, 0, 10, 12, 5);
        assert_eq!(s.decide(&c1, [1, 0], Some([2, 0]), 1, -1, false, false, 0).set_season, None);
        let c2 = mk_clock(2026, 0, 10, 12, 10);
        assert_eq!(s.decide(&c2, [1, 0], Some([2, 0]), 1, -1, false, false, 0).set_season, None);

        let c3 = mk_clock(2026, 0, 10, 14, 0);
        assert_eq!(
            s.decide(&c3, [1, 0], Some([2, 0]), 1, -1, false, false, 0).set_season,
            Some(([2, 0], "summer, cycle 0"))
        );
        s.pending = false;
        let c4 = mk_clock(2026, 0, 10, 14, 5);
        assert_eq!(
            s.decide(&c4, [2, 0], Some([3, 0]), 0, -1, false, false, 0).set_season,
            Some(([3, 0], "autumn, cycle 0"))
        );
    }

    #[test]
    fn mission_and_script_weather_holds_are_untouched() {
        let mut s = Session::new();
        let c0 = mk_clock(2026, 0, 10, 12, 0);
        assert_eq!(
            s.decide(&c0, [0, 0], Some([2, 0]), 1, 3, false, false, 0),
            Decision { release_pin: None, set_season: None }
        );
        let c1 = mk_clock(2026, 0, 10, 12, 3);
        assert_eq!(
            s.decide(&c1, [0, 0], Some([2, 0]), 1, -1, true, false, 0),
            Decision { release_pin: None, set_season: None }
        );
        let c2 = mk_clock(2026, 0, 10, 12, 5);
        assert_eq!(
            s.decide(&c2, [0, 0], Some([2, 0]), 1, -1, false, true, 0),
            Decision { release_pin: None, set_season: None }
        );
        let c3 = mk_clock(2026, 0, 10, 12, 6);
        assert_eq!(
            s.decide(&c3, [0, 0], Some([2, 0]), 1, -1, false, false, 0).set_season,
            Some(([2, 0], "summer, cycle 0"))
        );
    }

    #[test]
    fn stale_forced_weather_releases_after_save_or_day_unless_held() {
        let mut s = Session::new();
        let c0 = mk_clock(2026, 0, 10, 10, 0);
        assert_eq!(s.decide(&c0, [0, 0], None, STORY.len(), 3, false, false, 0).release_pin, None);
        let c1 = mk_clock(2026, 0, 10, 10, 5);
        assert_eq!(s.decide(&c1, [0, 0], None, STORY.len(), 3, false, false, 1).release_pin, None);
        let c2 = mk_clock(2026, 0, 10, 10, 14);
        assert_eq!(s.decide(&c2, [0, 0], None, STORY.len(), 3, false, false, 1).release_pin, None);

        let mut held = Session::new();
        held.decide(&c0, [0, 0], None, STORY.len(), 3, false, false, 0);
        held.decide(&c1, [0, 0], None, STORY.len(), 3, false, false, 1);
        let d = held.decide(&mk_clock(2026, 0, 10, 10, 15), [0, 0], Some([2, 0]), 1, 3, true, false, 1);
        assert_eq!(d, Decision { release_pin: None, set_season: None });

        let c3 = mk_clock(2026, 0, 10, 10, 15);
        assert_eq!(
            s.decide(&c3, [0, 0], None, STORY.len(), 3, false, false, 1).release_pin,
            Some("still on after a save")
        );

        let mut t = mk_clock(2026, 0, 11, 0, 0);
        assert_eq!(s.decide(&t, [0, 0], None, STORY.len(), 5, false, false, 1).release_pin, None);
        let mut released = None;
        for step in 1..=145 {
            t.hour = (step * 10) / 60 % 24;
            t.minute = (step * 10) % 60;
            t.day = 11 + (step * 10) / 1440;
            if let Some(why) = s.decide(&t, [0, 0], None, STORY.len(), 5, false, false, 1).release_pin {
                released = Some((step, why));
                break;
            }
        }
        assert_eq!(released, Some((144, "on for a whole in-game day")));
    }

    #[test]
    fn prior_save_does_not_trigger_early_release() {
        let mut s = Session::new();
        s.decide(&mk_clock(2026, 0, 10, 10, 0), [0, 0], None, STORY.len(), -1, false, false, 0);
        s.decide(&mk_clock(2026, 0, 10, 10, 5), [0, 0], None, STORY.len(), -1, false, false, 1);
        assert_eq!(
            s.decide(&mk_clock(2026, 0, 10, 10, 10), [0, 0], None, STORY.len(), 7, false, false, 1)
                .release_pin,
            None
        );
        assert_eq!(
            s.decide(&mk_clock(2026, 0, 10, 10, 25), [0, 0], None, STORY.len(), 7, false, false, 1)
                .release_pin,
            None
        );
        assert_eq!(
            s.decide(&mk_clock(2026, 0, 10, 10, 30), [0, 0], None, STORY.len(), 8, false, false, 1)
                .release_pin,
            None
        );
    }

    #[test]
    fn only_game_save_slots_count_as_saves() {
        let before = SAVES.load(Relaxed);
        saved("Player");
        saved("SettingsProfileSettings");
        assert_eq!(SAVES.load(Relaxed), before);
        saved("SARC0004");
        assert_eq!(SAVES.load(Relaxed), before + 1);
    }

    #[test]
    fn non_matching_builds_and_bytes_are_left_untouched() {
        let image = vec![0u8; 0x4C4_0000];
        // SAFETY: `image` is a valid allocated byte slice.
        unsafe {
            assert!(checks(image.as_ptr() as usize, image.len()).is_err());
            assert!(checks(image.as_ptr() as usize, 16).is_err());
            assert_eq!(install_story("00", 0, 0), StoryInstall::UnsupportedBuild);
            assert!(matches!(
                install_story(RETAIL_BUILD, image.as_ptr() as usize, image.len()),
                StoryInstall::Differs(_)
            ));
        }
        assert_eq!(BASE.load(Relaxed), 0);
        assert!(!ACTIVE.load(Relaxed));
    }

    #[test]
    fn checked_sites_are_self_consistent() {
        let mut sites: Vec<usize> = USES.iter().chain([&UNLOCK_JUMP]).map(|u| u.0).collect();
        for &(at, len, disp, op, want, what) in USES.iter().chain([&UNLOCK_JUMP]) {
            assert!(disp >= op.len() && disp + 4 <= len, "{what}");
            assert!(at != 0 && want != 0, "{what}");
        }
        sites.sort_unstable();
        sites.dedup();
        assert_eq!(sites.len(), USES.len() + 1, "duplicate verification site");
        let reached = |target: usize| USES.iter().any(|u| u.4 == target);
        for global in [
            OVER_TYPE,
            HOLD_UNTIL,
            FORCED_TYPE,
            FROZEN,
            TRANSITION_FROM,
            SETS,
            SET_COUNT,
            ACTIVE_SET,
            ACTIVE_CYCLE,
            CLOCK,
            FLAGS_CAPACITY,
            FLAGS_USED,
            FLAGS_ENTRIES,
            WEATHER_LOCK,
            LOCK,
            HOLD_EXPIRED,
            SET_CYCLE_BY_HASH,
        ] {
            assert!(reached(global), "title+{global:#x} is used unchecked");
        }
        assert_eq!(UNLOCK_JUMP.4, UNLOCK);
        assert!(ENTRIES.iter().any(|e| e.0 == CLEAR_FORCED));
        assert!(ENTRIES.iter().any(|e| e.0 == STORY_HOOK_RVA));
        assert!((CLEAR_FORCED..CLEAR_FORCED + 0x30).contains(&0x237_0E80));
        assert!((CLEAR_FORCED..CLEAR_FORCED + 0x30).contains(&0x237_0E8F));
        for (i, a) in STORY.iter().enumerate() {
            assert!(SEASON_HASHES.contains(&a.1));
            for b in &STORY[i + 1..] {
                assert_ne!(a.0, b.0);
                assert_ne!(a.2, b.2);
            }
        }
    }

    #[test]
    fn clock_validation_and_ordering() {
        assert!(clock_valid(&mk_clock(2026, 5, 15, 12, 30)));
        assert!(!clock_valid(&mk_clock(0, 0, 0, 0, 0)));
        assert!(!clock_valid(&mk_clock(2026, 12, 1, 0, 0)));
        assert!(
            clock_minutes(&mk_clock(2026, 0, 31, 23, 59))
                < clock_minutes(&mk_clock(2026, 1, 1, 0, 0))
        );
    }
}
