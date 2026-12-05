//! Xiaohu v3.0 settings persistence:
//! - `settings.ini` beside the title's saves (`[picture]`, `[untested]`, and
//!   `[xiaohu]`), preserved line-by-line so user comments remain intact.
//! - `victory-settings.txt` (`VICTORY_MENU_FILE` / `VICTORY_HOME` /
//!   `%LOCALAPPDATA%\victory\victory-settings.txt`), preserving all other
//!   `VICTORY_*` keys verbatim for full backwards compatibility with the
//!   Xiaohu launcher and existing user configs.

use std::path::PathBuf;

use xiaohu_game::settings::{Page, SETTINGS, Setting, When};

pub(super) struct File {
    lines: Vec<String>,
}

/// One `key = value` line: its 1-based line number, key, and trimmed value
/// without inline comments.
pub(super) struct Entry<'a> {
    pub(super) line: usize,
    pub(super) key: &'a str,
    pub(super) value: &'a str,
}

fn entry(line: &str) -> Option<(&str, &str)> {
    let t = line.trim();
    if t.is_empty() || t.starts_with([';', '#', '[']) {
        return None;
    }
    let (key, value) = t.split_once('=')?;
    let value = value.split([';', '#']).next().unwrap_or("");
    Some((key.trim(), value.trim()))
}

/// The ini section name for a `xiaohu_game::settings::Page`.
pub(super) fn section(page: Page) -> &'static str {
    match page {
        Page::Picture => "picture",
        Page::Untested => "untested",
    }
}

impl File {
    pub(super) fn parse(text: &str) -> File {
        File {
            lines: text.lines().map(str::to_owned).collect(),
        }
    }

    pub(super) fn strays(&self) -> impl Iterator<Item = usize> + '_ {
        self.lines.iter().enumerate().filter_map(|(i, l)| {
            let t = l.trim();
            let plain = t.is_empty()
                || t.starts_with([';', '#'])
                || (t.starts_with('[') && t.ends_with(']'));
            (!plain && entry(l).is_none()).then_some(i + 1)
        })
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        self.lines.iter().enumerate().filter_map(|(i, l)| {
            entry(l).map(|(key, value)| Entry {
                line: i + 1,
                key,
                value,
            })
        })
    }

    pub(super) fn set(&mut self, key: &str, value: &str, page: Page) {
        self.set_in_section(key, value, section(page));
    }

    /// Replaces `key`'s last line with `key = value`, or inserts it at the end
    /// of `[section_name]`.
    pub(super) fn set_in_section(&mut self, key: &str, value: &str, section_name: &str) {
        let line = format!("{key} = {value}");
        if let Some(i) = self
            .lines
            .iter()
            .rposition(|l| entry(l).is_some_and(|(k, _)| k == key))
        {
            self.lines[i] = line;
            return;
        }
        let header = format!("[{section_name}]");
        match self.lines.iter().position(|l| l.trim() == header) {
            Some(start) => {
                let end = self.lines[start + 1..]
                    .iter()
                    .position(|l| l.trim().starts_with('['))
                    .map_or(self.lines.len(), |n| start + 1 + n);
                let after = (start + 1..end)
                    .rev()
                    .find(|&i| entry(&self.lines[i]).is_some())
                    .unwrap_or(start);
                self.lines.insert(after + 1, line);
            }
            None => {
                self.lines.push(String::new());
                self.lines.push(header);
                self.lines.push(line);
            }
        }
    }

    pub(super) fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        text.push('\n');
        text
    }
}

pub(super) fn values(setting: &Setting) -> String {
    let numbers: Vec<Option<i64>> = setting
        .choices
        .iter()
        .map(|c| c.text.parse::<i64>().ok().filter(|&n| n as f64 == c.value))
        .collect();
    let consecutive = numbers.len() > 4
        && numbers.iter().all(Option::is_some)
        && numbers
            .windows(2)
            .all(|w| w[1].unwrap() == w[0].unwrap() + 1);
    if consecutive {
        return format!(
            "default, {} to {}",
            setting.choices[0].text,
            setting.choices[setting.choices.len() - 1].text
        );
    }
    let mut out = String::from("default");
    for c in setting.choices {
        out.push_str(", ");
        out.push_str(c.text);
    }
    out
}

pub(super) fn when(when: When) -> String {
    match when {
        When::Now => "Takes effect at once.".into(),
        When::Reset => "Takes effect at once: the title makes its renderer's resources again.".into(),
        When::Start(why) => format!("Takes effect at the next start ({why})."),
    }
}

