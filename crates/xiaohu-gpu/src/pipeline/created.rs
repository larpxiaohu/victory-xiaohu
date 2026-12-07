//! Every pipeline the title creates, kept on disk as the title described
//! it with the containers of its shaders, so that the next start can make
//! the host pipeline of each before the title creates it (`make::listed`).
//!
//! The title creates its whole set while it loads, the same in every run:
//! some 60,000 in its first seconds, before its menu (54,474 vertex and
//! pixel pipelines, its 2,682 compute, 2,829 with a mesh stage), and some
//! 23,500 after the start is pressed, about 23 s before its world's first
//! frame (21,984 of them with a mesh stage: the world's materials); tens
//! more in minutes of play. It never says which of
//! them a place in the world draws with: its own are precompiled, so it
//! creates every permutation and binds what it needs. Compiled anew the
//! second batch takes minutes (3.5 of them on 32 threads) and
//! the title gives it 23 seconds; with this list they are compiled while
//! the menu shows.
//!
//! A record is one creation: its shaders by stage and container hash, then
//! the subobjects of its stream that the graphics state reads
//! (`GraphicsState::read`), as the title passed them, with an input
//! layout's elements and names written out in place of its pointers. A
//! record replayed goes through the same reading as the title's call, so
//! the list outlives a change to how those subobjects are read, and a
//! change to the translator. A subobject type the reading newly takes is
//! not in the records written before: the runs after such a change list
//! those creations again, and the files are then to be deleted for a run
//! to write anew.
//!
//! Three files beside the pipelines' blobs. [`FILE`]: [`TAG`], then each record
//! behind its length. [`SHADERS_FILE`]: the containers the records name.
//! [`QUADS_FILE`]: the keys of the pipelines a draw asked a quad mask
//! variant of, which the title says only at the draw ([`note_quad`]). A
//! run appends what the files lack; creations are told apart by the key a
//! title pipeline has across runs (`make::key_of`: the title's bytes can
//! differ in their padding). The creating thread only puts its record
//! aside ([`note`]); the files are read and written by whoever saves
//! ([`save`]: the blobs' writer, and the end). A run's first save reuses the
//! keys scanned at startup when available, else reads the files whole and
//! works out every record's key on the saving thread. A file's reading ends
//! at the first record that does not read (one a kill cut short), and the
//! next append writes over it.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::PCSTR;

use super::Shader;
use super::host::GraphicsState;

const FILE: &str = "created-pipelines.bin";
const TAG: &[u8; 8] = b"VICPSOS1";
/// The containers of the listed creations' shaders, each behind its length.
const SHADERS_FILE: &str = "created-shaders.bin";
const SHADERS_TAG: &[u8; 8] = b"VICPSHD1";
/// The keys of the pipelines a draw asked a quad mask variant of, a line each.
const QUADS_FILE: &str = "quad-pipelines.txt";
/// The keys of the graphics pipelines a draw actually used, a line each.
const DRAWN_FILE: &str = "drawn-pipelines.txt";

/// The stages a record names, by their number in it.
const STAGES: [&str; 8] = ["vertex", "pixel", "domain", "hull", "geometry", "compute", "amplification", "mesh"];

/// The input layout's subobject type: the one whose data is pointers.
const INPUT_LAYOUT: u32 = 12;

/// One creation, taken down while the title's description is read.
pub(crate) struct Record {
    /// Per shader: its stage's number, then its container hash.
    shaders: Vec<u8>,
    count: u8,
    /// The subobjects of a stream, each as its type, its length and its
    /// data; `None` for a description that is no stream.
    state: Option<Vec<u8>>,
}

impl Record {
    pub(crate) fn new(stream: bool) -> Record {
        Record { shaders: Vec::new(), count: 0, state: stream.then(Vec::new) }
    }

    pub(crate) fn shader(&mut self, s: &Shader) {
        let (Some(stage), Ok(hash)) = (STAGES.iter().position(|&n| n == s.stage), u64::from_str_radix(&s.hash, 16))
        else {
            return;
        };
        self.shaders.push(stage as u8);
        self.shaders.extend_from_slice(&hash.to_le_bytes());
        self.count += 1;
    }

