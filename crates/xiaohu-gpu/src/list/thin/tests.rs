//! Deferred list translation (`XIAOHU_THIN_LISTS`): the stream, the waits,
//! what is taken at the call, and the table.

use super::*;
use std::sync::atomic::AtomicU32;

/// A title list with no host list (calls reach the methods and do nothing
/// on a GPU) whose calls are written down.
fn thin_list() -> Box<List> {
    let mut list = Box::new(List {
        object: Object::new(&super::super::NEWER_LIST_FUNCTIONS),
        kind: 0,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        uploads: Default::default(),
        host: None,
        state: Default::default(),
        earlier: Vec::new(),
        gate: Vec::new(),
        taken: std::sync::atomic::AtomicBool::new(false),
        worked: std::sync::atomic::AtomicBool::new(false),
        syncs: std::sync::atomic::AtomicU32::new(0),
        open_events: std::sync::Mutex::new(OpenEvents::default()),
        cut_units: 0,
        thin: AtomicPtr::new(std::ptr::null_mut()),
    });
    let this: This = std::ptr::from_ref::<List>(&list).cast();
    let front = Box::into_raw(Front::new());
    *list.thin.get_mut() = front;
    // SAFETY: just made.
    unsafe { (*front).begin(this) };
    list
}

fn this_of(list: &List) -> This {
    std::ptr::from_ref(list).cast()
}

fn front(list: &List) -> &mut Front {
    // SAFETY: made by `thin_list`.
    unsafe { &mut *list.thin.load(Ordering::Relaxed) }
}

/// The calls written so far (published first), as (op, words), without
/// the frame and phase marks.
fn calls(list: &List) -> Vec<(u16, Vec<u64>)> {
    let f = front(list);
    f.publish();
    let rec = f.rec().clone();
    let (mut block, mut pos, mut total) = (rec.first, 0usize, 0u64);
    let mut out = Vec::new();
    while total < rec.published.load(Ordering::Acquire) {
        // SAFETY: published words of the recording's blocks.
        let head = unsafe { (*block).words.add(pos).read() };
        let (op, len) = ((head & 0xffff) as u16, (head >> 16) as usize);
        if op == NEXT {
            // SAFETY: linked before the words past it were published.
            block = unsafe { (*block).next.load(Ordering::Acquire) };
            pos = 0;
            total += 1;
            continue;
        }
        // SAFETY: as above.
        let w = unsafe { std::slice::from_raw_parts((*block).words.add(pos + 1), len) }.to_vec();
        pos += 1 + len;
        total += 1 + len as u64;
        if op != FRAME && op != SCOPE {
            out.push((op, w));
        }
    }
    out
}

/// Translating threads for the tests that want them (once per run).
fn with_threads() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| start(2));
}

#[test]
fn calls_round_trip_across_blocks_with_odd_sized_bytes() {
    let list = thin_list();
    let f = front(&list);
    let mut expected = Vec::new();
    for i in 0..3000u64 {
        // 1 to 23 bytes, not a whole number of words.
        let blob: Vec<u8> = (0..(i % 23 + 1) as u8).map(|b| b.wrapping_mul(7).wrapping_add(i as u8)).collect();
        f.put(VIEWPORTS, &[i, !i], &[blob.as_slice()]);
        let mut words = vec![i, !i];
        let mut padded = blob.clone();
        padded.resize(blob.len().div_ceil(8) * 8, 0);
        words.extend(padded.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())));
        expected.push((VIEWPORTS, words));
    }
    // One call larger than a block: a block of its own.
    let big: Vec<u64> = (0..(BLOCK_WORDS as u64 + 100)).collect();
    f.put(CONSTANTS, &big, &[]);
    expected.push((CONSTANTS, big));
    f.put(TOPOLOGY, &[4], &[]);
    expected.push((TOPOLOGY, vec![4]));
    let got = calls(&list);
    assert_eq!(got.len(), expected.len());
    assert!(got == expected, "the calls read back differ from those written");
    // Several blocks were used.
    let rec = front(&list).rec().clone();
    // SAFETY: the recording's first block.
    assert!(!unsafe { (*rec.first).next.load(Ordering::Acquire) }.is_null());
    // The recording is let go of with everything translated (no list
    // method touches a list without a host list).
    let this = this_of(&list);
    settle_list(this);
    assert_eq!(rec.translated.load(Ordering::Acquire), rec.published.load(Ordering::Acquire));
}

