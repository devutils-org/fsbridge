//! Universal filesystem engine: turns user-facing locations into readers.
//!
//! Location syntax:
//!
//! * `disk.img:/some/path` — path inside the (single) filesystem of an image
//!   or device;
//! * `disk.img@2:/some/path` — partition 2 of a partitioned image/device;
//! * `disk.img` — root of the image's filesystem;
//! * anything else — a host path (native backend).
//!
//! An image location is recognised only if the part before `:` / `@N` is an
//! existing regular file or block/character device, so ordinary host paths
//! containing `:` keep working.

#![forbid(unsafe_code)]

pub mod scan;

use fsbridge_block::{open_device, BlockDevice, DeviceRef};
use fsbridge_core::{Capabilities, FilesystemReader, FsError, Result, Support, VPath};
use fsbridge_partition::{discover, PartitionTable, TableKind};
use fsbridge_probe::{probe_all, FsKind, ProbeResult};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Image {
        image: PathBuf,
        partition: Option<u32>,
        path: VPath,
    },
    Native {
        path: PathBuf,
    },
}

impl Location {
    pub fn parse(s: &str) -> Result<Self> {
        if let Some(loc) = Self::try_image(s)? {
            return Ok(loc);
        }
        Ok(Location::Native {
            path: PathBuf::from(s),
        })
    }

    fn try_image(s: &str) -> Result<Option<Self>> {
        // Split at the last ':' whose prefix is an existing file/device.
        let candidates: Vec<usize> = s.match_indices(':').map(|(i, _)| i).collect();
        for &i in candidates.iter().rev() {
            let (img, rest) = (&s[..i], &s[i + 1..]);
            if let Some((p, part)) = split_partition(img) {
                if is_image_like(Path::new(p)) {
                    return Ok(Some(Location::Image {
                        image: p.into(),
                        partition: part,
                        path: VPath::parse(rest)?,
                    }));
                }
            }
        }
        // Without ':', a regular file is a disk image only if it carries a
        // partition table or a filesystem signature: `fsbridge stat notes.txt`
        // must address the host file, not fail as an unknown image.
        if let Some((p, part)) = split_partition(s) {
            if is_image_like(Path::new(p))
                && (part.is_some()
                    || !is_plain_file(Path::new(p))
                    || has_volume_signature(Path::new(p)))
            {
                return Ok(Some(Location::Image {
                    image: p.into(),
                    partition: part,
                    path: VPath::root(),
                }));
            }
        }
        Ok(None)
    }

    pub fn is_image(&self) -> bool {
        matches!(self, Location::Image { .. })
    }
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Location::Image {
                image,
                partition,
                path,
            } => {
                write!(f, "{}", image.display())?;
                if let Some(p) = partition {
                    write!(f, "@{p}")?;
                }
                write!(f, ":{path}")
            }
            Location::Native { path } => write!(f, "{}", path.display()),
        }
    }
}

fn split_partition(s: &str) -> Option<(&str, Option<u32>)> {
    if let Some(i) = s.rfind('@') {
        if let Ok(n) = s[i + 1..].parse::<u32>() {
            return Some((&s[..i], Some(n)));
        }
    }
    Some((s, None))
}

fn is_plain_file(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file())
}

fn has_volume_signature(p: &Path) -> bool {
    let Ok(dev) = open_device(p) else {
        return false;
    };
    match discover(dev.as_ref()) {
        Ok(t) if t.kind != TableKind::None => true,
        _ => !probe_all(dev.as_ref()).is_empty() || fsbridge_hfsplus::probe(dev.as_ref()),
    }
}

fn is_image_like(p: &Path) -> bool {
    if p.as_os_str().is_empty() {
        return false;
    }
    match std::fs::metadata(p) {
        Ok(m) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                m.is_file() || m.file_type().is_block_device() || m.file_type().is_char_device()
            }
            #[cfg(not(unix))]
            {
                m.is_file()
            }
        }
        Err(_) => false,
    }
}

