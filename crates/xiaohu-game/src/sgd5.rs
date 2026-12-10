//! `SGD5`: the engine's shader file. Each record holds one shader container,
//! deflate-packed. The header tables are not decoded yet, so records are
//! found by their marker and cross-checked by their sizes:
//!
//! ```text
//! u8 name length (with NUL), name, NUL, u8 kind,
//! u32 n, u32 0x000DDCE7, u32 n, u32 unpacked size, raw deflate (n - 12 bytes)
//! ```

pub const MAGIC: &[u8; 4] = b"SGD5";
const MARKER: [u8; 4] = 0x000D_DCE7_u32.to_le_bytes();
/// Containers are at most a few MiB; refuse to allocate for absurd sizes.
const MAX_UNPACKED: usize = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record<'a> {
    /// Offset of the marker in the file.
    pub offset: usize,
    /// Like `PS_<name>_<hash>_Wrapped`; `None` if the bytes before the
    /// record do not read as one.
    pub name: Option<&'a str>,
    /// Record type, meaning unknown (0x32 most shaders, 0x41 mesh shaders
    /// and some material families, 0x3c compute, 0x40, 0x42).
    pub kind: u8,
    packed: &'a [u8],
    unpacked_size: usize,
}

/// `XIAOHU_INFLATE_FAST` / `VICTORY_INFLATE_FAST` (default ON; `=0` restores
/// per-call `Inflate::new` and zero-filled resizing): reuses a thread-local
/// `zlib_rs::Inflate` state and writes into uninitialized `Vec` spare capacity.
fn inflate_fast_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let is_off = |k: &str| {
            std::env::var(k).is_ok_and(|v| {
                matches!(
                    v.trim(),
                    "0" | "false" | "off" | "no" | "FALSE" | "OFF" | "NO"
                )
            })
        };
        !(is_off("XIAOHU_INFLATE_FAST") || is_off("VICTORY_INFLATE_FAST"))
    })
}

impl Record<'_> {
    /// Expected unpacked byte length of this container.
    #[inline]
    pub fn unpacked_size(&self) -> usize {
        self.unpacked_size
    }

    /// The container, or `None` if the stream is corrupt.
    pub fn unpack(&self) -> Option<Vec<u8>> {
        if inflate_fast_enabled() {
            self.unpack_fast()
        } else {
            self.unpack_legacy()
        }
    }

    fn unpack_fast(&self) -> Option<Vec<u8>> {
        thread_local! {
            static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
                std::cell::RefCell::new(zlib_rs::Inflate::new(false, 15));
        }
        let expected = self.unpacked_size;
        INFLATE.with_borrow_mut(|state| {
            state.reset(false);
            if expected == 0 {
                let mut extra = [std::mem::MaybeUninit::uninit(); 1];
                let status = state
                    .decompress_uninit(self.packed, &mut extra, zlib_rs::InflateFlush::Finish)
                    .ok()?;
                return (status == zlib_rs::Status::StreamEnd && state.total_out() == 0)
                    .then_some(Vec::new());
            }
            let init_cap = expected.min(self.packed.len().saturating_mul(8).max(4096));
            let mut out: Vec<u8> = Vec::with_capacity(init_cap);
            let (mut in_pos, mut out_pos) = (0usize, 0usize);
            loop {
                if out_pos == expected {
                    let mut extra = [std::mem::MaybeUninit::uninit(); 1];
                    let status = state
                        .decompress_uninit(
                            &self.packed[in_pos..],
                            &mut extra,
                            zlib_rs::InflateFlush::Finish,
                        )
                        .ok()?;
                    return (status == zlib_rs::Status::StreamEnd
                        && state.total_out() as usize == expected)
                        .then_some(out);
                }
                if out_pos == out.capacity() {
                    let next_cap = out.capacity().saturating_mul(2).min(expected);
                    out.reserve_exact(next_cap - out.len());
                }
                let room = (expected - out_pos).min(out.capacity() - out_pos);
                let flush = if out_pos + room == expected
                    && self.packed.len() - in_pos <= u32::MAX as usize
                    && room <= u32::MAX as usize
                {
                    zlib_rs::InflateFlush::Finish
                } else {
                    zlib_rs::InflateFlush::NoFlush
                };
                let spare = &mut out.spare_capacity_mut()[..room];
                let status = state
                    .decompress_uninit(&self.packed[in_pos..], spare, flush)
                    .ok()?;
                let next_in = state.total_in() as usize;
                let next_out = state.total_out() as usize;
                debug_assert!(next_out >= out_pos && next_out <= out_pos + room);
                // SAFETY: `decompress_uninit` initialized `next_out - out_pos` bytes into `spare`.
                unsafe { out.set_len(next_out) };
                match status {
                    zlib_rs::Status::StreamEnd => {
                        return (next_out == expected).then_some(out);
                    }
                    zlib_rs::Status::Ok if next_in != in_pos || next_out != out_pos => {
                        in_pos = next_in;
                        out_pos = next_out;
                    }
                    zlib_rs::Status::Ok | zlib_rs::Status::BufError => return None,
                }
            }
        })
    }

    fn unpack_legacy(&self) -> Option<Vec<u8>> {
        let mut state = zlib_rs::Inflate::new(false, 15);
        let mut out = Vec::new();
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        loop {
            if out_pos == self.unpacked_size {
                let mut extra = [0u8; 1];
                let status = state
                    .decompress(
                        &self.packed[in_pos..],
                        &mut extra,
                        zlib_rs::InflateFlush::NoFlush,
                    )
                    .ok()?;
                return (status == zlib_rs::Status::StreamEnd
                    && state.total_out() as usize == self.unpacked_size)
                    .then_some(out);
            }
            if out_pos == out.len() {
                let next_len = if out.is_empty() {
                    self.unpacked_size
                        .min(self.packed.len().saturating_mul(4).max(4096))
                } else {
                    out.len().saturating_mul(2).min(self.unpacked_size)
                };
                out.resize(next_len, 0);
            }
            let status = state
                .decompress(
                    &self.packed[in_pos..],
                    &mut out[out_pos..],
                    zlib_rs::InflateFlush::NoFlush,
                )
                .ok()?;
            let next_in = state.total_in() as usize;
            let next_out = state.total_out() as usize;
            match status {
                zlib_rs::Status::StreamEnd => {
                    out.truncate(next_out);
                    return (next_out == self.unpacked_size).then_some(out);
                }
                zlib_rs::Status::Ok if next_in != in_pos || next_out != out_pos => {
                    in_pos = next_in;
                    out_pos = next_out;
                }
                zlib_rs::Status::Ok | zlib_rs::Status::BufError => return None,
            }
        }
    }
}

