//! Pure-Rust, read-only Btrfs reader.
//!
//! Supported: superblock (mirror fallback only when the primary has the
//! magic but is damaged, and only to a mirror with the same fsid and
//! generation), all four checksum types (crc32c, xxhash64, sha256,
//! blake2b-256) verified on the superblock, every tree block (plus the
//! generation and owner its parent expects) and on file data of inodes
//! without NODATASUM (a sector missing from the checksum tree is an error,
//! as in the kernel);
//! sys_chunk_array + chunk tree logical→physical mapping for SINGLE and DUP
//! (and single-device mirrored) profiles with fallback to the second copy of
//! a DUP block on checksum failure; root tree, subvolumes and snapshots
//! (exposed as directories, as the kernel does), the default subvolume as
//! the volume root (subvolumes being deleted, refs == 0, are hidden as the
//! kernel does); INODE_ITEM, DIR_INDEX (listing), DIR_ITEM (hashed
//! lookup), XATTR_ITEM, EXTENT_DATA (inline, regular, prealloc read as
//! zeros, explicit holes and NO_HOLES implicit holes), zlib/LZO/zstd
//! compressed extents (inline and regular), symlinks, hard links,
//! nanosecond timestamps and birth time (otime).
//!
//! Refused with `Unsupported`: multi-device volumes and striped/parity
//! chunk profiles (RAID0/10/5/6), extent-tree-v2, raid-stripe-tree, zoned
//! and unknown incompat features, metadump images, extents flagged as
//! encrypted or using another encoding. The tree log is never replayed.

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
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tree::{Key, Lru, Meta, TreeRoot};

pub use csum::CsumType;

#[derive(Debug, Clone)]
pub struct BtrfsOptions {
    /// Verify superblock and tree block checksums.
    pub verify_checksums: bool,
    /// Verify file data against the checksum tree (inodes without
    /// NODATASUM; a missing checksum is reported as corruption).
    pub verify_data_checksums: bool,
    /// Subvolume to expose as the root (`None` = the default subvolume, as
    /// a plain `mount` would show; `Some(5)` = the top-level tree).
    pub subvolume: Option<u64>,
    /// Device cache size in 4 KiB pages.
    pub cache_pages: usize,
}

