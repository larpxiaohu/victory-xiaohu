//! The title's alias pool on the host: its resources' host copies share
//! memory where the title has them share physical pages.
//!
//! The title's render targets, the other textures its passes write and its
//! pass-lifetime buffers lie in one reservation, the alias pool, whose
//! address pages show few physical pages: resources whose passes do not
//! overlap are given the same pages.
//! A drive as a Series S had 1,739 MiB of addresses over 360 MiB of pages.
//! A host copy of memory of its own for each resource holds what the
//! addresses come to, not what the pages do: 1,072 MiB for the 530
//! resources used in one run, 1,645 for all 644.
//!
//! Here the pool's resources are placed in one heap, and two of them
//! overlap in it only if the title has them share a physical page. That
//! restriction is what makes the title's own records enough: the title
//! takes a resource into use by a barrier from the undefined layout, with
//! the discard flag or a clear behind it for a texture, and at that barrier
//! puts every resource that shares a page with it back to undefined
//! (`crate::barriers` passes them unchanged), which is what D3D12 asks of
//! resources that share memory. Two resources the title does not have
//! share get no such barriers between them, however far apart their passes
//! are, so they never overlap here. The title's pages cannot be followed
//! page by page: it gives a resource pages that are not next to each
//! other, and a placed resource is one range of its heap. So the layer
//! packs them itself under the restriction, which came to 387 MiB for
//! those 530 resources and 476 for the 644.
//!
//! **The members** are the title's objects at addresses in the pool
//! ([`member`], at `crate::resource` `create_at_address`; [`gone`] at their
//! end). The title places the pool and creates every object of it before
//! any is used, at start-up and again at a frame reset, where it frees the
//! reservation and takes a new one.
//!
//! **The layout** of a reservation is made at the first host copy asked
//! for in it ([`texture`], [`buffer`]): each member's size and alignment
//! from the device, the physical pages under it from `xiaohu_hle`
//! (`crate::regions::pool_pages`), the members packed largest first at the
//! lowest offset where everything they would overlap shares a page with
//! them, and a heap of what that comes to. A host whose heaps hold one kind
//! of resource gets a heap for targets, one for other textures and one for
//! buffers. A member made after the layout, or whose description is not
//! the one laid out, gets memory of its own as before (counted).
//!
//! A placed resource holds its heap (private data), so a layout whose
//! reservation the title freed is dropped here and its heap goes with the
//! last resource in it.
//!
//! Sharing is for a card that has no room for a host copy each
//! (`crate::cardmem::share_pool`); with room, nothing here is used.
//!
//! Lock order: [`STATE`] is taken under a texture's own lock
//! (`crate::resource` `hosted`); a buffer's copy asks for its place with no
//! lock of `crate::shadow`'s held. Under it only the reservations' lock
//! (`crate::regions`) is taken, and `xiaohu_hle`'s table of pages is
//! asked without waiting for it. A place is fixed per member and nothing
//! is reserved by asking: a copy made and let go unused (another thread's
//! was stored first) leaves nothing behind.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_FEATURE_D3D12_OPTIONS, D3D12_FEATURE_DATA_D3D12_OPTIONS, D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_FLAGS, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_HEAP_TIER_2, ID3D12Heap,
    ID3D12Resource,
};
use windows::core::{GUID, HRESULT, IUnknown, Interface};

use Ordering::Relaxed;

const PAGE: usize = 64 << 10;

/// A title object at an address of the pool.
struct Member {
    /// The object (several may be made at one address; the last is the
    /// member).
    object: usize,
    /// The end of its title memory.
    end: usize,
    /// Its host copy's description (a buffer's: its bytes on 64 KiB), and
    /// the formats a texture's host copy is made castable to
    /// (`crate::formatviews::casts_for`).
    desc: D3D12_RESOURCE_DESC,
    casts: Box<[u32]>,
}

/// Where a member's host copy lies.
struct Place {
    heap: usize,
    offset: u64,
    desc: D3D12_RESOURCE_DESC,
}

/// A reservation's layout.
struct Layout {
    /// Unique monotonic id for this layout (stored as private data on every
    /// resource placed in its heaps so retired-pool descriptor slots can be
    /// identified without ABA on raw COM pointers).
    id: u64,
    range: (usize, usize),
    /// Which placement of the pool it is of
    /// (`crate::regions::pool_placements`).
    placement: u64,
    heaps: Vec<ID3D12Heap>,
    places: HashMap<usize, Place>,
}

/// Frames a retired alias pool waits before arming its GPU-fence token for
/// `HostHeap::kept` cleanup: matches the title's `g_frame_render_counter + 2`
/// wait (`crate::texevents::LINGER_FRAMES`) so any command list recorded on a
/// title thread across the reset has closed and been submitted.
pub(crate) const POOL_RETIRE_FRAMES: u64 = 2;