/// An SGD5 file, or a file holding one (an archive: records are found by
/// their marker, so no index is needed).
pub fn is_sgd5(file: &[u8]) -> bool {
    memchr::memmem::find(file, MAGIC).is_some()
}

/// Every record in an SGD5 file, in file order.
pub fn records(file: &[u8]) -> impl Iterator<Item = Record<'_>> {
    memchr::memmem::find_iter(file, &MARKER).filter_map(|at| record(file, at))
}

fn record(file: &[u8], at: usize) -> Option<Record<'_>> {
    let u32_at = |o: usize| {
        file.get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
    };
    let n = u32_at(at.checked_sub(4)?)?;
    let unpacked_size = u32_at(at + 8)?;
    if u32_at(at + 4)? != n || n < 12 || unpacked_size > MAX_UNPACKED {
        return None;
    }
    let nul = at.checked_sub(6)?;
    Some(Record {
        offset: at,
        name: (file[nul] == 0).then(|| name_before(file, nul)).flatten(),
        kind: file[at - 5],
        packed: file.get(at + 12..at + n)?,
        unpacked_size,
    })
}

/// The printable name that ends at `nul` and follows its length byte.
fn name_before(file: &[u8], nul: usize) -> Option<&str> {
    let run = file[..nul]
        .iter()
        .rposition(|b| !b.is_ascii_graphic())
        .map_or(0, |p| p + 1);
    // From 32 characters on, the length byte is printable too.
    (run.saturating_sub(1)..nul)
        .find(|&l| usize::from(file[l]) == nul - l)
        .and_then(|l| std::str::from_utf8(&file[l + 1..nul]).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_deflate(raw: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; zlib_rs::compress_bound(raw.len()) + 16];
        let cfg = zlib_rs::DeflateConfig {
            window_bits: -15,
            ..zlib_rs::DeflateConfig::new(6)
        };
        let (packed, rc) = zlib_rs::compress_slice(&mut buf, raw, cfg);
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        packed.to_vec()
    }

    #[test]
    fn sgd5_unpack_fast_matches_legacy_and_rejects_bad_streams() {
        let payloads: Vec<Vec<u8>> = vec![
            vec![],
            vec![0xAB],
            (0..12000).map(|i| (i * 29 + 3) as u8).collect(),
            vec![0x77u8; 96 * 1024],
        ];
        for raw in payloads {
            let packed = raw_deflate(&raw);
            let rec = Record {
                offset: 0,
                name: None,
                kind: 0x32,
                packed: &packed,
                unpacked_size: raw.len(),
            };
            let leg = rec.unpack_legacy();
            let fast = rec.unpack_fast();
            assert_eq!(leg.as_deref(), Some(raw.as_slice()));
            assert_eq!(fast, leg);

            if !raw.is_empty() {
                let small = Record { unpacked_size: raw.len() - 1, ..rec };
                assert_eq!(small.unpack_legacy(), None);
                assert_eq!(small.unpack_fast(), None);
            }
            let big = Record { unpacked_size: raw.len() + 1, ..rec };
            assert_eq!(big.unpack_legacy(), None);
            assert_eq!(big.unpack_fast(), None);
        }
    }
}
