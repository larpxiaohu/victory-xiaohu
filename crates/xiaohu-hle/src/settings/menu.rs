//! Xiaohu v3.0 Modern Glass Settings Menu (`XIAOHU // SETTINGS`).
//!
//! Toggled with F1 / F10 (or controller View+Menu / LB+RB+View), driven by
//! keyboard arrows / Enter / Escape / Tab / PageUp / PageDown or gamepad
//! D-pad / Left Stick / A / B / LB / RB. While open (and until keys are
//! released after closing), the title receives no pad or keyboard input.
//! Rendered by `xiaohu_gpu::overlay` as a translucent obsidian + warm amber
//! glass panel with glowing toggle switches and crisp GDI typography.

use std::time::{Duration, Instant};

use xiaohu_game::settings::{Page, Target, When};
use xiaohu_gpu::overlay::{self, Band, Panel, Row, Span, Tone};

use super::{
    Pick, QUEUED, State, apply_extra, file, save, save_share, state, sync_victory_for_opt,
};

/// The menu's actions, as bits of what is held.
pub const UP: u32 = 1;
pub const DOWN: u32 = 2;
pub const LEFT: u32 = 4;
pub const RIGHT: u32 = 8;
pub const CONFIRM: u32 = 0x10;
pub const BACK: u32 = 0x20;
pub const PREV_PAGE: u32 = 0x40;
pub const NEXT_PAGE: u32 = 0x80;
pub const TOGGLE: u32 = 0x100;
/// F7 switches the `first_person` option, menu open or not.
pub const FIRST_PERSON: u32 = 0x200;

const DIRECTIONS: u32 = UP | DOWN | LEFT | RIGHT;
const REPEAT_AFTER: Duration = Duration::from_millis(350);
const REPEAT_EVERY: Duration = Duration::from_millis(90);

const COLUMNS: u16 = 78;
/// Rows shown at once in the scrollable list pane.
const VISIBLE: usize = 15;
const LABEL_AT: u16 = 2;
const VALUE_AT: u16 = 34;
const WHEN_AT: u16 = 62;
const ABOUT_ROWS: usize = 2;
const EFFECT_ROWS: usize = 1;
const PAGE_COUNT: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    SaveAndRestart,
    ExitGame,
    PreloadShaders,
    ResetDefaults,
    ExportSave,
    ImportSave,
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Section(&'static str),
    Opt(usize),
    Extra(usize),
    Action(Action),
}

impl Entry {
    fn selectable(self) -> bool {
        !matches!(self, Entry::Section(_))
    }
}

struct ImportPicker {
    items: Vec<String>,
    cursor: usize,
    top: usize,
    confirm: Option<usize>,
}

#[derive(Default)]
pub(super) struct Menu {
    open: bool,
    /// 0 = Xiaohu curated F1 page, 1 = Picture (all Xiaohu Picture opts), 2 = Untested.
    page: usize,
    /// Per page: index of the currently selected selectable item (0-based among selectable items).
    cursor: [usize; PAGE_COUNT],
    /// Per page: first flat-row index shown in the viewport.
    top: [usize; PAGE_COUNT],
    /// Pending two-press confirmation for destructive/exit actions (Exit Game, Preload Shaders, Reset).
    confirm_action: Option<Action>,
    /// Active Save Import picker sub-screen, if opened.
    import_picker: Option<ImportPicker>,
    held: u32,
    repeat: Option<(u32, Instant)>,
    swallow: bool,
    note: Option<String>,
}

fn find_opt(s: &State, key: &str) -> Option<usize> {
    s.opts.iter().position(|o| o.def.key == key)
}

fn find_extra(s: &State, key: &str) -> Option<usize> {
    s.extras.iter().position(|e| e.def.key == key)
}

/// Builds the flat display list (including section headers) for `page`.
fn entries_for_page(s: &State, page: usize) -> Vec<Entry> {
    match page {
        0 => {
            let mut out = Vec::with_capacity(29);
            let push_opt = |out: &mut Vec<Entry>, k: &str| {
                if let Some(i) = find_opt(s, k) {
                    out.push(Entry::Opt(i));
                }
            };
            let push_extra = |out: &mut Vec<Entry>, k: &str| {
                if let Some(i) = find_extra(s, k) {
                    out.push(Entry::Extra(i));
                }
            };

            out.push(Entry::Section("menu.section.visual"));
            push_opt(&mut out, "upscaler");
            push_opt(&mut out, "upscaler_mode");
            push_extra(&mut out, "dlss_preset");
            push_opt(&mut out, "upscaler_sharpening");
            push_opt(&mut out, "resolution");
            push_extra(&mut out, "ray_tracing");
            push_opt(&mut out, "exposure");
            push_opt(&mut out, "texture_detail");

            out.push(Entry::Section("menu.section.framegen"));
            push_opt(&mut out, "frame_generation");
            push_opt(&mut out, "frame_generator");
            push_opt(&mut out, "reflex");
            push_opt(&mut out, "frame_rate");

            out.push(Entry::Section("menu.section.display"));
            push_extra(&mut out, "fps_pill");
            push_extra(&mut out, "perf_panel");
            push_opt(&mut out, "first_person");
            push_opt(&mut out, "language");

            out.push(Entry::Section("menu.section.controls"));
            push_extra(&mut out, "mnk_mode");
            push_extra(&mut out, "ds5_icons");
            push_extra(&mut out, "ds5_triggers");

            out.push(Entry::Section("menu.section.actions"));
            out.push(Entry::Action(Action::SaveAndRestart));
            out.push(Entry::Action(Action::ExitGame));
            out.push(Entry::Action(Action::PreloadShaders));
            out.push(Entry::Action(Action::ResetDefaults));
            out.push(Entry::Action(Action::ExportSave));
            out.push(Entry::Action(Action::ImportSave));
            out.push(Entry::Action(Action::Close));
            out
        }
        1 => (0..s.opts.len())
            .filter(|&i| s.opts[i].def.page == Page::Picture)
            .map(Entry::Opt)
            .collect(),
        _ => (0..s.opts.len())
            .filter(|&i| s.opts[i].def.page == Page::Untested)
            .map(Entry::Opt)
            .collect(),
    }
}

