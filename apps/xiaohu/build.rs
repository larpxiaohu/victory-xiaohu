//! Exports the two data symbols the D3D12 loader reads to pick the Agility
//! SDK's runtime (`src/agility.rs`), and compiles the replacement shaders
//! (`shaders/replace/`) into `target/shader-replace/` using `dxc` (with
//! `-Qstrip_reflect` and defensive `-Qstrip_debug`). Reruns when any shader
//! source/include/sidecar, the resolved `dxc` binary (resolved via `DXC`,
//! Windows Kits, or `PATH`/`PATHEXT` in `build_support/dxc_path.rs`), or the
//! output folder changes, and rebuilds outputs older than the source,
//! includes, or `dxc`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

#[path = "build_support/shader_sources.rs"]
mod shader_sources;
#[path = "build_support/dxc_path.rs"]
mod dxc_path;
use shader_sources::source_files;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        // Windows reads `D3D12SDKVersion` when `d3d12.dll` is loaded: on
        // its first use, after `agility::choose` set it in `main`.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
    replacements();
}

/// A replacement's stage names and dxc's target profiles.
const STAGES: [(&str, &str); 4] = [
    ("compute", "cs_6_6"),
    ("pixel", "ps_6_6"),
    ("vertex", "vs_6_6"),
    ("mesh", "ms_6_6"),
];

/// The target profile of a file named `<16 hex>.<stage>` (without its
/// extension); `None` for any other name.
fn profile(name: &str) -> Option<&'static str> {
    let (hash, stage) = name.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    STAGES.iter().find(|(s, _)| *s == stage).map(|(_, p)| *p)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Walks `dir` for the shaders' inputs: a rerun line for every file the
/// compile reads (sources, includes, and the `.views`/`.interface` copies),
/// and the newest include's modification time, since every `.hlsl` output
/// depends on any include.
fn shader_inputs(dir: &Path, newest: &mut Option<SystemTime>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            shader_inputs(&path, newest);
            continue;
        }
        let Some(kind) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !matches!(kind, "hlsl" | "hlsli" | "h" | "views" | "interface") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        if matches!(kind, "hlsli" | "h") {
            *newest = (*newest).max(modified(&path));
        }
    }
}

/// The compiler: a file's path wherever one can be told, so that it is
/// watched (`replacements`) and the file watched is the file run.
fn dxc() -> PathBuf {
    let named = std::env::var_os("DXC").filter(|d| !d.is_empty());
    if let Some(named) = &named
        && !dxc_path::is_bare(named)
    {
        return named.into();
    }
    if cfg!(windows) && named.is_none() {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return newest;
        }
    }
    // A bare name (`DXC=dxc`, or no `DXC` and no Windows Kits) is looked for
    // on the path here, not left to the system when dxc is started: cargo
    // watches files, so only a file found now can be watched, and a path
    // that changes gives another one.
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=PATHEXT");
    let name = named.unwrap_or_else(|| "dxc".into());
    let path = std::env::var_os("PATH").unwrap_or_default();
    let pathext = cfg!(windows).then(|| std::env::var("PATHEXT").unwrap_or_default());
    dxc_path::on_path(&name, &path, pathext.as_deref(), Path::is_file).unwrap_or_else(|| name.into())
}

/// One file compiled; written beside the output and renamed, so a reader
/// never sees half a file, and on failure the old output stays.
fn compile(
    dxc: &Path,
    from: &Path,
    to: &Path,
    profile: &str,
    opt_flag: &str,
    heap_size: Option<u32>,
    rt_counters: bool,
) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let mut command = Command::new(dxc);
    command.args([
        "-nologo",
        "-T",
        profile,
        "-E",
        "main",
        "-HV",
        "2021",
        opt_flag,
        "-Qstrip_reflect",
        "-Qstrip_debug",
    ]);
    if let Some(size) = heap_size {
        // No -validator-version pin: Windows SDK dxc (1.8) rejects 1.9, and
        // the DXIL it emits matches every existing replacement shader.
        command.arg(format!("-DXIAOHU_VIEW_HEAP_SIZE={size}u"));
    }
    if rt_counters {
        command.arg("-DXIAOHU_RT_COUNTERS=1");
    }
    let run = command
        .arg(from)
        .arg("-Fo")
        .arg(&part)
        .output()
        .map_err(|e| {
            format!(
                "dxc ({}) did not start: {e}; set DXC or install the Windows SDK",
                dxc.display()
            )
        })?;
    if !run.status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(format!(
            "{}:\n{}",
            from.display(),
            String::from_utf8_lossy(&run.stderr)
        ));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

