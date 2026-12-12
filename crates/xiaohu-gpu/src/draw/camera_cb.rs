//! Read-only probe of CPU-side descriptor contents at command recording time.
use super::{Root, State};
use crate::{descriptor::View, object::This};
use std::sync::Mutex;
use xiaohu_shader::RootType;

// The descriptor is loaded via t252[(ud[9] + entry * 32) >> 5].
// The root slot supplying ud[9] comes from each translated stage's metadata.
const PROGRAMS: [(u64, u64); 5] = [
    (0xadc5c689b0552cc2, 10),
    (0x89a622617919c92a, 12),
    (0xff2afa5e9a460ff0, 10),
    (0x9b330a4c15bc3e97, 10),
    (0xfd08d25a8c755b78, 9),
];

struct Window {
    first: Option<u64>,
    start: u64,
    seen: Vec<u8>,
}

impl Window {
    fn claim(&mut self, frame: u64, program: usize) -> bool {
        if frame < self.start {
            return false;
        }
        let first = *self.first.get_or_insert(frame);
        let Some(index) = frame.checked_sub(first) else {
            return false;
        };
        let Some(seen) = self.seen.get_mut(index as usize) else {
            return false;
        };
        let mask = 1 << program;
        let new = *seen & mask == 0;
        *seen |= mask;
        new
    }
}

pub(super) fn snapshot(address: u64, len: u64) -> Option<[u32; 120]> {
    let mut bytes = [0u8; 480];
    if len < 480
        || address.checked_add(479).is_none()
        || !crate::host::read_into(address as *const u8, &mut bytes)
    {
        return None;
    }
    Some(std::array::from_fn(|i| {
        u32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap())
    }))
}
impl State {
    pub(crate) fn camera_cb_sample(&self) {
        static WINDOW: std::sync::LazyLock<Mutex<Window>> = std::sync::LazyLock::new(|| {
            Mutex::new(Window {
                start: std::env::var("XIAOHU_CAMERA_CB_DUMP_START")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
                first: None,
                seen: vec![
                    0;
                    std::env::var("XIAOHU_CAMERA_CB_DUMP_FRAMES")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(2usize)
                        .clamp(1, 600)
                ],
            })
        });
        static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        use std::sync::atomic::Ordering::Relaxed;
        if DONE.load(Relaxed) {
            return;
        }
        let Some(pipeline) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return;
        };
        for stage in &pipeline.stages {
            let Some(index) = PROGRAMS
                .iter()
                .position(|&(hash, _)| stage.shader.hash_u64 == hash)
            else {
                continue;
            };
            let frame = crate::queue::presented();
            let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
            if window
                .first
                .is_some_and(|first| frame.saturating_sub(first) >= window.seen.len() as u64)
            {
                DONE.store(true, Relaxed);
                return;
            }
            if !window.claim(frame, index) {
                return;
            }
            drop(window);
            let entry = PROGRAMS[index].1;
            let found = (|| {
                let arg = stage
                    .translated()
                    .host
                    .user_data
                    .iter()
                    .find(|u| u.index == 9 && u.root == RootType::Table)?;
                let Root::Table(table) = self.roots_ref(false).get(usize::from(arg.slot))? else {
                    return None;
                };
                let view = crate::descriptor::view(table.checked_add(entry * 32)?)?;
                let (address, len) = match view {
                    View::Constant(address, len) => (address, u64::from(len)),
                    other => crate::descriptor::host::buffer_range(&other)?,
                };
                Some((arg.slot, address, len))
            })();
            if let Some((slot, address, len)) = found {
                tracing::info!(frame, hash = %stage.shader.hash, slot, entry, address, len,
                    words_le_u32 = ?snapshot(address, len), "camera CB candidate (CPU at record)");
            } else {
                tracing::info!(frame, hash = %stage.shader.hash, entry, "camera CB candidate unavailable");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn camera_probe_limits_frames_and_programs() {
        let mut w = Window {
            first: None,
            start: 41,
            seen: vec![0; 2],
        };
        assert!(!w.claim(40, 0));
        assert!(w.claim(41, 0));
        assert!(!w.claim(41, 0));
        assert!(w.claim(41, 1));
        assert!(w.claim(42, 0));
        assert!(!w.claim(40, 2));
        assert!(!w.claim(43, 2));
    }
}
