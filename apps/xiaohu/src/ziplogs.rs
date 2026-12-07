//! `xiaohu zip-logs`: bundles the latest Xiaohu v3.0 logs and settings into a
//! single `.zip` with the Windows username stripped out for safe bug reporting.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

fn sanitize_text(input: &str) -> String {
    let mut out = input.to_owned();
    if let Ok(user) = std::env::var("USERNAME")
        && user.len() >= 2
    {
        for prefix in ["C:\\Users\\", "c:\\users\\", "C:/Users/", "c:/users/"] {
            let needle = format!("{prefix}{user}");
            let replacement = format!("{prefix}<user>");
            out = out.replace(&needle, &replacement);
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && profile.len() >= 4
    {
        out = out.replace(&profile, "C:\\Users\\<user>");
        let forward = profile.replace('\\', "/");
        out = out.replace(&forward, "C:/Users/<user>");
    }
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Chooses a fresh archive name without replacing an earlier diagnostic bundle.
fn next_zip_path(out_dir: &Path, stamp: u64) -> PathBuf {
    let first = out_dir.join(format!("xiaohu-v3-logs-{stamp}.zip"));
    if !first.exists() {
        return first;
    }
    for suffix in 1u64.. {
        let candidate = out_dir.join(format!("xiaohu-v3-logs-{stamp}-{suffix}.zip"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("the finite directory cannot contain every u64 suffix")
}

/// Writes a standard uncompressed (Store) ZIP file containing `(name, bytes)` entries.
fn write_zip(dest: &Path, entries: &[(String, Vec<u8>)]) -> Result<()> {
    // create_new closes the race between choosing a free name and creating it.
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("creating {}", dest.display()))?;
    let mut central = Vec::new();
    let mut offset = 0u32;

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = data.len() as u32;

        // Local file header
        let mut local = Vec::with_capacity(30 + name_bytes.len());
        local.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes()); // version needed
        const UTF8_NAMES: u16 = 1 << 11;
        local.extend_from_slice(&UTF8_NAMES.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // method = Store
        local.extend_from_slice(&0u16.to_le_bytes()); // mod time
        local.extend_from_slice(&0u16.to_le_bytes()); // mod date
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // extra len
        local.extend_from_slice(name_bytes);

        f.write_all(&local)?;
        f.write_all(data)?;

        // Central directory header
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&UTF8_NAMES.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // method = Store
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);

        offset = offset.wrapping_add((local.len() + data.len()) as u32);
    }

    let cd_offset = offset;
    let cd_size = central.len() as u32;
    f.write_all(&central)?;

    // End of central directory record
    let count = entries.len() as u16;
    f.write_all(&0x0605_4B50u32.to_le_bytes())?;
    f.write_all(&0u16.to_le_bytes())?;
    f.write_all(&0u16.to_le_bytes())?;
    f.write_all(&count.to_le_bytes())?;
    f.write_all(&count.to_le_bytes())?;
    f.write_all(&cd_size.to_le_bytes())?;
    f.write_all(&cd_offset.to_le_bytes())?;
    f.write_all(&0u16.to_le_bytes())?;
    Ok(())
}

/// Writes an archive without losing a name if another collector wins the race.
fn write_zip_unique(out_dir: &Path, stamp: u64, entries: &[(String, Vec<u8>)]) -> Result<PathBuf> {
    write_zip_unique_with(out_dir, stamp, entries, write_zip)
}

fn write_zip_unique_with(
    out_dir: &Path,
    stamp: u64,
    entries: &[(String, Vec<u8>)],
    mut write: impl FnMut(&Path, &[(String, Vec<u8>)]) -> Result<()>,
) -> Result<PathBuf> {
    loop {
        let dest = next_zip_path(out_dir, stamp);
        match write(&dest, entries) {
            Ok(()) => return Ok(dest),
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|io_error| io_error.kind() == io::ErrorKind::AlreadyExists)
                }) =>
            {
                // Another process created this candidate after next_zip_path checked it.
            }
            Err(error) => return Err(error),
        }
    }
}
fn add_text_file(
    entries: &mut Vec<(String, Vec<u8>)>,
    seen: &mut HashSet<String>,
    zip_name: String,
    path: &Path,
) {
    if !seen.insert(zip_name.to_ascii_lowercase()) {
        return;
    }
    if let Ok(text) = fs::read_to_string(path) {
        let clean = sanitize_text(&text);
        entries.push((zip_name, clean.into_bytes()));
    }
}

