//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator
//! that translated it (the BLAKE3 of its sources and settings, [`build`]),
//! and by the rules by hash that apply to the container's program
//! (`xiaohu_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, one that did not change keeps its translations
//! through a rebuild, and a rule by hash edited, added or removed translates
//! again only the programs it applies to. Entries go through
//! `xiaohu-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

mod reuse;
pub use reuse::reuse_preload_entries;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use xiaohu_pipeline::{Cache, CacheKey};
use xiaohu_shader::emit::{HostShader, StaticSampler, UserData};
use xiaohu_shader::resource::RootIndexedView;
use xiaohu_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static PENDING_WRITES: AtomicU64 = AtomicU64::new(0);

/// Number of background writer shards for translated shader cache files.
const SHADER_WRITER_SHARDS: usize = 4;

struct WriteJob {
    cache: Cache,
    key: CacheKey,
    bytes: Vec<u8>,
}

/// Scales the per-shard translated shader writer channel bound by host
/// physical RAM: `64` on `<20 GiB` hosts, `256` otherwise.
fn resolve_shader_writer_channel_bound(total_phys: Option<u64>) -> usize {
    match total_phys {
        Some(total) if total > 0 && total < (20 << 30) => 64,
        _ => 256,
    }
}

fn shader_writers() -> &'static [Option<Mutex<SyncSender<WriteJob>>>; SHADER_WRITER_SHARDS] {
    static WRITERS: OnceLock<[Option<Mutex<SyncSender<WriteJob>>>; SHADER_WRITER_SHARDS]> =
        OnceLock::new();
    WRITERS.get_or_init(|| {
        let bound = resolve_shader_writer_channel_bound(
            crate::pipeline::host_memory_status().map(|(total, _, _)| total),
        );
        std::array::from_fn(|shard| {
            // Bounded queue prevents unbounded RAM buildup during cold preloads.
            let (tx, rx) = sync_channel::<WriteJob>(bound);
            let spawned = std::thread::Builder::new()
                .name(format!("xiaohu-shader-cache-{shard}"))
                .spawn(move || {
                    for job in rx {
                        if let Err(e) = job.cache.write_bytes(&job.key, &job.bytes) {
                            tracing::debug!(error = %e, "shader cache: background write failed");
                        }
                        PENDING_WRITES.fetch_sub(1, Ordering::Relaxed);
                    }
                });
            match spawned {
                Ok(_) => Some(Mutex::new(tx)),
                Err(e) => {
                    tracing::warn!(error = %e, shard, "shader cache: writer thread not started");
                    None
                }
            }
        })
    })
}

fn enqueue_write(cache: &Cache, key: CacheKey, bytes: Vec<u8>) {
    let hex_first = key.to_hex().as_bytes().first().copied().unwrap_or(0) as usize;
    let shard = hex_first % SHADER_WRITER_SHARDS;
    if let Some(sender) = &shader_writers()[shard] {
        PENDING_WRITES.fetch_add(1, Ordering::Relaxed);
        let sent = sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(WriteJob {
                cache: cache.clone(),
                key,
                bytes,
            })
            .is_ok();
        if sent {
            return;
        }
        PENDING_WRITES.fetch_sub(1, Ordering::Relaxed);
    } else if let Err(e) = cache.write_bytes(&key, &bytes) {
        tracing::debug!(error = %e, "shader cache: direct write failed");
    }
}

/// Waits until all queued translated shader cache writes have completed.
pub(crate) fn flush_writer() {
    while PENDING_WRITES.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(10));
    }
}

static PRELOAD_READ_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn preload_reader(dir: PathBuf) {
    PRELOAD_READ_ONLY.store(true, Ordering::Relaxed);
    use_shader_cache(dir);
}

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "shader cache: cannot be opened, every shader is translated afresh"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// Explicit encoding-format version tag hashed into [`build`] instead of
/// `include_str!("shader_cache.rs")` so I/O-only edits to this file never
/// invalidate every cached shader translation on disk.
const SHADER_CACHE_FORMAT_TAG: &[u8] = b"xiaohu-vsh1-format-v2";

/// Normalized boolean helper matching `apps/xiaohu/src/preload.rs` so unset
/// and explicit default values (`"0"` / `"1"`) produce identical shader cache
/// keys instead of triggering spurious full re-translations.
fn normalized_bool(xiaohu: &str, victory: &str, default_on: bool) -> u8 {
    let raw = std::env::var(xiaohu)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var(victory).ok().filter(|s| !s.trim().is_empty()));
    let on = match raw.as_deref().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => default_on,
    };
    u8::from(on)
}