/// Result of opening an image/device volume.
pub struct Volume {
    pub reader: Arc<dyn FilesystemReader>,
    pub kind: FsKind,
    pub probe: ProbeResult,
    pub partition: Option<u32>,
    pub device: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceReport {
    pub device: String,
    pub size: u64,
    pub sector_size: u32,
    pub table: PartitionTable,
    /// Filesystem found directly on the device (no partition table).
    pub whole_device: Vec<ProbeResult>,
    pub partitions: Vec<PartitionReport>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionReport {
    pub index: u32,
    pub start: u64,
    pub size: u64,
    pub type_name: String,
    pub name: Option<String>,
    pub uuid: Option<String>,
    pub filesystems: Vec<ProbeResult>,
    pub readable: bool,
}

/// Inspect a device: partition table + signatures (never mounts or writes).
pub fn probe_device(path: &Path) -> Result<DeviceReport> {
    let dev = open_device(path)?;
    let table = discover(dev.as_ref()).map_err(|e| FsError::corrupt(e.to_string()))?;
    let mut partitions = Vec::new();
    for p in &table.partitions {
        let fss = table
            .open(&dev, p.index)
            .map(|d| probe_all(d.as_ref()))
            .unwrap_or_default();
        let readable = fss.first().is_some_and(|f| backend_for(f.kind).is_some());
        partitions.push(PartitionReport {
            index: p.index,
            start: p.start,
            size: p.size,
            type_name: p.type_name.clone(),
            name: p.name.clone(),
            uuid: p.uuid.clone(),
            filesystems: fss,
            readable,
        });
    }
    let whole_device = if table.kind == TableKind::None {
        probe_all(dev.as_ref())
    } else {
        vec![]
    };
    Ok(DeviceReport {
        device: dev.describe(),
        size: dev.size(),
        sector_size: dev.sector_size(),
        table,
        whole_device,
        partitions,
    })
}

/// Options that change how a volume is interpreted (never what is written:
/// readers are read-only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenOptions {
    /// UTC offset (minutes east of UTC) of the local time FAT timestamps
    /// were recorded in, also used for exFAT stamps without a recorded
    /// offset. 0 = read them as UTC.
    pub fat_utc_offset_minutes: i32,
    /// Other member devices (images or block devices) of a multi-device
    /// Btrfs volume, in any order; the location's image is one member.
    /// Refused for non-Btrfs volumes.
    pub btrfs_devices: Vec<PathBuf>,
    /// Btrfs subvolume or snapshot to expose as the root: a numeric id, or
    /// a path from the top level (`snaps/daily`, `/` = top level). `None` =
    /// the default subvolume. Refused for non-Btrfs volumes.
    pub btrfs_subvolume: Option<String>,
    /// Image or device holding the external realtime section of an XFS
    /// volume (`mount -o rtdev=`). Refused for any other filesystem.
    pub xfs_rtdev: Option<PathBuf>,
}

impl OpenOptions {
    fn has_btrfs(&self) -> bool {
        !self.btrfs_devices.is_empty() || self.btrfs_subvolume.is_some()
    }
}

/// [`fsbridge_btrfs::BtrfsOptions`] for a `--btrfs-subvol` value: digits
/// select by id, anything else by path (a leading `/` forces a path).
pub fn btrfs_options(subvolume: Option<&str>) -> fsbridge_btrfs::BtrfsOptions {
    let mut o = fsbridge_btrfs::BtrfsOptions::default();
    match subvolume {
        Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            // Out of range ids cannot exist: keep them as a (missing) path.
            match s.parse() {
                Ok(id) => o.subvolume = Some(id),
                Err(_) => o.subvolume_path = Some(s.into()),
            }
        }
        Some(s) => o.subvolume_path = Some(s.into()),
        None => {}
    }
    o
}

/// Open a Btrfs volume whose first member is `first` with the extra member
/// devices and subvolume of `opts`.
fn open_btrfs(first: DeviceRef, opts: &OpenOptions) -> Result<fsbridge_btrfs::BtrfsFs> {
    let mut devs = vec![first];
    for p in &opts.btrfs_devices {
        devs.push(open_device(p)?);
    }
    fsbridge_btrfs::BtrfsFs::open_devices(devs, btrfs_options(opts.btrfs_subvolume.as_deref()))
}

/// Largest accepted |[`OpenOptions::fat_utc_offset_minutes`]|.
pub const MAX_FAT_UTC_OFFSET_MINUTES: i32 = fsbridge_fat::MAX_UTC_OFFSET_MINUTES;

