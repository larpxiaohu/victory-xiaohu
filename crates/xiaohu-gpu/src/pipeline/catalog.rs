//! The pipeline catalogs' bytes at startup (`created-pipelines.bin`,
//! `created-shaders.bin`): a read-only memory mapping of the file's length
//! at open, or a private copy (the default, as before; a mapping that
//! fails falls back to it too).
//!
//! `XIAOHU_CATALOG_MMAP=1` maps them: the start then keeps the files' pages
//! in the system's file cache instead of copying about 250 MB (on a
//! well-filled cache) into private memory while the earlier runs' creations
//! are listed (`make::listed`).
//!
//! The mapping is of a snapshot: its length is the file's length when it
//! was opened, and appends made later do not change what it reads. The
//! valid length (the bytes up to the first record that does not read) is
//! worked out by the caller (`valid_len` at open, or [`Catalog::cut`] after
//! its own scan), and only those bytes are handed out ([`Catalog::bytes`]).
//!
//! A catalog whose last record is torn is copied instead: the writer
//! repairs it by truncating the file to the valid length, and Windows does
//! not truncate a file with a mapped view. The copy is of the valid prefix
//! only. A clean catalog is only ever appended to by the writer
//! (`created::append` leaves a file that ends at the valid length as it
//! is), which a mapping allows.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::OnceLock;

/// File bytes, mapped or copied, with the valid length worked out.
pub(crate) struct Catalog {
    source: Source,
    valid: usize,
}

enum Source {
    Mapped(Mapped),
    Owned(Vec<u8>),
}

impl Catalog {
    /// The file at `path` as a read-only mapping when `mmap` (a private copy
    /// when not, or when the mapping fails), cut at `valid_len`. A missing
    /// or empty file is an empty catalog.
    pub(crate) fn open_with(path: &Path, mmap: bool, valid_len: impl Fn(&[u8]) -> u64) -> io::Result<Self> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::empty()),
            Err(error) => return Err(error),
        };
        let len = usize::try_from(file.metadata()?.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "catalog longer than an address space"))?;
        if len == 0 {
            return Ok(Self::empty());
        }
        // SAFETY: `file` is open over the call; the mapping keeps the
        // file's contents itself once made.
        let mapped = if mmap { unsafe { Mapped::new(&file, len) }.ok() } else { None };
        let mut catalog = match mapped {
            Some(mapped) => Self { source: Source::Mapped(mapped), valid: len },
            None => Self::from_vec(read_whole(&mut file, len)?),
        };
        let whole = usize::try_from(valid_len(catalog.bytes())).unwrap_or(len);
        catalog.cut(whole);
        Ok(catalog)
    }

    /// Bytes read already (the copy the switch's off state reads, as before).
    pub(crate) fn from_vec(bytes: Vec<u8>) -> Self {
        Self { valid: bytes.len(), source: Source::Owned(bytes) }
    }

    pub(crate) fn empty() -> Self {
        Self::from_vec(Vec::new())
    }

    /// Hands out only the first `whole` bytes from now on. A mapping with
    /// bytes past them (a torn last record, which the next save truncates)
    /// becomes a copy of the valid prefix, so no view of the file outlives
    /// this call; a copy is only cut short, never copied again.
    pub(crate) fn cut(&mut self, whole: usize) {
        let whole = whole.min(self.source.len());
        if whole < self.source.len() && matches!(self.source, Source::Mapped(_)) {
            let prefix = self.bytes()[..whole].to_vec();
            self.source = Source::Owned(prefix);
        }
        self.valid = whole;
    }

    /// The valid bytes, as of the file's length when it was opened.
    pub(crate) fn bytes(&self) -> &[u8] {
        match &self.source {
            // SAFETY: the view is of `valid` bytes or more and lives as long
            // as this catalog; it is only read, and the file was opened
            // without write access.
            Source::Mapped(mapped) => unsafe { std::slice::from_raw_parts(mapped.view.Value.cast::<u8>(), self.valid) },
            Source::Owned(bytes) => &bytes[..self.valid],
        }
    }

    /// The valid length in bytes.
    pub(crate) fn len(&self) -> usize {
        self.valid
    }

    /// Whether the bytes are a memory mapping rather than a private copy.
    pub(crate) fn mapped(&self) -> bool {
        matches!(self.source, Source::Mapped(_))
    }
}

impl Source {
    fn len(&self) -> usize {
        match self {
            Source::Mapped(mapped) => mapped.len,
            Source::Owned(bytes) => bytes.len(),
        }
    }
}