/// Parses `XIAOHU_POOL_RETIRE` / `VICTORY_POOL_RETIRE` (default ON; `0`/`off`/
/// `false`/`no` disables retired alias-pool descriptor slot cleanup for bisecting).
pub(crate) fn parse_pool_retire_env(raw: Option<&str>) -> bool {
    !matches!(
        raw.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("0" | "off" | "false" | "no")
    )
}

/// Whether retired alias-pool `HostHeap::kept` cleanup is enabled (read once at
/// start; ON by default, `XIAOHU_POOL_RETIRE=0` / `VICTORY_POOL_RETIRE=0` turns
/// it off).
pub(crate) fn pool_retire_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let raw = std::env::var("XIAOHU_POOL_RETIRE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("VICTORY_POOL_RETIRE")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let on = parse_pool_retire_env(raw.as_deref());
        tracing::info!(
            "alias pool: retired-pool descriptor slot cleanup {} (XIAOHU_POOL_RETIRE / VICTORY_POOL_RETIRE, settle {} frames + GPU fence)",
            if on { "on" } else { "off" },
            POOL_RETIRE_FRAMES
        );
        on
    })
}

/// Ensures the one-line startup log for `XIAOHU_POOL_RETIRE` is emitted once.
pub(crate) fn log_pool_retire_setting() {
    let _ = pool_retire_enabled();
}

static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);
static POOLS_ALIVE: AtomicU64 = AtomicU64::new(0);
static HEAPS_ALIVE: AtomicU64 = AtomicU64::new(0);
static BYTES_ALIVE: AtomicU64 = AtomicU64::new(0);
static POOLS_FREED: AtomicU64 = AtomicU64::new(0);

/// Live alias pools and heaps currently alive on the host device:
/// `(pools_alive, heaps_alive, bytes_alive)`. Backed by private-data COM tags
/// on each heap, so counts drop at exact D3D12 heap destruction.
pub(crate) fn alive() -> (u64, u64, u64) {
    (
        POOLS_ALIVE.load(Relaxed),
        HEAPS_ALIVE.load(Relaxed),
        BYTES_ALIVE.load(Relaxed),
    )
}

/// Active layout ids currently held in `STATE.layouts` (non-retired pools).
pub(crate) fn active_pool_ids() -> Vec<u64> {
    let g = state();
    g.as_ref()
        .map(|s| s.layouts.iter().map(|l| l.id).collect())
        .unwrap_or_default()
}

struct PoolLive;

impl PoolLive {
    fn new() -> Arc<Self> {
        POOLS_ALIVE.fetch_add(1, Relaxed);
        Arc::new(Self)
    }
}

impl Drop for PoolLive {
    fn drop(&mut self) {
        POOLS_ALIVE.fetch_sub(1, Relaxed);
        POOLS_FREED.fetch_add(1, Relaxed);
    }
}

/// Private-data COM object attached to every alias-pool `ID3D12Heap` to track
/// exact live heap count, bytes, and live pool count until D3D12 destroys it.
#[repr(C)]
struct PoolHeapTag {
    methods: &'static PoolHeapTagMethods,
    refs: AtomicU32,
    bytes: u64,
    _pool: Arc<PoolLive>,
}

#[repr(C)]
struct PoolHeapTagMethods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static POOL_HEAP_TAG_METHODS: PoolHeapTagMethods = PoolHeapTagMethods {
    query: PoolHeapTag::query,
    add_ref: PoolHeapTag::add_ref,
    release: PoolHeapTag::release,
};

/// {C3A9E147-2D4B-4F88-9E12-7A4C0E5B8F31}
const POOL_LIVE_KEY: GUID = GUID::from_u128(0xc3a9e147_2d4b_4f88_9e12_7a4c0e5b8f31);
/// {5D84A712-B630-4C91-A0E3-19F6C4B2D805}
const POOL_ID_KEY: GUID = GUID::from_u128(0x5d84a712_b630_4c91_a0e3_19f6c4b2d805);

impl PoolHeapTag {
    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: caller's out pointer and live `PoolHeapTag`.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                PoolHeapTag::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: live `PoolHeapTag`.
        unsafe { &*this.cast::<PoolHeapTag>() }.refs.fetch_add(1, Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: live `PoolHeapTag`.
        let left = unsafe { &*this.cast::<PoolHeapTag>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: last reference, allocated by `Box::into_raw` in `track_heap`.
            let tag = unsafe { Box::from_raw(this.cast::<PoolHeapTag>()) };
            HEAPS_ALIVE.fetch_sub(1, Relaxed);
            BYTES_ALIVE.fetch_sub(tag.bytes, Relaxed);
            drop(tag);
        }
        left
    }
}

