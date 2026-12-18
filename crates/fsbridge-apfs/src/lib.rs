//! Pure-Rust, read-only APFS reader.
//!
//! Implemented from Apple's *Apple File System Reference*:
//!
//! * container superblock (`NXSB`): the newest checksum-valid superblock of
//!   the checkpoint descriptor area is used (falls back to block 0);
//! * object maps (virtual → physical, newest xid not after the checkpoint);
//! * volume superblock (`APSB`) and the file-system B-tree: inodes, hashed
//!   and plain directory records, extended attributes (embedded and stored
//!   in data streams), file extents (holes, sparse files), symlinks
//!   (`com.apple.fs.symlink`), hard links (shared inode), device numbers;
//! * every object read is **Fletcher-64 verified**, its oid checked and any
//!   object newer than the checkpoint rejected.
//!
//! * transparently compressed files (`decmpfs`, `UF_COMPRESSED`): the
//!   `com.apple.decmpfs` header and, for the chunked types, the
//!   `com.apple.ResourceFork` attribute are decoded by `fsbridge-decmpfs`
//!   (zlib, LZVN, LZFSE, stored); the file reports its uncompressed size and
//!   both attributes are hidden from [`FilesystemReader::xattrs`], as macOS
//!   hides them for a compressed file.
//!
//! Refused with [`FsError::Unsupported`] (never read as wrong data):
//! encrypted volumes (FileVault / software encryption), volumes in the middle
//! of an encryption change, sealed system volumes, Fusion containers,
//! unknown incompatible features, the *content* of dataless (cloud-evicted)
//! files and of compressed files of a type not decoded (sparse, LZBITMAP,
//! unknown), and compressed files that also have a non-empty data stream.
//!
//! The live file system is read; snapshots are ignored. By default volume 0
//! of the container is opened ([`ApfsFs::open_volume`] selects another one;
//! [`list_volumes`] enumerates them).

#![forbid(unsafe_code)]

mod btree;
mod container;
mod raw;

use btree::TreeSpec;
use container::*;
use fsbridge_block::{BlockDevice, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::NameRules, Capabilities, CaseSensitivity, DirEntry, FileType, FilesystemReader, FsError,
    FsName, Metadata, NodeId, Result, Support, Timestamp, VolumeInfo, Xattr,
};
use fsbridge_decmpfs::{Decmpfs, ResourceFork, DECMPFS_XATTR, RESOURCE_FORK_XATTR};
use raw::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub use raw::{fix_checksum, fletcher64};

const OBJ_ID_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;
const J_INODE: u8 = 3;
const J_XATTR: u8 = 4;
const J_FILE_EXTENT: u8 = 8;
const J_DIR_REC: u8 = 9;

const ROOT_DIR_INO: u64 = 2;

const INODE_IS_SPARSE: u64 = 0x200;
const UF_COMPRESSED: u32 = 0x20;
const SF_DATALESS: u32 = 0x4000_0000;

const INO_EXT_TYPE_DSTREAM: u8 = 8;
const INO_EXT_TYPE_SPARSE_BYTES: u8 = 13;
const INO_EXT_TYPE_RDEV: u8 = 14;

const XATTR_DATA_STREAM: u16 = 0x1;
const XATTR_DATA_EMBEDDED: u16 = 0x2;

const SYMLINK_XATTR: &str = "com.apple.fs.symlink";
/// Opened compressed files kept (chunk tables, last chunk).
const DECMPFS_CACHE_MAX: usize = 256;

/// Caps on hostile input.
const MAX_RECORDS: usize = 1 << 22;
const MAX_EXTENTS: usize = 1 << 22;
const MAX_XATTR_STREAM: u64 = 64 << 20;
/// Total bytes of extended-attribute values materialised for one inode
/// (many records may point at the same large stream).
const MAX_XATTR_TOTAL: u64 = 64 << 20;
/// Total bytes of raw records copied out by one tree scan.
const MAX_RECORD_BYTES: usize = 256 << 20;
const MAX_SYMLINK: u64 = 64 << 10;
const EXTENT_CACHE_MAX: usize = 1024;

/// Value of an extended attribute record, not yet read.
#[derive(Debug, Clone)]
enum XattrVal {
    Embedded(Vec<u8>),
    /// In a data stream: (stream object id, logical size).
    Stream(u64, u64),
}

impl XattrVal {
    fn len(&self) -> u64 {
        match self {
            XattrVal::Embedded(v) => v.len() as u64,
            XattrVal::Stream(_, s) => *s,
        }
    }
}