fn read_whole(file: &mut File, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(len);
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

struct Mapped {
    mapping: windows_sys::Win32::Foundation::HANDLE,
    view: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

impl Mapped {
    /// # Safety
    /// `file` must stay open while the mapping is made (it may be dropped
    /// afterwards); the mapping keeps the file's contents itself.
    unsafe fn new(file: &File, len: usize) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY};
        let max = len as u64;
        // SAFETY: a live file handle opened for reading.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle().cast(),
                std::ptr::null(),
                PAGE_READONLY,
                (max >> 32) as u32,
                max as u32,
                std::ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the mapping just made, of `len` bytes.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        if view.Value.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: the handle made above, closed once.
            unsafe { CloseHandle(mapping) };
            return Err(error);
        }
        Ok(Self { mapping, view, len })
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        // SAFETY: both came from the calls in `Mapped::new` and are closed
        // once, here.
        unsafe {
            UnmapViewOfFile(self.view);
            CloseHandle(self.mapping);
        }
    }
}

/// Whether catalogs are mapped: off unless `XIAOHU_CATALOG_MMAP` is `1` /
/// `on` / `true` / `yes`. Read once, logged once.
pub(crate) fn mmap_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool_default_off(
        &ON,
        "XIAOHU_CATALOG_MMAP",
        "map the pipeline catalogs at startup instead of copying them",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xiaohu-catalog-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_mapping_reads_what_a_copy_reads() {
        let dir = temp_dir("same");
        let path = dir.join("catalog.bin");
        let data: Vec<u8> = (0..70_000u32).map(|i| (i * 7) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let mapped = Catalog::open_with(&path, true, |b| b.len() as u64).unwrap();
        let copied = Catalog::open_with(&path, false, |b| b.len() as u64).unwrap();
        assert!(mapped.mapped());
        assert!(!copied.mapped());
        assert_eq!(mapped.bytes(), copied.bytes());
        assert_eq!(mapped.bytes(), &data[..]);
        assert_eq!(Catalog::from_vec(data.clone()).bytes(), &data[..]);
        drop((mapped, copied));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_and_empty_files_are_empty_catalogs() {
        let dir = temp_dir("empty");
        let missing = Catalog::open_with(&dir.join("absent.bin"), true, |_| 0).unwrap();
        assert_eq!(missing.len(), 0);
        assert!(missing.bytes().is_empty());
        let path = dir.join("empty.bin");
        std::fs::write(&path, b"").unwrap();
        let empty = Catalog::open_with(&path, true, |_| 0).unwrap();
        assert!(empty.bytes().is_empty() && !empty.mapped());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clean catalog stays mapped while the file grows behind it (what a
    /// save does while the start still reads); the mapping keeps reading
    /// the snapshot it opened.
    #[test]
    fn an_append_behind_a_mapping_leaves_its_snapshot() {
        let dir = temp_dir("append");
        let path = dir.join("catalog.bin");
        std::fs::write(&path, b"first record").unwrap();
        let catalog = Catalog::open_with(&path, true, |b| b.len() as u64).unwrap();
        assert!(catalog.mapped());
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b", second").unwrap();
        }
        assert_eq!(catalog.bytes(), b"first record");
        drop(catalog);
        assert_eq!(std::fs::read(&path).unwrap(), b"first record, second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A torn tail (valid length short of the file) is a copy of the valid
    /// prefix, at open or at a later cut, so the file can be truncated to
    /// that length while the catalog is alive.
    #[test]
    fn a_torn_catalog_is_a_copy_and_the_file_can_be_truncated() {
        let dir = temp_dir("torn");
        let path = dir.join("catalog.bin");
        std::fs::write(&path, b"valid part|torn").unwrap();
        let at_open = Catalog::open_with(&path, true, |_| 10).unwrap();
        assert!(!at_open.mapped());
        assert_eq!(at_open.bytes(), b"valid part");
        let mut later = Catalog::open_with(&path, true, |b| b.len() as u64).unwrap();
        assert!(later.mapped());
        later.cut(10);
        assert!(!later.mapped());
        assert_eq!(later.bytes(), b"valid part");
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(10).expect("no mapped view left to refuse the truncation");
        drop(file);
        assert_eq!(at_open.bytes(), b"valid part");
        assert_eq!(later.bytes(), b"valid part");
        // A cut at or past the end changes nothing, and a copy is cut in place.
        let mut whole = Catalog::from_vec(b"abc".to_vec());
        whole.cut(10);
        assert_eq!(whole.bytes(), b"abc");
        whole.cut(2);
        assert_eq!(whole.bytes(), b"ab");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