fn track_heap(heap: &ID3D12Heap, bytes: u64, pool: Arc<PoolLive>) {
    let tag = Box::into_raw(Box::new(PoolHeapTag {
        methods: &POOL_HEAP_TAG_METHODS,
        refs: AtomicU32::new(1),
        bytes,
        _pool: pool,
    }));
    // SAFETY: valid minimal COM object owned by `unknown`.
    let unknown = unsafe { IUnknown::from_raw(tag.cast()) };
    HEAPS_ALIVE.fetch_add(1, Relaxed);
    BYTES_ALIVE.fetch_add(bytes, Relaxed);
    // SAFETY: plain private-data attachment on a live heap; on failure `unknown`
    // drops here and rolls back the counts.
    let _ = unsafe { heap.SetPrivateDataInterface(&POOL_LIVE_KEY, &unknown) };
}

/// Pure two-stage retirement queue for dropped alias-pool layouts:
/// 1. `WaitFrames`: holds `pool_id` until `current_frame >= retire_frame + POOL_RETIRE_FRAMES`
///    so every command list recorded across the reset has been closed and submitted.
/// 2. `WaitFence`: once frame-settled, arms a GPU fence token via `crate::host::retire`
///    and waits until `done` becomes `true` (every submission started or registering
///    through `retire_frame + POOL_RETIRE_FRAMES` has finished on the GPU).
/// Only then is `pool_id` returned for `HostHeap::kept` descriptor-slot cleanup.
#[derive(Default)]
struct RetireQueue {
    entries: Vec<RetireEntry>,
}

struct RetireEntry {
    pool_id: u64,
    stage: RetireStage,
}

enum RetireStage {
    WaitFrames { retire_frame: u64 },
    WaitFence { done: Arc<AtomicBool> },
}

/// Token queued into `crate::host::retire`: drops inside `host::bury` (or under
/// the idle retire gate) only after every submission started or registering at
/// enqueue time has finished on the GPU.
struct PoolFenceToken {
    done: Arc<AtomicBool>,
}

impl Drop for PoolFenceToken {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
    }
}

impl RetireQueue {
    fn push(&mut self, pool_id: u64, retire_frame: u64) {
        if self.entries.iter().any(|e| e.pool_id == pool_id) {
            return;
        }
        self.entries.push(RetireEntry {
            pool_id,
            stage: RetireStage::WaitFrames { retire_frame },
        });
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Advances frame-settled entries into `WaitFence` (calling `arm_fence` to
    /// schedule completion notification after in-flight GPU work) and drains
    /// fence-completed `pool_id`s that are now safe to sweep.
    fn poll(&mut self, current_frame: u64, mut arm_fence: impl FnMut(Arc<AtomicBool>)) -> Vec<u64> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            let entry = &mut self.entries[i];
            match &entry.stage {
                RetireStage::WaitFrames { retire_frame } => {
                    if current_frame >= retire_frame.saturating_add(POOL_RETIRE_FRAMES) {
                        let done = Arc::new(AtomicBool::new(false));
                        arm_fence(Arc::clone(&done));
                        if done.load(Ordering::Acquire) {
                            // GPU was already idle when the fence token ran.
                            let finished = self.entries.swap_remove(i);
                            ready.push(finished.pool_id);
                            continue;
                        }
                        entry.stage = RetireStage::WaitFence { done };
                    }
                    i += 1;
                }
                RetireStage::WaitFence { done } => {
                    if done.load(Ordering::Acquire) {
                        let finished = self.entries.swap_remove(i);
                        ready.push(finished.pool_id);
                    } else {
                        i += 1;
                    }
                }
            }
        }
        ready
    }
}

static RETIRE_QUEUE: Mutex<RetireQueue> = Mutex::new(RetireQueue { entries: Vec::new() });
static RETIRE_PENDING: AtomicU64 = AtomicU64::new(0);
static LAST_CHECKED_PLACEMENT: AtomicU64 = AtomicU64::new(0);

fn enqueue_retire(pool_id: u64) {
    if !pool_retire_enabled() {
        return;
    }
    let frame = crate::frame::current();
    let mut q = RETIRE_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let before = q.entries.len();
    q.push(pool_id, frame);
    if q.entries.len() > before {
        RETIRE_PENDING.fetch_add(1, Relaxed);
    }
}