    /// Takes down a subobject the graphics state read.
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`, `size` bytes long.
    pub(crate) unsafe fn subobject(&mut self, kind: u32, at: *const u8, size: usize) {
        let Some(state) = &mut self.state else { return };
        let mut data = Vec::new();
        if kind == INPUT_LAYOUT {
            // SAFETY: an input layout's description lies at +8; its
            // elements and their names are the title's, alive for the call.
            unsafe {
                let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                if layout.pInputElementDescs.is_null() {
                    return;
                }
                let elements = std::slice::from_raw_parts(layout.pInputElementDescs, layout.NumElements as usize);
                data.extend_from_slice(&layout.NumElements.to_le_bytes());
                for e in elements {
                    let name = CStr::from_ptr(e.SemanticName.0.cast()).to_bytes();
                    data.extend_from_slice(&(name.len() as u32).to_le_bytes());
                    data.extend_from_slice(name);
                    for field in [
                        e.SemanticIndex,
                        e.Format.0 as u32,
                        e.InputSlot,
                        e.AlignedByteOffset,
                        e.InputSlotClass.0 as u32,
                        e.InstanceDataStepRate,
                    ] {
                        data.extend_from_slice(&field.to_le_bytes());
                    }
                }
            }
        } else {
            // SAFETY: the caller's subobject; its data begins at +4.
            data.extend_from_slice(unsafe { std::slice::from_raw_parts(at.add(4), size.saturating_sub(4)) });
        }
        state.extend_from_slice(&kind.to_le_bytes());
        state.extend_from_slice(&(data.len() as u32).to_le_bytes());
        state.extend_from_slice(&data);
    }

    fn body(&self) -> Vec<u8> {
        let mut body = vec![self.count];
        body.extend_from_slice(&self.shaders);
        body.push(u8::from(self.state.is_some()));
        body.extend_from_slice(self.state.as_deref().unwrap_or_default());
        body
    }
}

/// Parses a 32-hex pipeline key into 16 compact bytes.
pub(super) fn parse_hex16(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    if b.len() != 32 {
        return None;
    }
    let hex = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = (hex(b[2 * i])? << 4) | hex(b[2 * i + 1])?;
    }
    Some(out)
}

fn parse_shader_hash(s: &str) -> Option<u64> {
    (s.len() == 16).then(|| u64::from_str_radix(s, 16).ok()).flatten()
}

fn merge_sets<T: Eq + std::hash::Hash>(target: &mut HashSet<T>, mut incoming: HashSet<T>) {
    if incoming.len() > target.len() {
        std::mem::swap(target, &mut incoming);
    }
    target.extend(incoming);
}

/// Consolidated deduplicated tracking table for this run's creations and on-disk
/// keys (avoiding redundant duplicate `String` sets between `NOTED` and `DISK`).
///
/// Once `seeded_*` is true, `keys`/`shaders`/`quads` hold the exact union of
/// on-disk entries and pending `fresh*` items (plus any in-flight `save()`
/// batch), so `note()` skips already-recorded creations in O(1) without
/// allocating record bodies or cloning shader containers.
#[derive(Default)]
struct Noted {
    keys: HashSet<[u8; 16]>,
    fresh: Vec<([u8; 16], Vec<u8>)>,
    seeded_pipelines: bool,
    seeded_whole: u64,
    seeded_pipeline_count: usize,

    shaders: HashSet<u64>,
    fresh_shaders: Vec<(u64, Vec<u8>)>,
    seeded_shaders: bool,
    seeded_shaders_whole: u64,

    quads: HashSet<[u8; 16]>,
    fresh_quads: Vec<String>,
    seeded_quads: bool,

    drawn: HashSet<[u8; 16]>,
    fresh_drawn: Vec<String>,
    seeded_drawn: bool,
}

static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

/// The title created the pipeline with `key`, described by `record`, of
/// `shaders`: put aside for the next save, with the containers of its
/// shaders, if this run has not seen the key. Nothing is kept without a
/// cache folder.
pub(crate) fn note(key: &str, record: &Record, shaders: &[Arc<Shader>]) {
    if super::blobs::dir().is_none() {
        return;
    }
    let Some(key16) = parse_hex16(key) else {
        return;
    };
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.keys.insert(key16) {
        noted.fresh.push((key16, record.body()));
        for s in shaders {
            if let Some(sh) = parse_shader_hash(&s.hash)
                && noted.shaders.insert(sh)
            {
                noted.fresh_shaders.push((sh, s.container.clone()));
            }
        }
    }
}

/// A draw asked for the quad mask variant of the pipeline with `key`.
pub(crate) fn note_quad(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let Some(key16) = parse_hex16(key) else {
        return;
    };
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.quads.insert(key16) {
        noted.fresh_quads.push(key.to_owned());
    }
}

/// A draw asked for the graphics pipeline with `key` (called at most once per
/// pipeline per run from `make::ready`).
pub(crate) fn note_drawn(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let Some(key16) = parse_hex16(key) else {
        return;
    };
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.drawn.insert(key16) {
        noted.fresh_drawn.push(key.to_owned());
    }
}

/// Whether anything waits for a save.
pub(crate) fn waiting() -> bool {
    NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|n| {
            !n.fresh.is_empty()
                || !n.fresh_shaders.is_empty()
                || !n.fresh_quads.is_empty()
                || !n.fresh_drawn.is_empty()
        })
}

/// File offsets and on-disk pipeline count for [`save`] (held across disk
/// appends so only one save runs at a time). Key sets live solely in [`NOTED`].
struct Disk {
    whole: u64,
    pipeline_count: usize,
    shaders_whole: u64,
    drawn: HashSet<String>,
    drawn_whole: u64,
}

static DISK: Mutex<Option<Disk>> = Mutex::new(None);

impl Disk {
    fn append_drawn(&mut self, path: &Path, pending: &mut Vec<String>) -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        // A failed write can leave whole keys before a torn one. Re-index on the
        // first nonempty file or a changed length. Normal saves reuse the index.
        if file.metadata()?.len() != self.drawn_whole {
            let bytes = std::fs::read(path)?;
            let (keys, whole) = drawn_index(&bytes);
            let mut end = whole as u64;
            if whole != bytes.len() {
                // Windows append handles cannot truncate. Refuse to trim a file
                // that changed while we were reading it.
                let repair = std::fs::OpenOptions::new().write(true).open(path)?;
                if repair.metadata()?.len() != bytes.len() as u64 {
                    return Err(std::io::Error::other(
                        "drawn pipeline history changed during recovery",
                    ));
                }
                repair.set_len(end)?;
            } else if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                file.write_all(b"\n")?;
                end += 1;
            }
            self.drawn = keys;
            self.drawn_whole = end;
        }
        pending.retain(|key| !self.drawn.contains(key));
        let batch: String = pending.iter().map(|key| format!("{key}\n")).collect();
        file.write_all(batch.as_bytes())?;
        self.drawn_whole += batch.len() as u64;
        Ok(())
    }
}

fn seed_pipelines(disk_keys: HashSet<[u8; 16]>, whole: u64) {
    let mut guard = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = guard.get_or_insert_with(Noted::default);
    if noted.seeded_pipelines {
        return;
    }
    let on_disk_count = disk_keys.len();
    noted.fresh.retain(|(k, _)| !disk_keys.contains(k));
    merge_sets(&mut noted.keys, disk_keys);
    noted.seeded_pipelines = true;
    noted.seeded_whole = whole;
    noted.seeded_pipeline_count = on_disk_count;
}

fn seed_shaders(disk_shaders: HashSet<u64>, shaders_whole: u64) {
    let mut guard = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = guard.get_or_insert_with(Noted::default);
    if noted.seeded_shaders {
        return;
    }
    noted.fresh_shaders.retain(|(h, _)| !disk_shaders.contains(h));
    merge_sets(&mut noted.shaders, disk_shaders);
    noted.seeded_shaders = true;
    noted.seeded_shaders_whole = shaders_whole;
}

/// Hands the pipeline keys and valid byte length scanned at startup directly
/// into [`NOTED`] so `note()` skips already-stored creations immediately and
/// the first `save()` never re-reads `created-pipelines.bin`.
pub(crate) fn cache_scanned_pipeline_keys(keys: HashSet<[u8; 16]>, whole: u64) {
    seed_pipelines(keys, whole);
}

/// Hands the quad-mask keys read at startup into [`NOTED`] so `save()` never
/// keeps a duplicate quad-key set in [`DISK`].
pub(crate) fn cache_scanned_quads(quad_keys: &HashSet<String>) {
    let mut disk_quads: HashSet<[u8; 16]> = HashSet::with_capacity(quad_keys.len());
    for k in quad_keys {
        if let Some(k16) = parse_hex16(k) {
            disk_quads.insert(k16);
        }
    }
    let mut guard = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = guard.get_or_insert_with(Noted::default);
    if noted.seeded_quads {
        return;
    }
    noted
        .fresh_quads
        .retain(|k| parse_hex16(k).is_some_and(|k16| !disk_quads.contains(&k16)));
    merge_sets(&mut noted.quads, disk_quads);
    noted.seeded_quads = true;
}

/// Hands the previously-drawn graphics pipeline keys read at startup into
/// [`NOTED`] so `save()` never re-reads `drawn-pipelines.txt`.
pub(crate) fn cache_scanned_drawn(drawn_keys: &HashSet<String>) {
    let mut disk_drawn: HashSet<[u8; 16]> = HashSet::with_capacity(drawn_keys.len());
    for k in drawn_keys {
        if let Some(k16) = parse_hex16(k) {
            disk_drawn.insert(k16);
        }
    }
    let mut guard = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = guard.get_or_insert_with(Noted::default);
    if noted.seeded_drawn {
        return;
    }
    noted
        .fresh_drawn
        .retain(|k| parse_hex16(k).is_some_and(|k16| !disk_drawn.contains(&k16)));
    merge_sets(&mut noted.drawn, disk_drawn);
    noted.seeded_drawn = true;
}

/// Writes `bodies`, each behind its length, at `whole` of the file at
/// `path` (behind `tag` in a new file); the file's length then.
fn append<K>(path: &Path, whole: u64, tag: &[u8; 8], bodies: &[(K, Vec<u8>)]) -> std::io::Result<u64> {
    let total = usize::from(whole == 0) * tag.len()
        + bodies.iter().map(|(_, b)| 4 + b.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    if whole == 0 {
        out.extend_from_slice(tag);
    }
    for (_, body) in bodies {
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
    }
    let mut file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    file.set_len(whole)?;
    file.seek(SeekFrom::End(0))?;
    file.write_all(&out)?;
    file.sync_data()?;
    Ok(whole + out.len() as u64)
}

/// Appends what was put aside and the files lack: the containers first,
/// so that the list names no shader the store has not. How many creations
/// it wrote and how many the list holds then; `None` with no cache folder
/// or nothing put aside. What a failed write leaves unwritten is put aside
/// again.
pub(crate) fn save() -> Option<std::io::Result<(usize, usize)>> {
    let dir = super::blobs::dir()?;
    // Held over the writes: one save at a time. Lock order is always `DISK -> NOTED`.
    let mut disk_guard = DISK.lock().unwrap_or_else(|e| e.into_inner());
    let (has_work, need_pipelines, need_shaders, need_quads, need_drawn) = {
        let guard = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let noted = guard.as_ref()?;
        let has_work = !noted.fresh.is_empty()
            || !noted.fresh_shaders.is_empty()
            || !noted.fresh_quads.is_empty()
            || !noted.fresh_drawn.is_empty();
        (
            has_work,
            !noted.seeded_pipelines,
            !noted.seeded_shaders,
            !noted.seeded_quads,
            !noted.seeded_drawn,
        )
    };
    if !has_work {
        return None;
    }

    if need_pipelines {
        let raw: Arc<[u8]> = Arc::from(std::fs::read(dir.join(FILE)).unwrap_or_default());
        let mut disk_keys = HashSet::new();
        let whole = visit_listed(&raw, |rec| {
            if let Some(k16) = parse_hex16(&rec.key()) {
                disk_keys.insert(k16);
            }
        });
        drop(raw);
        seed_pipelines(disk_keys, whole);
    }
    if need_shaders {
        let mut disk_shaders = HashSet::new();
        let shaders_whole = visit_shaders(
            &std::fs::read(dir.join(SHADERS_FILE)).unwrap_or_default(),
            |hash, _| {
                if let Some(sh) = parse_shader_hash(&hash.to_hex()[..16]) {
                    disk_shaders.insert(sh);
                }
            },
        );
        seed_shaders(disk_shaders, shaders_whole);
    }
    if need_quads {
        cache_scanned_quads(&quads());
    }
    if need_drawn {
        cache_scanned_drawn(&drawn());
    }

    let (new, new_shaders, new_quads, mut new_drawn, seeded_whole, seeded_count, seeded_shaders_whole) = {
        let mut guard = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let noted = guard.as_mut()?;
        (
            std::mem::take(&mut noted.fresh),
            std::mem::take(&mut noted.fresh_shaders),
            std::mem::take(&mut noted.fresh_quads),
            std::mem::take(&mut noted.fresh_drawn),
            noted.seeded_whole,
            noted.seeded_pipeline_count,
            noted.seeded_shaders_whole,
        )
    };
    let disk = disk_guard.get_or_insert_with(|| Disk {
        whole: seeded_whole,
        pipeline_count: seeded_count,
        shaders_whole: seeded_shaders_whole,
        drawn: HashSet::new(),
        drawn_whole: 0,
    });
    if new.is_empty() && new_shaders.is_empty() && new_quads.is_empty() && new_drawn.is_empty() {
        return None;
    }

    let put_back = |new_shaders: Vec<(u64, Vec<u8>)>,
                    new: Vec<([u8; 16], Vec<u8>)>,
                    new_quads: Vec<String>,
                    new_drawn: Vec<String>| {
        if let Some(noted) = NOTED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            noted.fresh_shaders.extend(new_shaders);
            noted.fresh.extend(new);
            noted.fresh_quads.extend(new_quads);
            noted.fresh_drawn.extend(new_drawn);
        }
    };
    if !new_shaders.is_empty() {
        match append(&dir.join(SHADERS_FILE), disk.shaders_whole, SHADERS_TAG, &new_shaders) {
            Ok(whole) => disk.shaders_whole = whole,
            Err(e) => {
                put_back(new_shaders, new, new_quads, new_drawn);
                return Some(Err(e));
            }
        }
    }
    if !new.is_empty() {
        match append(&dir.join(FILE), disk.whole, TAG, &new) {
            Ok(whole) => {
                disk.whole = whole;
                disk.pipeline_count += new.len();
            }
            Err(e) => {
                put_back(Vec::new(), new, new_quads, new_drawn);
                return Some(Err(e));
            }
        }
    }
    let count = new.len();
    if !new_quads.is_empty() {
        let written = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(QUADS_FILE)).and_then(|mut file| {
            file.write_all(new_quads.iter().map(|key| format!("{key}\n")).collect::<String>().as_bytes())
        });
        if let Err(e) = written {
            put_back(Vec::new(), Vec::new(), new_quads, new_drawn);
            return Some(Err(e));
        }
    }
    if new_drawn.iter().any(|key| !disk.drawn.contains(key)) {
        if let Err(e) = disk.append_drawn(&dir.join(DRAWN_FILE), &mut new_drawn) {
            put_back(Vec::new(), Vec::new(), Vec::new(), new_drawn);
            return Some(Err(e));
        }
        disk.drawn.extend(new_drawn);
    }
    Some(Ok((count, disk.pipeline_count)))
}

/// Fast linear scan collecting complete shader container `(file_offset, slice)`
/// pairs and the valid byte length up to the last whole record.
fn scan_shader_entries<'a>(bytes: &'a [u8]) -> (Vec<(u64, &'a [u8])>, u64) {
    if !bytes.starts_with(SHADERS_TAG) {
        return (Vec::new(), 0);
    }
    let mut at = Reader::new(bytes, SHADERS_TAG.len());
    let mut whole = SHADERS_TAG.len();
    let mut entries = Vec::new();
    while let Some((offset, container)) = at.u32().and_then(|len| {
        let (start, end) = at.take_range(len as usize)?;
        Some((start as u64, &bytes[start..end]))
    }) {
        whole += 4 + container.len();
        entries.push((offset, container));
    }
    (entries, whole as u64)
}

/// Hashes complete shader container entries in parallel across up to half the
/// logical cores (max 8) at BELOW_NORMAL priority, preserving record order.
fn hash_shader_entries<'a>(entries: &[(u64, &'a [u8])]) -> Vec<(blake3::Hash, u64, &'a [u8])> {
    if entries.is_empty() {
        return Vec::new();
    }
    let logical = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let threads = (logical / 2).clamp(1, 8);
    if threads <= 1 || entries.len() < 32 {
        return entries
            .iter()
            .map(|&(off, c)| (blake3::hash(c), off, c))
            .collect();
    }
    let workers = threads.min(entries.len());
    let chunk_size = entries.len().div_ceil(workers);
    let mut out = Vec::with_capacity(entries.len());
    std::thread::scope(|scope| {
        let handles: Vec<_> = entries
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    // SAFETY: plain thread priority call on our own worker thread.
                    unsafe {
                        use windows::Win32::System::Threading::*;
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    chunk
                        .iter()
                        .map(|&(off, c)| (blake3::hash(c), off, c))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for h in handles {
            if let Ok(part) = h.join() {
                out.extend(part);
            }
        }
    });
    out
}

/// Visit only complete records, hashing each container once from its actual bytes
/// in parallel across available CPU threads.
fn visit_shaders<'a>(bytes: &'a [u8], mut visit: impl FnMut(blake3::Hash, &'a [u8])) -> u64 {
    let (entries, whole) = scan_shader_entries(bytes);
    for (hash, _, container) in hash_shader_entries(&entries) {
        visit(hash, container);
    }
    whole
}

pub(crate) fn container_bytes() -> Vec<u8> {
    super::blobs::dir().and_then(|dir| std::fs::read(dir.join(SHADERS_FILE)).ok()).unwrap_or_default()
}

/// Compact disk-offset index into `created-shaders.bin` (`short_hash ->
/// (full_blake3, file_offset, byte_len)`) so background Tier-2 trickle can
/// resolve uncached shaders lazily without keeping ~197 MB resident in RAM.
pub(crate) struct ShaderDiskIndex {
    entries: HashMap<u64, (blake3::Hash, u64, u32)>,
}

impl ShaderDiskIndex {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn resolve_lazy(
        &self,
        file: &mut Option<std::fs::File>,
        stage: &'static str,
        short: &str,
    ) -> Option<Arc<Shader>> {
        let key = parse_shader_hash(short)?;
        let &(full, offset, len) = self.entries.get(&key)?;
        if let Some(existing) = super::find_shader(full) {
            return Some(existing);
        }
        if file.is_none() {
            let path = super::blobs::dir()?.join(SHADERS_FILE);
            *file = Some(std::fs::File::open(path).ok()?);
        }
        let f = file.as_mut()?;
        f.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact(&mut buf).ok()?;
        if blake3::hash(&buf) != full {
            return None;
        }
        Some(super::shader_hashed(stage, &buf, full))
    }
}

/// The listed thread owns this index. Many recipes name the same shader: a
/// repeat should neither hash its bytes again nor contend with live creations.
pub(crate) struct ListedShaders<'a>(HashMap<String, (blake3::Hash, &'a [u8], Option<Arc<Shader>>, u64)>);