/// Indices into `entries` that are selectable.
fn selectable_rows(entries: &[Entry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| e.selectable().then_some(i))
        .collect()
}

fn index(pick: Pick) -> usize {
    pick.map_or(0, |i| i + 1)
}

fn pick(index: usize) -> Pick {
    index.checked_sub(1)
}

/// Whether the menu is currently shown.
pub fn is_open() -> bool {
    state().as_ref().is_some_and(|s| s.menu.open)
}

pub fn input(held: u32, anything: bool) -> bool {
    let mut guard = state();
    let Some(s) = guard.as_mut() else {
        return false;
    };
    let pressed = held & !s.menu.held;
    s.menu.held = held;
    if pressed & FIRST_PERSON != 0
        && let Some(o) = s.opts.iter().position(|o| o.def.target == Target::FirstPerson)
    {
        change_opt(s, o, Some(usize::from(!crate::firstperson::on())));
        if s.menu.open {
            show(s);
        }
    }
    if pressed & TOGGLE != 0 {
        if s.menu.open {
            close(s);
        } else {
            s.menu.open = true;
            s.menu.swallow = false;
            show(s);
        }
        return true;
    }
    if !s.menu.open {
        if s.menu.swallow && anything {
            return true;
        }
        s.menu.swallow = false;
        return false;
    }
    let now = Instant::now();
    let mut act = pressed;
    match s.menu.repeat {
        _ if pressed & DIRECTIONS != 0 => {
            let d = pressed & DIRECTIONS;
            s.menu.repeat = Some((d & d.wrapping_neg(), now + REPEAT_AFTER));
        }
        Some((d, _)) if held & d == 0 => s.menu.repeat = None,
        Some((d, at)) if now >= at => {
            act |= d;
            s.menu.repeat = Some((d, now + REPEAT_EVERY));
        }
        _ => {}
    }
    if act != 0 {
        act_on(s, act);
        if s.menu.open {
            show(s);
        }
    }
    true
}

fn close(s: &mut State) {
    s.menu.open = false;
    s.menu.confirm_action = None;
    s.menu.import_picker = None;
    s.menu.repeat = None;
    s.menu.note = None;
    s.menu.swallow = true;
    overlay::hide();
}

fn keep_in_view(entries: &[Entry], flat_idx: usize, top: &mut usize) {
    // Include the section header directly above `flat_idx` when moving upward.
    let anchor = if flat_idx > 0 && matches!(entries[flat_idx - 1], Entry::Section(_)) {
        flat_idx - 1
    } else {
        flat_idx
    };
    if anchor < *top {
        *top = anchor;
    } else if flat_idx >= *top + VISIBLE {
        *top = flat_idx + 1 - VISIBLE;
    }
}

fn act_on_import_picker(s: &mut State, act: u32) {
    let Some(picker) = s.menu.import_picker.as_mut() else { return };
    // Rows: `items` + 1 "Back to settings" row.
    let total = picker.items.len() + 1;
    let back_row = picker.items.len();
    if act & BACK != 0 {
        if picker.confirm.take().is_some() {
            s.menu.note = None;
        } else {
            s.menu.import_picker = None;
            s.menu.note = None;
        }
        return;
    }
    if act & UP != 0 {
        picker.confirm = None;
        s.menu.note = None;
        picker.cursor = (picker.cursor + total - 1) % total;
    } else if act & DOWN != 0 {
        picker.confirm = None;
        s.menu.note = None;
        picker.cursor = (picker.cursor + 1) % total;
    } else if act & CONFIRM != 0 {
        if picker.cursor == back_row {
            s.menu.import_picker = None;
            s.menu.note = None;
            return;
        }
        if picker.confirm == Some(picker.cursor) {
            let chosen = picker.items[picker.cursor].clone();
            s.menu.import_picker = None;
            match save_share::stage_import(&chosen) {
                Ok(msg) => s.menu.note = Some(msg),
                Err(err) => s.menu.note = Some(format!("Import failed: {err}")),
            }
            return;
        }
        picker.confirm = Some(picker.cursor);
        s.menu.note = Some(
            xiaohu_core::i18n::lookup("menu.import.confirm")
                .unwrap_or("Confirm import? Press Enter / A again (backs up current save first)")
                .to_owned(),
        );
        return;
    }
    if picker.cursor < picker.top {
        picker.top = picker.cursor;
    } else if picker.cursor >= picker.top + VISIBLE {
        picker.top = picker.cursor + 1 - VISIBLE;
    }
}