/// Drops any cached layouts whose reservation/placement has been freed by the
/// title and schedules their pool ids for fence-safe descriptor-slot cleanup.
fn retire_stale_layouts() {
    let placement = crate::regions::pool_placements();
    let live = crate::regions::pool_ranges();
    let dropped_ids: Vec<u64> = {
        let mut g = state();
        let Some(s) = g.as_mut() else {
            LAST_CHECKED_PLACEMENT.store(placement, Relaxed);
            return;
        };
        let mut gone = Vec::new();
        s.layouts.retain(|l| {
            let keep = l.placement == placement && live.contains(&l.range);
            if !keep {
                gone.push(l.id);
            }
            keep
        });
        s.refused.retain(|r| r.2 == placement && live.contains(&(r.0, r.1)));
        gone
    };
    LAST_CHECKED_PLACEMENT.store(placement, Relaxed);
    for id in dropped_ids {
        enqueue_retire(id);
    }
}

/// Called from `Host::texture_send` on the submitter thread before the new
/// submission's command lists execute: advances retiring alias pools through
/// `WaitFrames -> WaitFence` and clears/remakes any `HostHeap::kept` slots
/// pointing into fence-completed retired pools.
///
/// Fast path during steady play (no pool retiring, placement unchanged):
/// two relaxed atomic loads.
pub(crate) fn sweep_retired() {
    if !pool_retire_enabled() {
        return;
    }
    let placement = crate::regions::pool_placements();
    if placement != LAST_CHECKED_PLACEMENT.load(Relaxed) {
        retire_stale_layouts();
    }
    if RETIRE_PENDING.load(Relaxed) == 0 {
        return;
    }
    let current_frame = crate::frame::current();
    let mut to_arm: Vec<Arc<AtomicBool>> = Vec::new();
    let ready: Vec<u64> = {
        let mut q = RETIRE_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let ready = q.poll(current_frame, |done| to_arm.push(done));
        RETIRE_PENDING.store(q.entries.len() as u64, Relaxed);
        ready
    };
    // Queue fence tokens outside `RETIRE_QUEUE` lock so lock order stays clean.
    for done in to_arm {
        crate::host::retire(PoolFenceToken { done });
    }
    if ready.is_empty() {
        return;
    }
    let (nulled, remade) = crate::descriptor::retire_pool_slots(&ready);
    let active = active_pool_ids();
    let remaining_retired_slots = crate::descriptor::count_retired_pool_slots(&active);
    let (pools_alive, heaps_alive, bytes_alive) = alive();
    tracing::info!(
        "alias pool: retired pool(s) {:?}: swept {} kept descriptor slot(s) ({} nulled, {} remade, {} still in retired pools); \
         {} pool(s) alive ({} heap(s), {} MB)",
        ready,
        nulled + remade,
        nulled,
        remade,
        remaining_retired_slots,
        pools_alive,
        heaps_alive,
        bytes_alive >> 20,
    );
}

#[derive(Default)]
struct State {
    /// By address.
    members: BTreeMap<usize, Member>,
    layouts: Vec<Layout>,
    /// Reservations (with their placement) no heap could be made for: not
    /// tried again.
    refused: Vec<(usize, usize, u64)>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

// Since the start.
const LAID_OUT: usize = 0;
const PLACED_TEXTURES: usize = 1;
const PLACED_BUFFERS: usize = 2;
/// A host copy asked for at a pool address that the layout does not have
/// (made after it), and one whose description is not the one laid out.
const LATE: usize = 3;
const UNLIKE: usize = 4;
/// The pages could not be asked without waiting; a heap was refused; a
/// placement was refused (the caller then makes the copy on its own).
const BUSY: usize = 5;
const NO_HEAP: usize = 6;
const REFUSED: usize = 7;
const COUNTS: usize = 8;
static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
/// Of the layout made last: members, the bytes of a host copy each, the
/// heaps' bytes.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The title made `object`, of host description `desc`, at `[address,
/// end)` (a buffer's: its bytes on 64 KiB): a member, if the address is in
/// the pool.
/// `casts`: the formats a texture's host copy is made castable to.
pub(crate) fn member(object: usize, address: usize, end: usize, desc: D3D12_RESOURCE_DESC, casts: Box<[u32]>) {
    if crate::regions::pool_range_of(address).is_none() {
        return;
    }
    state().get_or_insert_with(State::default).members.insert(address, Member { object, end, desc, casts });
}

/// `object` at `address` ended.
pub(crate) fn gone(object: usize, address: usize) {
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    if s.members.get(&address).is_some_and(|m| m.object == object) {
        s.members.remove(&address);
    }
}

/// Where the host copy of the texture at `address`, of host description
/// `desc`, is placed: the heap, the offset, and the layout's unique pool id.
/// `None`: it is made with memory of its own.
pub(crate) fn texture(address: usize, desc: &D3D12_RESOURCE_DESC) -> Option<(ID3D12Heap, u64, u64)> {
    let found = place(address, desc);
    if found.is_some() {
        COUNT[PLACED_TEXTURES].fetch_add(1, Relaxed);
    }
    found
}

/// As [`texture`], for the host copy of the buffer at `address` of `size`
/// bytes (on 64 KiB).
pub(crate) fn buffer(address: usize, size: u64) -> Option<(ID3D12Heap, u64, u64)> {
    let found = place(address, &buffer_desc(size));
    if found.is_some() {
        COUNT[PLACED_BUFFERS].fetch_add(1, Relaxed);
    }
    found
}

/// A placement the host refused: the caller made the copy on its own.
pub(crate) fn refused() {
    COUNT[REFUSED].fetch_add(1, Relaxed);
}

/// `resource`, placed in `heap`, holds it until the host destroys it.
/// `false` where it cannot be made to (said once): the caller lets the
/// resource go and makes the copy on its own.
pub(crate) fn hold(resource: &ID3D12Resource, heap: &ID3D12Heap) -> bool {
    // {8E0B2F64-6C1D-4E57-9A33-51D0C7A4E2B9}
    const KEY: windows::core::GUID = windows::core::GUID::from_u128(0x8e0b2f64_6c1d_4e57_9a33_51d0c7a4e2b9);
    // SAFETY: a plain call on a live object; the host takes a reference of
    // its own to the heap and releases it when it destroys the resource.
    match unsafe { resource.SetPrivateDataInterface(&KEY, heap) } {
        Ok(()) => true,
        Err(e) => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::warn!(error = %e, "alias pool: a resource placed in its heap could not be made to hold the heap: made on its own (said once)"));
            false
        }
    }
}

