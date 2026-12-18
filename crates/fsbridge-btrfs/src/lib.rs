//! Pure-Rust, read-only Btrfs reader.
//!
//! Supported: superblock (mirror fallback only when the primary has the
//! magic but is damaged, and only to a mirror with the same fsid and
//! generation), all four checksum types (crc32c, xxhash64, sha256,
//! blake2b-256) verified on the superblock, every tree block (plus the
//! generation and owner its parent expects) and on file data of inodes
//! without NODATASUM (a sector missing from the checksum tree is an error,
//! as in the kernel);
//! multi-device volumes (members matched by fsid and devid, given in any
//! order; stale members left out) with SINGLE, DUP, RAID1, RAID1C3,
//! RAID1C4, RAID0 and RAID10 chunks: a block failing its checksum (or on a
//! missing device) is read from the other copies, sector by sector for
//! file data; a missing member is tolerated only while every chunk keeps a
//! complete copy; root tree, subvolumes and snapshots
//! (exposed as directories, as the kernel does), the default subvolume as
//! the volume root, or any subvolume chosen by id or path (subvolumes being
//! deleted, refs == 0, are hidden as the kernel does); INODE_ITEM,
//! DIR_INDEX (listing), DIR_ITEM (hashed
//! lookup), XATTR_ITEM, EXTENT_DATA (inline, regular, prealloc read as
//! zeros, explicit holes and NO_HOLES implicit holes), zlib/LZO/zstd
//! compressed extents (inline and regular), symlinks, hard links,
//! nanosecond timestamps and birth time (otime).
//!
//! Refused with `Unsupported`: reading from RAID5/RAID6 chunks,
//! extent-tree-v2, raid-stripe-tree, zoned and unknown incompat features,
//! metadump images, extents flagged as encrypted or using another encoding.
//! The tree log is never replayed.

#![forbid(unsafe_code)]

mod chunk;
mod compress;
mod csum;
mod items;
mod lzo;
mod raw;
mod sb;
mod tree;

use chunk::{ChunkMap, CHUNK_ITEM_KEY};
use csum::name_hash;
use fsbridge_block::{BlockDeviceExt, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::NameRules, Capabilities, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, VolumeInfo, Xattr,
};
use items::*;
use sb::{incompat, Superblock};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tree::{Key, Lru, Member, Meta, TreeRoot};

pub use csum::CsumType;

#[derive(Debug, Clone)]
pub struct BtrfsOptions {
    /// Verify superblock and tree block checksums.
    pub verify_checksums: bool,
    /// Verify file data against the checksum tree (inodes without
    /// NODATASUM; a missing checksum is reported as corruption).
    pub verify_data_checksums: bool,
    /// Subvolume to expose as the root, by id (`None` = the default
    /// subvolume, as a plain `mount` would show; `Some(5)` = the top-level
    /// tree). Exclusive with `subvolume_path`.
    pub subvolume: Option<u64>,
    /// Subvolume to expose as the root, by its path from the top-level
    /// tree as `btrfs subvolume list` prints it (`snaps/daily`; `/` or ``
    /// = the top level). Exclusive with `subvolume`.
    pub subvolume_path: Option<String>,
    /// Device cache size in 4 KiB pages (per member device).
    pub cache_pages: usize,
}

impl Default for BtrfsOptions {
    fn default() -> Self {
        Self {
            verify_checksums: true,
            verify_data_checksums: true,
            subvolume: None,
            subvolume_path: None,
            cache_pages: 4096,
        }
    }
}

/// A subvolume (or snapshot) tree.
#[derive(Debug, Clone)]
pub struct Subvolume {
    pub id: u64,
    pub root_dirid: u64,
    pub read_only: bool,
    pub generation: u64,
    root: TreeRoot,
    uuid: Option<[u8; 16]>,
    parent_uuid: Option<[u8; 16]>,
    /// ROOT_BACKREF: parent subvolume id, directory in it, name.
    backref: Option<(u64, u64, Vec<u8>)>,
}

/// A subvolume as listed for the user (`btrfs subvolume list` columns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubvolumeInfo {
    pub id: u64,
    /// Subvolume containing it (`None` for the top level 5, or an orphan).
    pub parent_id: Option<u64>,
    /// Path from the top level, `/`-separated (empty for the top level;
    /// `None` if it is not reachable: no back reference).
    pub path: Option<Vec<u8>>,
    pub generation: u64,
    pub read_only: bool,
    pub uuid: Option<String>,
    /// Uuid of the subvolume this one is a snapshot of.
    pub parent_uuid: Option<String>,
    /// The default subvolume (what a plain mount shows).
    pub is_default: bool,
    /// The subvolume exposed as the reader's root.
    pub is_root: bool,
}

/// A member device of the volume as found at open time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub devid: u64,
    pub uuid: String,
    /// Description of the device providing it (`None` = missing).
    pub source: Option<String>,
}

/// NodeId layout: subvolume index in the top 16 bits, inode number below.
const INO_BITS: u32 = 48;
const INO_MASK: u64 = (1 << INO_BITS) - 1;
/// Marks the empty placeholder directory the kernel shows (inode 2,
/// `BTRFS_EMPTY_SUBVOL_DIR_OBJECTID`) where a snapshot holds the entry of a
/// subvolume nested in its source: snapshots are not recursive. The low
/// bits keep the inode number of the directory holding the entry.
const PLACEHOLDER: u64 = 1 << (INO_BITS - 1);
const MAX_SUBVOLS: usize = 0xFFFF;
const MAX_SYMLINK: u64 = 4096;
/// Bytes read and verified per step for uncompressed data.
const READ_STEP: u64 = 1 << 20;
/// Upper bound on member devices accepted for one volume.
const MAX_DEVICES: usize = 256;
/// Upper bound on path components walked to name a subvolume.
const MAX_PATH_DEPTH: usize = 4096;

#[derive(Debug, Clone)]
enum ExtKind {
    Inline(Arc<Vec<u8>>),
    Hole,
    Prealloc,
    Data {
        disk: u64,
        disk_len: u64,
        ext_off: u64,
        comp: u8,
        ram: u64,
    },
}

#[derive(Debug, Clone)]
struct Ext {
    off: u64,
    len: u64,
    kind: ExtKind,
}

type DecompKey = (u64, u64, u8, u64);

pub struct BtrfsFs {
    meta: Meta,
    sb: Superblock,
    opts: BtrfsOptions,
    subvols: Vec<Subvolume>,
    by_id: HashMap<u64, usize>,
    default_id: u64,
    root_node: NodeId,
    csum_root: Option<TreeRoot>,
    devices: Vec<DeviceInfo>,
    warnings: Vec<String>,
    extents: Mutex<Lru<NodeId, Arc<Vec<Ext>>>>,
    decomp: Mutex<Lru<DecompKey, Arc<Vec<u8>>>>,
}

impl std::fmt::Debug for BtrfsFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BtrfsFs")
            .field("devices", &self.devices)
            .finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Superblocks of the given devices, checked to form one volume: same fsid,