fn add_logs(
    entries: &mut Vec<(String, Vec<u8>)>,
    seen: &mut HashSet<String>,
    cfg_logs_dir: Option<&Path>,
    root: &Path,
    bin_dir: &Path,
) {
    let root_logs = root.join("logs");
    let bin_logs = bin_dir.join("logs");
    let mut dirs: Vec<(PathBuf, &str)> = Vec::with_capacity(3);
    if let Some(dir) = cfg_logs_dir
        && dir != root_logs
        && dir != bin_logs
    {
        dirs.push((dir.to_path_buf(), "local/logs"));
    }
    dirs.push((root_logs, "logs"));
    dirs.push((bin_logs, "bin/logs"));

    for (dir, prefix) in dirs {
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_file()
                    && p.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("log"))
                    && let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned())
                {
                    add_text_file(entries, seen, format!("{prefix}/{name}"), &p);
                }
            }
        }
    }
}

pub fn run() -> Result<()> {
    let exe = std::env::current_exe().context("locating Xiaohu executable")?;
    let bin_dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let root = bin_dir.parent().unwrap_or(bin_dir);
    let cfg = xiaohu_core::Config::load().ok();

    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. Xiaohu v3.0 logs (%LOCALAPPDATA%\victory\logs\*.log) plus portable logs\*.log and bin\logs\*.log
    add_logs(
        &mut entries,
        &mut seen,
        cfg.as_ref().map(|c| c.logs_dir.as_path()),
        root,
        bin_dir,
    );
    let mut add_file = |zip_name: String, path: &Path| {
        add_text_file(&mut entries, &mut seen, zip_name, path);
    };

    // 2. victory-settings.txt (active settings file) + options.ini & controls.ini
    if let Some(settings_path) = xiaohu_core::config::find_settings_file() {
        add_file(xiaohu_core::config::SETTINGS_FILE_NAME.to_owned(), &settings_path);
    }
    for name in ["options.ini", "controls.ini"] {
        for base in [bin_dir, root] {
            let p = base.join(name);
            if p.is_file() {
                add_file(name.to_owned(), &p);
                break;
            }
        }
    }

    // 3. data\*\crashes.log & settings.ini (from Xiaohu/Victory data_dir, plus portable data\)
    let mut data_dirs: Vec<PathBuf> = Vec::new();
    if let Some(ref c) = cfg {
        data_dirs.push(c.data_dir.clone());
    }
    data_dirs.push(root.join("data"));

    for data_dir in &data_dirs {
        if let Ok(rd) = fs::read_dir(data_dir) {
            for ent in rd.flatten() {
                let sub = ent.path();
                if sub.is_dir() {
                    let title_id = sub.file_name().unwrap_or_default().to_string_lossy();
                    for fname in ["crashes.log", "settings.ini"] {
                        let p = sub.join(fname);
                        if p.is_file() {
                            add_file(format!("data/{title_id}/{fname}"), &p);
                        }
                    }
                }
            }
        }
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let out_dir = if let Some(ref c) = cfg
        && c.logs_dir.is_dir()
    {
        c.logs_dir.clone()
    } else if root.join("logs").is_dir() {
        root.join("logs")
    } else {
        root.to_path_buf()
    };
    let zip_path = write_zip_unique(&out_dir, stamp, &entries)?;

    println!("Xiaohu v3.0 bug-report log bundle:");
    for (name, _) in &entries {
        println!("  included     {name}");
    }
    if entries.is_empty() {
        println!("  No Xiaohu log files found yet.");
    }
    let kb = fs::metadata(&zip_path)
        .map_or(0, |m| m.len())
        .div_ceil(1024);
    println!(
        "Xiaohu logs zipped ({kb} KB, Windows username stripped): {}",
        zip_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod zip_path_tests {
    use super::{next_zip_path, write_zip, write_zip_unique, write_zip_unique_with};

    #[test]
    fn zip_path_uses_a_suffix_instead_of_replacing_an_existing_archive() {
        let dir = std::env::temp_dir().join(format!("xiaohu-zip-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let first = next_zip_path(&dir, 42);
        assert_eq!(first.file_name().unwrap(), "xiaohu-v3-logs-42.zip");
        std::fs::write(&first, b"keep this archive").unwrap();

        let second = next_zip_path(&dir, 42);
        assert_eq!(second.file_name().unwrap(), "xiaohu-v3-logs-42-1.zip");
        std::fs::write(&second, b"keep this archive too").unwrap();

        let third = next_zip_path(&dir, 42);
        assert_eq!(third.file_name().unwrap(), "xiaohu-v3-logs-42-2.zip");
        assert_eq!(std::fs::read(&first).unwrap(), b"keep this archive");
        assert_eq!(std::fs::read(&second).unwrap(), b"keep this archive too");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unique_writer_skips_names_claimed_before_it_starts() {
        let dir = std::env::temp_dir().join(format!("xiaohu-zip-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("xiaohu-v3-logs-42.zip");
        let second = dir.join("xiaohu-v3-logs-42-1.zip");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();

        let path = write_zip_unique(&dir, 42, &[]).unwrap();
        assert_eq!(path.file_name().unwrap(), "xiaohu-v3-logs-42-2.zip");
        assert_eq!(std::fs::read(first).unwrap(), b"first");
        assert_eq!(std::fs::read(second).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unique_writer_retries_when_another_process_claims_the_name() {
        let dir = std::env::temp_dir().join(format!("xiaohu-zip-race-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut attempts = 0;
        let path = write_zip_unique_with(&dir, 42, &[], |dest, entries| {
            attempts += 1;
            if attempts == 1 {
                std::fs::write(dest, b"created by racing process").unwrap();
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
            }
            write_zip(dest, entries)
        })
        .unwrap();

        assert_eq!(attempts, 2);
        assert_eq!(path.file_name().unwrap(), "xiaohu-v3-logs-42-1.zip");
        assert_eq!(
            std::fs::read(dir.join("xiaohu-v3-logs-42.zip")).unwrap(),
            b"created by racing process"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_zip_never_truncates_an_existing_archive() {
        let dir = std::env::temp_dir().join(format!("xiaohu-zip-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("existing.zip");
        std::fs::write(&dest, b"keep this archive").unwrap();

        assert!(write_zip(&dest, &[]).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"keep this archive");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unicode_entry_names_are_marked_as_utf8_in_both_headers() {
        let name = "logs/日本語.log";
        let dest = std::env::temp_dir().join(format!("xiaohu-zip-utf8-{}.zip", std::process::id()));
        let _ = std::fs::remove_file(&dest);
        super::write_zip(&dest, &[(name.to_owned(), Vec::new())]).unwrap();
        let zip = std::fs::read(&dest).unwrap();
        std::fs::remove_file(dest).unwrap();
        let central = 30 + name.len();
        for (flags, filename) in [(6, 30), (central + 8, central + 46)] {
            assert_ne!(u16::from_le_bytes([zip[flags], zip[flags + 1]]) & (1 << 11), 0);
            assert_eq!(&zip[filename..filename + name.len()], name.as_bytes());
        }
    }

    #[test]
    fn same_named_logs_keep_their_source_directories() {
        let root = std::env::temp_dir().join(format!("xiaohu-log-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        for (dir, data) in [(&root, "root"), (&bin, "bin")] {
            std::fs::create_dir_all(dir.join("logs")).unwrap();
            std::fs::write(dir.join("logs/play.log"), data).unwrap();
        }
        let mut entries = Vec::new();
        let mut seen = std::collections::HashSet::new();
        super::add_logs(&mut entries, &mut seen, None, &root, &bin);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            entries,
            [
                ("logs/play.log".into(), b"root".to_vec()),
                ("bin/logs/play.log".into(), b"bin".to_vec()),
            ]
        );
    }
}