type OpenFn = fn(DeviceRef) -> Result<Arc<dyn FilesystemReader>>;

/// Backend registry: filesystem kind -> opener.
pub fn backend_for(kind: FsKind) -> Option<OpenFn> {
    match kind {
        FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4 => {
            Some(|d| Ok(Arc::new(fsbridge_ext4::Ext4Fs::open(d)?)))
        }
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 => {
            Some(|d| Ok(Arc::new(fsbridge_fat::FatFs::open(d)?)))
        }
        FsKind::Exfat => Some(|d| Ok(Arc::new(fsbridge_fat::ExfatFs::open(d)?))),
        FsKind::Ntfs => Some(|d| Ok(Arc::new(fsbridge_ntfs::NtfsFs::open(d)?))),
        FsKind::Apfs => Some(|d| Ok(Arc::new(fsbridge_apfs::ApfsFs::open(d)?))),
        FsKind::Hfsplus => Some(|d| Ok(Arc::new(fsbridge_hfsplus::HfsPlusFs::open(d)?))),
        FsKind::Btrfs => Some(|d| Ok(Arc::new(fsbridge_btrfs::BtrfsFs::open(d)?))),
        FsKind::Xfs => Some(|d| Ok(Arc::new(fsbridge_xfs::XfsFs::open(d)?))),
        _ => None,
    }
}

/// Open the filesystem of an image/device, selecting a partition.
pub fn open_volume(image: &Path, partition: Option<u32>) -> Result<Volume> {
    open_volume_with(image, partition, &OpenOptions::default())
}

/// [`open_volume`] with explicit [`OpenOptions`].
pub fn open_volume_with(
    image: &Path,
    partition: Option<u32>,
    opts: &OpenOptions,
) -> Result<Volume> {
    let (vol_dev, part, pr) = locate_volume(image, partition)?;
    let open = backend_for(pr.kind).ok_or_else(|| {
        FsError::Unsupported(format!(
            "{}: detected {} but FSBridge has no read backend for it yet (see `fsbridge capabilities`)",
            vol_dev.describe(),
            pr.kind.name()
        ))
    })?;
    if opts.has_btrfs() && pr.kind != FsKind::Btrfs {
        return Err(FsError::InvalidPath(format!(
            "{}: Btrfs device/subvolume options given, but the volume is {}",
            vol_dev.describe(),
            pr.kind.name()
        )));
    }
    if opts.xfs_rtdev.is_some() && pr.kind != FsKind::Xfs {
        return Err(FsError::Unsupported(format!(
            "{}: a realtime device was given but the volume is {}, not XFS",
            vol_dev.describe(),
            pr.kind.name()
        )));
    }
    let fat_opts = fsbridge_fat::FatOptions {
        utc_offset_minutes: opts.fat_utc_offset_minutes,
    };
    let reader: Arc<dyn FilesystemReader> = match pr.kind {
        FsKind::Xfs if opts.xfs_rtdev.is_some() => {
            let rt = opts.xfs_rtdev.as_deref().map(open_device).transpose()?;
            Arc::new(fsbridge_xfs::XfsFs::open_with_rt(
                vol_dev.clone(),
                rt,
                fsbridge_xfs::XfsOptions::default(),
            )?)
        }
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 => {
            Arc::new(fsbridge_fat::FatFs::open_with(vol_dev.clone(), fat_opts)?)
        }
        FsKind::Exfat => Arc::new(fsbridge_fat::ExfatFs::open_with(vol_dev.clone(), fat_opts)?),
        FsKind::Btrfs if opts.has_btrfs() => Arc::new(open_btrfs(vol_dev.clone(), opts)?),
        _ => open(vol_dev.clone())?,
    };
    Ok(Volume {
        reader,
        kind: pr.kind,
        probe: pr,
        partition: part,
        device: vol_dev.describe(),
    })
}