impl<'a> ListedShaders<'a> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        let (raw_entries, _) = scan_shader_entries(bytes);
        let hashed = hash_shader_entries(&raw_entries);
        let mut entries = HashMap::with_capacity(hashed.len());
        for (full, offset, container) in hashed {
            entries.insert(full.to_hex()[..16].to_owned(), (full, container, None, offset));
        }
        Self(entries)
    }

    /// Scans `created-shaders.bin` once for startup prewarm (hashing containers
    /// in parallel) and seeds [`NOTED`] with the resulting hash set + valid
    /// byte length so `note()` and `save()` never re-read or duplicate it.
    pub(crate) fn new_and_cache_disk(bytes: &'a [u8]) -> Self {
        let (raw_entries, whole) = scan_shader_entries(bytes);
        let hashed = hash_shader_entries(&raw_entries);
        let mut entries = HashMap::with_capacity(hashed.len());
        let mut disk_shaders = HashSet::with_capacity(hashed.len());
        for (full, offset, container) in hashed {
            let short = full.to_hex()[..16].to_owned();
            if let Some(sh) = parse_shader_hash(&short) {
                disk_shaders.insert(sh);
            }
            entries.insert(short, (full, container, None, offset));
        }
        seed_shaders(disk_shaders, whole);
        Self(entries)
    }

    pub(crate) fn contains(&self, short: &str) -> bool {
        self.0.contains_key(short)
    }

    pub(crate) fn resolve(&mut self, stage: &'static str, short: &str) -> Option<Arc<Shader>> {
        let (full, bytes, held, _) = self.0.get_mut(short)?;
        Some(held.get_or_insert_with(|| super::shader_hashed(stage, bytes, *full)).clone())
    }

    pub(crate) fn into_disk_index(self) -> ShaderDiskIndex {
        let mut entries = HashMap::with_capacity(self.0.len());
        for (short, (full, slice, _, offset)) in self.0 {
            if let (Some(sh), Ok(len)) = (parse_shader_hash(&short), u32::try_from(slice.len())) {
                entries.insert(sh, (full, offset, len));
            }
        }
        ShaderDiskIndex { entries }
    }
}