/// Public crate-internal accessor for the deterministic translator build digest
/// (used by the pipeline warm-skip manifest).
pub(crate) fn build_digest() -> &'static [u8; 32] {
    build()
}

/// What identifies this translator: the BLAKE3 of its sources
/// (`xiaohu_shader::sources`: the rules by hash are not among them, each
/// program's key takes its own, [`cached`]), of the entry format tag,
/// and of the translation settings it runs with (the loop limit, the view heap's null slot and the
/// end of the title's slots there, the clean-up passes, and every
/// `XIAOHU_` switch a translation reads, `xiaohu_shader::SWITCHES`).
fn build() -> &'static [u8; 32] {
    static BUILD: OnceLock<[u8; 32]> = OnceLock::new();
    BUILD.get_or_init(|| {
        let limit = xiaohu_shader::emit::loop_limit();
        if limit != xiaohu_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::info!(
                limit,
                "XIAOHU_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut hash = blake3::Hasher::new();
        for source in xiaohu_shader::sources().iter().copied() {
            hash.update(&(source.len() as u64).to_le_bytes());
            hash.update(source.as_bytes());
        }
        hash.update(&(SHADER_CACHE_FORMAT_TAG.len() as u64).to_le_bytes());
        hash.update(SHADER_CACHE_FORMAT_TAG);
        hash.update(&limit.to_le_bytes());
        // So are the view heap's null slot (it differs by host GPU) and the
        // null slot that ends the title's slots there (it follows from the
        // host's own regions, `descriptor/host.rs`): a translation cached
        // with another clamp must not be served.
        crate::descriptor::host::probe_view_limit();
        hash.update(&xiaohu_shader::emit::view_heap_limit().to_le_bytes());
        hash.update(&xiaohu_shader::emit::view_title_limit().to_le_bytes());
        // And whether the host runs waves of 32 (wave64 programs are made
        // for them then): known once the host is made, as it is now.
        hash.update(&[u8::from(xiaohu_shader::emit::host_uses_wave32())]);
        hash.update(&xiaohu_shader::emit::host_float_bits().to_le_bytes());
        // And whether graphics stages add the host zero dword to user-data rows
        // (`xiaohu_shader::emit::USER_ZERO`: default on on NVIDIA, overridable via
        // `XIAOHU_NVIDIA_USER_ZERO` / `VICTORY_NVIDIA_USER_ZERO`).
        hash.update(&[u8::from(xiaohu_shader::emit::nvidia_user_zero())]);
        // Normalized boolean switches so unset and explicit defaults share entries.
        let norm: &[(&str, u8)] = &[
            ("hw_rt", u8::from(xiaohu_shader::emit::hw_rt())),
            ("hw_rt_lift", normalized_bool("XIAOHU_HW_RT_LIFT", "VICTORY_HW_RT_LIFT", true)),
            ("hwrt_min_t", normalized_bool("XIAOHU_HWRT_MIN_T", "VICTORY_HWRT_MIN_T", true)),
            ("bvh_miss", normalized_bool("XIAOHU_BVH_MISS", "VICTORY_BVH_MISS", true)),
            (
                "amd_heap_index_split",
                u8::from(xiaohu_shader::emit::amd_heap_index_split()),
            ),
            (
                "amd_heap_first_lane",
                u8::from(xiaohu_shader::emit::amd_heap_first_lane()),
            ),
            (
                "amd_coherent_views",
                u8::from(xiaohu_shader::emit::amd_coherent_views()),
            ),
            (
                "amd_bvh_fences",
                u8::from(xiaohu_shader::emit::amd_bvh_fences()),
            ),
            (
                "amd_wave32_fallback",
                u8::from(xiaohu_shader::emit::amd_wave32_fallback()),
            ),
            (
                "amd_wave32_lane_mask",
                u8::from(xiaohu_shader::emit::amd_wave32_lane_mask()),
            ),
            (
                "amd_loop_exit",
                u8::from(xiaohu_shader::emit::amd_loop_exit()),
            ),
            (
                "amd_join_edges",
                u8::from(xiaohu_shader::emit::amd_join_edges()),
            ),
            (
                "shader_cfg_simplify",
                u8::from(xiaohu_shader::emit::shader_cfg_simplify()),
            ),
            (
                "shader_float_bitcast_opt",
                u8::from(xiaohu_shader::emit::shader_float_bitcast_opt()),
            ),
        ];
        for &(name, val) in norm {
            hash.update(name.as_bytes());
            hash.update(b"=");
            hash.update(&[val, 0]);
        }
        if let Some(nlq) = xiaohu_shader::emit::amd_no_live_quads_key() {
            hash.update(b"amd_no_live_quads=");
            hash.update(nlq.as_bytes());
            hash.update(&[0]);
        }
        // Forms for an Intel card under Windows (`xiaohu_shader::emit::intel_forms`):
        // nothing hashed when none is on, so the keys of other hosts stay unchanged.
        let intel_forms = xiaohu_shader::emit::intel_forms();
        if intel_forms != 0 {
            hash.update(b"INTEL_FORMS=");
            hash.update(&[intel_forms, 0]);
        }
        if let Some(scope) = xiaohu_shader::emit::table_atomics_scope_key() {
            hash.update(b"TABLE_ATOMICS_SCOPE=");
            hash.update(scope.as_bytes());
            hash.update(&[0]);
        }
        // And whether pixel shaders keep the console's own waterfall loops (Windows AMD RDNA 1;
        // `xiaohu_shader::emit::ps_keep_waterfall_enabled`), separating enabled vs. disabled
        // translations within the same build (even when `XIAOHU_PS_KEEP_WATERFALL` is unset and
        // resolved from the host default). Nothing is hashed when it is off, so other hosts keep
        // their keys; the switch itself is normalized (listed below), its effect hashed here.
        if xiaohu_shader::emit::ps_keep_waterfall_enabled() {
            hash.update(b"ps_keep_waterfall");
        }
        const NORMALIZED_SWITCHES: &[&str] = &[
            "XIAOHU_HW_RT",
            "XIAOHU_HW_RT_LIFT",
            "XIAOHU_HWRT_MIN_T",
            "XIAOHU_BVH_MISS",
            "XIAOHU_AMD_BVH_FENCES",
            "VICTORY_AMD_BVH_FENCES",
            "XIAOHU_AMD_COHERENT_VIEWS",
            "VICTORY_AMD_COHERENT_VIEWS",
            "XIAOHU_AMD_HEAP_FIRST_LANE",
            "VICTORY_AMD_HEAP_FIRST_LANE",
            "XIAOHU_AMD_HEAP_INDEX_SPLIT",
            "VICTORY_AMD_HEAP_INDEX_SPLIT",
            "XIAOHU_AMD_JOIN_EDGES",
            "VICTORY_AMD_JOIN_EDGES",
            "XIAOHU_AMD_LOOP_EXIT",
            "VICTORY_AMD_LOOP_EXIT",
            "XIAOHU_AMD_NO_LIVE_QUADS",
            "VICTORY_AMD_NO_LIVE_QUADS",
            "XIAOHU_AMD_WAVE32_FALLBACK",
            "VICTORY_AMD_WAVE32_FALLBACK",
            "XIAOHU_AMD_WAVE32_LANE_MASK",
            "VICTORY_AMD_WAVE32_LANE_MASK",
            "XIAOHU_NVIDIA_USER_ZERO",
            "VICTORY_NVIDIA_USER_ZERO",
            "XIAOHU_PS_KEEP_WATERFALL",
            "VICTORY_PS_KEEP_WATERFALL",
            "XIAOHU_SHADER_CFG_SIMPLIFY",
            "VICTORY_SHADER_CFG_SIMPLIFY",
            "XIAOHU_SHADER_FLOAT_BITCAST_OPT",
            "VICTORY_SHADER_FLOAT_BITCAST_OPT",
        ];
        // Remaining switches a translation reads.
        for name in xiaohu_shader::SWITCHES {
            if NORMALIZED_SWITCHES.contains(name) {
                continue;
            }
            hash.update(name.as_bytes());
            hash.update(b"=");
            if let Some(value) = std::env::var_os(name) {
                hash.update(value.as_encoded_bytes());
            }
            hash.update(&[0]);
        }
        // And which clean-up passes ran over the translated code.
        hash.update(&xiaohu_shader::emit::shader_opt().to_le_bytes());
        *hash.finalize().as_bytes()
    })
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| xiaohu_shader::emit::translate(c).map_err(|e| e.to_string());
    // Reflect the live thread-local `hw_rt_lift()` state in the per-call cache id
    // (because `build()` hashes the startup env switch once in a `OnceLock`), so
    // an active replacement translating under `with_hw_rt_lift(false, ...)` never
    // receives or poisons a lifted `HostShader` entry, while default un-overridden
    // keys remain identical to existing cache entries on disk.
    let id = if xiaohu_shader::emit::hw_rt_lift() {
        "shader.dxil"
    } else {
        "shader-unlifted.dxil"
    };
    translation(container, id, translate)
}

