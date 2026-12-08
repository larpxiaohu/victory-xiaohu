//! Guard integration test: asserts that no file under the user's REAL
//! `%LOCALAPPDATA%\victory` directory (resolved strictly from `USERPROFILE`,
//! ignoring redirected `LOCALAPPDATA`, `VICTORY_HOME`, `XIAOHU_HOME`, and
//! `VICTORY_MENU_FILE`) changed its last-write time during the `cargo test` run.
//!
//! Strictly READ-ONLY against the real user profile: only reads directory
//! listings and file metadata timestamps, never opens or writes any file there.

use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

#[cfg(windows)]
fn filetime_to_u64(ft: windows_sys::Win32::Foundation::FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

#[cfg(windows)]
fn process_creation_filetime(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;

    if pid == std::process::id() {
        // SAFETY: current process pseudo-handle and valid out pointers.
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        return (ok != 0).then(|| filetime_to_u64(creation));
    }

    // SAFETY: read-only limited-information handle for querying creation time.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: valid handle and out pointers.
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    // SAFETY: balanced close.
    unsafe { CloseHandle(handle) };
    (ok != 0).then(|| filetime_to_u64(creation))
}

#[cfg(windows)]
fn test_run_start_filetime() -> u64 {
    use std::collections::HashMap;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let own_pid = std::process::id();
    let own_start = process_creation_filetime(own_pid).unwrap_or(0);

    // Walk up the parent process chain to find the outermost `cargo.exe` that
    // launched this test run, so writes made by earlier test binaries in the
    // same `cargo test --workspace` invocation are caught too.
    // SAFETY: read-only process snapshot.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return own_start;
    }
    let mut parents: HashMap<u32, (u32, String)> = HashMap::new();
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: properly sized PROCESSENTRY32W.
    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_ascii_lowercase();
            parents.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
            // SAFETY: valid snapshot and entry.
            if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                break;
            }
        }
    }
    // SAFETY: balanced close.
    unsafe { CloseHandle(snap) };

    let mut cur = own_pid;
    let mut best_cargo_start: Option<u64> = None;
    for _ in 0..16 {
        let Some(&(ppid, _)) = parents.get(&cur) else {
            break;
        };
        if ppid == 0 || ppid == cur {
            break;
        }
        if let Some((_, pname)) = parents.get(&ppid)
            && pname == "cargo.exe"
            && let Some(ft) = process_creation_filetime(ppid)
            && (own_start == 0 || ft <= own_start)
        {
            best_cargo_start = Some(ft);
        }
        cur = ppid;
    }

    best_cargo_start.unwrap_or(own_start)
}

#[cfg(windows)]
fn collect_modified_since(root: &Path, since_filetime: u64, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_modified_since(&path, since_filetime, out);
        } else if meta.is_file() {
            let mtime = meta.last_write_time();
            if mtime >= since_filetime {
                out.push((path, mtime));
            }
        }
    }
}

#[cfg(windows)]
#[test]
fn real_user_profile_victory_dir_was_not_modified_during_test_run() {
    let Some(real_dir) = xiaohu_core::test_home::real_user_victory_dir() else {
        return;
    };
    if !real_dir.is_dir() {
        return;
    }
    let run_start = test_run_start_filetime();
    assert!(run_start > 0, "could not read test run start FILETIME");

    let mut touched = Vec::new();
    collect_modified_since(&real_dir, run_start, &mut touched);

    assert!(
        touched.is_empty(),
        "one or more files under the real user profile ({}) were modified during the test run \
         (run_start_filetime={run_start}):\n{}",
        real_dir.display(),
        touched
            .iter()
            .map(|(p, ft)| format!("  - {} (last_write_time={ft})", p.display()))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[cfg(windows)]
#[test]
fn real_profile_guard_detects_a_write_in_temp_dir() {
    let run_start = test_run_start_filetime();
    assert!(run_start > 0);
    let home = xiaohu_core::test_home::TestHome::new("guard-self-check");
    let marker = home.victory_settings();
    std::fs::write(&marker, "VICTORY_GUARD_TEST=1\r\n").expect("write temp marker");

    let mut touched = Vec::new();
    collect_modified_since(home.path(), run_start, &mut touched);
    assert!(
        touched.iter().any(|(p, _)| p == &marker),
        "guard detector must flag a file written during this test run (found: {touched:?})"
    );
}
