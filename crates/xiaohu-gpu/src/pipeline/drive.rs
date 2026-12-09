//! Detects whether the pipeline cache folder resides on a local fixed drive
//! without a seek penalty (SSD). Reloading evicted pipelines from `.pak` blobs
//! is only acceptable on an SSD: on a hard disk a cold read incurs a ~10-15 ms
//! seek and causes frame hitches under 16 GB RAM pressure when the OS file
//! cache does not retain `.pak` pages.
//!
//! Unknown, network (`DRIVE_REMOTE` / UNC), removable, USB-bus, and
//! spanned/multi-extent volumes are all conservatively treated as "not SSD".

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DriveType {
    Fixed,
    Removable,
    Remote,
    CdRom,
    RamDisk,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BusKind {
    NonRemovable,
    Usb,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DiskProbe {
    pub(crate) incurs_seek_penalty: Option<bool>,
    pub(crate) bus: BusKind,
    pub(crate) removable_media: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VolumeProbe {
    pub(crate) drive_type: DriveType,
    /// Physical disk extents backing the volume. `None` = query failed/unknown,
    /// `len() > 1` = spanned/striped/multi-disk volume (treated as not SSD).
    pub(crate) disk_extents: Option<Vec<DiskProbe>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheDriveKind {
    Ssd,
    NotSsd(&'static str),
}

impl CacheDriveKind {
    pub(crate) fn is_ssd(self) -> bool {
        matches!(self, Self::Ssd)
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Ssd => "SSD",
            Self::NotSsd(why) => why,
        }
    }
}

/// Pure drive classification from OS probe results (unit-tested with mocks).
pub(crate) fn classify_volume(probe: &VolumeProbe) -> CacheDriveKind {
    match probe.drive_type {
        DriveType::Fixed => {}
        DriveType::Remote => return CacheDriveKind::NotSsd("network"),
        DriveType::Removable => return CacheDriveKind::NotSsd("removable"),
        DriveType::CdRom => return CacheDriveKind::NotSsd("optical"),
        DriveType::RamDisk | DriveType::Unknown => return CacheDriveKind::NotSsd("unknown"),
    }
    let Some(extents) = probe.disk_extents.as_deref() else {
        return CacheDriveKind::NotSsd("unknown");
    };
    if extents.is_empty() {
        return CacheDriveKind::NotSsd("unknown");
    }
    if extents.len() > 1 {
        return CacheDriveKind::NotSsd("spanned volume");
    }
    let disk = extents[0];
    if disk.bus == BusKind::Usb {
        return CacheDriveKind::NotSsd("removable USB");
    }
    if disk.removable_media == Some(true) {
        return CacheDriveKind::NotSsd("removable");
    }
    match disk.incurs_seek_penalty {
        Some(false) => CacheDriveKind::Ssd,
        Some(true) => CacheDriveKind::NotSsd("hard disk"),
        None => CacheDriveKind::NotSsd("unknown"),
    }
}

/// Evaluates whether `path` (or its nearest existing ancestor) is on a local
/// fixed non-USB single-extent drive without a seek penalty.
pub(crate) fn detect_cache_drive(path: Option<&Path>) -> CacheDriveKind {
    let Some(p) = path else {
        return CacheDriveKind::NotSsd("unknown");
    };
    let probe = probe_path(p);
    classify_volume(&probe)
}

#[cfg(windows)]
fn probe_path(path: &Path) -> VolumeProbe {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        BusTypeUsb, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetDriveTypeW, GetFinalPathNameByHandleW,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING, VOLUME_NAME_GUID,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
        StorageDeviceSeekPenaltyProperty, VOLUME_DISK_EXTENTS,
    };

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;

    let unknown = || VolumeProbe {
        drive_type: DriveType::Unknown,
        disk_extents: None,
    };

    // Walk up to the first existing directory (handles a cache folder not created yet).
    let mut cur = path;
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            return unknown();
        };
        if parent.as_os_str().is_empty() {
            return unknown();
        }
        cur = parent;
    }

    let mut wide_dir: Vec<u16> = cur.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: NUL-terminated UTF-16 path; 0 desired access only queries metadata.
    let dir_handle = unsafe {
        CreateFileW(
            wide_dir.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    wide_dir.clear();
    if dir_handle.is_null() || dir_handle == INVALID_HANDLE_VALUE {
        return unknown();
    }
    // SAFETY: owned handle just created above.
    let dir_file = unsafe { std::fs::File::from_raw_handle(dir_handle) };

    let mut final_path = vec![0u16; 512];
    loop {
        // SAFETY: `final_path` has `final_path.len()` u16 elements.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                dir_file.as_raw_handle(),
                final_path.as_mut_ptr(),
                final_path.len() as u32,
                VOLUME_NAME_GUID,
            )
        } as usize;
        match n {
            0 => return unknown(),
            n if n >= final_path.len() => final_path.resize(n + 1, 0),
            n => {
                final_path.truncate(n);
                break;
            }
        }
    }
    drop(dir_file);

    // UNC network paths resolve to `\\?\UNC\server\share\...`.
    const UNC_PREFIX: &[u16] = &[
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if final_path.len() >= UNC_PREFIX.len()
        && final_path[..UNC_PREFIX.len()]
            .iter()
            .zip(UNC_PREFIX)
            .all(|(&a, &b)| {
                let upper = u8::try_from(a).map_or(a, |c| u16::from(c.to_ascii_uppercase()));
                upper == b
            })
    {
        return VolumeProbe {
            drive_type: DriveType::Remote,
            disk_extents: None,
        };
    }

    // `\\?\Volume{...}\...`: volume root with trailing `\` ends at 4th `\` + 1.
    let Some(fourth_slash) = final_path
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c == u16::from(b'\\'))
        .nth(3)
        .map(|(i, _)| i)
    else {
        return unknown();
    };

    let mut root_with_slash = final_path[..=fourth_slash].to_vec();
    root_with_slash.push(0);
    // SAFETY: NUL-terminated volume root path.
    let raw_type = unsafe { GetDriveTypeW(root_with_slash.as_ptr()) };
    let drive_type = match raw_type {
        DRIVE_FIXED => DriveType::Fixed,
        DRIVE_REMOVABLE => DriveType::Removable,
        DRIVE_REMOTE => DriveType::Remote,
        DRIVE_CDROM => DriveType::CdRom,
        DRIVE_RAMDISK => DriveType::RamDisk,
        _ => DriveType::Unknown,
    };
    if drive_type != DriveType::Fixed {
        return VolumeProbe {
            drive_type,
            disk_extents: None,
        };
    }

    let mut vol_path = final_path[..fourth_slash].to_vec();
    vol_path.push(0);
    // SAFETY: NUL-terminated volume path (`\\?\Volume{...}`); 0 desired access needs no admin rights.
    let vol_handle = unsafe {
        CreateFileW(
            vol_path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if vol_handle.is_null() || vol_handle == INVALID_HANDLE_VALUE {
        return VolumeProbe {
            drive_type,
            disk_extents: None,
        };
    }
    // SAFETY: owned handle just created above.
    let vol_file = unsafe { std::fs::File::from_raw_handle(vol_handle) };

    // Query physical disk extents backing this volume so spanned / multi-disk
    // volumes are detected and treated as not SSD.
    #[repr(C)]
    struct ExtentsBuf {
        header: VOLUME_DISK_EXTENTS,
        extra: [windows_sys::Win32::System::Ioctl::DISK_EXTENT; 15],
    }
    // SAFETY: zero-initialized plain C struct buffer.
    let mut ext_buf: ExtentsBuf = unsafe { std::mem::zeroed() };
    let mut ext_bytes = 0u32;
    // SAFETY: synchronous IOCTL with valid output buffer and size.
    let ext_ok = unsafe {
        DeviceIoControl(
            vol_file.as_raw_handle(),
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            std::ptr::null(),
            0,
            (&raw mut ext_buf).cast(),
            size_of_val(&ext_buf) as u32,
            &mut ext_bytes,
            std::ptr::null_mut(),
        )
    };
    let disk_number = if ext_ok != 0 {
        let count = ext_buf.header.NumberOfDiskExtents as usize;
        if count == 0 {
            return VolumeProbe {
                drive_type,
                disk_extents: Some(Vec::new()),
            };
        }
        if count > 1 {
            // Multiple extents -> spanned/striped/multi-disk volume -> not SSD.
            let dummy = DiskProbe {
                incurs_seek_penalty: None,
                bus: BusKind::Unknown,
                removable_media: None,
            };
            return VolumeProbe {
                drive_type,
                disk_extents: Some(vec![dummy; count.min(16)]),
            };
        }
        ext_buf.header.Extents[0].DiskNumber
    } else {
        // SAFETY: reads thread-local Win32 error code.
        let err = unsafe { GetLastError() };
        if err == ERROR_MORE_DATA {
            // More than 16 extents -> spanned volume -> not SSD.
            let dummy = DiskProbe {
                incurs_seek_penalty: None,
                bus: BusKind::Unknown,
                removable_media: None,
            };
            return VolumeProbe {
                drive_type,
                disk_extents: Some(vec![dummy; 2]),
            };
        }
        return VolumeProbe {
            drive_type,
            disk_extents: None,
        };
    };

    // Prefer querying `\\.\PhysicalDrive{disk_number}` directly; if standard user
    // permissions refuse opening the physical drive, fall back to the single-extent
    // volume handle (which forwards `IOCTL_STORAGE_QUERY_PROPERTY` to that disk).
    let phys_name: Vec<u16> = format!("\\\\.\\PhysicalDrive{disk_number}\0")
        .encode_utf16()
        .collect();
    // SAFETY: NUL-terminated path; 0 desired access.
    let phys_handle = unsafe {
        CreateFileW(
            phys_name.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    let phys_file = if !phys_handle.is_null() && phys_handle != INVALID_HANDLE_VALUE {
        // SAFETY: owned handle just created above.
        Some(unsafe { std::fs::File::from_raw_handle(phys_handle) })
    } else {
        None
    };
    let query_handle = phys_file
        .as_ref()
        .map_or(vol_file.as_raw_handle(), |f| f.as_raw_handle());

    let query_seek_penalty = |h| -> Option<bool> {
        let q = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut ans = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
        let mut out_len = 0u32;
        // SAFETY: valid synchronous IOCTL buffers.
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&raw const q).cast(),
                size_of_val(&q) as u32,
                (&raw mut ans).cast(),
                size_of_val(&ans) as u32,
                &mut out_len,
                std::ptr::null_mut(),
            )
        };
        (ok != 0 && out_len as usize >= size_of_val(&ans)).then_some(ans.IncursSeekPenalty)
    };

    let query_device_props = |h| -> (BusKind, Option<bool>) {
        let q = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut buf = vec![0u8; 512];
        let mut out_len = 0u32;
        // SAFETY: valid synchronous IOCTL buffers.
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&raw const q).cast(),
                size_of_val(&q) as u32,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut out_len,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || (out_len as usize) < size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
            return (BusKind::Unknown, None);
        }
        // SAFETY: `out_len >= size_of::<STORAGE_DEVICE_DESCRIPTOR>()`.
        let desc = unsafe { buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>().read_unaligned() };
        let bus = if desc.BusType == BusTypeUsb {
            BusKind::Usb
        } else {
            BusKind::NonRemovable
        };
        (bus, Some(desc.RemovableMedia))
    };

    let incurs_seek_penalty = query_seek_penalty(query_handle)
        .or_else(|| phys_file.is_some().then(|| query_seek_penalty(vol_file.as_raw_handle())).flatten());
    let (bus, removable_media) = query_device_props(query_handle);

    VolumeProbe {
        drive_type,
        disk_extents: Some(vec![DiskProbe {
            incurs_seek_penalty,
            bus,
            removable_media,
        }]),
    }
}

