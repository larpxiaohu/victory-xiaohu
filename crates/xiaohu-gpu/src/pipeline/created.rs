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
use std::io::{Seek, SeekFrom, Write};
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

/// This run's creations: their keys and their shaders' hashes, and what
/// of them is not looked up in the files yet (records by key, containers
/// by hash); and the pipelines a draw asked a quad mask variant of.
#[derive(Default)]
struct Noted {
    keys: HashSet<String>,
    fresh: Vec<(String, Vec<u8>)>,
    shaders: HashSet<String>,
    fresh_shaders: Vec<(String, Vec<u8>)>,
    quads: HashSet<String>,
    fresh_quads: Vec<String>,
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
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.keys.insert(key.to_owned()) {
        noted.fresh.push((key.to_owned(), record.body()));
        for s in shaders {
            if noted.shaders.insert(s.hash.clone()) {
                noted.fresh_shaders.push((s.hash.clone(), s.container.clone()));
            }
        }
    }
}

/// A draw asked for the quad mask variant of the pipeline with `key`.
pub(crate) fn note_quad(key: &str) {
    if super::blobs::dir().is_none() {
        return;
    }
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Noted::default);
    if noted.quads.insert(key.to_owned()) {
        noted.fresh_quads.push(key.to_owned());
    }
}

/// Whether anything waits for a save.
pub(crate) fn waiting() -> bool {
    NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|n| !n.fresh.is_empty() || !n.fresh_shaders.is_empty() || !n.fresh_quads.is_empty())
}

/// The files as the saves of this run know them: the keys of the list's
/// records, the hashes of the stored containers, each file's length up to
/// its last whole record, and the pipelines with a quad mask variant.
struct Disk {
    keys: HashSet<String>,
    whole: u64,
    shaders: HashSet<String>,
    shaders_whole: u64,
    quads: HashSet<String>,
}

static DISK: Mutex<Option<Disk>> = Mutex::new(None);

/// Cached `(shader_hashes, shaders_whole)` from the startup scan of
/// `created-shaders.bin` (`ListedShaders::new_and_cache_disk`) so the first
/// `save()` does not re-read and re-BLAKE3-hash the entire shader store.
static SCANNED_SHADERS: Mutex<Option<(HashSet<String>, u64)>> = Mutex::new(None);

/// Cached `(pipeline_keys, whole)` from the startup scan of
/// `created-pipelines.bin` (`make::listed`) so the first `save()` does not
/// re-read, re-parse, and re-hash 83,909 pipeline records at t=20 s.
static SCANNED_PIPELINES: Mutex<Option<(HashSet<String>, u64)>> = Mutex::new(None);

/// Hands the pipeline keys and valid byte length scanned at startup to [`save`]
/// so the first save never re-reads and re-parses `created-pipelines.bin`.
#[allow(dead_code)]
pub(crate) fn cache_scanned_pipeline_keys(keys: HashSet<String>, whole: u64) {
    *SCANNED_PIPELINES.lock().unwrap_or_else(|e| e.into_inner()) = Some((keys, whole));
}