/// The quad mask variant of a pixel program's translation
/// (`xiaohu_shader::emit::translate_quad_masked`), from the cache when there
/// is one: an entry of its own, beside the program's translation.
pub(crate) fn host_shader_quad_masked(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| xiaohu_shader::emit::translate_quad_masked(c).map_err(|e| e.to_string());
    let id = if xiaohu_shader::emit::hw_rt_lift() {
        "shader-quad-mask.dxil"
    } else {
        "shader-quad-mask-unlifted.dxil"
    };
    translation(container, id, translate)
}

fn translation(
    container: &[u8],
    id: &'static str,
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    match CACHE.get() {
        Some(cache) => cached(
            cache,
            id,
            build(),
            xiaohu_shader::emit::host_uses_wave32(),
            xiaohu_shader::emit::differs_by_diagnostics(container),
            &xiaohu_shader::emit::rules_for(container),
            container,
            translate,
        ),
        None => translate(container),
    }
}

/// Converter version for shader cache entries (v2 distinguishes 32-lane hosts).
const SHADER_CACHE_VERSION: u32 = 2;

/// `diagnostics`: whether this build's translation of the container is one a
/// build without the diagnostics feature does not make
/// (`xiaohu_shader::emit::differs_by_diagnostics`). Only those entries are
/// kept apart: every other translation is the same in both builds, which
/// share them. `rules`: the digest of the rules by hash that apply to the
/// container's program (`xiaohu_shader::emit::rules_for`).
fn cached(
    cache: &Cache,
    id: &'static str,
    build: &[u8; 32],
    wave32: bool,
    diagnostics: bool,
    rules: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let wave_b = [u8::from(wave32)];
    let diag_b = [u8::from(diagnostics)];
    let key = {
        let _zone = xiaohu_tracy::zone!("shader cache: key");
        CacheKey::from_parts(
            id,
            SHADER_CACHE_VERSION,
            &[&build[..], &wave_b, &diag_b, &rules[..], container],
        )
    };
    // Single-syscall hit path: read directly without a redundant `is_file()` stat.
    {
        let _zone = xiaohu_tracy::zone!("shader cache: read");
        if let Some(bytes) = cache.read_bytes(&key) {
            if let Some(shader) = decode(&bytes) {
                HITS.fetch_add(1, Ordering::Relaxed);
                tracing::trace!(key = %key.to_hex(), "shader cache: from the cache");
                return Ok(shader);
            }
            tracing::debug!(key = %key.to_hex(), "shader cache: entry unreadable, translated again");
            if !PRELOAD_READ_ONLY.load(Ordering::Relaxed) { cache.remove(&key); }
        }
    }
    if PRELOAD_READ_ONLY.load(Ordering::Relaxed) { return translate(container); }
    // Miss path: coalesce concurrent misses for the same shader cache path so
    // only one thread translates and enqueues the background write; waiters
    // decode the shared encoded bytes directly without blocking on NTFS writes.
    let path = cache.path_for(&key);
    let flight = ShaderFlight::new(&path);
    let mut slot = flight.slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(bytes) = slot.as_deref()
        && let Some(shader) = decode(bytes)
    {
        HITS.fetch_add(1, Ordering::Relaxed);
        tracing::trace!(key = %key.to_hex(), "shader cache: coalesced miss");
        return Ok(shader);
    }
    if let Some(bytes) = cache.read_bytes(&key)
        && let Some(shader) = decode(&bytes)
    {
        *slot = Some(bytes);
        HITS.fetch_add(1, Ordering::Relaxed);
        tracing::trace!(key = %key.to_hex(), "shader cache: from the cache");
        return Ok(shader);
    }
    let shader = translate(container)?;
    let encoded = {
        let _zone = xiaohu_tracy::zone!("shader cache: encode");
        encode(&shader)
    };
    *slot = Some(encoded.clone());
    enqueue_write(cache, key, encoded);
    MISSES.fetch_add(1, Ordering::Relaxed);
    tracing::trace!(key = %key.to_hex(), "shader cache: translated and cached");
    Ok(shader)
}