/// distinct devids, the newest generation wins (older members are stale:
/// left out, with a warning, so stale data is never mixed in).
fn assemble(
    devs: Vec<DeviceRef>,
    verify: bool,
    warnings: &mut Vec<String>,
) -> Result<(Superblock, BTreeMap<u64, Member>, Vec<(u64, String)>)> {
    if devs.is_empty() {
        return Err(FsError::InvalidPath("btrfs: no device given".into()));
    }
    if devs.len() > MAX_DEVICES {
        return Err(FsError::Unsupported(format!(
            "btrfs: more than {MAX_DEVICES} devices"
        )));
    }
    let mut found: Vec<(Superblock, DeviceRef)> = Vec::new();
    for d in devs {
        let sb = read_superblock(&d, verify, warnings)
            .map_err(|e| prefix_err(e, &format!("{}: ", d.describe())))?;
        found.push((sb, d));
    }
    let best = found
        .iter()
        .enumerate()
        .max_by_key(|(i, (sb, _))| (sb.generation, std::cmp::Reverse(*i)))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let main = found[best].0.clone();
    let mut members: BTreeMap<u64, Member> = BTreeMap::new();
    let mut sources: Vec<(u64, String)> = Vec::new();
    for (sb, d) in found {
        if sb.fsid != main.fsid {
            return Err(FsError::InvalidPath(format!(
                "btrfs: {} belongs to another filesystem (fsid {}, expected {})",
                d.describe(),
                sb::fmt_uuid(&sb.fsid),
                sb::fmt_uuid(&main.fsid)
            )));
        }
        if let Some((_, other)) = sources.iter().find(|(id, _)| *id == sb.devid) {
            return Err(FsError::InvalidPath(format!(
                "btrfs: devid {} given twice ({other} and {})",
                sb.devid,
                d.describe()
            )));
        }
        sources.push((sb.devid, d.describe()));
        if sb.generation != main.generation {
            warnings.push(format!(
                "device {} (devid {}) is stale (generation {}, volume at {}): not used",
                d.describe(),
                sb.devid,
                sb.generation,
                main.generation
            ));
            continue;
        }
        members.insert(
            sb.devid,
            Member {
                dev: d,
                uuid: sb.dev_uuid,
            },
        );
    }
    Ok((main, members, sources))
}

/// One error for a block whose every copy failed: the single error as is,
/// or (several copies) every copy's reason, as `Corrupt` if any copy was
/// damaged, else `NotFound` if a device was missing.
pub(crate) fn all_copies_failed(logical: u64, mut errs: Vec<FsError>) -> FsError {
    match errs.len() {
        0 => FsError::corrupt(format!("btrfs: logical {logical} is unreadable")),
        1 => errs.remove(0),
        _ => {
            let many = &errs;
            let list: Vec<String> = many
                .iter()
                .enumerate()
                .map(|(i, e)| format!("copy {}: {e}", i + 1))
                .collect();
            let msg = format!(
                "btrfs: logical {logical}: all {} copies failed ({})",
                many.len(),
                list.join("; ")
            );
            if many.iter().any(|e| matches!(e, FsError::Corrupt(_))) {
                FsError::Corrupt(msg)
            } else if many.iter().all(|e| matches!(e, FsError::NotFound(_))) {
                FsError::NotFound(msg)
            } else {
                FsError::Corrupt(msg)
            }
        }
    }
}

fn prefix_err(e: FsError, p: &str) -> FsError {
    match e {
        FsError::Corrupt(m) => FsError::Corrupt(format!("{p}{m}")),
        FsError::Unsupported(m) => FsError::Unsupported(format!("{p}{m}")),
        FsError::NotFound(m) => FsError::NotFound(format!("{p}{m}")),
        e => e,
    }
}

