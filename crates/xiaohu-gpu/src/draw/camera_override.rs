//! Frame-local copies of the retail title's camera-relative view constants.
use super::{HostList, Placed, Root, Source, State};
use crate::descriptor::{View, host::HostHeap};
use crate::pipeline::host::Plan;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use xiaohu_core::mod_api::{PRE_VIEW, VIEW_EPOCH, ViewPose};
use xiaohu_shader::ResourceType;

type Words = [u32; 120];
type Mat = [[f32; 4]; 4];

fn matrix(data: &Words, word: usize) -> Mat {
    std::array::from_fn(|i| std::array::from_fn(|j| f32::from_bits(data[word + 4 * i + j])))
}
fn store(data: &mut Words, word: usize, m: Mat) {
    for (out, x) in data[word..word + 16]
        .iter_mut()
        .zip(m.into_iter().flatten())
    {
        *out = x.to_bits();
    }
}
fn product(a: Mat, b: Mat) -> Mat {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum()))
}
fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}
fn valid(p: &ViewPose) -> bool {
    p.iter().all(|x| x.is_finite())
        && (1.0..179.0).contains(&p[12])
        && (0..3).all(|i| {
            (0..3).all(|j| {
                let dot: f32 = (0..3).map(|k| p[i * 3 + k] * p[j * 3 + k]).sum();
                (dot - if i == j { 1.0 } else { 0.0 }).abs() < 0.002
            })
        })
        && (p[0] * (p[4] * p[8] - p[5] * p[7])
            + p[1] * (p[5] * p[6] - p[3] * p[8])
            + p[2] * (p[3] * p[7] - p[4] * p[6]))
            > 0.998
}

fn native(w: &Words) -> Option<ViewPose> {
    let projection = matrix(w, 16);
    if projection[2][3] != -1.0
        || projection[3][3] != 0.0
        || projection[0][0] <= 0.0
        || projection[1][1] <= 0.0
        || projection[3][2] <= 0.0
    {
        return None;
    }
    let v = matrix(w, 0);
    let inv = matrix(w, 32);
    let vp = matrix(w, 88);
    let measured = product(v, projection);
    if !(0..4).all(|i| (0..4).all(|j| close(v[i][j], inv[j][i]) && close(measured[i][j], vp[i][j])))
        || !v[3].iter().zip([0., 0., 0., 1.]).all(|(a, b)| close(*a, b))
    {
        return None;
    }
    let mut pose = [0.; 13];
    for i in 0..3 {
        pose[i * 3..i * 3 + 3].copy_from_slice(&inv[i][..3]);
        pose[9 + i] = -f32::from_bits(w[48 + i]);
    }
    pose[12] = (2.0 * (1.0 / projection[1][1]).atan()).to_degrees();
    valid(&pose).then_some(pose)
}

fn view(p: &ViewPose, origin: &[f32]) -> Mat {
    let mut v = [[0.; 4]; 4];
    for axis in 0..3 {
        for k in 0..3 {
            v[k][axis] = p[axis * 3 + k];
            v[3][axis] += (origin[k] - p[9 + k]) * v[k][axis];
        }
    }
    v[3][3] = 1.;
    v
}

fn projection(mut p: Mat, fov: f32) -> Mat {
    let focal = 1.0 / (0.5 * fov.to_radians()).tan();
    p[0][0] *= focal / p[1][1];
    p[1][1] = focal;
    p
}

fn rewrite(
    original: &Words,
    base: &ViewPose,
    edited: &ViewPose,
    previous: &ViewPose,
) -> Option<Words> {
    if !valid(edited) || !valid(previous) {
        return None;
    }
    let origin = &base[9..12];
    let v = view(edited, origin);
    let old = view(previous, origin);
    let mut inv = [[0.; 4]; 4];
    for i in 0..3 {
        inv[i][..3].copy_from_slice(&edited[i * 3..i * 3 + 3]);
        inv[3][i] = edited[9 + i] - origin[i];
    }
    inv[3][3] = 1.;
    let p = projection(matrix(original, 16), edited[12]);
    // The title reprojects with this frame's jitter, even for the previous view.
    let old_p = projection(matrix(original, 72), previous[12]);
    let mut out = *original;
    // Keep the native geometry origin and packed XY cell. Draws already hold
    // positions relative to it. Apply the camera displacement in V exactly once.
    for (offset, m) in [
        (0, v),
        (16, p),
        (32, inv),
        (56, old),
        (72, old_p),
        (88, product(v, p)),
        (104, product(old, old_p)),
    ] {
        if !m.iter().flatten().all(|v| v.is_finite()) {
            return None;
        }
        store(&mut out, offset, m);
    }
    Some(out)
}