/// As [`hold`], and also tags `resource` with its alias-pool `pool_id` so
/// retired-pool cleanup can identify stale `HostHeap::kept` descriptor slots
/// directly on the live COM object without ABA on raw pointers.
pub(crate) fn hold_in_pool(resource: &ID3D12Resource, heap: &ID3D12Heap, pool_id: u64) -> bool {
    if !hold(resource, heap) {
        return false;
    }
    let bytes = pool_id.to_le_bytes();
    // SAFETY: plain 8-byte private data copy onto a live D3D12 resource.
    if let Err(e) = unsafe { resource.SetPrivateData(&POOL_ID_KEY, bytes.len() as u32, Some(bytes.as_ptr().cast())) } {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(error = %e, "alias pool: could not tag placed resource with pool id (said once)"));
    }
    true
}

/// Returns the alias-pool layout id of `resource` if it was placed in a
/// `poolheap` alias pool via [`hold_in_pool`]; `None` for committed resources,
/// streamed textures, and `ownedslab` buffers.
pub(crate) fn resource_pool_id(resource: &ID3D12Resource) -> Option<u64> {
    let mut bytes = [0u8; 8];
    let mut size = bytes.len() as u32;
    // SAFETY: plain private-data query into an 8-byte stack buffer on a live resource.
    let ok = unsafe { resource.GetPrivateData(&POOL_ID_KEY, &mut size, Some(bytes.as_mut_ptr().cast())) };
    (ok.is_ok() && size as usize == bytes.len()).then(|| u64::from_le_bytes(bytes))
}

/// The description of a host buffer of `size` bytes, as
/// `Host::uav_buffer_from` makes it.
pub(crate) fn buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_TEXTURE_LAYOUT_ROW_MAJOR};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    }
}

fn same(a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC) -> bool {
    (a.Dimension, a.Width, a.Height, a.DepthOrArraySize, a.MipLevels, a.Format, a.SampleDesc.Count, a.SampleDesc.Quality, a.Flags)
        == (b.Dimension, b.Width, b.Height, b.DepthOrArraySize, b.MipLevels, b.Format, b.SampleDesc.Count, b.SampleDesc.Quality, b.Flags)
}