/// Writes `bodies`, each behind its length, at `whole` of the file at
/// `path` (behind `tag` in a new file); the file's length then.
fn append(path: &Path, whole: u64, tag: &[u8; 8], bodies: &[(String, Vec<u8>)]) -> std::io::Result<u64> {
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
    // Held over the writes: one save at a time.
    let mut disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
    let (fresh, fresh_shaders, fresh_quads) = {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let noted = noted.as_mut()?;
        (
            std::mem::take(&mut noted.fresh),
            std::mem::take(&mut noted.fresh_shaders),
            std::mem::take(&mut noted.fresh_quads),
        )
    };
    if fresh.is_empty() && fresh_shaders.is_empty() && fresh_quads.is_empty() {
        return None;
    }
    let disk = disk.get_or_insert_with(|| {
        let (keys, whole) = SCANNED_PIPELINES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| {
                let raw: Arc<[u8]> = Arc::from(std::fs::read(dir.join(FILE)).unwrap_or_default());
                let (records, whole) = parse(raw);
                (records.iter().map(Listed::key).collect(), whole)
            });
        let (shaders, shaders_whole) = SCANNED_SHADERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| {
                let mut shaders = HashSet::new();
                let shaders_whole = visit_shaders(
                    &std::fs::read(dir.join(SHADERS_FILE)).unwrap_or_default(),
                    |hash, _| {
                        shaders.insert(hash.to_hex()[..16].to_owned());
                    },
                );
                (shaders, shaders_whole)
            });
        Disk {
            keys,
            whole,
            shaders,
            shaders_whole,
            quads: quads(),
        }
    });
    let new_shaders: Vec<_> = fresh_shaders.into_iter().filter(|(hash, _)| !disk.shaders.contains(hash)).collect();
    let new: Vec<_> = fresh.into_iter().filter(|(key, _)| !disk.keys.contains(key)).collect();
    let new_quads: Vec<_> = fresh_quads.into_iter().filter(|key| !disk.quads.contains(key)).collect();
    let put_back = |new_shaders, new, new_quads: Vec<String>| {
        if let Some(noted) = NOTED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            noted.fresh_shaders.extend::<Vec<_>>(new_shaders);
            noted.fresh.extend::<Vec<_>>(new);
            noted.fresh_quads.extend(new_quads);
        }
    };
    if !new_shaders.is_empty() {
        match append(&dir.join(SHADERS_FILE), disk.shaders_whole, SHADERS_TAG, &new_shaders) {
            Ok(whole) => {
                disk.shaders_whole = whole;
                disk.shaders.extend(new_shaders.into_iter().map(|(hash, _)| hash));
            }
            Err(e) => {
                put_back(new_shaders, new, new_quads);
                return Some(Err(e));
            }
        }
    }
    if !new.is_empty() {
        match append(&dir.join(FILE), disk.whole, TAG, &new) {
            Ok(whole) => disk.whole = whole,
            Err(e) => {
                put_back(Vec::new(), new, new_quads);
                return Some(Err(e));
            }
        }
    }
    let count = new.len();
    disk.keys.extend(new.into_iter().map(|(key, _)| key));
    if !new_quads.is_empty() {
        let written = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(QUADS_FILE)).and_then(|mut file| {
            file.write_all(new_quads.iter().map(|key| format!("{key}\n")).collect::<String>().as_bytes())
        });
        match written {
            Ok(()) => disk.quads.extend(new_quads),
            Err(e) => {
                put_back(Vec::new(), Vec::new(), new_quads);
                return Some(Err(e));
            }
        }
    }
    Some(Ok((count, disk.keys.len())))
}

/// Fast linear scan collecting complete shader container slices and the valid
/// byte length up to the last whole record.
fn scan_shader_slices<'a>(bytes: &'a [u8]) -> (Vec<&'a [u8]>, u64) {
    if !bytes.starts_with(SHADERS_TAG) {
        return (Vec::new(), 0);
    }
    let mut at = Reader::new(bytes, SHADERS_TAG.len());
    let mut whole = SHADERS_TAG.len();
    let mut slices = Vec::new();
    while let Some(container) = at.u32().and_then(|len| at.bytes(len as usize)) {
        whole += 4 + container.len();
        slices.push(container);
    }
    (slices, whole as u64)
}

/// Hashes complete shader container slices in parallel across up to 16 threads,
/// preserving record order.
fn hash_shader_slices<'a>(slices: &[&'a [u8]]) -> Vec<(blake3::Hash, &'a [u8])> {
    if slices.is_empty() {
        return Vec::new();
    }
    let threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(16);
    if threads <= 1 || slices.len() < 32 {
        return slices.iter().map(|&c| (blake3::hash(c), c)).collect();
    }
    let workers = threads.min(slices.len());
    let chunk_size = slices.len().div_ceil(workers);
    let mut out = Vec::with_capacity(slices.len());
    std::thread::scope(|scope| {
        let handles: Vec<_> = slices
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|&c| (blake3::hash(c), c))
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
    let (slices, whole) = scan_shader_slices(bytes);
    for (hash, container) in hash_shader_slices(&slices) {
        visit(hash, container);
    }
    whole
}

pub(crate) fn container_bytes() -> Vec<u8> {
    super::blobs::dir().and_then(|dir| std::fs::read(dir.join(SHADERS_FILE)).ok()).unwrap_or_default()
}

/// The listed thread owns this index. Many recipes name the same shader: a
/// repeat should neither hash its bytes again nor contend with live creations.
pub(crate) struct ListedShaders<'a>(HashMap<String, (blake3::Hash, &'a [u8], Option<Arc<Shader>>)>);