/// A compressed file opened for reading, with its resource fork attribute.
struct Compressed {
    file: Decmpfs,
    fork: Option<XattrVal>,
}

/// The `com.apple.ResourceFork` attribute seen as a resource fork.
struct AttrFork<'a> {
    fs: &'a ApfsFs,
    val: &'a XattrVal,
}

impl ResourceFork for AttrFork<'_> {
    fn len(&self) -> u64 {
        self.val.len()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let n = match self.val {
            XattrVal::Embedded(v) => {
                ResourceFork::read_exact_at(v, offset, buf)?;
                buf.len()
            }
            XattrVal::Stream(oid, size) => self.fs.read_stream(*oid, *size, false, offset, buf)?,
        };
        if n != buf.len() {
            return Err(corrupt("read past the end of com.apple.ResourceFork"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct Extent {
    logical: u64,
    len: u64,
    /// Physical block, 0 = hole.
    phys: u64,
}

#[derive(Debug, Clone)]
struct Inode {
    id: u64,
    private_id: u64,
    btime: u64,
    mtime: u64,
    ctime: u64,
    atime: u64,
    internal_flags: u64,
    nlink: i32,
    bsd_flags: u32,
    uid: u32,
    gid: u32,
    mode: u16,
    /// (size, allocated) from the dstream extended field.
    dstream: Option<(u64, u64)>,
    rdev: Option<u32>,
    sparse_bytes: bool,
}

impl Inode {
    fn file_type(&self) -> FileType {
        match self.mode & 0o170000 {
            0o040000 => FileType::Directory,
            0o100000 => FileType::Regular,
            0o120000 => FileType::Symlink,
            0o060000 => FileType::BlockDevice,
            0o020000 => FileType::CharDevice,
            0o010000 => FileType::Fifo,
            0o140000 => FileType::Socket,
            _ => FileType::Unknown,
        }
    }
    fn sparse(&self) -> bool {
        self.internal_flags & INODE_IS_SPARSE != 0 || self.sparse_bytes
    }
}

/// Summary of one volume of a container.
#[derive(Debug, Clone)]
pub struct ApfsVolumeSummary {
    pub index: usize,
    pub name: String,
    pub uuid: String,
    pub role: u16,
    pub encrypted: bool,
}

/// List the volumes of an APFS container.
pub fn list_volumes(dev: DeviceRef) -> Result<Vec<ApfsVolumeSummary>> {
    let c = Container::open(cached(dev))?;
    (0..c.fs_oids.len())
        .map(|i| {
            let v = c.volume(i)?;
            Ok(ApfsVolumeSummary {
                index: i,
                encrypted: v.encrypted(),
                name: v.name,
                uuid: v.uuid,
                role: v.role,
            })
        })
        .collect()
}

fn cached(dev: DeviceRef) -> DeviceRef {
    Arc::new(CachedDevice::new(dev, 4096, 4096))
}

pub struct ApfsFs {
    ctx: Ctx,
    vol_omap_tree: u64,
    root_tree: u64,
    root_tree_physical: bool,
    hashed_names: bool,
    case_insensitive: bool,
    norm_insensitive: bool,
    info: VolumeInfo,
    extent_cache: Mutex<HashMap<u64, Arc<Vec<Extent>>>>,
    decmpfs_cache: Mutex<HashMap<u64, Arc<Compressed>>>,
}

impl ApfsFs {
    /// Open volume 0 of the container on `dev`.
    pub fn open(dev: DeviceRef) -> Result<Self> {
        Self::open_volume(dev, 0)
    }

    /// Open volume `index` (0-based among the container's volumes).
    pub fn open_volume(dev: DeviceRef, index: usize) -> Result<Self> {
        let c = Container::open(cached(dev))?;
        let v = c.volume(index)?;
        if v.encrypted() {
            return Err(FsError::Unsupported(format!(
                "apfs: volume {index} ({:?}) is encrypted (FileVault / encrypted APFS); decryption is not supported",
                v.name
            )));
        }
        let inc = v.incompat;
        if inc & INCOMPAT_ENC_ROLLED != 0 {
            return Err(FsError::Unsupported(
                "apfs: volume encryption keys were rolled (encrypted volume)".into(),
            ));
        }
        if inc & INCOMPAT_INCOMPLETE_RESTORE != 0 {
            return Err(FsError::Unsupported(
                "apfs: volume is an incomplete restore".into(),
            ));
        }
        if inc & INCOMPAT_SEALED_VOLUME != 0 {
            return Err(FsError::Unsupported(
                "apfs: sealed (signed system) volumes are not supported".into(),
            ));
        }
        let known = INCOMPAT_CASE_INSENSITIVE
            | INCOMPAT_DATALESS_SNAPS
            | INCOMPAT_NORMALIZATION_INSENSITIVE;
        if inc & !known != 0 {
            return Err(FsError::Unsupported(format!(
                "apfs: unknown volume incompatible features {:#x}",
                inc & !known
            )));
        }
        if v.root_tree_type & 0xFFFF != T_BTREE {
            return Err(corrupt("volume root tree is not a B-tree"));
        }
        let root_tree_physical = match v.root_tree_type & OBJ_STORAGE_MASK {
            0 => false,
            OBJ_PHYSICAL => true,
            _ => return Err(corrupt("volume root tree has an invalid storage type")),
        };
        let vol_omap_tree = c.ctx.omap_tree(v.omap_oid)?;
        let case_insensitive = inc & INCOMPAT_CASE_INSENSITIVE != 0;
        let norm_insensitive = inc & INCOMPAT_NORMALIZATION_INSENSITIVE != 0;
        let mut features = vec![
            format!("volume {} of {}", index, c.fs_oids.len()),
            format!("container={}", c.uuid),
            format!("allocated_blocks={}", v.alloc_blocks),
        ];
        if v.reserve_blocks > 0 {
            features.push(format!("reserved_blocks={}", v.reserve_blocks));
        }
        if case_insensitive {
            features.push("case-insensitive".into());
        }
        if norm_insensitive {
            features.push("normalization-insensitive".into());
        }
        if let Some(r) = role_name(v.role) {
            features.push(format!("role={r}"));
        }
        let mut warnings = c.warnings.clone();
        if v.num_snapshots > 0 {
            warnings.push(format!(
                "{} snapshot(s) present: only the live file system is read",
                v.num_snapshots
            ));
        }
        if c.fs_oids.len() > 1 {
            let others: Vec<String> = (0..c.fs_oids.len())
                .filter(|&i| i != index)
                .map(|i| match c.volume(i) {
                    Ok(o) => format!("{i}:{:?}", o.name),
                    Err(_) => format!("{i}:<unreadable>"),
                })
                .collect();
            warnings.push(format!(
                "container holds {} volumes; showing volume {index}, others: {}",
                c.fs_oids.len(),
                others.join(", ")
            ));
        }
        let bs = c.ctx.bs;
        let info = VolumeInfo {
            filesystem: "apfs".into(),
            label: Some(v.name.clone()),
            uuid: Some(v.uuid.clone()),
            block_size: bs as u32,
            total_bytes: c.ctx.block_count.checked_mul(bs),
            free_bytes: None,
            total_inodes: [v.num_files, v.num_dirs, v.num_symlinks, v.num_other]
                .iter()
                .try_fold(0u64, |a, b| a.checked_add(*b)),
            free_inodes: None,
            features,
            warnings,
        };
        let fs = Self {
            ctx: c.ctx,
            vol_omap_tree,
            root_tree: v.root_tree_oid,
            root_tree_physical,
            hashed_names: case_insensitive || norm_insensitive,
            case_insensitive,
            norm_insensitive,
            info,
            extent_cache: Mutex::new(HashMap::new()),
            decmpfs_cache: Mutex::new(HashMap::new()),
        };
        let root = fs.inode(ROOT_DIR_INO)?;
        if root.file_type() != FileType::Directory {
            return Err(corrupt("root inode is not a directory"));
        }
        Ok(fs)
    }

    /// Visit all records `(oid, ty)` of the file-system tree.
    fn records(&self, oid: u64, ty: u8) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let spec = TreeSpec {
            subtype: T_FSTREE,
            physical: self.root_tree_physical,
            fixed: None,
        };
        let src = Virt {
            ctx: &self.ctx,
            omap_tree: self.vol_omap_tree,
        };
        let cmp = |k: &[u8]| {
            let h = le64(k, 0)?;
            Ok((h & OBJ_ID_MASK, (h >> 60) as u8).cmp(&(oid, ty)))
        };
        let mut out = Vec::new();
        let mut bytes = 0usize;
        btree::scan(&src, &spec, self.root_tree, &cmp, &mut |k, v| {
            if out.len() >= MAX_RECORDS {
                return Err(corrupt("too many records for one object"));
            }
            bytes = bytes.saturating_add(k.len() + v.len() + 48);
            if bytes > MAX_RECORD_BYTES {
                return Err(corrupt("records of one object exceed the size limit"));
            }
            out.push((k.to_vec(), v.to_vec()));
            Ok(())
        })?;
        Ok(out)
    }

    fn inode(&self, id: u64) -> Result<Inode> {
        let recs = self.records(id, J_INODE)?;
        let v = match recs.as_slice() {
            [] => return Err(FsError::NotFound(format!("apfs inode {id}"))),
            [(_, v)] => v,
            _ => return Err(corrupt(format!("inode {id} has several records"))),
        };
        let mut ino = Inode {
            id,
            private_id: le64(v, 8)?,
            btime: le64(v, 16)?,
            mtime: le64(v, 24)?,
            ctime: le64(v, 32)?,
            atime: le64(v, 40)?,
            internal_flags: le64(v, 48)?,
            nlink: le32(v, 56)? as i32,
            bsd_flags: le32(v, 68)?,
            uid: le32(v, 72)?,
            gid: le32(v, 76)?,
            mode: le16(v, 80)?,
            dstream: None,
            rdev: None,
            sparse_bytes: false,
        };
        if v.len() > 92 {
            for (t, d) in xfields(&v[92..])? {
                match t {
                    INO_EXT_TYPE_DSTREAM => ino.dstream = Some((le64(d, 0)?, le64(d, 8)?)),
                    INO_EXT_TYPE_RDEV => ino.rdev = Some(le32(d, 0)?),
                    INO_EXT_TYPE_SPARSE_BYTES => ino.sparse_bytes = le64(d, 0)? != 0,
                    _ => {}
                }
            }
        } else if v.len() < 92 {
            return Err(corrupt(format!("inode {id} record too short")));
        }
        Ok(ino)
    }

    fn extents(&self, oid: u64) -> Result<Arc<Vec<Extent>>> {
        if let Some(e) = self
            .extent_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&oid)
        {
            return Ok(e.clone());
        }
        let recs = self.records(oid, J_FILE_EXTENT)?;
        if recs.len() > MAX_EXTENTS {
            return Err(corrupt("too many extents"));
        }
        let mut v: Vec<Extent> = Vec::with_capacity(recs.len());
        for (k, val) in recs {
            let logical = le64(&k, 8)?;
            let len = le64(&val, 0)? & 0x00FF_FFFF_FFFF_FFFF;
            let phys = le64(&val, 8)?;
            logical
                .checked_add(len)
                .ok_or_else(|| corrupt("extent end overflows"))?;
            if len == 0 {
                return Err(corrupt("zero-length extent"));
            }
            if let Some(p) = v.last() {
                if p.logical + p.len > logical {
                    return Err(corrupt("overlapping or unsorted file extents"));
                }
            }
            if phys != 0 {
                let blocks = len.div_ceil(self.ctx.bs);
                if phys
                    .checked_add(blocks)
                    .is_none_or(|e| e > self.ctx.block_count)
                {
                    return Err(corrupt(format!(
                        "extent {phys:#x}+{blocks} outside the container"
                    )));
                }
            }
            v.push(Extent { logical, len, phys });
        }
        let v = Arc::new(v);
        let mut c = self.extent_cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.len() >= EXTENT_CACHE_MAX {
            c.clear();
        }
        c.insert(oid, v.clone());
        Ok(v)
    }

    /// Read a data stream (`oid` = dstream object id) of logical `size`.
    fn read_stream(
        &self,
        oid: u64,
        size: u64,
        sparse_ok: bool,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize> {
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(size - offset) as usize;
        let ex = self.extents(oid)?;
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let left = (want - done) as u64;
            let i = ex.partition_point(|e| e.logical <= pos);
            let cur = i
                .checked_sub(1)
                .map(|j| &ex[j])
                .filter(|e| pos < e.logical + e.len);
            let n = match cur {
                Some(e) => {
                    let within = pos - e.logical;
                    let n = (e.len - within).min(left) as usize;
                    if e.phys == 0 {
                        buf[done..done + n].fill(0);
                    } else {
                        let at = e
                            .phys
                            .checked_mul(self.ctx.bs)
                            .and_then(|o| o.checked_add(within))
                            .ok_or_else(|| corrupt("extent address overflows"))?;
                        self.ctx.dev.read_at(at, &mut buf[done..done + n])?;
                    }
                    n
                }
                None => {
                    if !sparse_ok {
                        return Err(corrupt(format!(
                            "no extent maps byte {pos} of data stream {oid:#x}"
                        )));
                    }
                    let next = ex.get(i).map_or(u64::MAX, |e| e.logical);
                    let n = (next - pos).min(left) as usize;
                    buf[done..done + n].fill(0);
                    n
                }
            };
            done += n;
        }
        Ok(want)
    }

    fn read_stream_all(&self, oid: u64, size: u64, cap: u64) -> Result<Vec<u8>> {
        if size > cap {
            return Err(FsError::Unsupported(format!(
                "apfs: attribute stream of {size} bytes exceeds the {cap}-byte limit"
            )));
        }
        let mut v = vec![0u8; size as usize];
        let n = self.read_stream(oid, size, false, 0, &mut v)?;
        if n != v.len() {
            return Err(corrupt("short attribute stream"));
        }
        Ok(v)
    }

    /// Extended attribute records of `id` whose name passes `want`, values
    /// not read yet.
    fn xattr_vals(&self, id: u64, want: &dyn Fn(&str) -> bool) -> Result<Vec<(String, XattrVal)>> {
        let mut out = Vec::new();
        for (k, v) in self.records(id, J_XATTR)? {
            let nlen = usize::from(le16(&k, 8)?);
            let name = cstr(slice(&k, 10, nlen)?)?;
            if !want(&name) {
                continue;
            }
            let flags = le16(&v, 0)?;
            let dlen = usize::from(le16(&v, 2)?);
            let data = slice(&v, 4, dlen)?;
            let val = if flags & XATTR_DATA_EMBEDDED != 0 {
                XattrVal::Embedded(data.to_vec())
            } else if flags & XATTR_DATA_STREAM != 0 {
                XattrVal::Stream(le64(data, 0)?, le64(data, 8)?)
            } else {
                return Err(corrupt(format!("xattr {name:?} has no data flag")));
            };
            out.push((name, val));
        }
        Ok(out)
    }

    /// Raw extended attributes whose name passes `want`: (name, value) with
    /// values resolved.
    fn raw_xattrs(&self, id: u64, want: &dyn Fn(&str) -> bool) -> Result<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut total = 0u64;
        for (name, val) in self.xattr_vals(id, want)? {
            let value = match val {
                XattrVal::Embedded(v) => v,
                XattrVal::Stream(xoid, size) => {
                    let cap = if name == SYMLINK_XATTR {
                        MAX_SYMLINK
                    } else {
                        MAX_XATTR_STREAM
                    };
                    // Checked before allocating: the per-inode total is
                    // bounded even when every record points at the same
                    // stream.
                    if total.saturating_add(size) > MAX_XATTR_TOTAL {
                        return Err(FsError::Unsupported(format!(
                            "apfs: extended attributes of inode {id} exceed the {MAX_XATTR_TOTAL}-byte limit"
                        )));
                    }
                    self.read_stream_all(xoid, size, cap)?
                }
            };
            total = total.saturating_add(value.len() as u64);
            if total > MAX_XATTR_TOTAL {
                return Err(FsError::Unsupported(format!(
                    "apfs: extended attributes of inode {id} exceed the {MAX_XATTR_TOTAL}-byte limit"
                )));
            }
            out.push((name, value));
        }
        Ok(out)
    }

    /// The `com.apple.decmpfs` value of an inode, if any.
    fn decmpfs_xattr(&self, id: u64) -> Result<Option<Vec<u8>>> {
        Ok(self
            .raw_xattrs(id, &|n| n == DECMPFS_XATTR)?
            .into_iter()
            .next()
            .map(|x| x.1))
    }

    /// Open (or fetch from the cache) the compressed inode `ino`.
    fn compressed(&self, ino: &Inode) -> Result<Arc<Compressed>> {
        let lock = || self.decmpfs_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = lock().get(&ino.id) {
            return Ok(c.clone());
        }
        if ino.dstream.is_some_and(|d| d.0 > 0) {
            return Err(FsError::Unsupported(format!(
                "apfs: inode {} is flagged compressed but also has a non-empty data stream",
                ino.id
            )));
        }
        let mut header = None;
        let mut fork = None;
        for (name, val) in
            self.xattr_vals(ino.id, &|n| n == DECMPFS_XATTR || n == RESOURCE_FORK_XATTR)?
        {
            if name == DECMPFS_XATTR {
                header = Some(val);
            } else {
                fork = Some(val);
            }
        }
        let header = match header {
            Some(XattrVal::Embedded(v)) => v,
            Some(XattrVal::Stream(oid, size)) => {
                self.read_stream_all(oid, size, MAX_XATTR_STREAM)?
            }
            None => {
                return Err(corrupt(format!(
                    "inode {} is flagged compressed but has no {DECMPFS_XATTR} attribute",
                    ino.id
                )))
            }
        };
        let file = {
            let f = fork.as_ref().map(|val| AttrFork { fs: self, val });
            Decmpfs::open(&header, f.as_ref().map(|f| f as &dyn ResourceFork))
                .map_err(|e| annotate(e, ino.id))?
        };
        let c = Arc::new(Compressed { file, fork });
        let mut g = lock();
        if g.len() >= DECMPFS_CACHE_MAX {
            g.clear();
        }
        g.insert(ino.id, c.clone());
        Ok(c)
    }

    fn read_compressed(&self, ino: &Inode, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let c = self.compressed(ino)?;
        let f = c.fork.as_ref().map(|val| AttrFork { fs: self, val });
        c.file
            .read_at(f.as_ref().map(|f| f as &dyn ResourceFork), offset, buf)
            .map_err(|e| annotate(e, ino.id))
    }

    fn symlink_target(&self, id: u64) -> Result<Vec<u8>> {
        let x = self.raw_xattrs(id, &|n| n == SYMLINK_XATTR)?;
        let mut t = x
            .into_iter()
            .next()
            .ok_or_else(|| corrupt(format!("symlink {id} has no target")))?
            .1;
        if t.last() == Some(&0) {
            t.pop();
        }
        if t.is_empty() || t.contains(&0) {
            return Err(corrupt(format!("symlink {id} has an invalid target")));
        }
        Ok(t)
    }

    /// File extents of a regular file as `(logical offset, length, physical
    /// byte offset or None for a hole)`. Diagnostic / test helper.
    pub fn file_extents(&self, node: NodeId) -> Result<Vec<(u64, u64, Option<u64>)>> {
        let ino = self.inode(node)?;
        if ino.dstream.is_none() {
            return Ok(Vec::new());
        }
        self.extents(ino.private_id)?
            .iter()
            .map(|e| {
                let phys = match e.phys {
                    0 => None,
                    p => Some(
                        p.checked_mul(self.ctx.bs)
                            .ok_or_else(|| corrupt("extent address overflows"))?,
                    ),
                };
                Ok((e.logical, e.len, phys))
            })
            .collect()
    }
}

/// Name the inode in a decmpfs error.
fn annotate(e: FsError, id: u64) -> FsError {
    match e {
        FsError::Corrupt(m) => FsError::Corrupt(format!("apfs inode {id}: {m}")),
        FsError::Unsupported(m) => FsError::Unsupported(format!("apfs inode {id}: {m}")),
        e => e,
    }
}

/// Parse an `xf_blob_t` into (type, data) pairs.
fn xfields(b: &[u8]) -> Result<Vec<(u8, &[u8])>> {
    let n = usize::from(le16(b, 0)?);
    let mut data = 4 + 4 * n;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let h = slice(b, 4 + 4 * i, 4)?;
        let size = usize::from(le16(h, 2)?);
        out.push((h[0], slice(b, data, size)?));
        data += size.div_ceil(8) * 8;
    }
    Ok(out)
}