fn place(address: usize, desc: &D3D12_RESOURCE_DESC) -> Option<(ID3D12Heap, u64, u64)> {
    let range = crate::regions::pool_range_of(address)?;
    if !crate::cardmem::share_pool() {
        return None;
    }
    let placement = crate::regions::pool_placements();
    let mut dropped_ids: Vec<u64> = Vec::new();
    let result = {
        let mut g = state();
        let Some(s) = g.as_mut() else {
            return None;
        };
        if !s.layouts.iter().any(|l| l.range == range && l.placement == placement) {
            // The layouts of placements before this one go, and of reservations
            // the title freed: their heaps stay with what is still placed in
            // them until retired-pool descriptor cleanup clears stale slots.
            let live = crate::regions::pool_ranges();
            s.layouts.retain(|l| {
                let keep = l.placement == placement && live.contains(&l.range);
                if !keep {
                    dropped_ids.push(l.id);
                }
                keep
            });
            s.refused.retain(|r| r.2 == placement && live.contains(&(r.0, r.1)));
            LAST_CHECKED_PLACEMENT.store(placement, Relaxed);
            if s.refused.contains(&(range.0, range.1, placement)) {
                None
            } else {
                match lay_out(&s.members, range, placement) {
                    Ok(layout) => {
                        s.layouts.push(layout);
                        let layout = s.layouts.iter().find(|l| l.range == range && l.placement == placement);
                        layout.and_then(|layout| match layout.places.get(&address) {
                            None => {
                                COUNT[LATE].fetch_add(1, Relaxed);
                                None
                            }
                            Some(place) if !same(&place.desc, desc) => {
                                COUNT[UNLIKE].fetch_add(1, Relaxed);
                                None
                            }
                            Some(place) => Some((layout.heaps[place.heap].clone(), place.offset, layout.id)),
                        })
                    }
                    Err(Why::Busy) => {
                        COUNT[BUSY].fetch_add(1, Relaxed);
                        None
                    }
                    Err(Why::NoHeap) => {
                        COUNT[NO_HEAP].fetch_add(1, Relaxed);
                        s.refused.push((range.0, range.1, placement));
                        None
                    }
                }
            }
        } else {
            let layout = s.layouts.iter().find(|l| l.range == range && l.placement == placement);
            layout.and_then(|layout| match layout.places.get(&address) {
                None => {
                    COUNT[LATE].fetch_add(1, Relaxed);
                    None
                }
                Some(place) if !same(&place.desc, desc) => {
                    COUNT[UNLIKE].fetch_add(1, Relaxed);
                    None
                }
                Some(place) => Some((layout.heaps[place.heap].clone(), place.offset, layout.id)),
            })
        }
    };
    for id in dropped_ids {
        enqueue_retire(id);
    }
    result
}

enum Why {
    Busy,
    NoHeap,
}

/// Which heap a resource of `desc` goes in on a host whose heaps hold one
/// kind: targets, other textures, buffers.
fn kind(desc: &D3D12_RESOURCE_DESC) -> usize {
    if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        2
    } else if (desc.Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)).0 != 0 {
        0
    } else {
        1
    }
}

