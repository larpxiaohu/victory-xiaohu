//! `xiaohu zip-logs`: bundles the latest Xiaohu v3.0 logs and settings into a
//! single `.zip` with the Windows username stripped out for safe bug reporting.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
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

/// Writes a standard uncompressed (Store) ZIP file containing `(name, bytes)` entries.
fn write_zip(dest: &Path, entries: &[(String, Vec<u8>)]) -> Result<()> {
    let mut f = File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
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
        local.extend_from_slice(&0u16.to_le_bytes()); // flags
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
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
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

pub fn run() -> Result<()> {
    let exe = std::env::current_exe().context("locating Xiaohu executable")?;
    let bin_dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let root = bin_dir.parent().unwrap_or(bin_dir);
    let cfg = xiaohu_core::Config::load().ok();

    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add_file = |zip_name: String, path: &Path| {
        if !seen.insert(zip_name.to_ascii_lowercase()) {
            return;
        }
        if let Ok(text) = fs::read_to_string(path) {
            let clean = sanitize_text(&text);
            entries.push((zip_name, clean.into_bytes()));
        }
    };

    // 1. Xiaohu v3.0 logs (%LOCALAPPDATA%\victory\logs\*.log) plus portable logs\*.log
    let mut log_dirs: Vec<PathBuf> = Vec::new();
    if let Some(ref c) = cfg {
        log_dirs.push(c.logs_dir.clone());
    }
    log_dirs.push(root.join("logs"));
    log_dirs.push(bin_dir.join("logs"));

    for dir in &log_dirs {
        if let Ok(rd) = fs::read_dir(dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_file()
                    && p.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("log"))
                    && let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned())
                {
                    add_file(format!("logs/{name}"), &p);
                }
            }
        }
    }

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
    let zip_path = out_dir.join(format!("xiaohu-v3-logs-{stamp}.zip"));
    write_zip(&zip_path, &entries)?;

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