impl<'a> ListedShaders<'a> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        let (slices, _) = scan_shader_slices(bytes);
        let hashed = hash_shader_slices(&slices);
        let mut entries = HashMap::with_capacity(hashed.len());
        for (full, container) in hashed {
            entries.insert(full.to_hex()[..16].to_owned(), (full, container, None));
        }
        Self(entries)
    }

    /// Scans `created-shaders.bin` once for startup prewarm (hashing containers
    /// in parallel) and hands the resulting hash set + valid byte length to
    /// [`save`] so the first save never re-reads and re-hashes the shader store.
    pub(crate) fn new_and_cache_disk(bytes: &'a [u8]) -> Self {
        let (slices, whole) = scan_shader_slices(bytes);
        let hashed = hash_shader_slices(&slices);
        let mut entries = HashMap::with_capacity(hashed.len());
        for (full, container) in hashed {
            entries.insert(full.to_hex()[..16].to_owned(), (full, container, None));
        }
        let keys: HashSet<String> = entries.keys().cloned().collect();
        *SCANNED_SHADERS.lock().unwrap_or_else(|e| e.into_inner()) = Some((keys, whole));
        Self(entries)
    }

    pub(crate) fn resolve(&mut self, stage: &'static str, short: &str) -> Option<Arc<Shader>> {
        let (full, bytes, held) = self.0.get_mut(short)?;
        Some(held.get_or_insert_with(|| super::shader_hashed(stage, bytes, *full)).clone())
    }
}

/// The keys of the pipelines a draw of some run asked a quad mask variant
/// of.
pub(crate) fn quads() -> HashSet<String> {
    let Some(dir) = super::blobs::dir() else { return HashSet::new() };
    let listed = std::fs::read_to_string(dir.join(QUADS_FILE)).unwrap_or_default();
    listed.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect()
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
    })
}

/// The records of a file's bytes, and the length up to the last whole one
/// (0 for a file of another tag, or none).
fn parse(bytes: Arc<[u8]>) -> (Vec<Listed>, u64) {
    let mut records = Vec::new();
    if !bytes.starts_with(TAG) {
        return (records, 0);
    }
    let mut at = Reader::new(&bytes, TAG.len());
    let mut whole = TAG.len();
    while let Some((len, record)) = at
        .u32()
        .and_then(|len| Some((len, at.take_range(len as usize)?)))
        .and_then(|(len, (start, end))| listed(&bytes, start, end).map(|l| (len, l)))
    {
        whole += 4 + len as usize;
        records.push(record);
    }
    (records, whole as u64)
}

/// Every creation the file holds and the valid byte length up to its last
/// whole record; empty and `0` with no cache folder or no file.
pub(crate) fn list_with_whole() -> (Vec<Listed>, u64) {
    let Some(dir) = super::blobs::dir() else {
        return (Vec::new(), 0);
    };
    let raw: Arc<[u8]> = Arc::from(std::fs::read(dir.join(FILE)).unwrap_or_default());
    parse(raw)
}

/// Every creation the file holds; empty with no cache
/// folder or no file.
#[allow(dead_code)]
pub(crate) fn list() -> Vec<Listed> {
    list_with_whole().0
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

        let (records, parsed_whole) = parse(Arc::from(file));
        assert_eq!(parsed_whole, whole);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].shaders, vec![("vertex", shader.hash.clone())]);
        let g = records[0].graphics().expect("stream record has graphics state");
        assert!(g.describe_str().contains("305419896")); // 0x1234_5678 in decimal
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