#[test]
fn upload_blocks_reach_the_list_in_order_on_this_thread_and_on_ours() {
    for threads in [false, true] {
        if threads {
            with_threads();
        }
        let list = thin_list();
        let this = this_of(&list);
        let mut handed = Vec::new();
        for i in 0..2000u32 {
            let at = t_allocate_upload(this, 64 + i % 7, 256);
            assert!(!at.is_null() && at as usize % 256 == 0);
            // The title writes the block at once.
            // SAFETY: 64 bytes at least were handed out.
            unsafe { std::ptr::write_bytes(at, i as u8, 64) };
            handed.push(at as usize);
            // Other calls between, as a list has them.
            t_topology(this, i);
        }
        assert_eq!(t_close(this), S_OK);
        submitted(&[this]);
        let rec = front(&list).rec().clone();
        assert!(rec.done.load(Ordering::Acquire), "the close was translated");
        assert_eq!(rec.translated.load(Ordering::Acquire), front(&list).written);
        let uploads = list.uploads.lock().unwrap();
        assert_eq!(uploads.len(), handed.len());
        for (i, (block, &at)) in uploads.iter().zip(&handed).enumerate() {
            let start = block.as_ptr() as usize;
            assert!(start <= at && at < start + block.len(), "block {i} is the one handed out");
            // SAFETY: inside the block.
            assert_eq!(unsafe { *(at as *const u8) }, i as u8);
        }
    }
}