impl BtrfsFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        Self::open_with(dev, BtrfsOptions::default())
    }

    pub fn open_with(dev: DeviceRef, opts: BtrfsOptions) -> Result<Self> {
        Self::open_devices(vec![dev], opts)
    }

    /// Open a volume from its member devices (any order). Devices are
    /// matched by fsid and devid; a missing member is tolerated only if
    /// every chunk keeps a complete copy without it (RAID1/RAID10/DUP), and
    /// is reported in the warnings.
    pub fn open_devices(devs: Vec<DeviceRef>, opts: BtrfsOptions) -> Result<Self> {
        if opts.subvolume.is_some() && opts.subvolume_path.is_some() {
            return Err(FsError::InvalidPath(
                "btrfs: select a subvolume by id or by path, not both".into(),
            ));
        }
        let devs: Vec<DeviceRef> = devs
            .into_iter()
            .map(|dev| -> DeviceRef {
                if opts.cache_pages > 0 {
                    Arc::new(CachedDevice::new(dev, 4096, opts.cache_pages))
                } else {
                    dev
                }
            })
            .collect();
        let mut warnings = Vec::new();
        let (sb, members, sources) = assemble(devs, opts.verify_checksums, &mut warnings)?;
        let unknown = sb.incompat & !incompat::SUPPORTED;
        if unknown != 0 {
            let names: Vec<&str> = incompat::NAMES
                .iter()
                .filter(|(b, _)| unknown & b != 0)
                .map(|(_, n)| *n)
                .collect();
            return Err(FsError::Unsupported(format!(
                "btrfs: incompatible features {unknown:#x} ({}) are not supported",
                if names.is_empty() {
                    "unknown".to_string()
                } else {
                    names.join(", ")
                }
            )));
        }
        if sb.num_devices == 0 || sb.num_devices > MAX_DEVICES as u64 {
            return Err(FsError::corrupt(format!(
                "btrfs: superblock claims {} devices",
                sb.num_devices
            )));
        }
        if sb.flags & (sb::FLAG_METADUMP | sb::FLAG_METADUMP_V2) != 0 {
            return Err(FsError::Unsupported(
                "btrfs: metadump image (metadata only, file data is absent)".into(),
            ));
        }
        if sb.flags & (sb::FLAG_CHANGING_FSID | sb::FLAG_CHANGING_FSID_V2) != 0 {
            return Err(FsError::Unsupported(
                "btrfs: an fsid change was interrupted on this volume".into(),
            ));
        }
        if sb.flags & sb::FLAG_SEEDING != 0 {
            warnings.push("seed device (read-only by design)".into());
        }
        if sb.log_root != 0 {
            warnings.push(
                "tree log present: it is NOT replayed; data fsync'ed after the last commit may be missing"
                    .into(),
            );
        }
        let sys = ChunkMap::from_sys_array(&sb.sys_chunk_array)?;
        let node_cache = (64usize << 20) / sb.nodesize as usize;
        let mut meta = Meta::new(
            members,
            sys,
            sb.nodesize,
            sb.csum_type,
            sb.meta_fsid(),
            opts.verify_checksums,
            node_cache,
        );
        // The system chunks must be readable to load the chunk tree.
        for c in meta.chunks.iter() {
            check_readable(&sb, c, &meta)?;
        }
        // Full chunk map and device list from the chunk tree.
        let chunk_root = TreeRoot {
            bytenr: sb.chunk_root,
            level: sb.chunk_root_level,
            generation: sb.chunk_root_generation,
            owner: CHUNK_TREE_OBJECTID,
        };
        let mut full = meta.chunks.clone();
        let mut dev_items: BTreeMap<u64, [u8; 16]> = BTreeMap::new();
        for (k, d) in meta.range(
            chunk_root,
            Key::new(0, 0, 0),
            Key::new(u64::MAX, u8::MAX, u64::MAX),
        )? {
            if k.ty == CHUNK_ITEM_KEY {
                full.insert(chunk::Chunk::parse(&k, &d)?.0)?;
            } else if k.ty == DEV_ITEM && k.objectid == DEV_ITEMS_OBJECTID {
                let mut u = [0u8; 16];
                u.copy_from_slice(raw::bytes_at(&d, 66, 16)?);
                if dev_items.len() >= MAX_DEVICES {
                    return Err(FsError::corrupt("btrfs: too many device items"));
                }
                dev_items.insert(raw::u64_at(&d, 0)?, u);
            }
        }
        meta.chunks = full;
        let devices = check_devices(&sb, &mut meta, &dev_items, &sources, &mut warnings)?;
        let root_tree = TreeRoot {
            bytenr: sb.root,
            level: sb.root_level,
            generation: sb.generation,
            owner: ROOT_TREE_OBJECTID,
        };
        // Subvolumes: the top-level tree (5) and ids >= 256 (kernel
        // `is_fstree`). Several ROOT_ITEMs for one id: the last (highest
        // offset) wins.
        let mut latest: BTreeMap<u64, RootItem> = Default::default();
        let mut backrefs: HashMap<u64, (u64, u64, Vec<u8>)> = HashMap::new();
        let mut csum_root = None;
        for (k, d) in meta.range(
            root_tree,
            Key::new(FS_TREE_OBJECTID, ROOT_ITEM, 0),
            Key::new(LAST_FREE_OBJECTID, ROOT_ITEM, u64::MAX),
        )? {
            if k.ty == ROOT_BACKREF && tree::is_fstree(k.objectid) {
                let r = RootRef::parse(&d)?;
                backrefs
                    .entry(k.objectid)
                    .or_insert((k.offset, r.dirid, r.name));
                continue;
            }
            if k.ty != ROOT_ITEM {
                continue;
            }
            if k.objectid == CSUM_TREE_OBJECTID {
                let r = RootItem::parse(&d)?;
                csum_root = Some(TreeRoot {
                    bytenr: r.bytenr,
                    level: r.level,
                    generation: r.generation,
                    owner: CSUM_TREE_OBJECTID,
                });
            } else if tree::is_fstree(k.objectid) {
                if latest.len() > MAX_SUBVOLS && !latest.contains_key(&k.objectid) {
                    return Err(FsError::Unsupported(format!(
                        "btrfs: more than {MAX_SUBVOLS} subvolumes"
                    )));
                }
                latest.insert(k.objectid, RootItem::parse(&d)?);
            }
        }
        let mut subvols: Vec<Subvolume> = Vec::new();
        let mut by_id = HashMap::new();
        for (id, r) in latest {
            if r.refs == 0 {
                // Deleted but not yet cleaned up: its blocks may already be
                // reused. The kernel refuses it (btrfs_get_root_ref).
                continue;
            }
            if r.root_dirid >= PLACEHOLDER {
                return Err(FsError::corrupt(
                    "btrfs: subvolume root directory id too large",
                ));
            }
            if subvols.len() >= MAX_SUBVOLS {
                return Err(FsError::Unsupported(format!(
                    "btrfs: more than {MAX_SUBVOLS} subvolumes"
                )));
            }
            by_id.insert(id, subvols.len());
            subvols.push(Subvolume {
                id,
                root_dirid: r.root_dirid,
                read_only: r.flags & ROOT_SUBVOL_RDONLY != 0,
                generation: r.generation,
                root: TreeRoot {
                    bytenr: r.bytenr,
                    level: r.level,
                    generation: r.generation,
                    owner: id,
                },
                uuid: r.uuid,
                parent_uuid: r.parent_uuid,
                backref: backrefs.remove(&id),
            });
        }
        // Default subvolume: DIR_ITEM "default" in the root tree directory.
        let h = name_hash(b"default");
        let mut default_id = FS_TREE_OBJECTID;
        for (_, d) in meta.range(
            root_tree,
            Key::new(sb.root_dir_objectid, DIR_ITEM, h),
            Key::new(sb.root_dir_objectid, DIR_ITEM, h),
        )? {
            for di in parse_dir_items(&d)? {
                if di.name == b"default" {
                    default_id = di.location.objectid;
                }
            }
        }
        if csum_root.is_none() && opts.verify_data_checksums {
            warnings.push("no checksum tree: file data is not verified".into());
        }
        let mut fs = Self {
            meta,
            sb,
            opts,
            subvols,
            by_id,
            default_id,
            root_node: 0,
            csum_root,
            devices,
            warnings,
            extents: Mutex::new(Lru::new(256)),
            decomp: Mutex::new(Lru::new(64)),
        };
        let root_id = match (&fs.opts.subvolume, &fs.opts.subvolume_path) {
            (Some(id), _) => *id,
            (None, Some(p)) => fs.subvolume_by_path(p)?,
            (None, None) => default_id,
        };
        let &idx = fs.by_id.get(&root_id).ok_or_else(|| {
            FsError::NotFound(format!(
                "btrfs: subvolume {root_id} does not exist (or is being deleted)"
            ))
        })?;
        let explicit = fs.opts.subvolume.is_some() || fs.opts.subvolume_path.is_some();
        if root_id != FS_TREE_OBJECTID && !explicit {
            fs.warnings.push(format!(
                "default subvolume is {root_id}: it is exposed as the root (the top-level tree 5 is not reachable from it)"
            ));
        }
        fs.root_node = node_id(idx, fs.subvols[idx].root_dirid)?;
        Ok(fs)
    }

    /// Member devices (present and missing) as found at open time.
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    /// Id of the default subvolume (what a plain mount shows).
    pub fn default_subvolume_id(&self) -> u64 {
        self.default_id
    }

    /// Id of the subvolume exposed as the root.
    pub fn root_subvolume_id(&self) -> u64 {
        self.subvols[(self.root_node >> INO_BITS) as usize].id
    }

    /// Path of a subvolume from the top level (`None`: not reachable).
    fn subvolume_path(&self, id: u64) -> Result<Option<Vec<u8>>> {
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut cur = id;
        let mut steps = 0usize;
        while cur != FS_TREE_OBJECTID {
            let Some(&i) = self.by_id.get(&cur) else {
                return Ok(None);
            };
            let Some((parent, dirid, name)) = &self.subvols[i].backref else {
                return Ok(None);
            };
            let Some(&pi) = self.by_id.get(parent) else {
                return Ok(None);
            };
            let psv = &self.subvols[pi];
            parts.push(name.clone());
            // Directory path of `dirid` inside the parent subvolume.
            let mut ino = *dirid;
            while ino != psv.root_dirid {
                steps += 1;
                if steps > MAX_PATH_DEPTH {
                    return Err(FsError::corrupt(
                        "btrfs: subvolume path too deep or looping",
                    ));
                }
                let refs = self.meta.range(
                    psv.root,
                    Key::new(ino, INODE_REF, 0),
                    Key::new(ino, INODE_REF, u64::MAX),
                )?;
                let Some((k, d)) = refs.first() else {
                    return Ok(None);
                };
                parts.push(inode_ref_name(d)?);
                ino = k.offset;
            }
            steps += 1;
            if steps > MAX_PATH_DEPTH {
                return Err(FsError::corrupt(
                    "btrfs: subvolume path too deep or looping",
                ));
            }
            cur = *parent;
        }
        parts.reverse();
        Ok(Some(parts.join(&b'/')))
    }

    fn subvolume_by_path(&self, path: &str) -> Result<u64> {
        let want: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        if want.iter().any(|c| *c == "." || *c == "..") {
            return Err(FsError::InvalidPath(format!(
                "btrfs: subvolume path {path:?} must not contain . or .."
            )));
        }
        let want = want.join("/");
        if want.is_empty() {
            return Ok(FS_TREE_OBJECTID);
        }
        for sv in &self.subvols {
            if self.subvolume_path(sv.id)?.as_deref() == Some(want.as_bytes()) {
                return Ok(sv.id);
            }
        }
        Err(FsError::NotFound(format!(
            "btrfs: no subvolume at path {path:?} (paths are relative to the top level, as `btrfs subvolume list` prints them)"
        )))
    }

    /// Every subvolume and snapshot (top level 5 included), by id.
    pub fn subvolume_list(&self) -> Result<Vec<SubvolumeInfo>> {
        let root_id = self.root_subvolume_id();
        self.subvols
            .iter()
            .map(|sv| {
                Ok(SubvolumeInfo {
                    id: sv.id,
                    parent_id: sv.backref.as_ref().map(|b| b.0),
                    path: self.subvolume_path(sv.id)?,
                    generation: sv.generation,
                    read_only: sv.read_only,
                    uuid: sv.uuid.as_ref().map(sb::fmt_uuid),
                    parent_uuid: sv.parent_uuid.as_ref().map(sb::fmt_uuid),
                    is_default: sv.id == self.default_id,
                    is_root: sv.id == root_id,
                })
            })
            .collect()
    }

    pub fn superblock_generation(&self) -> u64 {
        self.sb.generation
    }

    /// Subvolumes and snapshots with the NodeId of their root directory.
    pub fn subvolumes(&self) -> Vec<(Subvolume, NodeId)> {
        self.subvols
            .iter()
            .enumerate()
            .filter_map(|(i, s)| node_id(i, s.root_dirid).ok().map(|n| (s.clone(), n)))
            .collect()
    }

    fn split(&self, node: NodeId) -> Result<(usize, &Subvolume, u64)> {
        let idx = (node >> INO_BITS) as usize;
        let sv = self
            .subvols
            .get(idx)
            .ok_or_else(|| FsError::NotFound(format!("btrfs: node {node:#x}")))?;
        Ok((idx, sv, node & INO_MASK))
    }

    fn inode(&self, node: NodeId) -> Result<InodeItem> {
        let (_, sv, ino) = self.split(node)?;
        if ino & PLACEHOLDER != 0 {
            // Kernel `new_simple_dir`: 0755 directory, owner and atime of
            // the directory holding it; the kernel stamps the other times
            // with the current time, the parent's mtime is used here.
            let p = self.inode(node & !PLACEHOLDER)?;
            return Ok(InodeItem {
                size: 0,
                nbytes: 0,
                nlink: 1,
                uid: p.uid,
                gid: p.gid,
                mode: 0o040755,
                rdev: 0,
                flags: 0,
                atime: p.atime,
                ctime: p.mtime,
                mtime: p.mtime,
                otime: p.mtime,
            });
        }
        let k = Key::new(ino, INODE_ITEM, 0);
        let items = self.meta.range(sv.root, k, k)?;
        let (_, d) = items.first().ok_or_else(|| {
            FsError::NotFound(format!("btrfs: inode {ino} in subvolume {}", sv.id))
        })?;
        InodeItem::parse(d)
    }

    fn entry_node(&self, idx: usize, dir: u64, di: &DirItem) -> Result<Option<NodeId>> {
        match di.location.ty {
            INODE_ITEM => node_id(idx, di.location.objectid).map(Some),
            ROOT_ITEM => match self.by_id.get(&di.location.objectid) {
                // A real mount point only if the subvolume's back reference
                // names this directory and entry (kernel
                // `fixup_tree_root_location`); otherwise (entry copied into a
                // snapshot) an empty placeholder directory.
                Some(&i) => match &self.subvols[i].backref {
                    Some((parent, dirid, name))
                        if *parent == self.subvols[idx].id && *dirid == dir && *name == di.name =>
                    {
                        node_id(i, self.subvols[i].root_dirid).map(Some)
                    }
                    _ => node_id(idx, dir).map(|n| Some(n | PLACEHOLDER)),
                },
                // Entry of a subvolume being deleted: not shown.
                None => Ok(None),
            },
            t => Err(FsError::corrupt(format!(
                "btrfs: directory entry points to key type {t}"
            ))),
        }
    }

    fn to_entry(&self, idx: usize, dir: u64, di: DirItem) -> Result<Option<DirEntry>> {
        let Some(node) = self.entry_node(idx, dir, &di)? else {
            return Ok(None);
        };
        let name = FsName::new(di.name)
            .ok_or_else(|| FsError::corrupt("btrfs: invalid name in directory"))?;
        let file_type = match di.ty {
            1 => Some(FileType::Regular),
            2 => Some(FileType::Directory),
            3 => Some(FileType::CharDevice),
            4 => Some(FileType::BlockDevice),
            5 => Some(FileType::Fifo),
            6 => Some(FileType::Socket),
            7 => Some(FileType::Symlink),
            _ => None,
        };
        Ok(Some(DirEntry {
            name,
            node,
            file_type,
        }))
    }

    fn extents(&self, node: NodeId) -> Result<Arc<Vec<Ext>>> {
        if let Some(e) = lock(&self.extents).get(&node) {
            return Ok(e);
        }
        let (_, sv, ino) = self.split(node)?;
        let ss = self.sb.sectorsize;
        let mut out: Vec<Ext> = Vec::new();
        for (k, d) in self.meta.range(
            sv.root,
            Key::new(ino, EXTENT_DATA, 0),
            Key::new(ino, EXTENT_DATA, u64::MAX),
        )? {
            let fe = FileExtentItem::parse(&d)?;
            if fe.encryption != 0 {
                return Err(FsError::Unsupported(format!(
                    "btrfs: inode {ino} has an encrypted extent (encryption type {})",
                    fe.encryption
                )));
            }
            if fe.other_encoding != 0 {
                return Err(FsError::Unsupported(format!(
                    "btrfs: inode {ino} has an extent with encoding {}",
                    fe.other_encoding
                )));
            }
            if fe.compression > compress::COMPRESS_ZSTD {
                return Err(FsError::Unsupported(format!(
                    "btrfs: inode {ino} uses unknown compression type {}",
                    fe.compression
                )));
            }
            let ext = match fe.ty {
                FILE_EXTENT_INLINE => {
                    if k.offset != 0 {
                        return Err(FsError::corrupt(format!(
                            "btrfs: inline extent at offset {} (inode {ino})",
                            k.offset
                        )));
                    }
                    let data = if fe.compression == compress::COMPRESS_NONE {
                        if fe.ram_bytes != fe.inline.len() as u64 {
                            return Err(FsError::corrupt(format!(
                                "btrfs: inline extent size mismatch (inode {ino})"
                            )));
                        }
                        fe.inline
                    } else {
                        compress::decompress(fe.compression, &fe.inline, fe.ram_bytes, ss)?
                    };
                    Ext {
                        off: 0,
                        len: data.len() as u64,
                        kind: ExtKind::Inline(Arc::new(data)),
                    }
                }
                _ => {
                    if fe.num_bytes == 0 {
                        continue;
                    }
                    let kind = if fe.disk_bytenr == 0 {
                        ExtKind::Hole
                    } else if fe.ty == FILE_EXTENT_PREALLOC {
                        ExtKind::Prealloc
                    } else {
                        let ss64 = u64::from(ss);
                        if !fe.disk_bytenr.is_multiple_of(ss64)
                            || !fe.disk_num_bytes.is_multiple_of(ss64)
                        {
                            return Err(FsError::corrupt(format!(
                                "btrfs: disk extent of inode {ino} is not sector aligned"
                            )));
                        }
                        if fe.disk_bytenr.checked_add(fe.disk_num_bytes).is_none() {
                            return Err(FsError::corrupt(format!(
                                "btrfs: disk extent of inode {ino} overflows the address space"
                            )));
                        }
                        let end = fe.offset.checked_add(fe.num_bytes);
                        if fe.compression == compress::COMPRESS_NONE {
                            if end.is_none_or(|e| e > fe.disk_num_bytes) {
                                return Err(FsError::corrupt(format!(
                                    "btrfs: extent of inode {ino} exceeds its disk extent"
                                )));
                            }
                        } else if fe.ram_bytes > compress::MAX_RAM_BYTES
                            || fe.disk_num_bytes > compress::MAX_RAM_BYTES
                            || end.is_none_or(|e| e > fe.ram_bytes)
                        {
                            return Err(FsError::corrupt(format!(
                                "btrfs: invalid compressed extent geometry (inode {ino})"
                            )));
                        }
                        ExtKind::Data {
                            disk: fe.disk_bytenr,
                            disk_len: fe.disk_num_bytes,
                            ext_off: fe.offset,
                            comp: fe.compression,
                            ram: fe.ram_bytes,
                        }
                    };
                    Ext {
                        off: k.offset,
                        len: fe.num_bytes,
                        kind,
                    }
                }
            };
            if ext.off.checked_add(ext.len).is_none() {
                return Err(FsError::corrupt("btrfs: file extent overflows"));
            }
            if let Some(p) = out.last() {
                if p.off + p.len > ext.off {
                    return Err(FsError::corrupt(format!(
                        "btrfs: overlapping file extents (inode {ino})"
                    )));
                }
            }
            if ext.len > 0 {
                out.push(ext);
            }
        }
        let out = Arc::new(out);
        lock(&self.extents).put(node, out.clone());
        Ok(out)
    }

    /// Data checksums for the sectors of `[start, start+len)`. A sector
    /// without an entry in the checksum tree is an error, as in the kernel
    /// (`btrfs_lookup_bio_sums` verifies such a sector against a zero
    /// checksum and fails the read): callers only ask for inodes without
    /// NODATASUM, whose every data sector must have a checksum.
    fn data_csums(&self, start: u64, len: u64) -> Result<Vec<Vec<u8>>> {
        let ss = u64::from(self.sb.sectorsize);
        let n = (len / ss) as usize;
        let mut out: Vec<Option<Vec<u8>>> = vec![None; n];
        let Some(root) = self.csum_root else {
            return Err(FsError::corrupt("btrfs: no checksum tree to verify data"));
        };
        if len == 0 {
            return Ok(Vec::new());
        }
        let cs = self.sb.csum_type.size();
        let max_cover = (u64::from(self.sb.nodesize) / cs as u64) * ss;
        let end = start
            .checked_add(len)
            .ok_or_else(|| FsError::corrupt("btrfs: data range overflows"))?;
        let items = self.meta.range(
            root,
            Key::new(
                EXTENT_CSUM_OBJECTID,
                EXTENT_CSUM,
                start.saturating_sub(max_cover),
            ),
            Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM, end - 1),
        )?;
        for (k, d) in items {
            if k.objectid != EXTENT_CSUM_OBJECTID || k.ty != EXTENT_CSUM {
                continue;
            }
            let count = (d.len() / cs) as u64;
            let Some(item_end) = count.checked_mul(ss).and_then(|c| k.offset.checked_add(c)) else {
                return Err(FsError::corrupt("btrfs: checksum item overflows"));
            };
            let lo = k.offset.max(start);
            let hi = item_end.min(end);
            let mut a = lo;
            while a < hi {
                if (a - k.offset).is_multiple_of(ss) && (a - start).is_multiple_of(ss) {
                    let j = ((a - k.offset) / ss) as usize;
                    out[((a - start) / ss) as usize] = Some(d[j * cs..(j + 1) * cs].to_vec());
                } else {
                    return Err(FsError::corrupt("btrfs: misaligned checksum item"));
                }
                a += ss;
            }
        }
        out.into_iter()
            .enumerate()
            .map(|(i, s)| {
                s.ok_or_else(|| {
                    FsError::corrupt(format!(
                        "btrfs: no data checksum for the sector at logical {} (inode without NODATASUM)",
                        start + i as u64 * ss
                    ))
                })
            })
            .collect()
    }

    /// Read `buf.len()` bytes at logical `addr` (sector aligned when
    /// `verify`), checking data checksums. Sectors that fail (checksum
    /// mismatch, I/O error, missing device) are read again from the other
    /// copies, sector run by sector run, so two copies damaged in different
    /// places still give the right data.
    fn read_data(&self, addr: u64, buf: &mut [u8], verify: bool) -> Result<()> {
        let copies = self.meta.copies(addr, buf.len() as u64)?;
        if !verify {
            match self.meta.read_mirror(addr, 0, buf) {
                Ok(_) => return Ok(()),
                Err(e @ FsError::Unsupported(_)) => return Err(e),
                Err(_) => {}
            }
            // The first copy failed somewhere (I/O error, missing device;
            // with RAID10 the copies of one range may sit on different
            // members): 4 KiB pieces, which never cross a stripe, from the
            // first copy that reads.
            let mut done = 0usize;
            let mut used_other = false;
            while done < buf.len() {
                let a = addr + done as u64;
                let n = ((4096 - a % 4096) as usize).min(buf.len() - done);
                let mut errs = Vec::new();
                let mut ok = false;
                for mirror in 0..copies {
                    match self.meta.read_mirror(a, mirror, &mut buf[done..done + n]) {
                        Ok(_) => {
                            ok = true;
                            used_other |= mirror > 0;
                            break;
                        }
                        Err(e @ FsError::Unsupported(_)) => return Err(e),
                        Err(e) => errs.push(e),
                    }
                }
                if !ok {
                    return Err(all_copies_failed(a, errs));
                }
                done += n;
            }
            if used_other {
                self.meta.note_fallback();
            }
            return Ok(());
        }
        let ss = self.sb.sectorsize as usize;
        let sums = self.data_csums(addr, buf.len() as u64)?;
        let n = sums.len();
        let mut bad: Vec<bool> = vec![true; n];
        // Errors per sector (one per copy tried), as indexes into `seen`.
        let mut seen: Vec<FsError> = Vec::new();
        let mut errs: Vec<Vec<usize>> = vec![Vec::new(); n];
        let check = |sec: &[u8], i: usize| -> Result<()> {
            if self.sb.csum_type.matches(sec, &sums[i]) {
                Ok(())
            } else {
                Err(FsError::corrupt(format!(
                    "btrfs: data checksum mismatch at logical {} ({})",
                    addr + (i * ss) as u64,
                    self.sb.csum_type.name()
                )))
            }
        };
        for mirror in 0..copies {
            // Runs of sectors still bad.
            let mut i = 0;
            while i < n {
                if !bad[i] {
                    i += 1;
                    continue;
                }
                let mut j = i;
                while j < n && bad[j] {
                    j += 1;
                }
                let a = addr + (i * ss) as u64;
                let dst = &mut buf[i * ss..j * ss];
                match self.meta.read_mirror(a, mirror, dst) {
                    Ok(_) => {
                        for k in i..j {
                            match check(&buf[k * ss..(k + 1) * ss], k) {
                                Ok(()) => bad[k] = false,
                                Err(e) => {
                                    seen.push(e);
                                    errs[k].push(seen.len() - 1);
                                }
                            }
                        }
                    }
                    Err(e @ FsError::Unsupported(_)) => return Err(e),
                    Err(e) if j - i == 1 => {
                        seen.push(e);
                        errs[i].push(seen.len() - 1);
                    }
                    Err(_) => {
                        // The run spans stripes on several devices (RAID0/10)
                        // or a bad region: sector by sector on this copy.
                        for k in i..j {
                            let a = addr + (k * ss) as u64;
                            let r = self
                                .meta
                                .read_mirror(a, mirror, &mut buf[k * ss..(k + 1) * ss])
                                .and_then(|_| check(&buf[k * ss..(k + 1) * ss], k));
                            match r {
                                Ok(()) => bad[k] = false,
                                Err(e) => {
                                    seen.push(e);
                                    errs[k].push(seen.len() - 1);
                                }
                            }
                        }
                    }
                }
                i = j;
            }
            if !bad.contains(&true) {
                if mirror > 0 {
                    self.meta.note_fallback();
                }
                return Ok(());
            }
        }
        let k = bad.iter().position(|&b| b).unwrap_or(0);
        let mut owned: Vec<Option<FsError>> = seen.into_iter().map(Some).collect();
        let picked: Vec<FsError> = errs[k].iter().filter_map(|&i| owned[i].take()).collect();
        Err(all_copies_failed(addr + (k * ss) as u64, picked))
    }

    /// Uncompressed data at logical `addr` into `dst`.
    fn read_plain(&self, addr: u64, dst: &mut [u8], verify: bool) -> Result<()> {
        if !verify {
            return self.read_chunked(addr, dst, false);
        }
        let ss = u64::from(self.sb.sectorsize);
        let mut done = 0usize;
        let overflow = || FsError::corrupt("btrfs: data address overflow");
        while done < dst.len() {
            let a = addr.checked_add(done as u64).ok_or_else(overflow)?;
            let a0 = a - a % ss;
            let want = ((dst.len() - done) as u64).min(READ_STEP);
            let a1 = a
                .checked_add(want)
                .and_then(|e| e.div_ceil(ss).checked_mul(ss))
                .ok_or_else(overflow)?;
            let mut tmp = vec![0u8; (a1 - a0) as usize];
            self.read_data(a0, &mut tmp, true)?;
            let s = (a - a0) as usize;
            dst[done..done + want as usize].copy_from_slice(&tmp[s..s + want as usize]);
            done += want as usize;
        }
        Ok(())
    }

    fn read_chunked(&self, addr: u64, dst: &mut [u8], verify: bool) -> Result<()> {
        for (i, c) in dst.chunks_mut(READ_STEP as usize).enumerate() {
            let a = (i as u64)
                .checked_mul(READ_STEP)
                .and_then(|o| addr.checked_add(o))
                .ok_or_else(|| FsError::corrupt("btrfs: data address overflow"))?;
            self.read_data(a, c, verify)?;
        }
        Ok(())
    }

    fn decompressed(&self, key: DecompKey, verify: bool) -> Result<Arc<Vec<u8>>> {
        if let Some(d) = lock(&self.decomp).get(&key) {
            return Ok(d);
        }
        let (disk, disk_len, comp, ram) = key;
        if disk.checked_add(disk_len).is_none() {
            return Err(FsError::corrupt("btrfs: compressed extent overflows"));
        }
        let mut raw = vec![0u8; disk_len as usize];
        // Sector alignment of `disk`/`disk_len` is checked in `extents`.
        self.read_data(disk, &mut raw, verify)?;
        let d = Arc::new(compress::decompress(comp, &raw, ram, self.sb.sectorsize)?);
        lock(&self.decomp).put(key, d.clone());
        Ok(d)
    }

    fn verify_for(&self, ii: &InodeItem) -> bool {
        self.opts.verify_data_checksums
            && self.csum_root.is_some()
            && ii.flags & inode_flags::NODATASUM == 0
    }

    fn read_inode_data(
        &self,
        node: NodeId,
        ii: &InodeItem,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize> {
        if offset >= ii.size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(ii.size - offset) as usize;
        let buf = &mut buf[..want];
        let ext = self.extents(node)?;
        let verify = self.verify_for(ii);
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let idx = ext.partition_point(|e| e.off + e.len <= pos);
            match ext.get(idx) {
                Some(e) if e.off <= pos => {
                    let in_ext = pos - e.off;
                    let n = (e.len - in_ext).min((want - done) as u64) as usize;
                    let dst = &mut buf[done..done + n];
                    match &e.kind {
                        ExtKind::Inline(d) => {
                            dst.copy_from_slice(&d[in_ext as usize..in_ext as usize + n])
                        }
                        ExtKind::Hole | ExtKind::Prealloc => dst.fill(0),
                        ExtKind::Data {
                            disk,
                            disk_len,
                            ext_off,
                            comp,
                            ram,
                        } => {
                            if *comp == compress::COMPRESS_NONE {
                                let a = ext_off
                                    .checked_add(in_ext)
                                    .and_then(|o| disk.checked_add(o))
                                    .filter(|a| a.checked_add(n as u64).is_some())
                                    .ok_or_else(|| FsError::corrupt("btrfs: address overflow"))?;
                                self.read_plain(a, dst, verify)?;
                            } else {
                                let d =
                                    self.decompressed((*disk, *disk_len, *comp, *ram), verify)?;
                                let s = (ext_off + in_ext) as usize;
                                let src = d.get(s..s + n).ok_or_else(|| {
                                    FsError::corrupt("btrfs: compressed extent too short")
                                })?;
                                dst.copy_from_slice(src);
                            }
                        }
                    }
                    done += n;
                }
                next => {
                    let hole_end = next.map(|e| e.off).unwrap_or(u64::MAX);
                    let n = (hole_end - pos).min((want - done) as u64) as usize;
                    buf[done..done + n].fill(0);
                    done += n;
                }
            }
        }
        Ok(want)
    }
}