pub(super) fn when_localized(when: When) -> String {
    match when {
        When::Now => xiaohu_core::i18n::text("menu.effect.now").to_owned(),
        When::Reset => xiaohu_core::i18n::text("menu.effect.reset").to_owned(),
        When::Start(why) => xiaohu_core::i18n::format("menu.effect.start", &[&localize_start_reason(why)]),
    }
}

fn localize_start_reason(why: &str) -> &str {
    let key = match why {
        "the title makes its window and back buffers at this size once, at start" => "setting.start_reason.resolution",
        "no hook of the condition of the settings manager's update" => "setting.start_reason.no_update_hook",
        "neither DLSS nor FSR is there, or no hook of the title's frame reset" => "setting.start_reason.no_upscaler_or_reset",
        _ => return why,
    };
    xiaohu_core::i18n::text(key)
}

pub(super) fn default_text() -> String {
    let mut out = String::from(
        "; Xiaohu v3.0 settings for this title: graphics settings, upscaler/frame-gen options,
; and Xiaohu overlay/controller/input preferences.
;
; `default` leaves the title's own value (or Xiaohu's built-in default). The in-game
; Xiaohu glass menu (F1 / F10) edits these live and syncs launcher options to
; victory-settings.txt while preserving comments. Environment variables (VICTORY_* / XIAOHU_*)
; take precedence over this file.
",
    );
    for page in [Page::Picture, Page::Untested] {
        out.push('\n');
        match page {
            Page::Picture => out.push_str("; Settings whose effect was read in the title's code.\n"),
            Page::Untested => out.push_str(
                "; Untested: settings the title reads whose effect on this host is not known. Quality levels:\n\
                 ; low, medium, high, ultra.\n",
            ),
        }
        out.push_str(&format!("[{}]\n", section(page)));
        for s in SETTINGS.iter().filter(|s| s.page == page) {
            out.push('\n');
            out.push_str(&format!("; {}. {}\n", s.label, s.about));
            let mut tail = format!("Values: {}. {}", values(s), when(s.when));
            if let Some(var) = s.env {
                tail.push_str(&format!(" {var} wins over it."));
            }
            out.push_str(&format!("; {tail}\n"));
            out.push_str(&format!("{} = default\n", s.key));
        }
    }
    out
}

/// Backwards-compatible `victory-settings.txt` reader & atomic writer.
pub(super) mod victory_txt {
    use super::PathBuf;

    /// Locates `victory-settings.txt` (`VICTORY_MENU_FILE` -> `VICTORY_HOME` ->
    /// `%LOCALAPPDATA%\victory\victory-settings.txt`).
    pub(crate) fn path() -> Option<PathBuf> {
        let env_path = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        env_path("VICTORY_MENU_FILE")
            .or_else(|| env_path("VICTORY_HOME").map(|home| home.join("victory-settings.txt")))
            .or_else(|| {
                env_path("LOCALAPPDATA").map(|base| base.join("victory").join("victory-settings.txt"))
            })
    }

    /// Reads all `VICTORY_*=value` pairs from `victory-settings.txt` if present.
    pub(crate) fn read_all() -> Vec<(String, String)> {
        let Some(p) = path() else { return Vec::new() };
        let Ok(raw) = std::fs::read_to_string(&p) else { return Vec::new() };
        raw.strip_prefix('\u{FEFF}')
            .unwrap_or(&raw)
            .lines()
            .filter_map(|line| {
                let t = line.trim();
                if t.is_empty() || t.starts_with(['#', ';']) {
                    return None;
                }
                let (k, v) = t.split_once('=')?;
                let k = k.trim();
                k.starts_with("VICTORY_").then(|| (k.to_owned(), v.trim().to_owned()))
            })
            .collect()
    }

    /// Updates a single `VICTORY_*` key in `victory-settings.txt`, preserving
    /// every other `VICTORY_*` entry verbatim.
    pub(crate) fn update(var: &str, value: &str) -> std::io::Result<PathBuf> {
        let Some(p) = path() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no folder for victory-settings.txt",
            ));
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut kept = read_all();
        kept.retain(|(k, _)| k != var);
        kept.push((var.to_owned(), value.to_owned()));

        let mut text = String::from(
            "# Saved by Xiaohu v3.0 F1 settings menu; applied over play settings at start (empty = unset).\r\n",
        );
        for (k, v) in &kept {
            text.push_str(&format!("{k}={v}\r\n"));
        }
        let tmp = p.with_extension("txt.new");
        std::fs::write(&tmp, &text)?;
        std::fs::rename(&tmp, &p)?;
        Ok(p)
    }
}