fn step_entry(s: &mut State, current: Entry, delta: isize) {
    match current {
        Entry::Opt(o) => {
            s.opts[o].env = None;
            let n = s.opts[o].def.choices.len() + 1;
            let cur = index(s.opts[o].wanted);
            let next = ((cur as isize + delta).rem_euclid(n as isize)) as usize;
            change_opt(s, o, pick(next));
        }
        Entry::Extra(ex) => {
            s.extras[ex].env_fixed = None;
            let n = s.extras[ex].def.choices.len();
            if n == 0 {
                return;
            }
            let cur = if s.extras[ex].def.live {
                s.extras[ex].current_live_idx()
            } else {
                s.extras[ex].wanted
            };
            let next = ((cur as isize + delta).rem_euclid(n as isize)) as usize;
            change_extra(s, ex, next);
        }
        _ => {}
    }
}

fn restart_marker_path() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|b| std::path::PathBuf::from(b).join("victory").join("menu-restarted.txt"))
}

fn write_restart_marker() {
    if let Some(marker) = restart_marker_path() {
        if let Some(parent) = marker.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(
            &marker,
            "the F1 menu restarted the game; PLAY_FRAMEGEN.cmd closes without pause\r\n",
        );
    }
}

fn spawn_launcher_restart(play: String, args: String, preload: bool) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

    let esc = |s: &str| s.replace('\'', "''");
    let preload_env = if preload {
        "$env:VICTORY_PRELOAD='1'; "
    } else {
        "Remove-Item Env:VICTORY_PRELOAD -ErrorAction SilentlyContinue; "
    };
    let ps_cmd = format!(
        "Start-Sleep -Milliseconds 1500; $env:VICTORY_MENU_RESTART='1'; {preload_env}& '{}' {args}",
        esc(&play)
    );
    let mut launched = false;
    for shell in ["pwsh.exe", "powershell.exe"] {
        let res = std::process::Command::new(shell)
            .env_remove("XIAOHU_HW_RT")
            .env_remove("VICTORY_HW_RT")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_cmd])
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn();
        if res.is_ok() {
            launched = true;
            break;
        }
    }
    if !launched {
        tracing::warn!("F1 menu: failed to spawn PowerShell for restart");
    }
}

fn trigger_restart(s: &mut State, preload: bool) {
    let Some(play) = std::env::var("VICTORY_MENU_PLAY").ok().filter(|v| !v.trim().is_empty()) else {
        s.menu.note = Some(if preload {
            "Saved. Close the game and click Preload Shaders in Xiaohu Launcher.".to_owned()
        } else {
            "Saved. Close and reopen Xiaohu to apply restart-only settings.".to_owned()
        });
        return;
    };
    let args = std::env::var("VICTORY_MENU_ARGS").unwrap_or_default();
    write_restart_marker();
    s.menu.note = Some(if preload {
        "Saving & launching Shader Preload...".to_owned()
    } else {
        "Saving & restarting Xiaohu...".to_owned()
    });
    show(s);
    crate::modules::lifecycle::end_title(
        if preload { "F1 menu preload" } else { "F1 menu restart" },
        Box::new(move || {
            spawn_launcher_restart(play, args, preload);
        }),
    );
}

fn reset_all_settings(s: &mut State) {
    for i in 0..s.opts.len() {
        s.opts[i].env = None;
        if s.opts[i].wanted.is_some() {
            change_opt(s, i, None);
        }
    }
    for i in 0..s.extras.len() {
        s.extras[i].env_fixed = None;
        let def_idx = s.extras[i].def.default_idx;
        if s.extras[i].wanted != def_idx {
            change_extra(s, i, def_idx);
        }
    }
    if let Ok(path) = std::env::var("VICTORY_MENU_FILE")
        && !path.trim().is_empty()
    {
        let _ = std::fs::remove_file(path.trim());
    }
    s.menu.note = Some("Reset to defaults (live changes applied; restart for resolution/console).".to_owned());
}