struct Frame {
    epoch: u64,
    id: u64,
    original: Words,
    output: Option<Words>,
    pose: Option<ViewPose>,
}
static FRAME: Mutex<Option<Frame>> = Mutex::new(None);
// When the editor observes a native view and declines it (normal gameplay),
// subsequent binds for that frame can use the ordinary stage caches.
static DECLINED: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub(super) struct Bind {
    frame: u64,
    epoch: u64,
}

pub(super) fn begin(pipeline: &super::HostPipeline) -> Option<Bind> {
    let frame = crate::queue::presented().checked_add(1)?;
    if !PRE_VIEW.active() || DECLINED.load(Ordering::Acquire) == frame {
        return None;
    }
    if pipeline.stages.iter().any(|s| {
        matches!(
            s.shader.hash_u64,
            0xff2afa5e9a460ff0 | 0x9b330a4c15bc3e97 | 0x92615d286d0dd6e8
        )
    }) {
        return None;
    }
    let epoch = VIEW_EPOCH.get()?();
    (epoch != 0).then_some(Bind { frame, epoch })
}

fn edited_words(frame: u64, epoch: u64, words: &Words, seed: bool) -> Option<Words> {
    let mut held = FRAME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(current) = held.as_ref().filter(|f| f.epoch == epoch) {
        if current.id == frame {
            return (current.original == *words)
                .then_some(current.output)
                .flatten();
        }
        if current.id > frame {
            return None;
        }
    }
    let base = native(words)?;
    // Before the first measured main mesh, a matching title viewport can
    // identify the same buffer in an earlier depth/velocity/compute pass.
    if !seed && !crate::dlssfg::matches_camera_pose(&base) {
        return None;
    }
    static FIRST: Once = Once::new();
    FIRST.call_once(|| tracing::info!(frame, position=?&base[9..12], vertical_fov=base[12], seed, "editor main view observed"));
    let edited = PRE_VIEW.edited_pose(frame, base).filter(valid);
    if VIEW_EPOCH.get().map_or(0, |query| query()) != epoch {
        return None;
    }
    let prev = held
        .as_ref()
        .filter(|p| p.epoch == epoch && p.id.checked_add(1) == Some(frame))
        .and_then(|p| p.pose);
    let output = edited.and_then(|pose| rewrite(words, &base, &pose, &prev.unwrap_or(pose)));
    if output.is_none() {
        DECLINED.store(frame, Ordering::Release);
    }
    let was_edited = held.as_ref().is_some_and(|f| f.output.is_some());
    if was_edited != output.is_some() {
        tracing::info!(
            frame,
            applied = output.is_some(),
            "editor draw camera transition"
        );
    }
    *held = Some(Frame {
        epoch,
        id: frame,
        original: *words,
        output,
        pose: edited,
    });
    output
}

pub(super) struct Cached {
    list: u64,
    part: u64,
    heap: usize,
    frame: u64,
    epoch: u64,
    words: Words,
    slot: u32,
}