/// Explicit error for a chunk without a complete copy on the present devices.
fn check_readable(sb: &Superblock, c: &chunk::Chunk, meta: &Meta) -> Result<()> {
    if c.readable(|d| meta.devs.contains_key(&d)) {
        return Ok(());
    }
    let mut list: Vec<String> = c
        .stripes
        .iter()
        .filter(|s| !meta.devs.contains_key(&s.devid))
        .map(|s| format!("devid {} (uuid {})", s.devid, sb::fmt_uuid(&s.dev_uuid)))
        .collect();
    list.dedup();
    Err(FsError::NotFound(format!(
        "btrfs: volume {} spans {} devices; {} missing, and chunk at {} ({}) has no complete copy without it: give every member device",
        sb::fmt_uuid(&sb.fsid),
        sb.num_devices,
        list.join(", "),
        c.logical,
        chunk::profile_name(c.ty)
    )))
}

/// Match the present devices against the chunk tree's device list and
/// make sure every chunk keeps a complete copy on them.
fn check_devices(
    sb: &Superblock,
    meta: &mut Meta,
    dev_items: &BTreeMap<u64, [u8; 16]>,
    sources: &[(u64, String)],
    warnings: &mut Vec<String>,
) -> Result<Vec<DeviceInfo>> {
    let source_of = |id: u64| {
        sources
            .iter()
            .find(|(d, _)| *d == id)
            .map(|(_, s)| s.clone())
    };
    let present: Vec<u64> = meta.devs.keys().copied().collect();
    for id in present {
        let uuid = meta.devs[&id].uuid;
        match dev_items.get(&id) {
            Some(u) if *u != uuid => {
                return Err(FsError::InvalidPath(format!(
                    "btrfs: {} is devid {id} with uuid {}, but the volume records uuid {} for devid {id} (replaced device?)",
                    source_of(id).unwrap_or_default(),
                    sb::fmt_uuid(&uuid),
                    sb::fmt_uuid(u)
                )))
            }
            Some(_) => {}
            None => {
                warnings.push(format!(
                    "{} (devid {id}) is not in the volume's device list: not used",
                    source_of(id).unwrap_or_default()
                ));
                meta.devs.remove(&id);
            }
        }
    }
    if dev_items.len() as u64 != sb.num_devices {
        warnings.push(format!(
            "superblock counts {} devices, the chunk tree lists {}",
            sb.num_devices,
            dev_items.len()
        ));
    }
    let missing: Vec<u64> = dev_items
        .keys()
        .copied()
        .filter(|id| !meta.devs.contains_key(id))
        .collect();
    let mut parity = 0usize;
    for c in meta.chunks.iter() {
        for s in &c.stripes {
            if let Some(m) = meta.devs.get(&s.devid) {
                if m.uuid != s.dev_uuid {
                    return Err(FsError::corrupt(format!(
                        "btrfs: chunk at {} expects device uuid {} for devid {}, found {}",
                        c.logical,
                        sb::fmt_uuid(&s.dev_uuid),
                        s.devid,
                        sb::fmt_uuid(&m.uuid)
                    )));
                }
            }
        }
        if c.profile == chunk::Profile::Parity {
            parity += 1;
        }
        check_readable(sb, c, meta)?;
    }
    if parity > 0 {
        warnings.push(format!(
            "{parity} RAID5/RAID6 chunk(s): their content cannot be read (parity profiles are refused)"
        ));
    }
    if !missing.is_empty() {
        let ids: Vec<String> = missing.iter().map(|d| d.to_string()).collect();
        warnings.push(format!(
            "degraded: devid(s) {} missing; reading the remaining copies (no redundancy left where a copy was on the missing device)",
            ids.join(", ")
        ));
    }
    let mut out: Vec<DeviceInfo> = dev_items
        .iter()
        .map(|(&devid, u)| DeviceInfo {
            devid,
            uuid: sb::fmt_uuid(u),
            source: meta
                .devs
                .contains_key(&devid)
                .then(|| source_of(devid))
                .flatten(),
        })
        .collect();
    if out.is_empty() {
        out = meta
            .devs
            .iter()
            .map(|(&devid, m)| DeviceInfo {
                devid,
                uuid: sb::fmt_uuid(&m.uuid),
                source: source_of(devid),
            })
            .collect();
    }
    Ok(out)
}

