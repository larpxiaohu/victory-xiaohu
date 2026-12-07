//! `xiaohu preload` and `xiaohu shader-key`: standalone offline pipeline
//! preloading, launcher cache-status reporting, and automatic `preloaded-keys.txt`
//! stamping once in-game shader warmup completes.
//!
//! Uses stock `xiaohu_gpu::pipeline` host creation and blob caching without
//! altering any runtime shader translation or pipeline compilation behavior.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

/// Resolves the cache root directory (`XIAOHU_CACHE_DIR` / `VICTORY_CACHE_DIR`
/// / `Config::load().cache_dir`).
fn resolve_cache_dir() -> Result<PathBuf> {
    for var in ["XIAOHU_CACHE_DIR", "VICTORY_CACHE_DIR"] {
        if let Some(v) = std::env::var_os(var).filter(|s| !s.is_empty()) {
            return Ok(PathBuf::from(v));
        }
    }
    Ok(xiaohu_core::Config::load()?.cache_dir)
}

/// Parses `XIAOHU_*` / `VICTORY_*` key-value lines from a settings file.
fn read_settings_kv(path: &Path) -> BTreeMap<String, String> {
    let mut kv = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(path) {
        for raw in text.lines() {
            let line = raw.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim();
                if key.starts_with("XIAOHU_") || key.starts_with("VICTORY_") {
                    kv.insert(key.to_owned(), v.trim().to_owned());
                }
            }
        }
    }
    kv
}

/// Computes the deterministic 64-hex BLAKE3 fingerprint of the shader translator
/// sources, version, active replacement shaders (`shader-replace/`), and
/// normalized shader switches (reading only `settings_file` when `Some` so GUI
/// and launcher env produce identical hashes).
pub fn compute_shader_key(settings_file: Option<&Path>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"xiaohu-v3-shader-key-v2\n");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\n");

    for src in xiaohu_shader::sources() {
        hasher.update(src.as_bytes());
        hasher.update(b"\0");
    }

    let file_kv = settings_file.map(read_settings_kv);
    let get = |key: &str| -> Option<String> {
        if let Some(ref kv) = file_kv {
            kv.get(key).cloned()
        } else {
            std::env::var(key).ok().map(|v| v.trim().to_owned())
        }
    };
    let bool_on = |x_key: &str, v_key: &str, default_on: bool| -> &'static str {
        let raw = get(x_key)
            .filter(|s| !s.is_empty())
            .or_else(|| get(v_key).filter(|s| !s.is_empty()));
        let on = match raw.as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => default_on,
        };
        if on { "1" } else { "0" }
    };

    // Normalized boolean switches so unset and explicit default ("0" or "1")
    // produce the exact same cache key.
    let hw_rt_val = bool_on("XIAOHU_HW_RT", "VICTORY_HW_RT", false);
    let norm: &[(&str, &str)] = &[
        ("hw_rt", hw_rt_val),
        ("hw_rt_lift", bool_on("XIAOHU_HW_RT_LIFT", "VICTORY_HW_RT_LIFT", true)),
        ("hwrt_min_t", bool_on("XIAOHU_HWRT_MIN_T", "VICTORY_HWRT_MIN_T", true)),
        ("bvh_miss", bool_on("XIAOHU_BVH_MISS", "VICTORY_BVH_MISS", true)),
        (
            "amd_glass_prepass",
            bool_on("XIAOHU_AMD_GLASS_PREPASS", "VICTORY_AMD_GLASS_PREPASS", false),
        ),
    ];
    for &(name, val) in norm {
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        hasher.update(val.as_bytes());
        hasher.update(b"\n");
    }

    let extra_switches: &[&str] = &[
        "XIAOHU_LEAVE_OUT",
        "VICTORY_LEAVE_OUT",
        "XIAOHU_SKIP_PIPELINES",
        "VICTORY_SKIP_PIPELINES",
        // Not here: XIAOHU_NVIDIA_SHADOW_REPLACE / XIAOHU_FORCE_191ECAED. Every name of this list is
        // hashed even when unset, so a new name changes the key on every PC and the launcher would
        // say "shaders changed" to everyone after an update. Which build of that replacement is used
        // already reaches the key through the replacement digest below.
    ];
    let normalized_skip: &[&str] = &[
        "XIAOHU_HW_RT",
        "XIAOHU_HW_RT_LIFT",
        "XIAOHU_HWRT_MIN_T",
        "XIAOHU_BVH_MISS",
    ];

    for &sw in xiaohu_shader::SWITCHES.iter().chain(extra_switches.iter()) {
        if normalized_skip.contains(&sw) {
            continue;
        }
        hasher.update(sw.as_bytes());
        hasher.update(b"=");
        if let Some(v) = get(sw) {
            hasher.update(v.as_bytes());
        }
        hasher.update(b"\n");
    }

    // Mix active `shader-replace/` contents (`.dxil`, `.views`, `.interface`)
    // so any replacement shader update invalidates `shader-key` and
    // `preloaded-keys.txt` on the very first launch.
    let _ = xiaohu_hle::modules::d3d12x::shader_replace::open();
    let replace_digest = if settings_file.is_some() {
        xiaohu_hle::modules::d3d12x::shader_replace::digest_for_hw_rt(hw_rt_val == "1")
    } else {
        xiaohu_hle::modules::d3d12x::shader_replace::digest()
    };
    hasher.update(b"shader_replace=");
    hasher.update(&replace_digest);
    hasher.update(b"\n");

    hasher.finalize().to_hex().to_string()
}