fn act_on(s: &mut State, act: u32) {
    if s.menu.import_picker.is_some() {
        act_on_import_picker(s, act);
        return;
    }

    let page = s.menu.page;
    let entries = entries_for_page(s, page);
    let sel = selectable_rows(&entries);
    if sel.is_empty() {
        return;
    }
    let at_sel = s.menu.cursor[page].min(sel.len() - 1);
    let flat_idx = sel[at_sel];
    let current = entries[flat_idx];

    if act & UP != 0 {
        s.menu.confirm_action = None;
        s.menu.note = None;
        s.menu.cursor[page] = (at_sel + sel.len() - 1) % sel.len();
    } else if act & DOWN != 0 {
        s.menu.confirm_action = None;
        s.menu.note = None;
        s.menu.cursor[page] = (at_sel + 1) % sel.len();
    } else if act & PREV_PAGE != 0 {
        s.menu.confirm_action = None;
        s.menu.note = None;
        s.menu.page = (page + PAGE_COUNT - 1) % PAGE_COUNT;
    } else if act & NEXT_PAGE != 0 {
        s.menu.confirm_action = None;
        s.menu.note = None;
        s.menu.page = (page + 1) % PAGE_COUNT;
    } else if act & LEFT != 0 {
        s.menu.confirm_action = None;
        s.menu.note = None;
        if matches!(current, Entry::Opt(_) | Entry::Extra(_)) {
            step_entry(s, current, -1);
        } else {
            s.menu.page = (page + PAGE_COUNT - 1) % PAGE_COUNT;
        }
    } else if act & RIGHT != 0 {
        s.menu.confirm_action = None;
        s.menu.note = None;
        if matches!(current, Entry::Opt(_) | Entry::Extra(_)) {
            step_entry(s, current, 1);
        } else {
            s.menu.page = (page + 1) % PAGE_COUNT;
        }
    } else if act & CONFIRM != 0 {
        match current {
            Entry::Opt(o) => {
                s.menu.confirm_action = None;
                s.menu.note = None;
                s.opts[o].env = None;
                if s.opts[o].is_toggle() {
                    let next_on = !s.opts[o].toggle_on();
                    change_opt(s, o, Some(usize::from(next_on)));
                } else {
                    step_entry(s, current, 1);
                }
            }
            Entry::Extra(ex) => {
                s.menu.confirm_action = None;
                s.menu.note = None;
                s.extras[ex].env_fixed = None;
                if s.extras[ex].def.is_toggle {
                    let cur = s.extras[ex].current_live_idx();
                    let next = usize::from(cur == 0);
                    change_extra(s, ex, next);
                } else {
                    step_entry(s, current, 1);
                }
            }
            Entry::Action(Action::SaveAndRestart) => {
                s.menu.confirm_action = None;
                trigger_restart(s, false);
                return;
            }
            Entry::Action(Action::ExitGame) => {
                if s.menu.confirm_action == Some(Action::ExitGame) {
                    s.menu.confirm_action = None;
                    s.menu.note = Some("Saving & exiting game cleanly...".to_owned());
                    show(s);
                    crate::modules::lifecycle::end_title("F1 menu exit", Box::new(|| {}));
                    return;
                }
                s.menu.confirm_action = Some(Action::ExitGame);
                s.menu.note = Some("Confirm EXIT GAME? Press Enter / A again (Esc / B cancels).".to_owned());
                return;
            }
            Entry::Action(Action::PreloadShaders) => {
                if s.menu.confirm_action == Some(Action::PreloadShaders) {
                    s.menu.confirm_action = None;
                    trigger_restart(s, true);
                    return;
                }
                s.menu.confirm_action = Some(Action::PreloadShaders);
                s.menu.note = Some("Confirm PRELOAD SHADERS? Press Enter / A again (restarts with preload).".to_owned());
                return;
            }
            Entry::Action(Action::ResetDefaults) => {
                if s.menu.confirm_action == Some(Action::ResetDefaults) {
                    s.menu.confirm_action = None;
                    reset_all_settings(s);
                    return;
                }
                s.menu.confirm_action = Some(Action::ResetDefaults);
                s.menu.note = Some("Confirm RESET TO DEFAULTS? Press Enter / A again (Esc / B cancels).".to_owned());
                return;
            }
            Entry::Action(Action::ExportSave) => {
                s.menu.confirm_action = None;
                match save_share::export_save() {
                    Ok(zip_name) => {
                        s.menu.note = Some(format!("Exported save -> Saves\\{zip_name}"));
                    }
                    Err(err) => {
                        s.menu.note = Some(format!("Save export failed: {err}"));
                    }
                }
            }
            Entry::Action(Action::ImportSave) => {
                s.menu.confirm_action = None;
                let items = save_share::list_imports();
                s.menu.import_picker = Some(ImportPicker {
                    items,
                    cursor: 0,
                    top: 0,
                    confirm: None,
                });
                return;
            }
            Entry::Action(Action::Close) => {
                close(s);
                return;
            }
            Entry::Section(_) => {}
        }
    } else if act & BACK != 0 {
        if s.menu.confirm_action.take().is_some() {
            s.menu.note = None;
            return;
        }
        close(s);
        return;
    }

    let page = s.menu.page;
    let entries = entries_for_page(s, page);
    let sel = selectable_rows(&entries);
    if !sel.is_empty() {
        let idx = s.menu.cursor[page].min(sel.len() - 1);
        s.menu.cursor[page] = idx;
        keep_in_view(&entries, sel[idx], &mut s.menu.top[page]);
    }
}