fn node_id(idx: usize, ino: u64) -> Result<NodeId> {
    if ino >= PLACEHOLDER || idx > MAX_SUBVOLS {
        return Err(FsError::Unsupported(format!(
            "btrfs: inode number {ino} does not fit FSBridge node ids"
        )));
    }
    Ok(((idx as u64) << INO_BITS) | ino)
}

/// Read the primary superblock. The mirrors (64 MiB, 256 GiB) are used only
/// when the primary still carries the btrfs magic but is otherwise unusable
/// (typically a checksum failure), and only a mirror with the primary's
/// fsid and generation is accepted. A primary without the magic means the
/// device is not (or no longer) btrfs: mkfs of another filesystem leaves
/// the old mirrors in place, and the kernel and libblkid ignore them too.
fn read_superblock(
    dev: &DeviceRef,
    verify: bool,
    warnings: &mut Vec<String>,
) -> Result<Superblock> {
    let primary_off = sb::SUPER_OFFSETS[0];
    if primary_off + sb::SUPER_SIZE as u64 > dev.size() {
        return Err(FsError::corrupt("btrfs: device too small for a superblock"));
    }
    let primary = dev.read_vec(primary_off, sb::SUPER_SIZE)?;
    let primary_err = match Superblock::parse(&primary, primary_off, verify) {
        Ok(s) => return Ok(s),
        Err(e) => e,
    };
    if matches!(primary_err, FsError::Unsupported(_)) || &primary[0x40..0x48] != sb::MAGIC {
        return Err(primary_err);
    }
    let fsid = &primary[0x20..0x30];
    let generation = &primary[0x48..0x50];
    let mut rejected = Vec::new();
    for &off in &sb::SUPER_OFFSETS[1..] {
        if off + sb::SUPER_SIZE as u64 > dev.size() {
            break;
        }
        let res = dev
            .read_vec(off, sb::SUPER_SIZE)
            .map_err(FsError::from)
            .and_then(|b| {
                let s = Superblock::parse(&b, off, verify)?;
                if b[0x20..0x30] != *fsid || b[0x48..0x50] != *generation {
                    return Err(FsError::corrupt(format!(
                        "btrfs: superblock copy at {off} has another fsid or generation than the primary"
                    )));
                }
                Ok(s)
            });
        match res {
            Ok(s) => {
                warnings.push(format!(
                    "primary superblock unusable ({primary_err}); using the copy at {off} (same fsid and generation)"
                ));
                return Ok(s);
            }
            Err(e) => rejected.push(e.to_string()),
        }
    }
    if rejected.is_empty() {
        Err(primary_err)
    } else {
        Err(FsError::corrupt(format!(
            "{primary_err}; no usable superblock copy: {}",
            rejected.join("; ")
        )))
    }
}