type ShaderFlightMap = HashMap<PathBuf, Arc<Mutex<Option<Vec<u8>>>>>;

fn shader_flights() -> &'static Mutex<ShaderFlightMap> {
    static FLIGHTS: OnceLock<Mutex<ShaderFlightMap>> = OnceLock::new();
    FLIGHTS.get_or_init(Mutex::default)
}

struct ShaderFlight<'a> {
    path: &'a Path,
    slot: Option<Arc<Mutex<Option<Vec<u8>>>>>,
}

impl<'a> ShaderFlight<'a> {
    fn new(path: &'a Path) -> Self {
        let mut active = shader_flights().lock().unwrap_or_else(|e| e.into_inner());
        let slot = match active.get(path) {
            Some(slot) => Arc::clone(slot),
            None => Arc::clone(active.entry(path.to_path_buf()).or_default()),
        };
        Self {
            path,
            slot: Some(slot),
        }
    }

    fn slot(&self) -> &Mutex<Option<Vec<u8>>> {
        self.slot.as_deref().expect("live shader flight")
    }
}

impl Drop for ShaderFlight<'_> {
    fn drop(&mut self) {
        let mut active = shader_flights().lock().unwrap_or_else(|e| e.into_inner());
        drop(self.slot.take());
        if active
            .get(self.path)
            .is_some_and(|slot| Arc::strong_count(slot) == 1)
        {
            active.remove(self.path);
        }
    }
}