fn cstr(b: &[u8]) -> Result<String> {
    let b = b.strip_suffix(&[0]).unwrap_or(b);
    String::from_utf8(b.to_vec()).map_err(|_| corrupt("name is not UTF-8"))
}

fn ts(ns: u64) -> Option<Timestamp> {
    // u64 nanoseconds since 1970: always representable as i64 seconds.
    Some(Timestamp::new(
        (ns / 1_000_000_000) as i64,
        (ns % 1_000_000_000) as u32,
    ))
}

fn role_name(r: u16) -> Option<&'static str> {
    Some(match r {
        0 => return None,
        0x1 => "system",
        0x2 => "user",
        0x4 => "recovery",
        0x8 => "vm",
        0x10 => "preboot",
        0x20 => "installer",
        0x40 => "data",
        0x80 => "baseband",
        0xC0 => "update",
        0x100 => "xart",
        0x140 => "hardware",
        0x180 => "backup",
        0x200 => "enterprise",
        0x280 => "prelogin",
        _ => "other",
    })
}

pub fn apfs_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "apfs".into(),
        backend: "fsbridge-apfs (pure Rust, read-only)".into(),
        detection: Support::Full,
        metadata: Support::partial(
            "POSIX mode, owner, ns timestamps (incl. birth time); BSD flags and Finder info not exposed",
        ),
        directory_listing: Support::Full,
        file_reading: Support::partial(
            "dataless (cloud-evicted) files and decmpfs types 5, 13/14 (LZBITMAP) and unknown are \
             refused; volume 0 by default",
        ),
        random_access: Support::Full,
        symlinks: Support::Full,
        hard_links: Support::Full,
        extended_attributes: Support::partial(
            "exposed as user.<name>; com.apple.fs.* (symlink target) hidden, and \
             com.apple.decmpfs / com.apple.ResourceFork of compressed files hidden (as macOS)",
        ),
        acl: Support::No,
        sparse_files: Support::partial("holes read as zeros and reported as data ranges; not validated on a real sparse fixture"),
        compression: Support::partial(
            "decmpfs decompressed transparently: types 1, 3/4 (zlib), 7/8 (LZVN), 9/10 (stored, \
             0xCC marker), 11/12 (LZFSE); types 5 (sparse), 13/14 (LZBITMAP) and unknown types \
             refused; validated on synthetic images only (no macOS-written compressed fixture)",
        ),
        encryption: Support::No,
        write: Support::No,
        posix_mode: true,
        ownership: true,
        mtime: true,
        atime: true,
        btime: true,
        timestamp_granularity_ns: 1,
        dos_attributes: false,
        max_file_size: None,
        names: NameRules::macos_apfs(),
        notes: vec![
            "encrypted volumes, sealed system volumes and Fusion containers are refused".into(),
            "snapshots are ignored: the live file system is read".into(),
            "name lookup is exact (no case/normalization folding)".into(),
            "Fletcher-64 checksums of every metadata object are verified".into(),
        ],
    }
}