fn change_opt(s: &mut State, o: usize, to: Pick) {
    let opt = &mut s.opts[o];
    opt.env = None;
    if opt.wanted == to {
        return;
    }
    let (was, def) = (opt.text(opt.wanted), opt.def);
    opt.wanted = to;
    let pick_text = to.map(|i| def.choices[i].text);
    let text = pick_text.unwrap_or("default");
    s.file.set(def.key, text, def.page);
    let saved = match save(&s.path, &s.file.text()) {
        Ok(()) => format!("written to {}", s.path.display()),
        Err(e) => format!("not written to {} ({e})", s.path.display()),
    };
    sync_victory_for_opt(def.key, pick_text);

    let opt = &mut s.opts[o];
    let when = match opt.when(s.live) {
        w @ (When::Now | When::Reset) if !def.target.in_block() => {
            opt.running = to;
            super::ours(def.target, to.map(|i| def.choices[i].value));
            if w == When::Now {
                "at once, by Xiaohu"
            } else {
                "at the title's frame reset, which Xiaohu asks for"
            }
            .to_owned()
        }
        w @ (When::Now | When::Reset) => {
            opt.queued = Some(to);
            QUEUED.store(true, std::sync::atomic::Ordering::Release);
            if w == When::Now {
                "at once"
            } else {
                "at once, by the title's frame reset"
            }
            .to_owned()
        }
        When::Start(why) => format!("at the next start ({why})"),
    };
    println!(
        "settings       menu: {} {} -> {}, {when}; {saved}",
        def.key,
        was,
        opt.text(to)
    );
}

fn change_extra(s: &mut State, idx: usize, to: usize) {
    let ex = &mut s.extras[idx];
    let to = to.min(ex.def.choices.len() - 1);
    let def = ex.def;
    let (ini_val, victory_val, _) = def.choices[to];
    ex.wanted = to;
    if def.live {
        ex.running = to;
        apply_extra(def, to);
    }
    s.file.set_in_section(def.key, ini_val, "xiaohu");
    let _ = save(&s.path, &s.file.text());
    match file::victory_txt::update(def.victory_var, victory_val) {
        Ok(p) => {
            println!(
                "settings       menu: {}={} -> {} (synced {})",
                def.key,
                ini_val,
                def.victory_var,
                p.display()
            );
            s.menu.note = Some(if def.live {
                format!("Saved & active now ({} = {ini_val})", def.victory_var)
            } else {
                format!("Saved to victory-settings.txt ({} = {ini_val}) — applies next start", def.victory_var)
            });
        }
        Err(e) => {
            println!("settings       menu: {}={} (settings.ini saved; victory-settings.txt: {e})", def.key, ini_val);
            s.menu.note = Some(if def.live {
                format!("Saved & active now ({ini_val})")
            } else {
                format!("Saved to settings.ini ({ini_val}) — applies next start")
            });
        }
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut col = 0usize;
    let mut is_first_word = true;
    for word in text.split_whitespace() {
        let word_w = xiaohu_core::i18n::display_width(word);
        let need_space = usize::from(!is_first_word && col > 0);
        if col > 0 && col + need_space + word_w <= width {
            let line = lines.last_mut().expect("one line at least");
            if need_space > 0 {
                line.push(' ');
                col += 1;
            }
            line.push_str(word);
            col += word_w;
        } else if word_w <= width {
            if col > 0 {
                lines.push(String::new());
            }
            let line = lines.last_mut().expect("one line at least");
            line.push_str(word);
            col = word_w;
        } else {
            if col > 0 && need_space > 0 {
                let first_cw = word.chars().next().map_or(1, xiaohu_core::i18n::char_width);
                if col + 1 + first_cw <= width {
                    lines.last_mut().expect("one line at least").push(' ');
                    col += 1;
                } else {
                    lines.push(String::new());
                    col = 0;
                }
            }
            for ch in word.chars() {
                let cw = xiaohu_core::i18n::char_width(ch);
                if col > 0 && col + cw > width {
                    lines.push(String::new());
                    col = 0;
                }
                lines.last_mut().expect("one line at least").push(ch);
                col += cw;
            }
        }
        is_first_word = false;
    }
    lines
}

fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
    Span {
        column,
        text: text.into(),
        tone,
    }
}

fn row(band: Band, spans: Vec<Span>) -> Row {
    Row { band, spans }
}

fn when_text(when: When) -> (&'static str, Tone) {
    match when {
        When::Now => (xiaohu_core::i18n::text("menu.when.now"), Tone::Now),
        When::Reset => (xiaohu_core::i18n::text("menu.when.reset"), Tone::Now),
        When::Start(_) => (xiaohu_core::i18n::text("menu.when.start"), Tone::Later),
    }
}

fn setting_label(def: &xiaohu_game::settings::Setting) -> &str {
    let key = format!("setting.{}.label", def.key);
    xiaohu_core::i18n::lookup(&key).unwrap_or(def.label)
}

fn setting_about(def: &xiaohu_game::settings::Setting) -> &str {
    let key = format!("setting.{}.about", def.key);
    xiaohu_core::i18n::lookup(&key).unwrap_or(def.about)
}

fn extra_label(def: &super::ExtraDef) -> &str {
    xiaohu_core::i18n::lookup(def.label_key).unwrap_or(def.label_fallback)
}

fn extra_about(def: &super::ExtraDef) -> &str {
    xiaohu_core::i18n::lookup(def.about_key).unwrap_or(def.about_fallback)
}