/// Subvolumes and snapshots of the Btrfs volume of an image/device (with
/// the extra member devices and selected root of `opts`), plus the member
/// devices found.
pub fn btrfs_subvolumes(
    image: &Path,
    partition: Option<u32>,
    opts: &OpenOptions,
) -> Result<(
    Vec<fsbridge_btrfs::SubvolumeInfo>,
    Vec<fsbridge_btrfs::DeviceInfo>,
)> {
    let (vol_dev, _, pr) = locate_volume(image, partition)?;
    if pr.kind != FsKind::Btrfs {
        return Err(FsError::Unsupported(format!(
            "{}: subvolumes exist only on Btrfs (this volume is {})",
            vol_dev.describe(),
            pr.kind.name()
        )));
    }
    let fs = open_btrfs(vol_dev, opts)?;
    Ok((fs.subvolume_list()?, fs.devices().to_vec()))
}

/// Select the volume device of an image (partition) and probe it.
fn locate_volume(
    image: &Path,
    partition: Option<u32>,
) -> Result<(DeviceRef, Option<u32>, ProbeResult)> {
    let dev = open_device(image)?;
    let table = discover(dev.as_ref()).map_err(|e| FsError::corrupt(e.to_string()))?;
    let (vol_dev, part) = match (partition, table.kind) {
        (Some(n), TableKind::None) => {
            return Err(FsError::NotFound(format!(
                "{}: no partition table, so no partition {n}",
                image.display()
            )))
        }
        (Some(n), _) => (
            table.open(&dev, n).ok_or_else(|| {
                FsError::NotFound(format!("{}: no partition {n}", image.display()))
            })?,
            Some(n),
        ),
        (None, TableKind::None) => (dev.clone(), None),
        (None, _) => {
            // Pick the only partition carrying a readable filesystem.
            let readable: Vec<u32> = table
                .partitions
                .iter()
                .filter(|p| {
                    table
                        .open(&dev, p.index)
                        .and_then(|d| fsbridge_probe::probe(d.as_ref()))
                        .is_some_and(|r| backend_for(r.kind).is_some())
                })
                .map(|p| p.index)
                .collect();
            match readable.as_slice() {
                [one] => (table.open(&dev, *one).expect("listed"), Some(*one)),
                [] => {
                    return Err(FsError::Unsupported(format!(
                        "{}: no partition with a supported filesystem (run `fsbridge probe`)",
                        image.display()
                    )))
                }
                many => {
                    return Err(FsError::InvalidPath(format!(
                        "{}: several readable partitions {:?}; choose one with {}@N:",
                        image.display(),
                        many,
                        image.display()
                    )))
                }
            }
        }
    };
    let mut pr = fsbridge_probe::probe(vol_dev.as_ref());
    // HFS+ inside an Apple Partition Map or an ISO9660/HFS+ hybrid: the
    // generic probe sees nothing (or only ISO9660); the HFS+ backend locates
    // the volume header itself.
    if pr.as_ref().is_none_or(|p| backend_for(p.kind).is_none())
        && fsbridge_hfsplus::probe(vol_dev.as_ref())
    {
        pr = Some(fsbridge_probe::ProbeResult {
            kind: FsKind::Hfsplus,
            uuid: None,
            label: None,
            notes: vec!["HFS+ volume located inside an APM / hybrid image".into()],
            details: None,
        });
    }
    let pr = pr.ok_or_else(|| {
        FsError::Unsupported(format!(
            "{}: no known filesystem signature",
            vol_dev.describe()
        ))
    })?;
    Ok((vol_dev, part, pr))
}

/// Open a location as a reader plus the path within it.
pub fn open_location(loc: &Location) -> Result<(Arc<dyn FilesystemReader>, VPath, String)> {
    open_location_with(loc, &OpenOptions::default())
}

/// [`open_location`] with explicit [`OpenOptions`] (ignored for host paths).
pub fn open_location_with(
    loc: &Location,
    opts: &OpenOptions,
) -> Result<(Arc<dyn FilesystemReader>, VPath, String)> {
    match loc {
        Location::Image {
            image,
            partition,
            path,
        } => {
            let v = open_volume_with(image, *partition, opts)?;
            Ok((v.reader, path.clone(), v.kind.name().to_string()))
        }
        Location::Native { path } => {
            let md = std::fs::symlink_metadata(path)
                .map_err(|e| FsError::io(path.display().to_string(), e))?;
            if md.is_dir() {
                Ok((
                    Arc::new(fsbridge_native::NativeReader::new(path)?),
                    VPath::root(),
                    "native".into(),
                ))
            } else {
                // Single host file: expose its parent and select the file.
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let name = path
                    .file_name()
                    .ok_or_else(|| FsError::InvalidPath(path.display().to_string()))?;
                let vp = VPath::parse(&name.to_string_lossy())?;
                Ok((
                    Arc::new(fsbridge_native::NativeReader::new(parent)?),
                    vp,
                    "native".into(),
                ))
            }
        }
    }
}