/// How many dxc runs go at once. Large sources need no serial pass: dxc peaks
/// near 260 MB on the largest (3 MiB) source and near 110 MB on
/// `191ecaed66eea3b1`, so the default four workers stay near 1 GB. (#249 is the
/// driver's compiler at runtime, not dxc.)
fn parallel_jobs() -> usize {
    if let Ok(val) = std::env::var("XIAOHU_DXC_JOBS").or_else(|_| std::env::var("VICTORY_DXC_JOBS"))
        && let Ok(n) = val.trim().parse::<usize>()
    {
        return n.clamp(1, 16);
    }
    std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

fn replacements() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let nvidia_small_sources = sources.join("nvidia-small");
    let out = repo.join("target").join("shader-replace");
    let nvidia_od_out = out.join("nvidia-od");
    let nvidia_small_out = out.join("nvidia-small");
    let rt_counters_out = out.join("rt-counters");
    let wide_out = out.join("heap-2097152");
    let wide_nvidia_od_out = wide_out.join("nvidia-od");
    let wide_nvidia_small_out = wide_out.join("nvidia-small");
    let wide_rt_counters_out = wide_out.join("rt-counters");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", nvidia_small_sources.display());
    println!("cargo:rerun-if-changed={}", out.display());
    println!("cargo:rerun-if-changed={}", nvidia_od_out.display());
    println!("cargo:rerun-if-changed={}", nvidia_small_out.display());
    println!("cargo:rerun-if-changed={}", rt_counters_out.display());
    println!("cargo:rerun-if-changed={}", wide_out.display());
    println!("cargo:rerun-if-changed={}", wide_nvidia_od_out.display());
    println!("cargo:rerun-if-changed={}", wide_nvidia_small_out.display());
    println!("cargo:rerun-if-changed={}", wide_rt_counters_out.display());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=XIAOHU_DXC_JOBS");
    println!("cargo:rerun-if-env-changed=VICTORY_DXC_JOBS");
    // The compiler is an input too: a newer dxc can emit different DXIL, and
    // an output kept from the old one would never be rebuilt. The compiler's
    // file is watched (`dxc` finds the one a bare name has on the path, and
    // watches `PATH` then); `DXC` itself is watched above. One that is no
    // file cannot be watched: say so, since its outputs are not rebuilt when
    // it is replaced.
    let compiler = dxc();
    if compiler.is_file() {
        println!("cargo:rerun-if-changed={}", compiler.display());
    } else {
        println!(
            "cargo:warning=dxc ({}) is not a file found by DXC, the Windows Kits or PATH: the compiler is not \
             cache-tracked, so replacing it does not rebuild target/shader-replace; name its file in DXC",
            compiler.display()
        );
    }
    let mut files = source_files(&sources).unwrap_or_else(|e| {
        panic!(
            "{e}; include `shaders/replace` (also in sparse checkouts); refusing incomplete build"
        )
    });
    // `source_files` lists one directory: an unexpected subdirectory under it
    // would be skipped without a word, so refuse any other than `nvidia-small`.
    for path in &files {
        if path.is_dir() && path != &nvidia_small_sources {
            panic!(
                "{}: unexpected subdirectories under shaders/replace are not compiled; move its files up",
                path.display()
            );
        }
    }
    files.sort();
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    let mut include = None;
    shader_inputs(&shaders, &mut include);
    // The compiler is an input like an include: an output older than the
    // compiler is rebuilt, so a dxc update does not keep stale DXIL.
    if compiler.is_file() {
        include = include.max(modified(&compiler));
    }
    let mut failed: Vec<String> = Vec::new();
    let mut jobs: Vec<(PathBuf, PathBuf, &'static str, &'static str, Option<u32>, bool)> = Vec::new();
    for path in &files {
        let (Some(name), Some(kind)) = (
            path.file_stem().and_then(|s| s.to_str()),
            path.extension().and_then(|e| e.to_str()),
        ) else {
            continue;
        };
        if !matches!(kind, "hlsl" | "views" | "interface") {
            continue;
        }
        let Some(profile) = profile(name) else {
            failed.push(format!(
                "{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.{kind}",
                path.display()
            ));
            continue;
        };
        let from = modified(path);
        if kind != "hlsl" {
            // A `.views`/`.interface` is data for the `.hlsl` of the same
            // name (the stem): one without it would be copied for nothing.
            let source = sources.join(format!("{name}.hlsl"));
            if !source.is_file() {
                failed.push(format!(
                    "{}: no source named {}",
                    path.display(),
                    source.display()
                ));
                continue;
            }
            let to = out.join(format!("{name}.{kind}"));
            if modified(&to) < from
                && let Err(e) = std::fs::copy(path, &to)
            {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let uses_layout = source.lines().any(|line| {
            line.trim_start().starts_with("#include") && line.contains("view_heap_layout.hlsli")
        });
        let has_rt_counters = source.contains("XIAOHU_RT_COUNTERS");
        let mut variants: Vec<(PathBuf, &'static str, Option<u32>, bool)> =
            vec![(out.clone(), "-O3", uses_layout.then_some(1_000_000), false)];
        if name == "191ecaed66eea3b1.compute" {
            variants.push((nvidia_od_out.clone(), "-Od", uses_layout.then_some(1_000_000), false));
        }
        if has_rt_counters {
            variants.push((rt_counters_out.clone(), "-O3", uses_layout.then_some(1_000_000), true));
        }
        if uses_layout {
            variants.push((wide_out.clone(), "-O3", Some(2_097_152), false));
            if name == "191ecaed66eea3b1.compute" {
                variants.push((wide_nvidia_od_out.clone(), "-Od", Some(2_097_152), false));
            }
            if has_rt_counters {
                variants.push((wide_rt_counters_out.clone(), "-O3", Some(2_097_152), true));
            }
        }
        for (dir, opt_flag, heap_size, rt_counters) in variants {
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let to = dir.join(format!("{name}.dxil"));
            if modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
                continue;
            }
            jobs.push((path.clone(), to, profile, opt_flag, heap_size, rt_counters));
        }
    }
    // Optional reduced-size `-O3` sidecars in `shaders/replace/nvidia-small/`
    // -> `target/shader-replace/nvidia-small/<name>.dxil` (and wide heap variant).
    if let Ok(small_entries) = std::fs::read_dir(&nvidia_small_sources) {
        let mut small_files: Vec<PathBuf> = small_entries.flatten().map(|e| e.path()).collect();
        small_files.sort();
        for path in small_files {
            let (Some(name), Some(kind)) = (
                path.file_stem().and_then(|s| s.to_str()),
                path.extension().and_then(|e| e.to_str()),
            ) else {
                continue;
            };
            if kind != "hlsl" {
                continue;
            }
            let Some(profile) = profile(name) else {
                failed.push(format!(
                    "{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.hlsl",
                    path.display()
                ));
                continue;
            };
            let from = modified(&path);
            let source = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let uses_layout = source
                .lines()
                .any(|line| matches!(line.trim(), "#include \"../view_heap_layout.hlsli\"" | "#include \"view_heap_layout.hlsli\""));
            let mut variants: Vec<(PathBuf, &'static str, Option<u32>, bool)> =
                vec![(nvidia_small_out.clone(), "-O3", uses_layout.then_some(1_000_000), false)];
            if uses_layout {
                variants.push((wide_nvidia_small_out.clone(), "-O3", Some(2_097_152), false));
            }
            for (dir, opt_flag, heap_size, rt_counters) in variants {
                std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
                let to = dir.join(format!("{name}.dxil"));
                if modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
                    continue;
                }
                jobs.push((path.clone(), to, profile, opt_flag, heap_size, rt_counters));
            }
        }
    }
    if !jobs.is_empty() {
        // Every job runs in the pool (see `parallel_jobs`), largest first, so
        // the longest compiles never start last and run alone.
        jobs.sort_by_cached_key(|(from, ..)| std::cmp::Reverse(std::fs::metadata(from).map_or(0, |m| m.len())));
        let workers = parallel_jobs().min(jobs.len());
        let next = AtomicUsize::new(0);
        let compile_failed = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some((from, to, profile, opt_flag, heap_size, rt_counters)) = jobs.get(index) else {
                            break;
                        };
                        if let Err(e) = compile(&compiler, from, to, profile, opt_flag, *heap_size, *rt_counters) {
                            compile_failed.lock().unwrap().push((index, e));
                        }
                    }
                });
            }
        });
        let mut compile_failed = compile_failed.into_inner().unwrap();
        compile_failed.sort_by_key(|(index, _)| *index);
        failed.extend(compile_failed.into_iter().map(|(_, e)| e));
    }

    assert!(
        failed.is_empty(),
        "replacement shaders:\n{}",
        failed.join("\n")
    );
}