fn file_type_of(mode: u32) -> FileType {
    match mode & 0o170000 {
        0o100000 => FileType::Regular,
        0o040000 => FileType::Directory,
        0o120000 => FileType::Symlink,
        0o060000 => FileType::BlockDevice,
        0o020000 => FileType::CharDevice,
        0o010000 => FileType::Fifo,
        0o140000 => FileType::Socket,
        _ => FileType::Unknown,
    }
}

pub fn btrfs_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "btrfs".into(),
        backend: "fsbridge-btrfs (pure Rust)".into(),
        detection: Support::Full,
        metadata: Support::Full,
        directory_listing: Support::Full,
        file_reading: Support::partial(
            "SINGLE, DUP, RAID1/1C3/1C4, RAID0, RAID10 (multi-device: every member given, or degraded while a complete copy remains); RAID5/6 refused",
        ),
        random_access: Support::Full,
        symlinks: Support::Full,
        hard_links: Support::Full,
        extended_attributes: Support::Full,
        acl: Support::partial(
            "POSIX ACLs exposed as system.posix_acl_* xattrs (stored by btrfs in the Linux VFS format)",
        ),
        sparse_files: Support::Full,
        compression: Support::Full,
        encryption: Support::NotApplicable,
        write: Support::No,
        posix_mode: true,
        ownership: true,
        mtime: true,
        atime: true,
        btime: true,
        timestamp_granularity_ns: 1,
        dos_attributes: false,
        max_file_size: Some(i64::MAX as u64),
        names: NameRules::posix(),
        notes: vec![
            "superblock, tree block and file data checksums verified (crc32c, xxhash64, sha256, blake2b); DUP/RAID1/RAID10 copies used as fallback (sector by sector for file data)".into(),
            "multi-device volumes: members matched by fsid/devid/device uuid; stale members (older generation) left out; a missing member is accepted only if every chunk keeps a complete copy (reported as degraded)".into(),
            "file data of inodes without NODATASUM must have checksums: a sector missing from the checksum tree is refused as corrupt (as the kernel does); NODATASUM files are read unverified".into(),
            "tree blocks must carry the generation and owner their parent records (stale or misdirected writes refused, other DUP copy tried)".into(),
            "superblock mirrors used only when the primary has the btrfs magic but is damaged, and only with the same fsid and generation".into(),
            "zlib, LZO and zstd compressed extents decompressed (inline and regular)".into(),
            "the default subvolume is the root; nested subvolumes and snapshots appear as directories; another subvolume or snapshot can be chosen by id or path".into(),
            "the tree log is never replayed (read-only)".into(),
            "extent-tree-v2, raid-stripe-tree, zoned and metadump images refused".into(),
        ],
    }
}