/// The layout of reservation `range`, the pool's `placement`th, for
/// `members` (module comment).
fn lay_out(members: &BTreeMap<usize, Member>, range: (usize, usize), placement: u64) -> Result<Layout, Why> {
    let host = crate::host::host().ok_or(Why::NoHeap)?;
    let pages = crate::regions::pool_pages(range.0, range.1).ok_or(Why::Busy)?;
    // (The pages come in address order.)
    let under = |from: usize, to: usize| {
        let first = pages.partition_point(|p| p.0 < from & !(PAGE - 1));
        pages[first..].iter().take_while(move |p| p.0 < to).map(|p| p.1)
    };
    struct One {
        address: usize,
        desc: D3D12_RESOURCE_DESC,
        size: u64,
        alignment: u64,
        heap: usize,
    }
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: a plain query into a structure of the size given.
    let one_heap = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut options).cast(),
            size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS>() as u32,
        )
    }
    .is_ok()
        && options.ResourceHeapTier.0 >= D3D12_RESOURCE_HEAP_TIER_2.0;
    let mut ones: Vec<One> = Vec::new();
    let mut by_page: HashMap<[usize; 2], Vec<usize>> = HashMap::new();
    for (&address, m) in members.range(range.0..range.1) {
        // One the title gave no pages has no memory of the pool's.
        let mut any = false;
        for page in under(address, m.end) {
            by_page.entry(page).or_default().push(ones.len());
            any = true;
        }
        if !any {
            continue;
        }
        let (size, alignment) = if m.desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
            (m.desc.Width.next_multiple_of(PAGE as u64), PAGE as u64)
        } else {
            // SAFETY: a plain query on a live device.
            let info = unsafe { host.device.GetResourceAllocationInfo(0, &[m.desc]) };
            if info.SizeInBytes == u64::MAX || info.Alignment == 0 {
                by_page.values_mut().for_each(|v| v.retain(|&i| i != ones.len()));
                continue;
            }
            // What it takes made castable, where the host says: no less
            // than that.
            let castable = castable_info(host, &m.desc, &m.casts);
            (
                info.SizeInBytes.max(castable.map_or(0, |c| c.0)),
                info.Alignment.max(castable.map_or(0, |c| c.1)).max(PAGE as u64),
            )
        };
        ones.push(One { address, desc: m.desc, size, alignment, heap: if one_heap { 0 } else { kind(&m.desc) } });
    }
    let mut shares: Vec<Vec<bool>> = vec![vec![false; ones.len()]; ones.len()];
    for there in by_page.values() {
        for &i in there {
            for &j in there {
                shares[i][j] = i != j;
            }
        }
    }
    // Largest first, each at the lowest offset (0, or the end of one
    // placed) where everything placed that it would overlap shares a page
    // with it.
    let mut order: Vec<usize> = (0..ones.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(ones[i].size), ones[i].address));
    let heaps_n = if one_heap { 1 } else { 3 };
    let mut placed: Vec<Vec<(u64, u64, usize)>> = vec![Vec::new(); heaps_n];
    let mut ends: Vec<Vec<u64>> = vec![vec![0]; heaps_n];
    let mut offsets = vec![0u64; ones.len()];
    for &i in &order {
        let one = &ones[i];
        let there = &mut placed[one.heap];
        let at = ends[one.heap]
            .iter()
            .map(|&end| end.next_multiple_of(one.alignment))
            .find(|&at| there.iter().all(|&(from, to, j)| to <= at || from >= at + one.size || shares[i][j]))
            .unwrap_or(0);
        offsets[i] = at;
        there.push((at, at + one.size, i));
        let end = at + one.size;
        let ends = &mut ends[one.heap];
        if let Err(spot) = ends.binary_search(&end) {
            ends.insert(spot, end);
        }
    }
    let flags: [D3D12_HEAP_FLAGS; 3] = if one_heap {
        [D3D12_HEAP_FLAG_NONE; 3]
    } else {
        [D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES, D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS]
    };
    let id = NEXT_POOL_ID.fetch_add(1, Relaxed);
    let pool_live = PoolLive::new();
    let mut heaps: Vec<ID3D12Heap> = Vec::new();
    let mut held = 0u64;
    for (n, there) in placed.iter().enumerate() {
        let top = there.iter().map(|p| p.1).max().unwrap_or(0).max(PAGE as u64).next_multiple_of(PAGE as u64);
        let alignment = there.iter().map(|p| ones[p.2].alignment).max().unwrap_or(PAGE as u64);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: top.next_multiple_of(alignment),
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: alignment,
            Flags: flags[n],
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
        let Some(heap) = made.as_ref().ok().and(heap) else {
            tracing::warn!(
                error = ?made.err(),
                bytes = desc.SizeInBytes,
                "alias pool: no heap for its host copies: each gets memory of its own"
            );
            return Err(Why::NoHeap);
        };
        if crate::residency::alias_pool() {
            crate::residency::set_heap(&host.device, &heap, crate::residency::Priority::Critical);
        }
        crate::hostmem::heap(crate::hostmem::Pool::AliasPool, &heap);
        track_heap(&heap, desc.SizeInBytes, Arc::clone(&pool_live));
        crate::host::name(&heap, || format!("the alias pool {:#x}+{:#x}, heap {n}", range.0, range.1 - range.0));
        held += desc.SizeInBytes;
        heaps.push(heap);
    }
    let own: u64 = ones.iter().map(|o| o.size).sum();
    COUNT[LAID_OUT].fetch_add(1, Relaxed);
    LAST[0].store(ones.len() as u64, Relaxed);
    LAST[1].store(own, Relaxed);
    LAST[2].store(held, Relaxed);
    tracing::info!(
        "alias pool: {:#x}+{:#x} (pool #{id}) laid out on the host: {} members of {} with pages under them, {} MB with \
         memory of its own each, {} MB in {} heap(s), members overlapping only where the title has them share a page",
        range.0,
        range.1 - range.0,
        ones.len(),
        members.range(range.0..range.1).count(),
        own >> 20,
        held >> 20,
        heaps.len(),
    );
    let places = ones
        .iter()
        .enumerate()
        .map(|(i, o)| (o.address, Place { heap: o.heap, offset: offsets[i], desc: o.desc }))
        .collect();
    Ok(Layout { id, range, placement, heaps, places })
}

/// The size and alignment of a texture of `desc` made castable to `casts`,
/// where there are any and the host has the call that says.
fn castable_info(host: &crate::host::Host, desc: &D3D12_RESOURCE_DESC, casts: &[u32]) -> Option<(u64, u64)> {
    use windows::Win32::Graphics::Direct3D12::{D3D12_MIP_REGION, D3D12_RESOURCE_DESC1, ID3D12Device12};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    use windows::core::Interface;
    if casts.is_empty() {
        return None;
    }
    let device: ID3D12Device12 = host.device.cast().ok()?;
    let desc1 = D3D12_RESOURCE_DESC1 {
        Dimension: desc.Dimension,
        Alignment: desc.Alignment,
        Width: desc.Width,
        Height: desc.Height,
        DepthOrArraySize: desc.DepthOrArraySize,
        MipLevels: desc.MipLevels,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Layout: desc.Layout,
        Flags: desc.Flags,
        SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
    };
    let formats: Vec<DXGI_FORMAT> = casts.iter().map(|&f| DXGI_FORMAT(f as i32)).collect();
    let (count, list) = (formats.len() as u32, formats.as_ptr());
    // SAFETY: one description, its one list of `count` formats.
    let info = unsafe { device.GetResourceAllocationInfo3(0, 1, &desc1, Some(&count), Some(&list), None) };
    (info.SizeInBytes != u64::MAX && info.Alignment != 0).then_some((info.SizeInBytes, info.Alignment))
}