/// Static capability rows for every known filesystem (implemented or not),
/// for `fsbridge capabilities`. Unimplemented formats are listed honestly.
pub fn all_capabilities() -> Vec<Capabilities> {
    let mut v = vec![
        fsbridge_ext4::ext4_capabilities(),
        fsbridge_fat::fat::fat_capabilities(),
        fsbridge_fat::exfat::exfat_capabilities(),
        fsbridge_ntfs::ntfs_capabilities(),
        fsbridge_apfs::apfs_capabilities(),
        fsbridge_hfsplus::hfsplus_capabilities(),
        fsbridge_btrfs::btrfs_capabilities(),
        fsbridge_xfs::xfs_capabilities(),
    ];
    for (fs, note) in [
        (
            "zfs",
            "detection only: `probe` decodes the vdev labels (pool name and GUID, version, \
             config txg, state, vdev tree, features_for_read; SHA-256 label checksums \
             verified) and reports the newest valid uberblock; files cannot be read",
        ),
        (
            "refs",
            "detection only: `probe` reports format version, cluster size, serial number \
             (FSRS checksum verified, backup header compared), superblock and current \
             checkpoint; metadata checksums not verified; files cannot be read",
        ),
    ] {
        v.push(detection_only(fs, note));
    }
    v
}

pub fn detection_only(fs: &str, note: &str) -> Capabilities {
    let mut c = fsbridge_ext4::ext4_capabilities();
    c.filesystem = fs.into();
    c.backend = "none".into();
    for s in [
        &mut c.metadata,
        &mut c.directory_listing,
        &mut c.file_reading,
        &mut c.random_access,
        &mut c.symlinks,
        &mut c.hard_links,
        &mut c.extended_attributes,
        &mut c.acl,
        &mut c.sparse_files,
        &mut c.compression,
        &mut c.encryption,
        &mut c.write,
    ] {
        *s = Support::No;
    }
    c.detection = Support::Full;
    c.notes = vec![note.into()];
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_subvol_selector() {
        let o = btrfs_options(Some("256"));
        assert_eq!((o.subvolume, o.subvolume_path), (Some(256), None));
        for p in ["/256", "snaps/daily", "/", "", "99999999999999999999999"] {
            let o = btrfs_options(Some(p));
            assert_eq!((o.subvolume, o.subvolume_path.as_deref()), (None, Some(p)));
        }
        let o = btrfs_options(None);
        assert_eq!((o.subvolume, o.subvolume_path), (None, None));
    }
    #[test]
    fn parse_locations() {
        let d = tempfile::tempdir().unwrap();
        let img = d.path().join("disk.img");
        std::fs::write(&img, b"x").unwrap();
        let s = format!("{}@2:/a/b", img.display());
        assert_eq!(
            Location::parse(&s).unwrap(),
            Location::Image {
                image: img.clone(),
                partition: Some(2),
                path: VPath::parse("/a/b").unwrap()
            }
        );
        // A plain file without any volume signature is a host file...
        let s = format!("{}", img.display());
        assert!(!Location::parse(&s).unwrap().is_image());
        // ...unless explicitly addressed as an image.
        let s = format!("{}:/", img.display());
        assert!(Location::parse(&s).unwrap().is_image());
        // A file that carries a filesystem signature is an image.
        let mut ext = vec![0u8; 2048];
        ext[1024 + 0x38] = 0x53;
        ext[1024 + 0x39] = 0xEF;
        let sig = d.path().join("fs.img");
        std::fs::write(&sig, &ext).unwrap();
        let has_sig = has_volume_signature(&sig);
        assert_eq!(
            Location::parse(&sig.display().to_string())
                .unwrap()
                .is_image(),
            has_sig
        );
        assert_eq!(
            Location::parse("./not:an:image").unwrap(),
            Location::Native {
                path: "./not:an:image".into()
            }
        );
    }
}