fn section_title(key: &str) -> &str {
    xiaohu_core::i18n::lookup(key).unwrap_or(match key {
        "menu.section.visual" => "VISUAL / UPSCALING",
        "menu.section.framegen" => "FRAME GEN / PERFORMANCE",
        "menu.section.display" => "DISPLAY / OVERLAYS",
        "menu.section.controls" => "CONTROLS / INPUT",
        "menu.section.actions" => "SAVES & ACTIONS",
        _ => key,
    })
}

fn action_label(a: Action) -> &'static str {
    match a {
        Action::SaveAndRestart => "SAVE AND RESTART NOW",
        Action::ExitGame => "EXIT GAME",
        Action::PreloadShaders => "PRELOAD SHADERS",
        Action::ResetDefaults => "RESET TO DEFAULTS",
        Action::ExportSave => xiaohu_core::i18n::lookup("menu.action.export_save")
            .unwrap_or("Export save (to Saves folder)"),
        Action::ImportSave => xiaohu_core::i18n::lookup("menu.action.import_save")
            .unwrap_or("Import save (pick from Saves)"),
        Action::Close => xiaohu_core::i18n::lookup("menu.action.close").unwrap_or("Close menu"),
    }
}

fn action_about(a: Action) -> &'static str {
    match a {
        Action::SaveAndRestart => "Saves all changes, closes cleanly (flushing saves & shader blobs), and relaunches Xiaohu.",
        Action::ExitGame => "Closes the game cleanly to desktop without restarting (flushes saves & pipeline cache). Press Enter/A twice.",
        Action::PreloadShaders => "Saves, closes cleanly, and runs Xiaohu v3.0 shader/pipeline preload before restarting the game. Press Enter/A twice.",
        Action::ResetDefaults => "Resets all F1 menu overrides back to Xiaohu defaults and clears victory-settings.txt. Press Enter/A twice.",
        Action::ExportSave => "Creates a timestamped .zip of your save in Saves beside the game exe (excludes local profile settings).",
        Action::ImportSave => "Pick a save .zip or folder from Saves; backs up your current save first and stages the import for next start.",
        Action::Close => "Close the Xiaohu v3.0 glass settings overlay and return to the game.",
    }
}