/// The keys of the pipelines a draw of some run asked a quad mask variant
/// of.
pub(crate) fn quads() -> HashSet<String> {
    super::blobs::dir().map_or_else(HashSet::new, |dir| read_key_file(dir, QUADS_FILE))
}

/// The keys of the graphics pipelines draws of earlier runs asked for.
pub(crate) fn drawn() -> HashSet<String> {
    super::blobs::dir()
        .and_then(|dir| std::fs::read(dir.join(DRAWN_FILE)).ok())
        .map_or_else(HashSet::new, |bytes| drawn_index(&bytes).0)
}

/// make::key_of emits 32 hex digits. Only a short hex suffix is a torn key.
/// Preserve complete keys without LF and leave unfamiliar records intact.
fn drawn_index(bytes: &[u8]) -> (HashSet<String>, usize) {
    let start = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let tail = &bytes[start..];
    let partial = !tail.is_empty() && tail.len() < 32 && tail.iter().all(u8::is_ascii_hexdigit);
    let whole = if partial { start } else { bytes.len() };
    let keys = bytes[..whole]
        .split(|&b| b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    (keys, whole)
}

fn read_key_file(dir: &Path, file: &str) -> HashSet<String> {
    let listed = std::fs::read_to_string(dir.join(file)).unwrap_or_default();
    listed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// One creation read back from the file.
pub(crate) struct Listed {
    /// Stage and container hash, as `Shader` has them.
    pub(crate) shaders: Vec<(&'static str, String)>,
    /// Shared backing bytes of `created-pipelines.bin` so subobjects borrow
    /// byte ranges instead of allocating ~1M small `Vec<u8>`s.
    raw: Arc<[u8]>,
    /// A stream's subobjects as `(kind, start, end)` byte ranges into [`Self::raw`];
    /// `None` if it was no stream.
    state: Option<Vec<(u32, usize, usize)>>,
    /// Byte offset and length of this record's body inside `created-pipelines.bin`
    /// so background Tier-2 trickle can re-read individual records lazily on demand.
    pub(crate) body_offset: u64,
    pub(crate) body_len: u32,
}

impl Listed {
    /// The graphics state the title's call made of these subobjects.
    pub(crate) fn graphics(&self) -> Option<Box<GraphicsState>> {
        let mut graphics = Box::new(GraphicsState::default());
        for &(kind, start, end) in self.state.as_ref()? {
            let data = &self.raw[start..end];
            if kind == INPUT_LAYOUT {
                let Some((names, elements)) = input_layout(data) else { continue };
                let layout =
                    D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: elements.as_ptr(), NumElements: elements.len() as u32 };
                let mut subobject = [0u64; 3];
                subobject[0] = u64::from(kind);
                // SAFETY: the layout fits at +8 of the 24 bytes; the state
                // copies the elements and their names (`names` and
                // `elements` live until after the call).
                unsafe {
                    subobject.as_mut_ptr().cast::<u8>().add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().write_unaligned(layout);
                    graphics.read(kind, subobject.as_ptr().cast());
                }
                drop(names);
            } else {
                // The type, then the data as the title had it at +4; the
                // room of the largest subobject, so a short record reads
                // zeros.
                let mut subobject = [0u8; 4 + 336];
                subobject[..4].copy_from_slice(&kind.to_le_bytes());
                let len = data.len().min(336);
                subobject[4..4 + len].copy_from_slice(&data[..len]);
                // SAFETY: a whole subobject of any type the state reads.
                unsafe { graphics.read(kind, subobject.as_ptr()) };
            }
        }
        Some(graphics)
    }

    /// The key the title pipeline has across runs (`make::key_of`).
    pub(crate) fn key(&self) -> String {
        super::make::key_of(self.shaders.iter().map(|(stage, hash)| (*stage, hash.as_str())), self.graphics().as_deref())
    }
}

/// An input layout's names and elements from a record's data.
fn input_layout(data: &[u8]) -> Option<(Vec<CString>, Vec<D3D12_INPUT_ELEMENT_DESC>)> {
    let mut at = Reader::new(data, 0);
    let count = at.u32()?;
    let mut names = Vec::new();
    let mut fields = Vec::new();
    for _ in 0..count {
        let len = at.u32()? as usize;
        names.push(CString::new(at.bytes(len)?).ok()?);
        fields.push([at.u32()?, at.u32()?, at.u32()?, at.u32()?, at.u32()?, at.u32()?]);
    }
    let elements = names
        .iter()
        .zip(fields)
        .map(|(name, f)| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(name.as_ptr().cast()),
            SemanticIndex: f[0],
            Format: DXGI_FORMAT(f[1] as i32),
            InputSlot: f[2],
            AlignedByteOffset: f[3],
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(f[4] as i32),
            InstanceDataStepRate: f[5],
        })
        .collect();
    Some((names, elements))
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8], pos: usize) -> Self {
        Self { buf, pos }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn take_range(&mut self, len: usize) -> Option<(usize, usize)> {
        let end = self.pos.checked_add(len)?;
        if end > self.buf.len() {
            return None;
        }
        let start = self.pos;
        self.pos = end;
        Some((start, end))
    }

    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (start, end) = self.take_range(len)?;
        Some(&self.buf[start..end])
    }

    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes(4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.bytes(8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes)
    }
}