/// Appends a 64-hex lowercase key to `<pipelines_dir>/preloaded-keys.txt` if
/// not already recorded.
pub fn append_preloaded_key(pipelines_dir: &Path, key: &str) -> Result<()> {
    let low = key.trim().to_ascii_lowercase();
    if low.len() != 64 || !low.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(());
    }
    std::fs::create_dir_all(pipelines_dir)?;
    let path = pipelines_dir.join("preloaded-keys.txt");
    let mut keys: Vec<String> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        for raw in text.lines() {
            let t = raw.trim().trim_start_matches('\u{feff}').to_ascii_lowercase();
            if t.len() == 64
                && t.bytes().all(|b| b.is_ascii_hexdigit())
                && !keys.iter().any(|k| k == &t)
            {
                keys.push(t);
            }
        }
    }
    if keys.iter().any(|k| k == &low) {
        return Ok(());
    }
    keys.push(low);
    let mut body = keys.join("\r\n");
    body.push_str("\r\n");
    let tmp = pipelines_dir.join("preloaded-keys.txt.tmp");
    std::fs::write(&tmp, body.as_bytes())?;
    let _ = std::fs::rename(&tmp, &path).or_else(|_| std::fs::write(&path, body.as_bytes()));
    let _ = std::fs::remove_file(&tmp);
    Ok(())
}