impl State {
    fn camera_slot(
        &mut self,
        list: &HostList,
        host: &HostHeap,
        heap: usize,
        frame: u64,
        epoch: u64,
        words: Words,
    ) -> Option<u32> {
        if let Some(c) = &self.camera_copy
            && c.list == list.id()
            && c.part == self.part
            && c.heap == heap
            && c.frame == frame
            && c.epoch == epoch
            && c.words == words
        {
            return Some(c.slot);
        }
        let (buffer, offset, _, dst) = list.scratch_view(480)?;
        let slot = self.single(heap, host)?;
        // The allocation and raw descriptor are owned by this list until retirement.
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), dst, 480) };
        host.raw_at_list_held(slot, &buffer, offset, 480);
        self.camera_copy = Some(Box::new(Cached {
            list: list.id(),
            part: self.part,
            heap,
            frame,
            epoch,
            words,
            slot,
        }));
        Some(slot)
    }

    pub(super) fn camera_tables(
        &mut self,
        list: &HostList,
        host: &HostHeap,
        heap: usize,
        compute: bool,
        plan: &Plan,
        hash: u64,
        words: &mut Vec<u32>,
        starts: &mut [Placed],
        bind: Bind,
    ) -> Option<()> {
        let Bind { frame, epoch } = bind;
        for placed in starts {
            let Some(table_plan) = plan.tables.get(usize::from(placed.table_idx)) else {
                continue;
            };
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(placed.slot))
            else {
                continue;
            };
            for (index, kind) in table_plan.named.iter().take(placed.len).enumerate() {
                if *kind != Some(ResourceType::Cbv) {
                    continue;
                }
                let Some(descriptor) = table
                    .checked_add(index as u64 * 32)
                    .and_then(crate::descriptor::view)
                else {
                    continue;
                };
                let range = match descriptor {
                    View::Constant(a, n) => Some((a, u64::from(n))),
                    v => crate::descriptor::host::buffer_range(&v),
                };
                let Some((address, 480)) = range else {
                    continue;
                };
                let Some(original) = super::camera_cb::snapshot(address, 480) else {
                    continue;
                };
                let seed = placed.slot == 1
                    && matches!(
                        (hash, index),
                        (0xadc5c689b0552cc2, 10)
                            | (0x89a622617919c92a, 12)
                            | (0xfd08d25a8c755b78, 9)
                    );
                let Some(out) = edited_words(frame, epoch, &original, seed) else {
                    continue;
                };
                let slot = self.camera_slot(list, host, heap, frame, epoch, out)?;
                let start = match placed.source {
                    Source::Own(off) => off,
                    Source::Table(at) => {
                        let off = words.len();
                        words.extend_from_slice(&self.built_ref(compute, at).words[..placed.len]);
                        placed.source = Source::Own(off);
                        off
                    }
                };
                words[start + index] = slot;
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(data: &[u8; 480]) -> Words {
        std::array::from_fn(|i| u32::from_le_bytes(data[4 * i..4 * i + 4].try_into().unwrap()))
    }

    #[test]
    fn retail_geometry_and_cascade_views_at_4205() {
        let original = words(include_bytes!("camera_fixtures/main.bin"));
        let native = native(&original).unwrap();
        assert!((native[12] - 49.55).abs() < 0.01);
        assert!((native[9] + 2392.5527).abs() < 0.001);
        assert!(super::native(&words(include_bytes!("camera_fixtures/cascade.bin"))).is_none());
    }

    #[test]
    fn edited_view_has_inverse_and_history_relative_to_this_frames_native_origin() {
        let original = words(include_bytes!("camera_fixtures/main.bin"));
        let base = native(&original).unwrap();
        let mut now = [
            1.,
            0.,
            0.,
            0.,
            1.,
            0.,
            0.,
            0.,
            1.,
            base[9] + 4.,
            base[10] - 2.,
            base[11] + 1.,
            82.,
        ];
        let mut prev = now;
        prev[9] -= 0.5;
        prev[12] = 60.;
        let output = rewrite(&original, &base, &now, &prev).unwrap();
        assert_eq!(&output[48..56], &original[48..56]);
        let v = matrix(&output, 0);
        assert_eq!(v[3], [-4., 2., -1., 1.]);
        let identity = product(v, matrix(&output, 32));
        for i in 0..4 {
            for j in 0..4 {
                assert!(close(identity[i][j], if i == j { 1. } else { 0. }));
            }
        }
        assert_eq!(matrix(&output, 56)[3], [-3.5, 2., -1., 1.]);
        assert_eq!(matrix(&output, 88), product(v, matrix(&output, 16)));
        assert_eq!(
            matrix(&output, 104),
            product(matrix(&output, 56), matrix(&output, 72))
        );
        assert_eq!(matrix(&output, 16)[2], matrix(&original, 16)[2]);
        assert_eq!(matrix(&output, 72)[2], matrix(&original, 72)[2]);
        assert!(matrix(&output, 16)[1][1] < matrix(&output, 72)[1][1]);
        now[3] = f32::NAN;
        assert!(rewrite(&original, &base, &now, &prev).is_none());
    }
}