/// One record's body at `raw[body_start..body_end]`.
fn listed(raw: &Arc<[u8]>, body_start: usize, body_end: usize) -> Option<Listed> {
    let mut at = Reader::new(&raw[..body_end], body_start);
    let count = usize::from(at.u8()?);
    let mut shaders = Vec::with_capacity(count);
    for _ in 0..count {
        let stage = *STAGES.get(usize::from(at.u8()?))?;
        shaders.push((stage, format!("{:016x}", at.u64()?)));
    }
    let state = match at.u8()? {
        0 => None,
        _ => {
            let mut state = Vec::with_capacity(12);
            while !at.is_empty() {
                let kind = at.u32()?;
                let len = at.u32()? as usize;
                let (start, end) = at.take_range(len)?;
                state.push((kind, start, end));
            }
            Some(state)
        }
    };
    Some(Listed {
        shaders,
        raw: Arc::clone(raw),
        state,
        body_offset: body_start as u64,
        body_len: u32::try_from(body_end - body_start).ok()?,
    })
}

/// Opens `created-pipelines.bin` for random-access lazy reads by the background
/// Tier-2 trickle thread.
pub(crate) fn open_pipelines_file() -> Option<std::fs::File> {
    let dir = super::blobs::dir()?;
    std::fs::File::open(dir.join(FILE)).ok()
}