impl FilesystemReader for BtrfsFs {
    fn info(&self) -> VolumeInfo {
        let sb = &self.sb;
        let mut features = sb.features();
        features.push(format!("subvolumes_{}", self.subvols.len()));
        features.push(format!("devices_{}", self.devices.len()));
        let mut profiles: Vec<&str> = self
            .meta
            .chunks
            .iter()
            .map(|c| chunk::profile_name(c.ty))
            .collect();
        profiles.sort_unstable();
        profiles.dedup();
        for p in profiles {
            features.push(format!("profile_{}", p.to_ascii_lowercase()));
        }
        VolumeInfo {
            filesystem: "btrfs".into(),
            label: (!sb.label.is_empty()).then(|| sb.label.clone()),
            uuid: Some(sb::fmt_uuid(&sb.fsid)),
            block_size: sb.sectorsize,
            total_bytes: Some(sb.total_bytes),
            free_bytes: Some(sb.total_bytes.saturating_sub(sb.bytes_used)),
            total_inodes: None,
            free_inodes: None,
            features,
            warnings: {
                let mut w = self.warnings.clone();
                let f = self.meta.fallbacks();
                if f > 0 {
                    w.push(format!(
                        "{f} read(s) used another copy after a checksum, I/O or missing-device failure on the first (consider `btrfs scrub`)"
                    ));
                }
                w
            },
        }
    }