const MAGIC: &[u8; 4] = b"VSH1";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        64 + s.dxil.len()
            + s.user_data.len() * 16
            + s.samplers.len() * 16
            + s.static_samplers.len() * 40,
    );
    out.extend_from_slice(MAGIC);
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let half_accesses = r.word()?;
    let lds_meetings = [r.word()?, r.word()?];
    let n = r.word()? as usize;
    let mut constant_reads = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        constant_reads.push((u8::try_from(r.word()?).ok()?, r.word()?, r.word()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut slot_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        slot_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        half_views,
        half_accesses,
        lds_meetings,
        constant_reads,
        slot_views,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_writer_channel_bound_scales_with_ram() {
        let gib = 1u64 << 30;
        assert_eq!(resolve_shader_writer_channel_bound(Some(16 * gib)), 64);
        assert_eq!(resolve_shader_writer_channel_bound(Some(19 * gib)), 64);
        assert_eq!(resolve_shader_writer_channel_bound(Some(20 * gib)), 256);
        assert_eq!(resolve_shader_writer_channel_bound(Some(32 * gib)), 256);
        assert_eq!(resolve_shader_writer_channel_bound(Some(64 * gib)), 256);
        assert_eq!(resolve_shader_writer_channel_bound(None), 256);
        assert_eq!(resolve_shader_writer_channel_bound(Some(0)), 256);
    }

    fn dummy_host_shader(dxil: Vec<u8>) -> HostShader {
        HostShader {
            stage: HwStage::Cs,
            dxil,
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0, 0],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        }
    }

    #[test]
    fn cached_coalesces_concurrent_misses_and_retries_errors() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Barrier;

        const WORKERS: usize = 8;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xiaohu-shader-coalesce-{}-{unique}",
            std::process::id()
        ));
        let cache = Cache::open(&dir).unwrap();
        let build = [0x11u8; 32];
        let rules = [0x22u8; 32];
        let start = Barrier::new(WORKERS);
        let calls = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                let (cache, start, calls) = (&cache, &start, &calls);
                scope.spawn(move || {
                    start.wait();
                    let shader = cached(
                        cache,
                        "test.shader",
                        &build,
                        true,
                        false,
                        &rules,
                        b"same-container",
                        |c| {
                            calls.fetch_add(1, Ordering::Relaxed);
                            std::thread::sleep(Duration::from_millis(40));
                            Ok(dummy_host_shader(c.to_vec()))
                        },
                    )
                    .unwrap();
                    assert_eq!(shader.dxil, b"same-container");
                });
            }
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Failed translation must not poison the flight map and can be retried.
        let attempts = AtomicUsize::new(0);
        let err = cached(
            &cache,
            "test.shader",
            &build,
            true,
            false,
            &rules,
            b"retry-container",
            |_| {
                attempts.fetch_add(1, Ordering::Relaxed);
                Err("transient".to_owned())
            },
        );
        assert!(err.is_err());
        let ok = cached(
            &cache,
            "test.shader",
            &build,
            true,
            false,
            &rules,
            b"retry-container",
            |c| {
                attempts.fetch_add(1, Ordering::Relaxed);
                Ok(dummy_host_shader(c.to_vec()))
            },
        )
        .unwrap();
        assert_eq!(ok.dxil, b"retry-container");
        assert_eq!(attempts.load(Ordering::Relaxed), 2);

        flush_writer();
        let key = CacheKey::from_parts(
            "test.shader",
            SHADER_CACHE_VERSION,
            &[&build[..], &[1], &[0], &rules[..], b"same-container"],
        );
        assert!(!shader_flights().lock().unwrap().contains_key(&cache.path_for(&key)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[path = "../../xiaohu-shader/tests/page_boundaries/dispatch.rs"]
mod page_boundary;

#[cfg(test)]
#[test]
#[ignore = "requires D3D12 with shader model 6.6"]
fn page_boundary_shader_cache_replays_dispatch() {
    use xiaohu_shader::emit::{self, host::Host};

    let host = Host::new().expect("D3D12 host");
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("xiaohu-shader-boundary-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("create empty shader cache");
    let lookup = |cache: &Cache, container: &[u8], translate: fn(&[u8]) -> Result<HostShader, String>| {
        let build = build();
        cached(
            cache,
            "shader.dxil",
            build,
            emit::host_uses_wave32(),
            emit::differs_by_diagnostics(container),
            &emit::rules_for(container),
            container,
            translate,
        )
        .expect("load shader translation")
    };

    let before = counts();
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |bytes| emit::translate(bytes).map_err(|e| e.to_string()))
    });
    assert_eq!(counts(), (before.0, before.1 + 1), "cold dispatch must translate");
    flush_writer();

    let cache = Cache::open(&dir).expect("reopen populated shader cache");
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |_| panic!("disk cache did not serve the translation"))
    });
    assert_eq!(counts(), (before.0 + 1, before.1 + 1), "warm dispatch must load from disk");
    std::fs::remove_dir_all(dir).expect("remove test shader cache");
}