/// Spawns a lightweight background thread during `run --execute` that stamps
/// `preloaded-keys.txt` the moment in-game startup shader warmup completes
/// (`holding_input()` transitions `true -> false`), so the launcher shows
/// `UP TO DATE` even if the user closes the window with X or crashes later.
pub fn spawn_auto_stamp_after_warmup(cache_dir: PathBuf) {
    let settings_file = std::env::var_os("VICTORY_MENU_FILE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    // Guard against stamping an RT-ON key during an RT-OFF run (e.g. PLAY_16GB
    // overriding a saved VICTORY_HW_RT=1 in victory-settings.txt).
    let file_rt_on = settings_file
        .as_deref()
        .map(read_settings_kv)
        .is_some_and(|kv| {
            kv.get("XIAOHU_HW_RT").map(String::as_str) == Some("1")
                || kv.get("VICTORY_HW_RT").map(String::as_str) == Some("1")
        });
    let runtime_rt_on = std::env::var("XIAOHU_HW_RT").as_deref() == Ok("1")
        || std::env::var("VICTORY_HW_RT").as_deref() == Ok("1");
    if file_rt_on != runtime_rt_on {
        return;
    }

    let key = compute_shader_key(settings_file.as_deref());
    let pipelines_dir = cache_dir.join("pipelines");

    let _ = std::thread::Builder::new()
        .name("xiaohu-shader-stamp".into())
        .spawn(move || {
            // Wait up to 5 minutes for startup pipeline warmup to begin.
            let mut saw_hold = false;
            for _ in 0..1200 {
                if xiaohu_hle::modules::d3d12x::holding_input() {
                    saw_hold = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            if !saw_hold {
                return;
            }
            // Wait until startup pipeline warmup finishes and input unlocks.
            while xiaohu_hle::modules::d3d12x::holding_input() {
                std::thread::sleep(Duration::from_millis(250));
            }
            if let Err(e) = append_preloaded_key(&pipelines_dir, &key) {
                tracing::warn!(error = %e, "shaders: could not auto-stamp preloaded-keys.txt");
            } else {
                tracing::info!(
                    hash = &key[..8],
                    "shaders: auto-stamped preloaded-keys.txt after in-game warmup"
                );
            }
        });
}

/// Runs `xiaohu preload`: compiles any missing cached D3D12 pipeline blobs from
/// `created-pipelines.bin` + `created-shaders.bin` using stock `HostPipeline`.
pub fn run(jobs: Option<usize>, again: bool, used: bool, all: bool) -> Result<()> {
    let cache_dir = resolve_cache_dir()?;
    let shaders_dir = cache_dir.join("shaders");
    let env_pipes = std::env::var_os("XIAOHU_PIPELINE_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("VICTORY_PIPELINE_CACHE_DIR"));
    let pipelines_dir = if let Some((dir, _)) =
        xiaohu_core::config::pipelines_override(env_pipes.as_deref(), None)
    {
        xiaohu_core::config::cache_dir_at(&dir).unwrap_or_else(|e| {
            tracing::warn!(
                "pipeline cache: {} cannot be used ({e:#}); the cache's pipelines folder is used",
                dir.display()
            );
            cache_dir.join("pipelines")
        })
    } else {
        cache_dir.join("pipelines")
    };
    let listed_file = pipelines_dir.join("created-pipelines.bin");

    let used_only = if all {
        false
    } else if used {
        true
    } else {
        std::env::var("VICTORY_PRELOAD_USED")
            .or_else(|_| std::env::var("XIAOHU_PRELOAD_USED"))
            .ok()
            .is_some_and(|v| v.trim() == "1")
    };

    #[cfg(windows)]
    {
        let own = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "victory.exe".to_owned());
        if let Some(heap_mb) = crate::nvprofile::query_heap_mb(&own)
            && heap_mb.is_none_or(|mb| mb <= 512)
        {
            let mb = heap_mb.unwrap_or(512);
            tracing::info!(
                heap_mb = mb,
                "preload: NVIDIA shader heap is <= 512 MiB; consider `victory.exe nv-profile --mb 2048` (or Fix-NVIDIA-ShaderHeap.cmd)"
            );
            println!(
                "[preload] Advisory: NVIDIA shader heap is {mb} MiB (<= 512 MiB default); run `victory.exe nv-profile --mb 2048` (or Fix-NVIDIA-ShaderHeap.cmd) for smoother compilation and stability."
            );
        }
    }

    xiaohu_hle::modules::d3d12x::use_shader_cache(shaders_dir, pipelines_dir.clone());
    xiaohu_hle::modules::d3d12x::shader_replace::open().map_err(anyhow::Error::msg)?;

    if !listed_file.is_file() {
        println!(
            "No pipeline list found yet ({}).",
            listed_file.display()
        );
        println!(
            "Launch the game once to the main menu so Xiaohu v3.0 can record the title's pipelines, then Preload Shaders can warm or rebuild them anytime."
        );
        return Ok(());
    }

    xiaohu_loader::report_crashes();
    xiaohu_hle::modules::kernel::report_host_aborts();

    let report = xiaohu_hle::modules::d3d12x::preload_pipelines(
        xiaohu_hle::modules::d3d12x::PreloadOptions {
            jobs,
            force: again,
            used_only,
        },
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    if report.total == 0 {
        println!(
            "Pipeline list {} had 0 entries to preload. Launch the game once to populate it.",
            listed_file.display()
        );
        return Ok(());
    }

    println!(
        "Preload complete in {:.1}s: {} total ({} cached, {} compiled, {} failed).",
        report.elapsed_s, report.total, report.cached, report.compiled, report.failed
    );
    if report.compiled == 0 && report.cached > 0 && !again {
        println!(
            "All listed pipelines are already cached on disk (pass --again after a GPU driver update to re-verify blobs)."
        );
    }

    let settings_file = std::env::var_os("VICTORY_MENU_FILE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let key = compute_shader_key(settings_file.as_deref());
    let _ = append_preloaded_key(&pipelines_dir, &key);
    Ok(())
}

/// Runs `xiaohu shader-key`: prints the deterministic 64-hex BLAKE3 fingerprint
/// of the shader translator sources, version, and normalized shader switches.
/// With `--probe-cache`, also reports v3.0 cache state.
pub fn shader_key(settings_file: Option<&Path>, probe_cache: bool) -> Result<()> {
    let hash = compute_shader_key(settings_file);
    println!("{hash}");

    if probe_cache
        && let Ok(cache_dir) = resolve_cache_dir()
    {
        let pipelines_dir = cache_dir.join("pipelines");
        let v3_listed = usize::from(pipelines_dir.join("created-pipelines.bin").is_file());
        let v3_blobs = xiaohu_hle::modules::d3d12x::count_blobs_in_cache(&pipelines_dir);
        let legacy_hits = v3_blobs;
        println!("v3_listed={v3_listed}");
        println!("v3_blobs={v3_blobs}");
        println!("legacy_hits={legacy_hits}");
    }

    Ok(())
}