#[test]
fn a_writer_and_our_threads_meet_at_the_submission() {
    with_threads();
    // Several lists written at once by several title threads, each
    // submitted when closed: every call is translated before the
    // submission returns.
    let workers: Vec<_> = (0..4)
        .map(|k| {
            std::thread::spawn(move || {
                for round in 0..20u32 {
                    let list = thin_list();
                    let this = this_of(&list);
                    for i in 0..(500 + 37 * k + round) {
                        t_topology(this, i);
                        if i % 50 == 0 {
                            let at = t_allocate_upload(this, 16, 16);
                            assert!(!at.is_null());
                        }
                    }
                    t_close(this);
                    submitted(&[this]);
                    let rec = front(&list).rec().clone();
                    assert!(rec.done.load(Ordering::Acquire));
                    assert_eq!(rec.translated.load(Ordering::Acquire), front(&list).written);
                    assert_eq!(list.uploads.lock().unwrap().len(), (500 + 37 * k + round).div_ceil(50) as usize);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
}

#[test]
fn a_reset_translates_what_was_recorded_before_and_begins_anew() {
    let list = thin_list();
    let this = this_of(&list);
    for i in 0..100u32 {
        t_allocate_upload(this, 32, 16);
        t_topology(this, i);
    }
    // Not closed, not submitted: a reset lets it go after translating it,
    // as it was translated at its calls before.
    let before = front(&list).rec().clone();
    let allocator: This = std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast();
    assert_eq!(t_reset(this, allocator, std::ptr::null()), S_OK);
    assert_eq!(before.translated.load(Ordering::Acquire), before.published.load(Ordering::Acquire));
    // 100 uploads and 100 topologies, two words each.
    assert_eq!(before.published.load(Ordering::Acquire), 400);
    // The reset itself cleared the uploads (made at once, on this thread).
    assert!(list.uploads.lock().unwrap().is_empty());
    let after = front(&list).rec().clone();
    assert!(!Arc::ptr_eq(&before, &after) && front(&list).open);
    assert_eq!(t_reset(this, std::ptr::null(), std::ptr::null()), E_INVALIDARG);
}

#[test]
fn a_call_on_a_closed_list_is_made_at_once() {
    let list = thin_list();
    let this = this_of(&list);
    t_close(this);
    let written = front(&list).written;
    // Allowed by the title's code: a block from a closed list.
    let at = t_allocate_upload(this, 100, 256);
    assert!(!at.is_null());
    assert_eq!(front(&list).written, written, "nothing is written down on a closed list");
    assert_eq!(list.uploads.lock().unwrap().len(), 1, "made at once, as without the switch");
}

/// Record bytes as the title's view slots hold them: a render target
/// view's tag, then words of its own.
fn record(seed: u8) -> RtvRecord {
    let mut bytes = [0u8; size_of::<RtvRecord>()];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(i as u8);
    }
    bytes[..4].copy_from_slice(b"vRTV");
    // SAFETY: plain words.
    unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<RtvRecord>()) }
}

fn record_eq(a: &Option<RtvRecord>, b: &Option<RtvRecord>) -> bool {
    record_bytes(a) == record_bytes(b)
}

#[test]
fn targets_keep_their_views_as_they_were_at_the_call() {
    let handles = [0x1000u64, 0, 0x1100, 0x1180, 0x1200, 0x1280, 0x1300, 0x1380, 0x1400, 0x1480];
    let views: Vec<Option<RtvRecord>> =
        handles.iter().enumerate().map(|(i, &h)| (h != 0 && i % 3 != 2).then(|| record(i as u8 * 9))).collect();
    for count in [0usize, 1, 8, 10] {
        for depth_view in [None, Some(record(200))] {
            let words = Targets::words(&handles[..count], &views[..count], 0xdead, &depth_view);
            let t = Targets::read(&words);
            assert_eq!(t.handles, handles[..count]);
            assert_eq!(t.depth, 0xdead);
            assert!(record_eq(&t.depth_view, &depth_view));
            assert_eq!(t.views.len(), count);
            for (a, b) in t.views.iter().zip(&views[..count]) {
                assert!(record_eq(a, b));
            }
        }
    }
    // Written by the method: the handles as `targets` reads them (one
    // range: 128 bytes apart), each view read at the call from its slot.
    let slots: Vec<RtvRecord> = (0..3).map(|i| record(40 + i)).collect();
    let mut memory = vec![0u8; 3 * 128];
    for (i, r) in slots.iter().enumerate() {
        // SAFETY: inside `memory`.
        unsafe { std::ptr::write_unaligned(memory.as_mut_ptr().add(128 * i).cast::<RtvRecord>(), *r) };
    }
    let first = memory.as_ptr() as u64;
    let list = thin_list();
    let this = this_of(&list);
    t_targets(this, 3, &first, 1, std::ptr::null());
    // The slots are written again at once: the stream keeps the views of
    // the call.
    memory.fill(0xee);
    let (op, w) = calls(&list).pop().unwrap();
    assert_eq!(op, TARGETS);
    let t = Targets::read(&w);
    assert_eq!(t.handles, vec![first, first + 128, first + 256]);
    assert_eq!(t.views.len(), 3);
    for (got, want) in t.views.iter().zip(&slots) {
        assert!(record_eq(got, &Some(*want)), "the view of the call, not the slot's bytes now");
    }
    // And the slot read now is no view at all.
    assert!(crate::descriptor::rtv_record(first).is_none());
    assert_eq!(t.depth, 0);
    assert!(t.depth_view.is_none());
}

#[test]
fn barrier_groups_are_copied_as_the_barriers_read_them() {
    let list = thin_list();
    let this = this_of(&list);
    let buffers: Vec<u8> = (0..2 * 40).map(|b| b as u8).collect();
    let textures: Vec<u8> = (0..3 * 64).map(|b| (b * 3) as u8).collect();
    let globals: Vec<u8> = (0..16).map(|b| (b + 100) as u8).collect();
    let groups = [
        GroupCopy { kind: 2, count: 2, records: buffers.as_ptr() },
        GroupCopy { kind: 1, count: 3, records: textures.as_ptr() },
        GroupCopy { kind: 0, count: 1, records: globals.as_ptr() },
        GroupCopy { kind: 2, count: 0, records: buffers.as_ptr() },
        GroupCopy { kind: 1, count: 1, records: std::ptr::null() },
        GroupCopy { kind: 9, count: 4, records: buffers.as_ptr() },
        GroupCopy { kind: 2, count: MOST_RECORDS + 1, records: buffers.as_ptr() },
    ];
    // (Records naming no object of ours: the holds skip null resources
    // only, so these name none: zero where a resource would be.)
    let mut buffers_zeroed = buffers.clone();
    for r in buffers_zeroed.chunks_exact_mut(40) {
        r[16..24].fill(0);
    }
    let mut textures_zeroed = textures.clone();
    for r in textures_zeroed.chunks_exact_mut(64) {
        r[24..32].fill(0);
    }
    let groups = [
        GroupCopy { records: buffers_zeroed.as_ptr(), ..groups[0] },
        GroupCopy { records: textures_zeroed.as_ptr(), ..groups[1] },
        GroupCopy { ..groups[2] },
        GroupCopy { ..groups[3] },
        GroupCopy { ..groups[4] },
        GroupCopy { ..groups[5] },
        GroupCopy { ..groups[6] },
    ];
    t_barrier_groups(this, groups.len() as u32, groups.as_ptr().cast());
    t_barrier_groups(this, 3, std::ptr::null());
    t_barrier_groups(this, MOST_GROUPS + 1, groups.as_ptr().cast());
    let got = calls(&list);
    let read: Vec<Option<Vec<GroupCopy>>> = got.iter().map(|(op, w)| {
        assert_eq!(*op, BARRIER_GROUPS);
        read_groups(w)
    }).collect();
    assert!(read[1].is_none() && read[2].is_none(), "null groups or too many: none, a full barrier");
    let copy = read[0].as_ref().unwrap();
    assert_eq!(copy.len(), groups.len());
    for (c, g) in copy.iter().zip(&groups) {
        assert_eq!((c.kind, c.count), (g.kind, g.count));
        assert_eq!(c.records.is_null(), g.records.is_null());
    }
    // SAFETY: the copies' records, as many as the groups say.
    unsafe {
        assert_eq!(std::slice::from_raw_parts(copy[0].records, 80), &buffers_zeroed[..]);
        assert_eq!(std::slice::from_raw_parts(copy[1].records, 192), &textures_zeroed[..]);
        assert_eq!(std::slice::from_raw_parts(copy[2].records, 16), &globals[..]);
    }
}

/// An object of ours that counts its references.
#[repr(C)]
struct Counted {
    object: Object,
}
static ADDS: AtomicU32 = AtomicU32::new(0);
static RELEASES: AtomicU32 = AtomicU32::new(0);
extern "system" fn counted_add_ref(_: This) -> u32 {
    ADDS.fetch_add(1, Ordering::SeqCst) + 1
}
extern "system" fn counted_release(_: This) -> u32 {
    RELEASES.fetch_add(1, Ordering::SeqCst) + 1
}
static COUNTED: Table<8> = {
    let mut f = [std::ptr::null(); 8];
    f[1] = counted_add_ref as *const ();
    f[2] = counted_release as *const ();
    Table(f)
};

#[test]
fn objects_named_by_a_call_are_held_until_the_close_is_translated() {
    let heap = Counted { object: Object::new(&COUNTED) };
    let heap_this: This = std::ptr::from_ref(&heap.object);
    let list = thin_list();
    let this = this_of(&list);
    let (adds, releases) = (ADDS.load(Ordering::SeqCst), RELEASES.load(Ordering::SeqCst));
    // The same heap set again: held once.
    t_heaps(this, 1, &heap_this);
    t_heaps(this, 1, &heap_this);
    assert_eq!(ADDS.load(Ordering::SeqCst) - adds, 1);
    assert_eq!(RELEASES.load(Ordering::SeqCst), releases);
    t_close(this);
    assert_eq!(RELEASES.load(Ordering::SeqCst), releases, "held until the close is translated");
    submitted(&[this]);
    assert_eq!(RELEASES.load(Ordering::SeqCst) - releases, 1);
}

#[test]
fn a_translated_call_sees_the_frame_of_its_call() {
    crate::frame::enable_override();
    let now = crate::frame::current();
    let before = crate::frame::set_override(now + 1 + 41);
    assert_eq!(crate::frame::current(), now + 41);
    crate::frame::set_override(before);
    assert_eq!(crate::frame::current(), now);
}

/// Slots a list whose calls are written down keeps as they are (older
/// titles' numbering): query, parent device, type, the ignored state
/// methods, the driver hint; none touches the list's host list or draw
/// state. (By slot, not by function: a release build may fold functions
/// with the same code, such as the empty pipeline sync and `ignored_state`,
/// into one address.)
const KEPT: [usize; 8] = [0, 7, 8, 33, 34, 73, 99, 124];

/// Every method the list table implements is written down, or is kept on
/// purpose: a method added to the table later and not written down would
/// reach the list beside its translation.
#[test]
fn every_list_method_is_written_down_or_kept_on_purpose() {
    let missing = object::d3d12_object(object::missing_table::<LIST, 160>());
    for newer in [false, true] {
        let plain = super::super::list_table(newer);
        let thin = thin_table(newer);
        let mut kept: Vec<usize> = KEPT.iter().map(|&s| if newer { newer_slot(s) } else { s }).collect();
        if newer {
            // `InsertTimingMarker`: logged only.
            kept.push(60);
        }
        for slot in 0..160 {
            if plain[slot] == missing[slot] {
                assert_eq!(thin[slot], missing[slot], "slot {slot} (newer {newer}) is in the thin table only");
                continue;
            }
            if kept.contains(&slot) {
                assert_eq!(thin[slot], plain[slot], "slot {slot} (newer {newer}) kept");
                continue;
            }
            assert_ne!(thin[slot], plain[slot], "slot {slot} (newer {newer}) is not written down");
        }
    }
}

#[test]
fn a_persistent_table_rewrite_waits_for_recordings_that_bound_it() {
    // Two recordings: one bound table 5, one table 70; neither translated.
    let (a, b) = (thin_list(), thin_list());
    for i in 0..300u32 {
        t_allocate_upload(this_of(&a), 16, 16);
        t_allocate_upload(this_of(&b), 16, 16);
        t_topology(this_of(&a), i);
    }
    for (list, table) in [(&a, 5u32), (&b, 70u32)] {
        let f = front(list);
        let bit = 1u128 << table;
        f.tables |= bit;
        let rec = f.rec().clone();
        let lane = usize::from(table >= 64);
        rec.tables[lane].fetch_or((bit >> (64 * lane)) as u64, Ordering::SeqCst);
        rec.registered.store(true, Ordering::SeqCst);
        held(&TABLE_RECS).push(rec);
    }
    // A rewrite of table 5 on this thread, which wrote both: all of `a`
    // (published first) is translated before it.
    wait_for_tables(1u128 << 5);
    let ra = front(&a).rec().clone();
    assert_eq!(ra.translated.load(Ordering::Acquire), front(&a).written);
    assert_eq!(a.uploads.lock().unwrap().len(), 300);
    // A rewrite of table 70: `b` likewise.
    wait_for_tables(1u128 << 70);
    let rb = front(&b).rec().clone();
    assert_eq!(rb.translated.load(Ordering::Acquire), front(&b).written);
    // Once closed and translated, a recording no longer stands in the list.
    t_close(this_of(&a));
    t_close(this_of(&b));
    submitted(&[this_of(&a), this_of(&b)]);
    assert!(!held(&TABLE_RECS).iter().any(|r| Arc::ptr_eq(r, &ra) || Arc::ptr_eq(r, &rb)));
}