    fn capabilities(&self) -> Capabilities {
        btrfs_capabilities()
    }

    fn root(&self) -> NodeId {
        self.root_node
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let ii = self.inode(node)?;
        let ft = file_type_of(ii.mode);
        let mut m = Metadata::new(ft, ii.size);
        m.mode = Some(ii.mode & 0o7777);
        m.uid = Some(ii.uid);
        m.gid = Some(ii.gid);
        m.mtime = Some(ii.mtime);
        m.atime = Some(ii.atime);
        m.ctime = Some(ii.ctime);
        m.btime = Some(ii.otime);
        m.nlink = Some(ii.nlink);
        m.file_id = Some(node);
        if matches!(ft, FileType::BlockDevice | FileType::CharDevice) {
            // Kernel dev_t encoding (MKDEV: major << 20 | minor).
            let major = (ii.rdev >> 20) & 0xFFF;
            let minor = ii.rdev & 0xF_FFFF;
            m.rdev = Some((major << 32) | minor);
        }
        m.allocated = Some(ii.nbytes);
        Ok(m)
    }

    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let ii = self.inode(node)?;
        if file_type_of(ii.mode) != FileType::Directory {
            return Err(FsError::NotADirectory(format!("btrfs: node {node:#x}")));
        }
        let (idx, sv, ino) = self.split(node)?;
        let mut out = Vec::new();
        if ino & PLACEHOLDER != 0 {
            return Ok(out);
        }
        for (_, d) in self.meta.range(
            sv.root,
            Key::new(ino, DIR_INDEX, 0),
            Key::new(ino, DIR_INDEX, u64::MAX),
        )? {
            for di in parse_dir_items(&d)? {
                if let Some(e) = self.to_entry(idx, ino, di)? {
                    out.push(e);
                }
            }
        }
        Ok(out)
    }

    fn lookup_in(&self, dir: NodeId, name: &FsName) -> Result<Option<DirEntry>> {
        let ii = self.inode(dir)?;
        if file_type_of(ii.mode) != FileType::Directory {
            return Err(FsError::NotADirectory(format!("btrfs: node {dir:#x}")));
        }
        let (idx, sv, ino) = self.split(dir)?;
        if ino & PLACEHOLDER != 0 {
            return Ok(None);
        }
        let k = Key::new(ino, DIR_ITEM, name_hash(name.as_bytes()));
        for (_, d) in self.meta.range(sv.root, k, k)? {
            for di in parse_dir_items(&d)? {
                if di.name == name.as_bytes() {
                    return self.to_entry(idx, ino, di);
                }
            }
        }
        Ok(None)
    }

    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let ii = self.inode(node)?;
        match file_type_of(ii.mode) {
            FileType::Regular | FileType::Symlink => self.read_inode_data(node, &ii, offset, buf),
            FileType::Directory => Err(FsError::IsADirectory(format!("btrfs: node {node:#x}"))),
            _ => Ok(0),
        }
    }

    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        let ii = self.inode(node)?;
        if file_type_of(ii.mode) != FileType::Symlink {
            return Err(FsError::NotASymlink(format!("btrfs: node {node:#x}")));
        }
        if ii.size > MAX_SYMLINK {
            return Err(FsError::corrupt("btrfs: symlink target too long"));
        }
        let mut v = vec![0u8; ii.size as usize];
        let n = self.read_inode_data(node, &ii, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }

    fn xattrs(&self, node: NodeId) -> Result<Vec<Xattr>> {
        let (_, sv, ino) = self.split(node)?;
        let mut out = Vec::new();
        if ino & PLACEHOLDER != 0 {
            return Ok(out);
        }
        for (_, d) in self.meta.range(
            sv.root,
            Key::new(ino, XATTR_ITEM, 0),
            Key::new(ino, XATTR_ITEM, u64::MAX),
        )? {
            for di in parse_dir_items(&d)? {
                let name = String::from_utf8(di.name)
                    .map_err(|_| FsError::corrupt("btrfs: xattr name is not UTF-8"))?;
                out.push(Xattr {
                    name,
                    value: di.data,
                });
            }
        }
        Ok(out)
    }

    fn data_ranges(&self, node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        let ii = self.inode(node)?;
        if file_type_of(ii.mode) != FileType::Regular {
            return Ok(None);
        }
        let mut out: Vec<(u64, u64)> = Vec::new();
        for e in self.extents(node)?.iter() {
            if matches!(e.kind, ExtKind::Hole | ExtKind::Prealloc) {
                continue;
            }
            if e.off >= ii.size {
                break;
            }
            let end = (e.off + e.len).min(ii.size);
            match out.last_mut() {
                Some(last) if last.0 + last.1 == e.off => last.1 += end - e.off,
                _ => out.push((e.off, end - e.off)),
            }
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsbridge_block::MemDevice;
    use proptest::prelude::*;

    #[test]
    fn name_hash_matches_kernel() {
        // btrfs_name_hash("default") as stored in every mkfs.btrfs root tree
        // (DIR_ITEM key offset 8000944908779495392 / 0x6f0995b0 low bits).
        assert_eq!(name_hash(b"default"), 0x8dbf_c2d2);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(200))]
        /// Random bytes behind a valid magic must never panic.
        #[test]
        fn garbage_superblock_never_panics(mut data in proptest::collection::vec(any::<u8>(), 0x11000..0x20000)) {
            data[0x10040..0x10048].copy_from_slice(sb::MAGIC);
            data[0x10030..0x10038].copy_from_slice(&0x10000u64.to_le_bytes());
            data[0x100C4] = 0; data[0x100C5] = 0;
            data[0x10090..0x10094].copy_from_slice(&4096u32.to_le_bytes());
            data[0x10094..0x10098].copy_from_slice(&4096u32.to_le_bytes());
            data[0x10088..0x10090].copy_from_slice(&1u64.to_le_bytes());
            let n = u32::from(data[0x100A0]) % 200;
            data[0x100A0..0x100A4].copy_from_slice(&n.to_le_bytes());
            let dev: DeviceRef = Arc::new(MemDevice::new(data));
            let opts = BtrfsOptions { verify_checksums: false, verify_data_checksums: false, subvolume: None, subvolume_path: None, cache_pages: 16 };
            if let Ok(fs) = BtrfsFs::open_with(dev, opts) {
                let _ = fs.info();
                if let Ok(entries) = fs.read_dir(fs.root()) {
                    for e in entries.iter().take(20) {
                        let _ = fs.metadata(e.node);
                        let mut b = [0u8; 4096];
                        let _ = fs.read_at(e.node, 0, &mut b);
                        let _ = fs.xattrs(e.node);
                        let _ = fs.read_link(e.node);
                    }
                }
            }
        }
    }
}