/// Reads and parses a single pipeline record body from `created-pipelines.bin`
/// at `(offset, len)` without holding the full file in RAM.
pub(crate) fn read_listed_at(file: &mut std::fs::File, offset: u64, len: u32) -> Option<Listed> {
    if len == 0 || len > 16 * 1024 * 1024 {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).ok()?;
    let raw: Arc<[u8]> = Arc::from(buf);
    listed(&raw, 0, raw.len())
}

/// Visits each valid recipe in file order, returning the append boundary
/// (0 for a file of another tag, or none). Process one at a time so decoded
/// recipes never accumulate in RAM while pending pipelines are built.
pub(crate) fn visit_listed(bytes: &Arc<[u8]>, mut visit: impl FnMut(Listed)) -> u64 {
    if !bytes.starts_with(TAG) {
        return 0;
    }
    let mut at = Reader::new(bytes, TAG.len());
    let mut whole = TAG.len();
    while let Some((len, record)) = at
        .u32()
        .and_then(|len| Some((len, at.take_range(len as usize)?)))
        .and_then(|(len, (start, end))| listed(bytes, start, end).map(|l| (len, l)))
    {
        whole += 4 + len as usize;
        visit(record);
    }
    whole as u64
}

/// Reads the raw bytes of `created-pipelines.bin` into a shared buffer, or
/// empty without a cache folder or catalog file.
pub(crate) fn raw_catalog() -> Arc<[u8]> {
    let Some(dir) = super::blobs::dir() else {
        return Arc::from(Vec::new());
    };
    Arc::from(std::fs::read(dir.join(FILE)).unwrap_or_default())
}

/// Scans `bytes` once (decoding one recipe at a time) to collect each valid
/// record's `(body_start, body_end)` range and the exact valid append boundary.
pub(crate) fn scan_record_ranges(bytes: &Arc<[u8]>) -> (Vec<(usize, usize)>, u64) {
    let mut ranges = Vec::new();
    let whole = visit_listed(bytes, |rec| {
        let start = rec.body_offset as usize;
        let end = start + rec.body_len as usize;
        ranges.push((start, end));
    });
    (ranges, whole)
}

/// Decodes a single recipe from `bytes[start..end]`.
pub(crate) fn decode_record(bytes: &Arc<[u8]>, start: usize, end: usize) -> Option<Listed> {
    listed(bytes, start, end)
}

/// Visits every saved creation one at a time, or nothing without a catalog file.
pub(crate) fn visit_list(visit: impl FnMut(Listed)) {
    let raw = raw_catalog();
    if !raw.is_empty() {
        visit_listed(&raw, visit);
    }
}