fn show_import_picker(s: &State, picker: &ImportPicker) {
    let mut rows = Vec::new();
    let title_str = xiaohu_core::i18n::lookup("menu.import.title").unwrap_or("XIAOHU // IMPORT SAVE");
    rows.push(row(
        Band::Title,
        vec![
            span(1, title_str, Tone::Value),
            span(COLUMNS.saturating_sub(11), "ESC  BACK", Tone::Dim),
        ],
    ));
    rows.push(row(
        Band::Plain,
        vec![span(
            1,
            "Select a save archive from Saves (newest first). Current save is backed up before import.",
            Tone::Dim,
        )],
    ));
    rows.push(row(Band::Rule, Vec::new()));

    let back_row = picker.items.len();
    let total = back_row + 1;
    if picker.items.is_empty() {
        rows.push(row(
            Band::Plain,
            vec![span(
                LABEL_AT,
                xiaohu_core::i18n::lookup("menu.import.empty")
                    .unwrap_or("No save .zip found yet in Saves folder."),
                Tone::Dim,
            )],
        ));
    }
    let slots_for_list = if picker.items.is_empty() { VISIBLE - 1 } else { VISIBLE };
    for slot in 0..slots_for_list {
        let idx = picker.top + slot;
        if idx >= total {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        }
        let selected = idx == picker.cursor;
        let label = if idx == back_row {
            xiaohu_core::i18n::lookup("menu.import.back").unwrap_or("Back to settings")
        } else {
            picker.items[idx].as_str()
        };
        let mut spans = vec![span(
            LABEL_AT,
            label,
            if selected { Tone::Heading } else { Tone::Text },
        )];
        if selected && idx < back_row {
            let badge = if picker.confirm == Some(idx) {
                "ENTER AGAIN"
            } else {
                "ENTER IMPORT"
            };
            spans.push(span(
                COLUMNS.saturating_sub(badge.len() as u16 + 2),
                badge,
                Tone::Value,
            ));
        }
        rows.push(row(
            if selected { Band::Selected } else { Band::Plain },
            spans,
        ));
    }

    let note_text = s.menu.note.clone().unwrap_or_else(|| {
        "Imports stage into import-pending and apply on next start; your game settings stay untouched.".to_owned()
    });
    rows.push(row(
        Band::Notice {
            amber: picker.confirm.is_some() || s.menu.note.is_some(),
        },
        vec![span(
            2,
            note_text,
            if picker.confirm.is_some() { Tone::Value } else { Tone::Text },
        )],
    ));
    rows.push(row(
        Band::Footer,
        vec![span(
            2,
            xiaohu_core::i18n::lookup("menu.import.hints")
                .unwrap_or("Up/Down pick   Enter/A import (twice)   Esc/B back"),
            Tone::Dim,
        )],
    ));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

fn show(s: &State) {
    if let Some(picker) = s.menu.import_picker.as_ref() {
        show_import_picker(s, picker);
        return;
    }

    let page = s.menu.page;
    let entries = entries_for_page(s, page);
    let sel = selectable_rows(&entries);
    let at_sel = s.menu.cursor[page].min(sel.len().saturating_sub(1));
    let selected_flat = sel.get(at_sel).copied().unwrap_or(0);
    let top = s.menu.top[page];

    let mut rows = Vec::new();
    // 1. Xiaohu obsidian glass header with geometric V-wing emblem + `XIAOHU // SETTINGS` + page tabs.
    let mut title = vec![span(1, xiaohu_core::i18n::text("menu.title"), Tone::Value)];
    let page_names = [
        xiaohu_core::i18n::lookup("menu.page.xiaohu").unwrap_or("Xiaohu"),
        xiaohu_core::i18n::text("menu.page.picture"),
        xiaohu_core::i18n::text("menu.page.untested"),
    ];
    let tabs_width: u16 = page_names
        .iter()
        .map(|name| xiaohu_core::i18n::display_width(name) as u16 + 3)
        .sum();
    let mut column = (COLUMNS - 2).saturating_sub(tabs_width);
    for (i, name) in page_names.iter().enumerate() {
        let tone = if i == page { Tone::Value } else { Tone::Dim };
        let text = if i == page {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        let width = xiaohu_core::i18n::display_width(&text) as u16 + 1;
        title.push(span(column, text, tone));
        column += width;
    }
    rows.push(row(Band::Title, title));

    let about_page = match page {
        0 => xiaohu_core::i18n::lookup("menu.page_about.xiaohu")
            .unwrap_or("Xiaohu v3.0 — Upscaling, Frame Gen, Overlays, DualSense & Saves"),
        1 => xiaohu_core::i18n::text("menu.page_about.picture"),
        _ => xiaohu_core::i18n::text("menu.page_about.untested"),
    };
    let counter = format!("{}/{}", at_sel + 1, sel.len().max(1));
    rows.push(row(
        Band::Plain,
        vec![
            span(2, about_page, Tone::Dim),
            span(COLUMNS.saturating_sub(counter.len() as u16 + 2), counter, Tone::Dim),
        ],
    ));

    // 2. Scrollable rows pane (with amber section headers & glowing toggle switches).
    for slot in 0..VISIBLE {
        let flat = top + slot;
        let Some(&entry) = entries.get(flat) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = flat == selected_flat;
        match entry {
            Entry::Section(sec_key) => {
                rows.push(row(
                    Band::Section,
                    vec![span(1, section_title(sec_key), Tone::Value)],
                ));
            }
            Entry::Opt(o) => {
                let opt = &s.opts[o];
                let label_tone = if selected { Tone::Heading } else { Tone::Text };
                let mut spans = vec![span(LABEL_AT, setting_label(opt.def), label_tone)];

                if opt.is_toggle() {
                    let on = opt.toggle_on();
                    let state_word = if on {
                        xiaohu_core::i18n::text("menu.choice.on")
                    } else {
                        xiaohu_core::i18n::text("menu.choice.off")
                    };
                    spans.push(span(
                        VALUE_AT + 4,
                        state_word,
                        if on { Tone::Now } else { Tone::Dim },
                    ));
                    let (w, t) = when_text(opt.when(s.live));
                    spans.push(span(WHEN_AT, w, t));
                    rows.push(row(
                        Band::Toggle {
                            selected,
                            on,
                            toggle_col: VALUE_AT,
                        },
                        spans,
                    ));
                } else {
                    let val_text = if let Some((text, _)) = &opt.env {
                        text.clone()
                    } else {
                        opt.display_text(opt.wanted)
                    };
                    let shown = if selected {
                        format!("< {val_text} >")
                    } else {
                        val_text
                    };
                    spans.push(span(VALUE_AT, shown, Tone::Value));
                    let (w, t) = when_text(opt.when(s.live));
                    spans.push(span(WHEN_AT, w, t));
                    rows.push(row(if selected { Band::Selected } else { Band::Plain }, spans));
                }
            }
            Entry::Extra(ex_i) => {
                let ex = &s.extras[ex_i];
                let label_tone = if selected { Tone::Heading } else { Tone::Text };
                let mut spans = vec![span(LABEL_AT, extra_label(ex.def), label_tone)];
                let (w_lbl, w_tone) = if ex.def.live {
                    (xiaohu_core::i18n::text("menu.when.now"), Tone::Now)
                } else {
                    (xiaohu_core::i18n::text("menu.when.start"), Tone::Later)
                };

                if ex.def.is_toggle {
                    let cur = ex.current_live_idx();
                    let on = cur != 0;
                    spans.push(span(
                        VALUE_AT + 4,
                        ex.display_idx(cur),
                        if on { Tone::Now } else { Tone::Dim },
                    ));
                    spans.push(span(WHEN_AT, w_lbl, w_tone));
                    rows.push(row(
                        Band::Toggle {
                            selected,
                            on,
                            toggle_col: VALUE_AT,
                        },
                        spans,
                    ));
                } else {
                    let val_text = ex.display_idx(ex.wanted);
                    let shown = if selected {
                        format!("< {val_text} >")
                    } else {
                        val_text
                    };
                    spans.push(span(VALUE_AT, shown, Tone::Value));
                    spans.push(span(WHEN_AT, w_lbl, w_tone));
                    rows.push(row(if selected { Band::Selected } else { Band::Plain }, spans));
                }
            }
            Entry::Action(action) => {
                let label_tone = if selected { Tone::Heading } else { Tone::Value };
                let mut spans = vec![span(LABEL_AT, action_label(action), label_tone)];
                if selected {
                    let badge = if s.menu.confirm_action == Some(action) {
                        "ENTER AGAIN"
                    } else {
                        "ENTER / A"
                    };
                    spans.push(span(WHEN_AT, badge, Tone::Value));
                }
                rows.push(row(if selected { Band::Selected } else { Band::Plain }, spans));
            }
        }
    }

    // 3. Description + Live status notice card.
    let selected_entry = entries.get(selected_flat).copied();
    let (about_text, effect_text, effect_tone, state_line, no_hooks_warn) = match selected_entry {
        Some(Entry::Opt(o)) => {
            let opt = &s.opts[o];
            let no_hooks = s.manager.is_none() && opt.def.target.in_block();
            let (eff, tone, st) = match (&opt.env, opt.def.env) {
                (Some((text, _)), Some(var)) => (
                    xiaohu_core::i18n::format("menu.effect.env", &[&var, text]),
                    Tone::Fixed,
                    String::new(),
                ),
                _ => {
                    let when = opt.when(s.live);
                    let tone = if matches!(when, When::Now | When::Reset) {
                        Tone::Now
                    } else {
                        Tone::Later
                    };
                    let running = if opt.wanted != opt.running && !matches!(when, When::Now | When::Reset) {
                        xiaohu_core::i18n::format("menu.status.this_run", &[&opt.display_text(opt.running)])
                    } else {
                        super::ours_status(opt.def.target)
                    };
                    (file::when_localized(when), tone, running)
                }
            };
            (setting_about(opt.def).to_owned(), eff, tone, st, no_hooks)
        }
        Some(Entry::Extra(ex_i)) => {
            let ex = &s.extras[ex_i];
            let (eff, tone) = if let Some(val) = &ex.env_fixed {
                (
                    xiaohu_core::i18n::format("menu.effect.env", &[&ex.def.victory_var, val]),
                    Tone::Fixed,
                )
            } else if ex.def.live {
                (xiaohu_core::i18n::text("menu.effect.now").to_owned(), Tone::Now)
            } else {
                (
                    format!("Saves to victory-settings.txt ({}); takes effect at next start.", ex.def.victory_var),
                    Tone::Later,
                )
            };
            let running = if !ex.def.live && ex.wanted != ex.running {
                xiaohu_core::i18n::format("menu.status.this_run", &[&ex.display_idx(ex.running)])
            } else {
                String::new()
            };
            (extra_about(ex.def).to_owned(), eff, tone, running, false)
        }
        Some(Entry::Action(a)) => (action_about(a).to_owned(), String::new(), Tone::Dim, String::new(), false),
        _ => (String::new(), String::new(), Tone::Dim, String::new(), false),
    };

    let mut about_lines = wrap(&about_text, (COLUMNS - 4) as usize);
    about_lines.resize(ABOUT_ROWS, String::new());
    for line in about_lines.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(2, line, Tone::Text)]));
    }

    let mut effect_lines = wrap(&effect_text, (COLUMNS - 4) as usize);
    effect_lines.resize(EFFECT_ROWS, String::new());
    for line in effect_lines.into_iter().take(EFFECT_ROWS) {
        rows.push(row(Band::Plain, vec![span(2, line, effect_tone)]));
    }

    let restart_pending = s.extras.iter().any(|e| !e.def.live && e.wanted != e.running)
        || s.opts
            .iter()
            .any(|o| o.wanted != o.running && matches!(o.when(s.live), When::Start(_)));
    let this_run_mismatch = match selected_entry {
        Some(Entry::Opt(o)) => {
            let opt = &s.opts[o];
            opt.wanted != opt.running && !matches!(opt.when(s.live), When::Now | When::Reset)
        }
        Some(Entry::Extra(ex_i)) => {
            let ex = &s.extras[ex_i];
            !ex.def.live && ex.wanted != ex.running
        }
        _ => false,
    };
    let state_empty = state_line.is_empty();
    let notice_line = if no_hooks_warn {
        xiaohu_core::i18n::text("menu.status.no_hooks").to_owned()
    } else if let Some(note) = &s.menu.note {
        note.clone()
    } else if !state_empty {
        state_line
    } else if restart_pending {
        "Restart required to apply pending changes — select SAVE AND RESTART NOW.".to_owned()
    } else {
        "Xiaohu v3.0 — Changes auto-save to settings.ini & victory-settings.txt".to_owned()
    };
    let amber_notice = no_hooks_warn
        || s.menu.note.is_some()
        || this_run_mismatch
        || (state_empty && restart_pending);
    rows.push(row(
        Band::Notice { amber: amber_notice },
        vec![span(
            2,
            notice_line,
            if amber_notice { Tone::Value } else { Tone::Dim },
        )],
    ));

    // 4. Bottom keybind footer bar.
    let hints = "Up/Down select   Left/Right change   Enter/A toggle/run   Tab/LB/RB pages   Esc/F1 close";
    rows.push(row(Band::Footer, vec![span(2, hints, Tone::Dim)]));

    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}