#[cfg(not(windows))]
fn probe_path(_path: &Path) -> VolumeProbe {
    VolumeProbe {
        drive_type: DriveType::Unknown,
        disk_extents: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(seek: Option<bool>, bus: BusKind, removable: Option<bool>) -> DiskProbe {
        DiskProbe {
            incurs_seek_penalty: seek,
            bus,
            removable_media: removable,
        }
    }

    #[test]
    fn fixed_single_disk_no_seek_penalty_non_usb_is_ssd() {
        let probe = VolumeProbe {
            drive_type: DriveType::Fixed,
            disk_extents: Some(vec![disk(Some(false), BusKind::NonRemovable, Some(false))]),
        };
        assert_eq!(classify_volume(&probe), CacheDriveKind::Ssd);
    }

    #[test]
    fn hard_disk_with_seek_penalty_is_not_ssd() {
        let probe = VolumeProbe {
            drive_type: DriveType::Fixed,
            disk_extents: Some(vec![disk(Some(true), BusKind::NonRemovable, Some(false))]),
        };
        assert_eq!(classify_volume(&probe), CacheDriveKind::NotSsd("hard disk"));
    }

    #[test]
    fn unknown_seek_penalty_or_failed_extent_query_is_not_ssd() {
        let unknown_seek = VolumeProbe {
            drive_type: DriveType::Fixed,
            disk_extents: Some(vec![disk(None, BusKind::NonRemovable, Some(false))]),
        };
        assert_eq!(classify_volume(&unknown_seek), CacheDriveKind::NotSsd("unknown"));

        let no_extents = VolumeProbe {
            drive_type: DriveType::Fixed,
            disk_extents: None,
        };
        assert_eq!(classify_volume(&no_extents), CacheDriveKind::NotSsd("unknown"));

        let empty_extents = VolumeProbe {
            drive_type: DriveType::Fixed,
            disk_extents: Some(Vec::new()),
        };
        assert_eq!(classify_volume(&empty_extents), CacheDriveKind::NotSsd("unknown"));
    }

    #[test]
    fn network_removable_usb_and_spanned_volumes_are_not_ssd() {
        let network = VolumeProbe {
            drive_type: DriveType::Remote,
            disk_extents: None,
        };
        assert_eq!(classify_volume(&network), CacheDriveKind::NotSsd("network"));

        let removable = VolumeProbe {
            drive_type: DriveType::Removable,
            disk_extents: Some(vec![disk(Some(false), BusKind::Usb, Some(true))]),
        };
        assert_eq!(classify_volume(&removable), CacheDriveKind::NotSsd("removable"));

        // External USB SSD reporting DRIVE_FIXED still treated as not SSD.
        let fixed_usb = VolumeProbe {
            drive_type: DriveType::Fixed,
            disk_extents: Some(vec![disk(Some(false), BusKind::Usb, Some(false))]),
        };
        assert_eq!(classify_volume(&fixed_usb), CacheDriveKind::NotSsd("removable USB"));

        // Spanned / multi-extent volume (even if both extents have no seek penalty).
        let spanned = VolumeProbe {
            drive_type: DriveType::Fixed,
            disk_extents: Some(vec![
                disk(Some(false), BusKind::NonRemovable, Some(false)),
                disk(Some(false), BusKind::NonRemovable, Some(false)),
            ]),
        };
        assert_eq!(classify_volume(&spanned), CacheDriveKind::NotSsd("spanned volume"));

        let optical = VolumeProbe {
            drive_type: DriveType::CdRom,
            disk_extents: None,
        };
        assert_eq!(classify_volume(&optical), CacheDriveKind::NotSsd("optical"));

        let unknown_type = VolumeProbe {
            drive_type: DriveType::Unknown,
            disk_extents: None,
        };
        assert_eq!(classify_volume(&unknown_type), CacheDriveKind::NotSsd("unknown"));
    }

    #[test]
    #[ignore = "measures real SSD drive detection and cold FILE_FLAG_NO_BUFFERING .pak blob read latency"]
    fn cold_ssd_pak_read_bench() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use std::time::Instant;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_NO_BUFFERING, FILE_FLAG_RANDOM_ACCESS, FILE_SHARE_READ, FILE_SHARE_WRITE,
            ReadFile, SetFilePointerEx, FILE_BEGIN,
        };

        let cache_dir = std::path::PathBuf::from(
            std::env::var("PIPEMEM_CACHE_DIR").expect("set PIPEMEM_CACHE_DIR"),
        );
        let pipelines_dir = cache_dir.join("pipelines");
        let drive_kind = detect_cache_drive(Some(&pipelines_dir));
        println!("detect_cache_drive({}) = {:?}", pipelines_dir.display(), drive_kind);
        assert_eq!(drive_kind, CacheDriveKind::Ssd, "expected test cache drive to be SSD");

        let blob_dir = std::path::PathBuf::from(
            std::env::var("PIPEMEM_BLOB_DIR").expect("set PIPEMEM_BLOB_DIR"),
        );

        const IDX_TAG: &[u8; 8] = b"VICBIDX1";
        const IDX_REC: usize = 32;
        const HEADER: u64 = 32;
        const SECTOR: usize = 4096;

        let mut recs: Vec<(usize, u64, u32)> = Vec::new();
        let mut unbuf_files: Vec<std::fs::File> = Vec::new();
        let mut buf_files: Vec<std::fs::File> = Vec::new();
        for shard in 0..4usize {
            let pak_path = blob_dir.join(format!("blobs-{shard}.pak"));
            let idx_path = blob_dir.join(format!("blobs-{shard}.idx"));
            let unbuf = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_RANDOM_ACCESS)
                .open(&pak_path)
                .expect("open unbuffered pak");
            let buf = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_RANDOM_ACCESS)
                .open(&pak_path)
                .expect("open buffered pak");
            let pak_len = unbuf.metadata().unwrap().len();
            let idx_bytes = std::fs::read(&idx_path).expect("read idx");
            assert!(idx_bytes.starts_with(IDX_TAG));
            for rec in idx_bytes[8..].chunks_exact(IDX_REC) {
                let offset = u64::from_le_bytes(rec[16..24].try_into().unwrap());
                let blob_len = u32::from_le_bytes(rec[24..28].try_into().unwrap());
                if blob_len > 0 && offset + HEADER + u64::from(blob_len) <= pak_len {
                    recs.push((shard, offset, blob_len));
                }
            }
            unbuf_files.push(unbuf);
            buf_files.push(buf);
        }

        // Deterministic stride across all 4 shards so reads are scattered randomly across the full 1.36 GB packs.
        let total = recs.len();
        let n_sample = 600usize.min(total);
        let stride = (total / n_sample).max(1);
        // Sector-aligned heap buffer (2 MiB, 4096-byte aligned).
        let layout = std::alloc::Layout::from_size_align(2 * 1024 * 1024, SECTOR).unwrap();
        let aligned_ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!aligned_ptr.is_null());

        let mut cold_read_us = Vec::with_capacity(n_sample);
        let mut cold_total_us = Vec::with_capacity(n_sample);
        let mut warm_read_us = Vec::with_capacity(n_sample);
        let mut sizes_kb = Vec::with_capacity(n_sample);

        for i in 0..n_sample {
            let (shard, offset, blob_len) = recs[(i * stride * 17) % total];
            let rec_len = (HEADER as usize) + (blob_len as usize);
            let aligned_off = offset & !((SECTOR as u64) - 1);
            let head_pad = (offset - aligned_off) as usize;
            let aligned_len = (head_pad + rec_len).div_ceil(SECTOR) * SECTOR;
            if aligned_len > layout.size() {
                continue;
            }
            sizes_kb.push(blob_len as usize / 1024);

            // 1. COLD unbuffered SSD read (FILE_FLAG_NO_BUFFERING bypasses Windows file cache).
            let t0 = Instant::now();
            let h = unbuf_files[shard].as_raw_handle();
            let mut new_pos = 0i64;
            let seek_ok = unsafe { SetFilePointerEx(h, aligned_off as i64, &mut new_pos, FILE_BEGIN) };
            assert_ne!(seek_ok, 0);
            let mut read_n = 0u32;
            let read_ok = unsafe {
                ReadFile(h, aligned_ptr, aligned_len as u32, &mut read_n, std::ptr::null_mut())
            };
            let t_io = t0.elapsed();
            assert_ne!(read_ok, 0);
            let rec_slice = unsafe {
                std::slice::from_raw_parts(aligned_ptr.add(head_pad), rec_len)
            };
            // Verify BLAKE3 hash (same work `blobs::read_pack` does on reload).
            let blob = &rec_slice[HEADER as usize..];
            let expected_hash = &rec_slice[16..32];
            assert_eq!(&blake3::hash(blob).as_bytes()[..16], expected_hash);
            let t_all = t0.elapsed();
            cold_read_us.push(t_io.as_micros() as u64);
            cold_total_us.push(t_all.as_micros() as u64);

            // 2. Compare buffered read (second read after priming OS cache).
            let bh = buf_files[shard].as_raw_handle();
            let mut dummy = vec![0u8; rec_len];
            let _ = unsafe { SetFilePointerEx(bh, offset as i64, &mut new_pos, FILE_BEGIN) };
            let _ = unsafe { ReadFile(bh, dummy.as_mut_ptr(), rec_len as u32, &mut read_n, std::ptr::null_mut()) };
            let tw0 = Instant::now();
            let _ = unsafe { SetFilePointerEx(bh, offset as i64, &mut new_pos, FILE_BEGIN) };
            let _ = unsafe { ReadFile(bh, dummy.as_mut_ptr(), rec_len as u32, &mut read_n, std::ptr::null_mut()) };
            warm_read_us.push(tw0.elapsed().as_micros() as u64);
        }
        unsafe { std::alloc::dealloc(aligned_ptr, layout) };

        let report = |name: &str, mut v: Vec<u64>| {
            v.sort_unstable();
            let n = v.len();
            let mean = v.iter().sum::<u64>() as f64 / n.max(1) as f64 / 1000.0;
            let pct = |p: f64| v[((n as f64 * p) as usize).min(n - 1)] as f64 / 1000.0;
            println!(
                "{name:<32} n={n} mean={mean:6.3} ms  p50={:6.3} ms  p95={:6.3} ms  p99={:6.3} ms  max={:6.3} ms",
                pct(0.50),
                pct(0.95),
                pct(0.99),
                v[n - 1] as f64 / 1000.0
            );
        };
        sizes_kb.sort_unstable();
        println!(
            "sampled_blobs={} avg_kb={:.1} p50_kb={} p95_kb={} max_kb={}",
            sizes_kb.len(),
            sizes_kb.iter().sum::<usize>() as f64 / sizes_kb.len().max(1) as f64,
            sizes_kb[sizes_kb.len() / 2],
            sizes_kb[sizes_kb.len() * 95 / 100],
            sizes_kb[sizes_kb.len() - 1],
        );
        report("cold_ssd_no_buffering_io", cold_read_us);
        report("cold_ssd_io_plus_blake3", cold_total_us);
        report("warm_os_cache_read", warm_read_us);
    }
}