#[cfg(test)]
fn parse(bytes: Arc<[u8]>) -> (Vec<Listed>, u64) {
    let mut records = Vec::new();
    let whole = visit_listed(&bytes, |record| records.push(record));
    (records, whole)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_shaders_share_live_creations_and_ignore_a_torn_last_record() {
        let data = b"synthetic listed shader";
        let mut file = SHADERS_TAG.to_vec();
        file.extend_from_slice(&(data.len() as u32).to_le_bytes());
        file.extend_from_slice(data);
        let whole = file.len();
        file.extend_from_slice(&12u32.to_le_bytes());
        file.push(9);
        let mut count = 0;
        assert_eq!(visit_shaders(&file, |_, _| count += 1), whole as u64);
        assert_eq!(count, 1);
        let live = super::super::shader("pixel", data);
        let mut stored = ListedShaders::new(&file);
        assert!(stored.resolve("pixel", "not in the file").is_none());
        for _ in 0..2 {
            assert!(Arc::ptr_eq(&live, &stored.resolve("pixel", &live.hash).unwrap()));
        }
    }

    #[test]
    fn parallel_visit_shaders_preserves_order_and_hashes() {
        let mut file = SHADERS_TAG.to_vec();
        let payloads: Vec<Vec<u8>> = (0..96u32)
            .map(|i| vec![(i & 0xff) as u8; 64 + (i as usize) * 17])
            .collect();
        for p in &payloads {
            file.extend_from_slice(&(p.len() as u32).to_le_bytes());
            file.extend_from_slice(p);
        }
        let whole = file.len() as u64;
        // Append a torn length+partial payload at the end.
        file.extend_from_slice(&500u32.to_le_bytes());
        file.extend_from_slice(&[0xaa; 7]);

        let mut seen = Vec::new();
        let scanned_whole = visit_shaders(&file, |hash, slice| {
            seen.push((hash, slice.to_vec()));
        });
        assert_eq!(scanned_whole, whole);
        assert_eq!(seen.len(), payloads.len());
        for (i, ((hash, slice), want)) in seen.iter().zip(&payloads).enumerate() {
            assert_eq!(slice, want, "payload mismatch at index {i}");
            assert_eq!(*hash, blake3::hash(want), "hash mismatch at index {i}");
        }
    }

    #[test]
    fn parse_zero_copy_subobjects_and_torn_tail() {
        let mut rec = Record::new(true);
        let shader = super::super::shader("vertex", b"synthetic vs container");
        rec.shader(&shader);
        // Subobject 9 (SampleMask): 4-byte kind + 4-byte mask.
        let mut sub_mask = [0u8; 8];
        sub_mask[0..4].copy_from_slice(&9u32.to_le_bytes());
        sub_mask[4..8].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        // SAFETY: valid 8-byte subobject for kind 9.
        unsafe { rec.subobject(9, sub_mask.as_ptr(), sub_mask.len()) };

        let body = rec.body();
        let mut file = TAG.to_vec();
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend_from_slice(&body);
        let whole = file.len() as u64;
        // Append a torn second record.
        file.extend_from_slice(&64u32.to_le_bytes());
        file.extend_from_slice(&[1, 2, 3]);

        let (records, parsed_whole) = parse(Arc::from(file.clone()));
        assert_eq!(parsed_whole, whole);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].shaders, vec![("vertex", shader.hash.clone())]);
        let g = records[0].graphics().expect("stream record has graphics state");
        assert!(g.describe_str().contains("305419896")); // 0x1234_5678 in decimal

        // Verify lazy single-record read from `(body_offset, body_len)` roundtrips cleanly.
        let tmp = std::env::temp_dir().join(format!(
            "xiaohu-created-lazy-{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp, &file).expect("write temp pipelines bin");
        let mut f = std::fs::File::open(&tmp).expect("open temp pipelines bin");
        let lazy = read_listed_at(&mut f, records[0].body_offset, records[0].body_len)
            .expect("lazy read single record");
        assert_eq!(lazy.shaders, records[0].shaders);
        assert_eq!(lazy.key(), records[0].key());
        drop(f);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn shader_disk_index_resolves_lazy_without_holding_full_buffer() {
        let payload = b"lazy tier2 shader container payload 0123456789";
        let mut file = SHADERS_TAG.to_vec();
        file.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        file.extend_from_slice(payload);

        let stored = ListedShaders::new(&file);
        let expected_hash = blake3::hash(payload).to_hex()[..16].to_owned();
        assert!(stored.contains(&expected_hash));
        let index = stored.into_disk_index();
        assert!(!index.is_empty());

        let tmp = std::env::temp_dir().join(format!(
            "xiaohu-shaders-lazy-{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp, &file).expect("write temp shaders bin");
        let mut handle = Some(std::fs::File::open(&tmp).expect("open temp shaders bin"));
        let resolved = index
            .resolve_lazy(&mut handle, "pixel", &expected_hash)
            .expect("lazy resolve shader");
        assert_eq!(resolved.hash, expected_hash);
        assert_eq!(resolved.container_len(), payload.len());
        drop(handle);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn drawn_key_file_reads_trimmed_lines_and_deduplicates() {
        let scratch = DrawnTestDir::new();
        let dir = &scratch.0;
        let k1 = "0123456789abcdef0123456789abcdef";
        let k2 = "fedcba9876543210fedcba9876543210";
        std::fs::write(dir.join(DRAWN_FILE), format!(" {k1} \n\n{k2}\n{k1}\n")).unwrap();
        let read = read_key_file(dir, DRAWN_FILE);
        assert_eq!(read, HashSet::from([k1.to_owned(), k2.to_owned()]));
    }

    #[test]
    fn visiting_recipes_stops_at_the_start_of_a_bad_record() {
        let recipe = [0u8, 0];
        let mut file = TAG.to_vec();
        file.extend_from_slice(&2u32.to_le_bytes());
        file.extend_from_slice(&recipe);
        let whole = file.len() as u64;
        for body in [&[1u8, 255][..], &recipe] {
            file.extend_from_slice(&(body.len() as u32).to_le_bytes());
            file.extend_from_slice(body);
        }
        let raw: Arc<[u8]> = Arc::from(file);
        let mut visited = 0;
        assert_eq!(visit_listed(&raw, |_| visited += 1), whole);
        assert_eq!(visited, 1);
        let (ranges, scan_whole) = scan_record_ranges(&raw);
        assert_eq!(scan_whole, whole);
        assert_eq!(ranges.len(), 1);
        assert!(decode_record(&raw, ranges[0].0, ranges[0].1).is_some());

        let wrong: Arc<[u8]> = Arc::from(b"wrong tag".as_slice());
        assert_eq!(visit_listed(&wrong, |_| panic!("unexpected recipe")), 0);
    }

    struct DrawnTestDir(std::path::PathBuf);

    impl DrawnTestDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "xiaohu-drawn-recovery-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for DrawnTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_dirs_made_at_once_on_many_threads_are_all_different() {
        const THREADS: usize = 16;
        for _ in 0..50 {
            let start = std::sync::Barrier::new(THREADS);
            let paths: Vec<std::path::PathBuf> = std::thread::scope(|s| {
                let made: Vec<_> = (0..THREADS)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            let dir = DrawnTestDir::new();
                            let path = dir.0.clone();
                            std::mem::forget(dir);
                            path
                        })
                    })
                    .collect();
                made.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let mut unique = paths.clone();
            unique.sort();
            unique.dedup();
            for path in &unique {
                let _ = std::fs::remove_dir_all(path);
            }
            assert_eq!(unique.len(), paths.len(), "two test folders got one name");
        }
    }

    struct FailAfter {
        file: std::fs::File,
        remaining: usize,
    }

    impl Write for FailAfter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                return Err(std::io::Error::other("simulated partial write"));
            }
            let take = buf.len().min(self.remaining);
            let written = self.file.write(&buf[..take])?;
            self.remaining -= written;
            Ok(written)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    fn save_draws(dir: &Path, disk: &mut Option<Disk>, keys: &[&str]) {
        let disk = disk.get_or_insert_with(|| Disk {
            whole: 0,
            pipeline_count: 0,
            shaders_whole: 0,
            drawn: HashSet::new(),
            drawn_whole: 0,
        });
        let mut new_drawn: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
        if new_drawn.iter().any(|key| !disk.drawn.contains(key)) {
            disk.append_drawn(&dir.join(DRAWN_FILE), &mut new_drawn).unwrap();
            disk.drawn.extend(new_drawn);
        }
    }

    #[test]
    fn drawn_retry_keeps_complete_lines_and_replaces_only_the_fragment() {
        let scratch = DrawnTestDir::new();
        let dir = &scratch.0;
        let path = dir.join(DRAWN_FILE);
        let mut disk = None;
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let c = "c".repeat(32);
        let d = "d".repeat(32);
        save_draws(dir, &mut disk, &[&a]);

        // One whole line and a prefix made it to disk before the batch failed.
        let mut writer = FailAfter {
            file: std::fs::OpenOptions::new().append(true).open(&path).unwrap(),
            remaining: 33 + 13,
        };
        assert!(writer.write_all(format!("{b}\n{c}\n").as_bytes()).is_err());
        drop(writer);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 33 + 33 + 13);

        // A new draw can arrive before the failed batch is retried.
        save_draws(dir, &mut disk, &[&d, &b, &c]);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{a}\n{b}\n{d}\n{c}\n")
        );
    }

    #[test]
    fn drawn_restart_keeps_a_full_key_without_a_newline_but_drops_a_short_tail() {
        let scratch = DrawnTestDir::new();
        let dir = &scratch.0;
        let path = dir.join(DRAWN_FILE);
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let c = "c".repeat(32);
        for len in [0, 1, 13, 31, 32] {
            std::fs::write(&path, format!("{a}\r\n{}", &b[..len])).unwrap();
            save_draws(dir, &mut None, &[&c, &b]);
            let expected = if len == 32 {
                format!("{a}\r\n{b}\n{c}\n")
            } else {
                format!("{a}\r\n{c}\n{b}\n")
            };
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                expected,
                "tail of {len} bytes"
            );
        }
    }

    #[test]
    fn drawn_recovery_preserves_unfamiliar_unterminated_records() {
        let scratch = DrawnTestDir::new();
        let path = scratch.0.join(DRAWN_FILE);
        let key = "a".repeat(32);
        let next = "c".repeat(32);
        for tail in ["legacy-key", &"b".repeat(33), &format!(" {key} ")] {
            std::fs::write(&path, tail).unwrap();
            save_draws(&scratch.0, &mut None, &[&next]);
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("{tail}\n{next}\n")
            );
        }
    }

    #[test]
    #[ignore = "offline timing: XIAOHU_LIST_BENCH_DIR is a private, populated pipeline cache"]
    fn compare_listed_shader_resolution() {
        use std::time::Instant;
        let Some(dir) = std::env::var_os("XIAOHU_LIST_BENCH_DIR").map(std::path::PathBuf::from) else { return };
        let recipes = parse(Arc::from(std::fs::read(dir.join(FILE)).unwrap())).0;
        let bytes = std::fs::read(dir.join(SHADERS_FILE)).unwrap();
        let mut expected = None;
        for fast in [false, true, true, false] {
            let began = Instant::now();
            let mut stored = ListedShaders::new(&bytes);
            let mut used = 0;
            let mut fingerprint = blake3::Hasher::new();
            for r in &recipes {
                for (stage, short) in &r.shaders {
                    let s = if fast {
                        stored.resolve(stage, short).unwrap()
                    } else {
                        super::super::shader(stage, stored.0.get(short).unwrap().1)
                    };
                    fingerprint.update(s.stage.as_bytes());
                    fingerprint.update(s.hash.as_bytes());
                    used += 1;
                }
            }
            let digest = fingerprint.finalize();
            assert_eq!(expected.get_or_insert(digest), &digest);
            println!(
                "listed resolver cached={fast} records={} references={used} containers={} ms={:.2}",
                recipes.len(),
                stored.0.len(),
                began.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}