/// The diagnostics report's line.
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].load(Relaxed));
    let members = state().as_ref().map_or(0, |s| s.members.len());
    tracing::debug!(
        "memory of the alias pool, shared on the host (on: {}): {members} title objects in it now; layouts made {}, the last \
         of {} members, {} MB with memory of its own each, {} MB in its heaps; host copies placed in a heap since the start: \
         {} textures, {} buffers; made with memory of their own: {} not in the layout (made after it), {} of another \
         description than laid out, {} whose placement the host refused (each expected 0); layouts put off because the \
         pages' table was busy {}, heaps refused {}",
        u8::from(crate::cardmem::share_pool()),
        c[LAID_OUT],
        LAST[0].load(Relaxed),
        LAST[1].load(Relaxed) >> 20,
        LAST[2].load(Relaxed) >> 20,
        c[PLACED_TEXTURES],
        c[PLACED_BUFFERS],
        c[LATE],
        c[UNLIKE],
        c[REFUSED],
        c[BUSY],
        c[NO_HEAP],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_retire_env_defaults_on_and_disables_on_off_values() {
        assert!(parse_pool_retire_env(None));
        assert!(parse_pool_retire_env(Some("")));
        assert!(parse_pool_retire_env(Some("1")));
        assert!(parse_pool_retire_env(Some("on")));
        assert!(parse_pool_retire_env(Some("true")));
        assert!(!parse_pool_retire_env(Some("0")));
        assert!(!parse_pool_retire_env(Some("off")));
        assert!(!parse_pool_retire_env(Some("FALSE")));
        assert!(!parse_pool_retire_env(Some(" no ")));
    }

    #[test]
    fn retire_queue_waits_for_both_frame_settle_and_gpu_fence() {
        let mut q = RetireQueue::default();
        q.push(1, 100);
        // Duplicate push is ignored (does not reset frame timer).
        q.push(1, 150);

        let mut armed: Vec<Arc<AtomicBool>> = Vec::new();
        // Before POOL_RETIRE_FRAMES have elapsed: neither armed nor ready.
        assert!(q.poll(100, |d| armed.push(d)).is_empty());
        assert!(armed.is_empty());
        assert!(q.poll(101, |d| armed.push(d)).is_empty());
        assert!(armed.is_empty());

        // At retire_frame + POOL_RETIRE_FRAMES: fence token is armed, still not ready.
        assert!(q.poll(100 + POOL_RETIRE_FRAMES, |d| armed.push(d)).is_empty());
        assert_eq!(armed.len(), 1);
        assert!(!q.is_empty());

        // While GPU fence has not signaled: stays waiting, does not re-arm.
        assert!(q.poll(105, |d| armed.push(d)).is_empty());
        assert_eq!(armed.len(), 1);

        // Once PoolFenceToken drops (in host::bury after GPU completion): ready!
        drop(PoolFenceToken { done: armed.pop().unwrap() });
        assert_eq!(q.poll(105, |d| armed.push(d)), vec![1]);
        assert!(q.is_empty());
    }

    #[test]
    fn retire_queue_handles_multiple_overlapping_resets_independently() {
        let mut q = RetireQueue::default();
        q.push(10, 50);
        q.push(11, 51);
        q.push(12, 53);

        let mut tokens: Vec<(u64, Arc<AtomicBool>)> = Vec::new();
        // Frame 52: only pool 10 arms.
        let mut arm_id = 10;
        assert!(q.poll(52, |d| {
            tokens.push((arm_id, d));
            arm_id += 1;
        }).is_empty());
        assert_eq!(tokens.len(), 1);

        // Frame 53: pool 11 arms while pool 10 still waits on its fence.
        assert!(q.poll(53, |d| tokens.push((11, d))).is_empty());
        assert_eq!(tokens.len(), 2);

        // Pool 10 finishes GPU fence -> drained; 11 and 12 remain pending.
        tokens[0].1.store(true, Ordering::Release);
        assert_eq!(q.poll(54, |d| tokens.push((12, d))), vec![10]);
        assert_eq!(tokens.len(), 2); // 12 is not frame-settled until frame 55

        // Frame 55: pool 12 arms, and if GPU is immediately idle it drains right away.
        tokens[1].1.store(true, Ordering::Release);
        let mut ready = q.poll(55, |d| d.store(true, Ordering::Release));
        ready.sort_unstable();
        assert_eq!(ready, vec![11, 12]);
        assert!(q.is_empty());
    }
}