impl Default for BtrfsOptions {
    fn default() -> Self {
        Self {
            verify_checksums: true,
            verify_data_checksums: true,
            subvolume: None,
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
    root: TreeRoot,
}

/// NodeId layout: subvolume index in the top 16 bits, inode number below.
const INO_BITS: u32 = 48;
const INO_MASK: u64 = (1 << INO_BITS) - 1;
const MAX_SUBVOLS: usize = 0xFFFF;
const MAX_SYMLINK: u64 = 4096;
/// Bytes read and verified per step for uncompressed data.
const READ_STEP: u64 = 1 << 20;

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
    root_node: NodeId,
    csum_root: Option<TreeRoot>,
    warnings: Vec<String>,
    extents: Mutex<Lru<NodeId, Arc<Vec<Ext>>>>,
    decomp: Mutex<Lru<DecompKey, Arc<Vec<u8>>>>,
}

impl std::fmt::Debug for BtrfsFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BtrfsFs")
            .field("dev", &self.meta.dev.describe())
            .finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl BtrfsFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        Self::open_with(dev, BtrfsOptions::default())
    }

    pub fn open_with(dev: DeviceRef, opts: BtrfsOptions) -> Result<Self> {
        let dev: DeviceRef = if opts.cache_pages > 0 {
            Arc::new(CachedDevice::new(dev, 4096, opts.cache_pages))
        } else {
            dev
        };
        let mut warnings = Vec::new();
        let sb = read_superblock(&dev, opts.verify_checksums, &mut warnings)?;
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
        if sb.num_devices != 1 {
            return Err(FsError::Unsupported(format!(
                "btrfs: volume spans {} devices; multi-device volumes are not supported",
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
        let sys = ChunkMap::from_sys_array(&sb.sys_chunk_array, sb.devid)?;
        let node_cache = (64usize << 20) / sb.nodesize as usize;
        let mut meta = Meta::new(
            dev,
            sys,
            sb.nodesize,
            sb.csum_type,
            sb.meta_fsid(),
            opts.verify_checksums,
            node_cache,
        );
        // Full chunk map from the chunk tree.
        let chunk_root = TreeRoot {
            bytenr: sb.chunk_root,
            level: sb.chunk_root_level,
            generation: sb.chunk_root_generation,
            owner: CHUNK_TREE_OBJECTID,
        };
        let mut full = meta.chunks.clone();
        for (k, d) in meta.range(
            chunk_root,
            Key::new(0, 0, 0),
            Key::new(u64::MAX, u8::MAX, u64::MAX),
        )? {
            if k.ty == CHUNK_ITEM_KEY {
                full.insert(chunk::Chunk::parse(&k, &d, sb.devid)?.0)?;
            }
        }
        meta.chunks = full;
        let root_tree = TreeRoot {
            bytenr: sb.root,
            level: sb.root_level,
            generation: sb.generation,
            owner: ROOT_TREE_OBJECTID,
        };
        // Subvolumes: the top-level tree (5) and ids >= 256 (kernel
        // `is_fstree`). Several ROOT_ITEMs for one id: the last (highest
        // offset) wins.
        let mut latest: std::collections::BTreeMap<u64, RootItem> = Default::default();
        let mut csum_root = None;
        for (k, d) in meta.range(
            root_tree,
            Key::new(FS_TREE_OBJECTID, ROOT_ITEM, 0),
            Key::new(LAST_FREE_OBJECTID, ROOT_ITEM, u64::MAX),
        )? {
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
            if r.root_dirid > INO_MASK {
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
                root: TreeRoot {
                    bytenr: r.bytenr,
                    level: r.level,
                    generation: r.generation,
                    owner: id,
                },
            });
        }
        // Default subvolume: DIR_ITEM "default" in the root tree directory.
        let default_id = match opts.subvolume {
            Some(id) => id,
            None => {
                let h = name_hash(b"default");
                let mut id = FS_TREE_OBJECTID;
                for (_, d) in meta.range(
                    root_tree,
                    Key::new(sb.root_dir_objectid, DIR_ITEM, h),
                    Key::new(sb.root_dir_objectid, DIR_ITEM, h),
                )? {
                    for di in parse_dir_items(&d)? {
                        if di.name == b"default" {
                            id = di.location.objectid;
                        }
                    }
                }
                id
            }
        };
        let &idx = by_id.get(&default_id).ok_or_else(|| {
            FsError::NotFound(format!(
                "btrfs: subvolume {default_id} does not exist (or is being deleted)"
            ))
        })?;
        if default_id != FS_TREE_OBJECTID && opts.subvolume.is_none() {
            warnings.push(format!(
                "default subvolume is {default_id}: it is exposed as the root (the top-level tree 5 is not reachable from it)"
            ));
        }
        let root_node = node_id(idx, subvols[idx].root_dirid)?;
        if csum_root.is_none() && opts.verify_data_checksums {
            warnings.push("no checksum tree: file data is not verified".into());
        }
        Ok(Self {
            meta,
            sb,
            opts,
            subvols,
            by_id,
            root_node,
            csum_root,
            warnings,
            extents: Mutex::new(Lru::new(256)),
            decomp: Mutex::new(Lru::new(64)),
        })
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
        let k = Key::new(ino, INODE_ITEM, 0);
        let items = self.meta.range(sv.root, k, k)?;
        let (_, d) = items.first().ok_or_else(|| {
            FsError::NotFound(format!("btrfs: inode {ino} in subvolume {}", sv.id))
        })?;
        InodeItem::parse(d)
    }

    fn entry_node(&self, idx: usize, di: &DirItem) -> Result<Option<NodeId>> {
        match di.location.ty {
            INODE_ITEM => node_id(idx, di.location.objectid).map(Some),
            ROOT_ITEM => match self.by_id.get(&di.location.objectid) {
                Some(&i) => node_id(i, self.subvols[i].root_dirid).map(Some),
                // Entry of a subvolume being deleted: not shown.
                None => Ok(None),
            },
            t => Err(FsError::corrupt(format!(
                "btrfs: directory entry points to key type {t}"
            ))),
        }
    }

    fn to_entry(&self, idx: usize, di: DirItem) -> Result<Option<DirEntry>> {
        let Some(node) = self.entry_node(idx, &di)? else {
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
    /// `verify`), checking data checksums and falling back to other copies.
    fn read_data(&self, addr: u64, buf: &mut [u8], verify: bool) -> Result<()> {
        let ss = u64::from(self.sb.sectorsize);
        let sums = if verify {
            Some(self.data_csums(addr, buf.len() as u64)?)
        } else {
            None
        };
        let mut mirror = 0usize;
        loop {
            let res = self.meta.read_mirror(addr, mirror, buf).and_then(|copies| {
                if let Some(sums) = &sums {
                    for (i, s) in sums.iter().enumerate() {
                        let sec = &buf[i * ss as usize..(i + 1) * ss as usize];
                        if !self.sb.csum_type.matches(sec, s) {
                            return Err(FsError::corrupt(format!(
                                "btrfs: data checksum mismatch at logical {} ({})",
                                addr + i as u64 * ss,
                                self.sb.csum_type.name()
                            )));
                        }
                    }
                }
                Ok(copies)
            });
            match res {
                Ok(_) => return Ok(()),
                Err(e) => {
                    let copies = self
                        .meta
                        .chunks
                        .lookup(addr, buf.len() as u64)
                        .map(|c| c.stripes.len())
                        .unwrap_or(1);
                    mirror += 1;
                    if mirror >= copies {
                        return Err(e);
                    }
                }
            }
        }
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

fn node_id(idx: usize, ino: u64) -> Result<NodeId> {
    if ino > INO_MASK || idx > MAX_SUBVOLS {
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
            "single-device volumes with SINGLE/DUP profiles only; RAID0/10/5/6 and multi-device volumes refused",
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
            "superblock, tree block and file data checksums verified (crc32c, xxhash64, sha256, blake2b); DUP copies used as fallback".into(),
            "file data of inodes without NODATASUM must have checksums: a sector missing from the checksum tree is refused as corrupt (as the kernel does); NODATASUM files are read unverified".into(),
            "tree blocks must carry the generation and owner their parent records (stale or misdirected writes refused, other DUP copy tried)".into(),
            "superblock mirrors used only when the primary has the btrfs magic but is damaged, and only with the same fsid and generation".into(),
            "zlib, LZO and zstd compressed extents decompressed (inline and regular)".into(),
            "the default subvolume is the root; nested subvolumes and snapshots appear as directories (subvolume ids selectable via options)".into(),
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
            warnings: self.warnings.clone(),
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
        for (_, d) in self.meta.range(
            sv.root,
            Key::new(ino, DIR_INDEX, 0),
            Key::new(ino, DIR_INDEX, u64::MAX),
        )? {
            for di in parse_dir_items(&d)? {
                if let Some(e) = self.to_entry(idx, di)? {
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
        let k = Key::new(ino, DIR_ITEM, name_hash(name.as_bytes()));
        for (_, d) in self.meta.range(sv.root, k, k)? {
            for di in parse_dir_items(&d)? {
                if di.name == name.as_bytes() {
                    return self.to_entry(idx, di);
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
            let opts = BtrfsOptions { verify_checksums: false, verify_data_checksums: false, subvolume: None, cache_pages: 16 };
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