impl FilesystemReader for ApfsFs {
    fn info(&self) -> VolumeInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        let mut c = apfs_capabilities();
        if !self.case_insensitive {
            c.names.case = CaseSensitivity::Sensitive;
            if !self.norm_insensitive {
                c.names.normalization = "none".into();
            }
        }
        c
    }

    fn root(&self) -> NodeId {
        ROOT_DIR_INO
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let ino = self.inode(node)?;
        let ft = ino.file_type();
        let size = match ft {
            // Without a decmpfs attribute the flag cannot be honoured (reads
            // are refused); the size on disk is reported.
            FileType::Regular if ino.bsd_flags & UF_COMPRESSED != 0 => {
                match self.decmpfs_xattr(node)? {
                    Some(x) => {
                        fsbridge_decmpfs::Header::parse(&x)
                            .map_err(|e| annotate(e, node))?
                            .size
                    }
                    None => ino.dstream.map_or(0, |d| d.0),
                }
            }
            FileType::Regular => ino.dstream.map_or(0, |d| d.0),
            FileType::Symlink => self.symlink_target(node)?.len() as u64,
            _ => 0,
        };
        let mut m = Metadata::new(ft, size);
        m.mode = Some(u32::from(ino.mode) & 0o7777);
        m.uid = Some(ino.uid);
        m.gid = Some(ino.gid);
        m.mtime = ts(ino.mtime);
        m.atime = ts(ino.atime);
        m.ctime = ts(ino.ctime);
        m.btime = ts(ino.btime);
        if ft != FileType::Directory {
            m.nlink = u32::try_from(ino.nlink).ok();
        }
        m.file_id = Some(ino.id);
        m.rdev = ino.rdev.map(u64::from);
        m.allocated = ino.dstream.map(|d| d.1);
        Ok(m)
    }

    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let ino = self.inode(node)?;
        if ino.file_type() != FileType::Directory {
            return Err(FsError::NotADirectory(format!("apfs inode {node}")));
        }
        let mut out = Vec::new();
        for (k, v) in self.records(node, J_DIR_REC)? {
            let name = if self.hashed_names {
                let lh = le32(&k, 8)?;
                let len = (lh & 0x3FF) as usize;
                if k.len() != 12 + len {
                    return Err(corrupt("hashed directory record length mismatch"));
                }
                slice(&k, 12, len)?
            } else {
                let len = usize::from(le16(&k, 8)?);
                if k.len() != 10 + len {
                    return Err(corrupt("directory record length mismatch"));
                }
                slice(&k, 10, len)?
            };
            let name = name.strip_suffix(&[0]).unwrap_or(name);
            let id = le64(&v, 0)? & OBJ_ID_MASK;
            let ty = le16(&v, 16)? & 0xF;
            let file_type = match ty {
                1 => FileType::Fifo,
                2 => FileType::CharDevice,
                4 => FileType::Directory,
                6 => FileType::BlockDevice,
                8 => FileType::Regular,
                10 => FileType::Symlink,
                12 => FileType::Socket,
                14 => continue, // whiteout
                _ => FileType::Unknown,
            };
            let name = FsName::new(name.to_vec()).ok_or_else(|| {
                corrupt(format!(
                    "invalid name {:?} in directory {node}",
                    String::from_utf8_lossy(name)
                ))
            })?;
            out.push(DirEntry {
                name,
                node: id,
                file_type: Some(file_type),
            });
        }
        Ok(out)
    }

    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let ino = self.inode(node)?;
        match ino.file_type() {
            FileType::Regular => {}
            FileType::Directory => return Err(FsError::IsADirectory(format!("apfs inode {node}"))),
            t => {
                return Err(FsError::Unsupported(format!(
                    "apfs: reading a {t:?} as a file"
                )))
            }
        }
        if ino.bsd_flags & SF_DATALESS != 0 {
            return Err(FsError::Unsupported(format!(
                "apfs: inode {node} is dataless (content evicted to the cloud)"
            )));
        }
        if ino.bsd_flags & UF_COMPRESSED != 0 {
            return self.read_compressed(&ino, offset, buf);
        }
        let Some((size, _)) = ino.dstream else {
            return Ok(0);
        };
        self.read_stream(ino.private_id, size, ino.sparse(), offset, buf)
    }

    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        let ino = self.inode(node)?;
        if ino.file_type() != FileType::Symlink {
            return Err(FsError::NotASymlink(format!("apfs inode {node}")));
        }
        self.symlink_target(node)
    }

    fn xattrs(&self, node: NodeId) -> Result<Vec<Xattr>> {
        // macOS hides the decmpfs header and the resource fork of a
        // compressed file (they are its content). Filtered before reading,
        // so a large resource fork is never materialised.
        let compressed = self.inode(node)?.bsd_flags & UF_COMPRESSED != 0;
        let want = |n: &str| {
            !n.starts_with("com.apple.fs.")
                && !(compressed && (n == DECMPFS_XATTR || n == RESOURCE_FORK_XATTR))
        };
        Ok(self
            .raw_xattrs(node, &want)?
            .into_iter()
            .map(|(n, value)| Xattr {
                name: format!("user.{n}"),
                value,
            })
            .collect())
    }

    fn data_ranges(&self, node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        let ino = self.inode(node)?;
        let Some((size, _)) = ino.dstream else {
            return Ok(None);
        };
        if ino.file_type() != FileType::Regular || ino.bsd_flags & UF_COMPRESSED != 0 {
            return Ok(None);
        }
        let ex = self.extents(ino.private_id)?;
        let mut covered = 0u64;
        let mut ranges = Vec::new();
        for e in ex.iter() {
            if e.logical >= size {
                break;
            }
            let len = e.len.min(size - e.logical);
            if e.phys != 0 {
                covered += len;
                match ranges.last_mut() {
                    Some((o, l)) if *o + *l == e.logical => *l += len,
                    _ => ranges.push((e.logical, len)),
                }
            }
        }
        Ok((covered < size).then_some(ranges))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xfields_parse_and_bounds() {
        // two fields: dstream (40 bytes) and rdev (4 bytes, padded to 8)
        let mut b = vec![2, 0, 48, 0, 8, 0, 40, 0, 14, 0, 4, 0];
        b.extend_from_slice(&[1u8; 40]);
        b.extend_from_slice(&[7, 0, 0, 0, 0, 0, 0, 0]);
        let x = xfields(&b).unwrap();
        assert_eq!(x.len(), 2);
        assert_eq!(x[1], (14, &[7u8, 0, 0, 0][..]));
        assert!(xfields(&b[..20]).is_err());
        assert!(xfields(&[0xff, 0xff, 0, 0]).is_err());
    }

    #[test]
    fn timestamps() {
        assert_eq!(
            ts(1_642_144_781_220_637_293),
            Some(Timestamp::new(1_642_144_781, 220_637_293))
        );
        assert_eq!(ts(u64::MAX).unwrap().secs, 18_446_744_073);
    }
}