#[cfg(test)]
#[test]
fn scoped_rules_invalidation_preserves_unaffected_cache_entries() {
    use std::sync::atomic::AtomicUsize;

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("xiaohu-shader-scoped-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("open scoped cache");

    let stub = |tag: u8| -> HostShader {
        HostShader {
            stage: HwStage::Cs,
            dxil: vec![0x44, 0x58, 0x42, 0x43, tag],
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0, 0],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        }
    };

    let build_digest = [0xAAu8; 32];
    let containers: [&[u8]; 4] = [
        b"bucket-rayquery",
        b"bucket-alike",
        b"bucket-own-bits",
        b"bucket-plain",
    ];
    let base_rules: [[u8; 32]; 4] = [[1u8; 32], [2u8; 32], [3u8; 32], [0u8; 32]];

    let run_pass = |rules: &[[u8; 32]; 4]| -> usize {
        let misses = AtomicUsize::new(0);
        for (i, &c) in containers.iter().enumerate() {
            let tag = i as u8;
            let got = cached(&cache, "shader.dxil", &build_digest, true, false, &rules[i], c, |_| {
                misses.fetch_add(1, Ordering::Relaxed);
                Ok(stub(tag))
            })
            .expect("cached lookup");
            assert_eq!(got.dxil, vec![0x44, 0x58, 0x42, 0x43, tag]);
        }
        flush_writer();
        misses.load(Ordering::Relaxed)
    };

    // Cold pass: all 4 entries miss.
    assert_eq!(run_pass(&base_rules), 4);
    // Warm pass: all 4 hit on disk.
    assert_eq!(run_pass(&base_rules), 0);

    // Independent change in each scoped bucket invalidates only that 1 entry; 3 remain warm.
    for bucket in 0..3 {
        let mut mutated = base_rules;
        mutated[bucket][0] ^= 0xFF;
        assert_eq!(run_pass(&mutated), 1, "bucket {bucket} flip must miss exactly 1 entry");
        // Immediate replay with the mutated rules is 100% warm again.
        assert_eq!(run_pass(&mutated), 0);
    }

    // Aux-only edit leaves both `build_digest` and `rules` unchanged: 0 misses.
    assert_eq!(run_pass(&base_rules), 0);
    std::fs::remove_dir_all(dir).expect("remove test scoped cache");
}
