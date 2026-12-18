//! Pure-Rust, read-only XFS reader.
//!
//! Supported: v4 and v5 (CRC) volumes, any block size (512 B–64 KiB) and
//! directory block size, inode v1/v2/v3 with bigtime timestamps and birth
//! time, large extent counters (nrext64), data forks in local, extent and
//! B+tree (BMBT) format, unwritten extents (read as zeros) and holes,
//! shortform/block/leaf/node/B+tree directories (with or without `ftype`),
//! local and remote symlinks, shortform/leaf/node attribute forks with
//! remote values, POSIX ACLs (converted to the Linux VFS xattr format),
//! parent pointers (hidden), metadir volumes. CRC32C is verified on every v5
//! metadata structure read (superblock, AGF/AGI, inodes, BMBT blocks,
//! directory data blocks, attribute leaf/node/remote blocks, remote
//! symlink blocks), together with the owner/UUID/block-number self checks.
//!
//! Not supported: files on the realtime device are refused, the log is
//! **never replayed**, directory hash indexes (leaf/node blocks) are not
//! read (names are listed from data blocks and looked up linearly), quota
//! and other metadata inodes are not exposed, and there is no write support.

#![forbid(unsafe_code)]

mod attr;
mod be;
mod bmap;
mod crc;
mod dir;
mod inode;
mod sb;

use bmap::Extent;
use fsbridge_block::{BlockDeviceExt, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::NameRules, Capabilities, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, VolumeInfo, Xattr,
};
use inode::{flags, flags2, fmt, ForkKind, Inode};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

pub use sb::Superblock as XfsSuperblock;

/// Longest symlink target XFS stores.
const SYMLINK_MAXLEN: u64 = 1024;
/// Remote symlink / attribute value block header size (v5).
const RMT_HDR: usize = 56;
const SYMLINK_MAGIC: u32 = 0x5853_4C4D; // "XSLM"
const EXTENT_CACHE: usize = 256;
/// Directory entries returned for one directory (memory bound).
const MAX_DIR_ENTRIES: usize = 1 << 24;
/// Attribute leaves followed for one inode.
const MAX_ATTR_LEAVES: usize = 1 << 16;
/// AG headers checked at open time.
const MAX_AG_SCAN: u32 = 4096;

#[derive(Debug, Clone)]
pub struct XfsOptions {
    /// Verify CRC32C metadata checksums on v5 volumes.
    pub verify_checksums: bool,
    /// Metadata cache size in pages of 4 KiB.
    pub cache_pages: usize,
}

impl Default for XfsOptions {
    fn default() -> Self {
        Self {
            verify_checksums: true,
            cache_pages: 8192,
        }
    }
}

type ExtentCache = (
    HashMap<(u64, ForkKind), Arc<Vec<Extent>>>,
    VecDeque<(u64, ForkKind)>,
);

pub struct XfsFs {
    dev: DeviceRef,
    sb: sb::Superblock,
    opts: XfsOptions,
    warnings: Vec<String>,
    counters: Option<sb::AgCounters>,
    extent_cache: Mutex<ExtentCache>,
}

impl std::fmt::Debug for XfsFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XfsFs")
            .field("dev", &self.dev.describe())
            .finish()
    }
}

impl XfsFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        Self::open_with(dev, XfsOptions::default())
    }

    pub fn open_with(dev: DeviceRef, opts: XfsOptions) -> Result<Self> {
        let dev: DeviceRef = if opts.cache_pages > 0 {
            Arc::new(CachedDevice::new(dev, 4096, opts.cache_pages))
        } else {
            dev
        };
        let head = dev.read_vec(0, 512)?;
        let sectsize = usize::from(be::u16_at(&head, 0x66)).clamp(512, 32768);
        let raw = if sectsize > 512 && dev.size() >= sectsize as u64 {
            dev.read_vec(0, sectsize)?
        } else {
            head
        };
        let sb = sb::Superblock::parse(&raw)?;
        let mut warnings = Vec::new();
        if sb.checksum_ok == Some(false) {
            if opts.verify_checksums {
                return Err(FsError::corrupt("xfs: superblock checksum mismatch"));
            }
            warnings.push("superblock checksum mismatch (ignored)".into());
        }
        if sb.has_incompat(sb::incompat::NEEDSREPAIR) {
            warnings.push("volume is flagged needsrepair (run xfs_repair on a copy)".into());
        }
        if sb.inprogress != 0 {
            warnings.push("mkfs did not complete on this volume (sb_inprogress set)".into());
        }
        if sb.log_incompat != 0 {
            warnings.push(format!(
                "log has incompatible items ({:#x}): the log is NOT replayed, recent changes may be missing",
                sb.log_incompat
            ));
        }
        if sb.rblocks > 0 {
            warnings
                .push("volume has a realtime section: files stored on it cannot be read".into());
        }
        if !sb.is_v5() {
            warnings.push("v4 volume: metadata has no checksums".into());
        }
        let needed = sb.dblocks.saturating_mul(u64::from(sb.block_size));
        if dev.size() < needed {
            warnings.push(format!(
                "device is smaller ({} bytes) than the filesystem ({needed} bytes): image truncated?",
                dev.size()
            ));
        }
        let mut fs = Self {
            dev,
            sb,
            opts,
            warnings,
            counters: None,
            extent_cache: Mutex::new((HashMap::new(), VecDeque::new())),
        };
        fs.counters = fs.scan_ags();
        let root = fs.live_inode(fs.sb.rootino)?;
        if root.file_type() != FileType::Directory {
            return Err(FsError::corrupt("xfs: root inode is not a directory"));
        }
        Ok(fs)
    }

    /// Sum the AGF/AGI counters (more accurate than the lazy superblock
    /// counters). Problems become warnings: AG headers are not needed to read files.
    fn scan_ags(&mut self) -> Option<sb::AgCounters> {
        if self.sb.agcount > MAX_AG_SCAN {
            self.warnings
                .push(format!("{} AGs: headers not checked", self.sb.agcount));
            return None;
        }
        let ss = usize::from(self.sb.sectsize);
        let mut total = sb::AgCounters::default();
        for agno in 0..self.sb.agcount {
            let base = self.sb.ag_offset(agno);
            let r = self
                .dev
                .read_vec(base + ss as u64, ss)
                .and_then(|agf| Ok((agf, self.dev.read_vec(base + 2 * ss as u64, ss)?)))
                .map_err(FsError::from)
                .and_then(|(agf, agi)| {
                    sb::parse_ag_headers(&self.sb, agno, &agf, &agi, self.opts.verify_checksums)
                });
            match r {
                Ok(c) => {
                    total.free_blocks += c.free_blocks;
                    total.inodes += c.inodes;
                    total.free_inodes += c.free_inodes;
                }
                Err(e) => {
                    self.warnings.push(format!("{e}"));
                    return None;
                }
            }
        }
        Some(total)
    }

    pub fn superblock(&self) -> &sb::Superblock {
        &self.sb
    }

    fn bs(&self) -> u64 {
        u64::from(self.sb.block_size)
    }

    fn csum_on(&self) -> bool {
        self.opts.verify_checksums && self.sb.is_v5()
    }

    fn daddr(&self, lin: u64) -> u64 {
        lin * (self.bs() / 512)
    }

    fn read_block(&self, lin: u64) -> Result<Vec<u8>> {
        if lin >= self.sb.dblocks {
            return Err(FsError::corrupt(format!(
                "xfs: block {lin} outside the data device"
            )));
        }
        Ok(self
            .dev
            .read_vec(lin * self.bs(), self.sb.block_size as usize)?)
    }

    pub fn read_inode(&self, ino: u64) -> Result<Inode> {
        let off = self
            .sb
            .inode_offset(ino)
            .ok_or_else(|| FsError::corrupt(format!("xfs: inode {ino} out of range")))?;
        let raw = self.dev.read_vec(off, usize::from(self.sb.inodesize))?;
        if self.sb.is_v5() {
            if self.csum_on() && !crc::verify(&raw, 100) {
                return Err(FsError::corrupt(format!(
                    "xfs: inode {ino} checksum mismatch"
                )));
            }
            if be::u64_at(&raw, 152) != ino || raw.get(160..176) != Some(&self.sb.meta_uuid[..]) {
                return Err(FsError::corrupt(format!(
                    "xfs: inode {ino}: self-check (number/UUID) failed"
                )));
            }
        }
        Inode::parse(ino, raw, &self.sb)
    }

    fn live_inode(&self, node: NodeId) -> Result<Inode> {
        let i = self.read_inode(node)?;
        if i.mode == 0 {
            return Err(FsError::corrupt(format!("xfs: inode {node} is not in use")));
        }
        if i.has_flag2(flags2::METADATA) {
            return Err(FsError::corrupt(format!(
                "xfs: inode {node} is a filesystem metadata inode"
            )));
        }
        Ok(i)
    }

    fn extents(&self, inode: &Inode, kind: ForkKind) -> Result<Arc<Vec<Extent>>> {
        let key = (inode.ino, kind);
        {
            let c = self.extent_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = c.0.get(&key) {
                return Ok(v.clone());
            }
        }
        let fork = inode.fork(kind).unwrap_or(&[]);
        let n = inode.fork_extents(kind);
        let ext = match inode.fork_format(kind) {
            fmt::EXTENTS => bmap::from_fork(&self.sb, fork, n, inode.ino)?,
            fmt::BTREE => {
                let mut read = |lin: u64| self.read_block(lin);
                bmap::from_btree(&self.sb, fork, n, inode.ino, self.csum_on(), &mut read)?
            }
            f => {
                return Err(FsError::corrupt(format!(
                    "xfs: inode {}: fork format {f} has no extent map",
                    inode.ino
                )))
            }
        };
        let ext = Arc::new(ext);
        let mut c = self.extent_cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.1.len() >= EXTENT_CACHE {
            if let Some(old) = c.1.pop_front() {
                c.0.remove(&old);
            }
        }
        c.1.push_back(key);
        c.0.insert(key, ext.clone());
        Ok(ext)
    }

    /// Fill `buf` from logical byte `offset` of a fork mapped by `ext`.
    /// Holes and unwritten extents read as zeros if `holes_ok`, else they
    /// are corruption (metadata blocks must be mapped).
    fn read_mapped(
        &self,
        ext: &[Extent],
        offset: u64,
        buf: &mut [u8],
        holes_ok: bool,
        ino: u64,
    ) -> Result<()> {
        let bs = self.bs();
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset
                .checked_add(done as u64)
                .ok_or_else(|| FsError::corrupt("xfs: offset overflow"))?;
            let lblk = pos / bs;
            let in_blk = pos % bs;
            let left = (buf.len() - done) as u64;
            let idx = bmap::find(ext, lblk);
            match ext.get(idx) {
                Some(e) if e.off <= lblk => {
                    let avail = (e.off + e.len - lblk) * bs - in_blk;
                    let n = avail.min(left) as usize;
                    if e.unwritten {
                        if !holes_ok {
                            return Err(FsError::corrupt(format!(
                                "xfs: inode {ino}: metadata in an unwritten extent"
                            )));
                        }
                        buf[done..done + n].fill(0);
                    } else {
                        let phys = (e.block + (lblk - e.off)) * bs + in_blk;
                        self.dev.read_at(phys, &mut buf[done..done + n])?;
                    }
                    done += n;
                }
                next => {
                    if !holes_ok {
                        return Err(FsError::corrupt(format!(
                            "xfs: inode {ino}: hole in a metadata fork at block {lblk}"
                        )));
                    }
                    let hole_end = next.and_then(|e| e.off.checked_mul(bs)).unwrap_or(u64::MAX);
                    let n = (hole_end - pos).min(left) as usize;
                    buf[done..done + n].fill(0);
                    done += n;
                }
            }
        }
        Ok(())
    }

    /// Linear block backing logical block `lblk` of a fork, if mapped.
    fn map_block(ext: &[Extent], lblk: u64) -> Option<u64> {
        let e = ext.get(bmap::find(ext, lblk))?;
        (e.off <= lblk && !e.unwritten).then(|| e.block + (lblk - e.off))
    }

    fn check_readable(&self, inode: &Inode) -> Result<()> {
        if inode.flags & flags::REALTIME != 0 {
            return Err(FsError::Unsupported(format!(
                "xfs: inode {} stores its data on the realtime device",
                inode.ino
            )));
        }
        Ok(())
    }

    fn read_file(&self, inode: &Inode, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.check_readable(inode)?;
        if offset >= inode.size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(inode.size - offset) as usize;
        let buf = &mut buf[..want];
        match inode.format {
            fmt::LOCAL => {
                let data = inode.fork(ForkKind::Data).unwrap_or(&[]);
                for (i, b) in buf.iter_mut().enumerate() {
                    *b = data.get(offset as usize + i).copied().unwrap_or(0);
                }
            }
            fmt::EXTENTS | fmt::BTREE => {
                let ext = self.extents(inode, ForkKind::Data)?;
                self.read_mapped(&ext, offset, buf, true, inode.ino)?;
            }
            f => {
                return Err(FsError::corrupt(format!(
                    "xfs: inode {}: data fork format {f} for a file",
                    inode.ino
                )))
            }
        }
        Ok(want)
    }

    fn dir_entries(&self, inode: &Inode) -> Result<Vec<DirEntry>> {
        if inode.file_type() != FileType::Directory {
            return Err(FsError::NotADirectory(format!("inode {}", inode.ino)));
        }
        let ftype = self.sb.has_ftype();
        let mut raw = Vec::new();
        match inode.format {
            fmt::LOCAL => {
                let fork = inode.fork(ForkKind::Data).unwrap_or(&[]);
                let size = usize::try_from(inode.size).unwrap_or(usize::MAX);
                let data = fork.get(..size).ok_or_else(|| {
                    FsError::corrupt(format!(
                        "xfs: dir inode {}: shortform size exceeds the fork",
                        inode.ino
                    ))
                })?;
                dir::parse_shortform(data, ftype, inode.ino, &mut raw)?;
            }
            fmt::EXTENTS | fmt::BTREE => {
                let ext = self.extents(inode, ForkKind::Data)?;
                let bs = self.bs();
                let dbs = self.sb.dir_block_size();
                // Directory blocks (in dir-block units) holding entries.
                let mut blocks = BTreeSet::new();
                for e in ext.iter() {
                    let start = e.off.saturating_mul(bs);
                    if start >= dir::LEAF_OFFSET {
                        break;
                    }
                    let end = (e.off + e.len).saturating_mul(bs).min(dir::LEAF_OFFSET);
                    for d in start / dbs..end.div_ceil(dbs) {
                        blocks.insert(d);
                        if blocks.len() > MAX_DIR_ENTRIES / 4 {
                            return Err(FsError::corrupt(format!(
                                "xfs: dir inode {}: too many directory blocks",
                                inode.ino
                            )));
                        }
                    }
                }
                let mut buf = vec![0u8; dbs as usize];
                for d in blocks {
                    let off = d * dbs;
                    self.read_mapped(&ext, off, &mut buf, false, inode.ino)?;
                    let first_lin = Self::map_block(&ext, off / bs).ok_or_else(|| {
                        FsError::corrupt(format!("xfs: dir inode {}: unmapped block", inode.ino))
                    })?;
                    dir::parse_data_block(
                        &buf,
                        self.sb.is_v5(),
                        ftype,
                        inode.ino,
                        self.daddr(first_lin),
                        &self.sb.meta_uuid,
                        self.csum_on(),
                        d == 0,
                        &mut raw,
                    )?;
                    if raw.len() > MAX_DIR_ENTRIES {
                        return Err(FsError::corrupt(format!(
                            "xfs: dir inode {}: too many entries",
                            inode.ino
                        )));
                    }
                }
            }
            f => {
                return Err(FsError::corrupt(format!(
                    "xfs: dir inode {}: data fork format {f}",
                    inode.ino
                )))
            }
        }
        raw.into_iter()
            .map(|r| {
                let name = FsName::new(r.name).ok_or_else(|| {
                    FsError::corrupt(format!("xfs: dir inode {}: invalid name", inode.ino))
                })?;
                if self.sb.inode_offset(r.ino).is_none() {
                    return Err(FsError::corrupt(format!(
                        "xfs: dir inode {}: entry {name} points to invalid inode {}",
                        inode.ino, r.ino
                    )));
                }
                Ok(DirEntry {
                    name,
                    node: r.ino,
                    file_type: r.ftype,
                })
            })
            .collect()
    }

    fn symlink_target(&self, inode: &Inode) -> Result<Vec<u8>> {
        let size = inode.size;
        if size == 0 || size > SYMLINK_MAXLEN {
            return Err(FsError::corrupt(format!(
                "xfs: symlink inode {}: invalid length {size}",
                inode.ino
            )));
        }
        let size = size as usize;
        match inode.format {
            fmt::LOCAL => inode
                .fork(ForkKind::Data)
                .and_then(|f| f.get(..size))
                .map(<[u8]>::to_vec)
                .ok_or_else(|| {
                    FsError::corrupt(format!(
                        "xfs: symlink inode {}: target exceeds the fork",
                        inode.ino
                    ))
                }),
            fmt::EXTENTS | fmt::BTREE => {
                let ext = self.extents(inode, ForkKind::Data)?;
                if !self.sb.is_v5() {
                    let mut v = vec![0u8; size];
                    self.read_mapped(&ext, 0, &mut v, false, inode.ino)?;
                    return Ok(v);
                }
                // v5: one header per mapping (contiguous buffer).
                let bs = self.bs() as usize;
                let space = bs - RMT_HDR;
                let nblocks = size.div_ceil(space) as u64;
                let mut out = Vec::with_capacity(size);
                for e in ext.iter() {
                    if e.off >= nblocks || out.len() >= size {
                        break;
                    }
                    let len = e.len.min(nblocks - e.off);
                    let bad = |m: &str| {
                        Err(FsError::corrupt(format!(
                            "xfs: symlink inode {}: {m}",
                            inode.ino
                        )))
                    };
                    if e.unwritten {
                        return bad("unwritten extent");
                    }
                    let buf = self.dev.read_vec(e.block * self.bs(), len as usize * bs)?;
                    let want = (buf.len() - RMT_HDR).min(size - out.len());
                    if be::u32_at(&buf, 0) != SYMLINK_MAGIC
                        || be::u32_at(&buf, 4) as usize != out.len()
                        || be::u32_at(&buf, 8) as usize != want
                        || buf.get(16..32) != Some(&self.sb.meta_uuid[..])
                        || be::u64_at(&buf, 32) != inode.ino
                        || be::u64_at(&buf, 40) != self.daddr(e.block)
                    {
                        return bad("remote block header mismatch");
                    }
                    if self.csum_on() && !crc::verify(&buf, 12) {
                        return bad("remote block checksum mismatch");
                    }
                    out.extend_from_slice(&buf[RMT_HDR..RMT_HDR + want]);
                }
                if out.len() != size {
                    return Err(FsError::corrupt(format!(
                        "xfs: symlink inode {}: target shorter than its size",
                        inode.ino
                    )));
                }
                Ok(out)
            }
            f => Err(FsError::corrupt(format!(
                "xfs: symlink inode {}: data fork format {f}",
                inode.ino
            ))),
        }
    }

    /// Read attribute-fork block `dablk`; returns the block and its sector address.
    fn attr_block(&self, ext: &[Extent], dablk: u32, ino: u64) -> Result<(Vec<u8>, u64)> {
        let lblk = u64::from(dablk);
        let lin = Self::map_block(ext, lblk).ok_or_else(|| {
            FsError::corrupt(format!("xfs: inode {ino}: attr block {dablk} not mapped"))
        })?;
        Ok((self.read_block(lin)?, self.daddr(lin)))
    }

    fn raw_attrs(&self, inode: &Inode) -> Result<(Vec<attr::RawAttr>, Option<Arc<Vec<Extent>>>)> {
        let Some(fork) = inode.fork(ForkKind::Attr) else {
            return Ok((Vec::new(), None));
        };
        match inode.aformat {
            fmt::LOCAL => Ok((attr::parse_shortform(fork, inode.ino)?, None)),
            fmt::EXTENTS | fmt::BTREE => {
                if inode.anextents == 0 {
                    return Ok((Vec::new(), None));
                }
                let ext = self.extents(inode, ForkKind::Attr)?;
                let v5 = self.sb.is_v5();
                let (leaf_magic, node_magic) = if v5 {
                    (attr::LEAF_MAGIC_V5, attr::NODE_MAGIC_V5)
                } else {
                    (attr::LEAF_MAGIC_V4, attr::NODE_MAGIC_V4)
                };
                let check = |b: &[u8], daddr: u64| {
                    attr::check_da_block(
                        b,
                        v5,
                        inode.ino,
                        daddr,
                        &self.sb.meta_uuid,
                        self.csum_on(),
                    )
                };
                // Descend to the leftmost leaf.
                let (mut buf, mut daddr) = self.attr_block(&ext, 0, inode.ino)?;
                let mut magic = check(&buf, daddr)?;
                let mut depth = 0;
                let mut prev_level = u16::MAX;
                while magic == node_magic {
                    let (level, child) = attr::node_first_child(&buf, v5, inode.ino)?;
                    depth += 1;
                    if depth > 5 || level >= prev_level {
                        return Err(FsError::corrupt(format!(
                            "xfs: inode {}: attr tree too deep or looping",
                            inode.ino
                        )));
                    }
                    prev_level = level;
                    (buf, daddr) = self.attr_block(&ext, child, inode.ino)?;
                    magic = check(&buf, daddr)?;
                }
                let mut out = Vec::new();
                let mut seen = HashSet::new();
                loop {
                    if magic != leaf_magic {
                        return Err(FsError::corrupt(format!(
                            "xfs: inode {}: bad attr block magic {magic:#x}",
                            inode.ino
                        )));
                    }
                    let (mut entries, forw) = attr::parse_leaf(&buf, v5, inode.ino)?;
                    out.append(&mut entries);
                    if forw == 0 {
                        break;
                    }
                    if !seen.insert(forw) || seen.len() > MAX_ATTR_LEAVES {
                        return Err(FsError::corrupt(format!(
                            "xfs: inode {}: attr leaf chain loops",
                            inode.ino
                        )));
                    }
                    (buf, daddr) = self.attr_block(&ext, forw, inode.ino)?;
                    magic = check(&buf, daddr)?;
                }
                Ok((out, Some(ext)))
            }
            f => Err(FsError::corrupt(format!(
                "xfs: inode {}: attr fork format {f}",
                inode.ino
            ))),
        }
    }

    fn remote_value(&self, ext: &[Extent], blk: u32, len: u32, ino: u64) -> Result<Vec<u8>> {
        let len = len as usize;
        if !self.sb.is_v5() {
            let mut v = vec![0u8; len];
            self.read_mapped(ext, u64::from(blk) * self.bs(), &mut v, false, ino)?;
            return Ok(v);
        }
        let space = self.bs() as usize - RMT_HDR;
        let mut out = Vec::with_capacity(len);
        let mut dablk = blk;
        while out.len() < len {
            let (b, daddr) = self.attr_block(ext, dablk, ino)?;
            let want = space.min(len - out.len());
            if be::u32_at(&b, 0) != attr::RMT_MAGIC
                || be::u32_at(&b, 4) as usize != out.len()
                || be::u32_at(&b, 8) as usize != want
                || b.get(16..32) != Some(&self.sb.meta_uuid[..])
                || be::u64_at(&b, 32) != ino
                || be::u64_at(&b, 40) != daddr
            {
                return Err(FsError::corrupt(format!(
                    "xfs: inode {ino}: remote attr block {dablk} header mismatch"
                )));
            }
            if self.csum_on() && !crc::verify(&b, 12) {
                return Err(FsError::corrupt(format!(
                    "xfs: inode {ino}: remote attr block {dablk} checksum mismatch"
                )));
            }
            out.extend_from_slice(&b[RMT_HDR..RMT_HDR + want]);
            dablk = dablk
                .checked_add(1)
                .ok_or_else(|| FsError::corrupt("xfs: remote attr block overflow"))?;
        }
        Ok(out)
    }
}

pub fn xfs_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "xfs".into(),
        backend: "fsbridge-xfs (pure Rust)".into(),
        detection: Support::Full,
        metadata: Support::Full,
        directory_listing: Support::partial(
            "all directory formats listed from their data blocks; lookups are linear and \
             exact-match (ascii-ci volumes are not folded)",
        ),
        file_reading: Support::partial("files on the realtime device are refused"),
        random_access: Support::Full,
        symlinks: Support::Full,
        hard_links: Support::Full,
        extended_attributes: Support::partial(
            "user/trusted/security namespaces; parent pointers hidden",
        ),
        acl: Support::partial("POSIX ACLs exposed as system.posix_acl_* xattrs (Linux VFS format)"),
        sparse_files: Support::Full,
        compression: Support::NotApplicable,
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
            "the log is never replayed (read-only)".into(),
            "CRC32C verified on all v5 metadata read (superblock, AG headers, inodes, bmbt, \
             directory data, attribute and remote blocks); v4 volumes have no checksums"
                .into(),
            "directory leaf/node hash blocks and free-space btrees are not read".into(),
        ],
    }
}

impl FilesystemReader for XfsFs {
    fn info(&self) -> VolumeInfo {
        let sb = &self.sb;
        let bs = u64::from(sb.block_size);
        let (free_blocks, inodes, free_inodes) = match self.counters {
            Some(c) => (c.free_blocks, c.inodes, c.free_inodes),
            None => (sb.fdblocks, sb.icount, sb.ifree),
        };
        VolumeInfo {
            filesystem: "xfs".into(),
            label: (!sb.label.is_empty()).then(|| sb.label.clone()),
            uuid: Some(sb.uuid_string()),
            block_size: sb.block_size,
            total_bytes: Some(sb.dblocks.saturating_mul(bs)),
            free_bytes: Some(free_blocks.saturating_mul(bs)),
            total_inodes: Some(inodes),
            free_inodes: Some(free_inodes),
            features: sb.features(),
            warnings: self.warnings.clone(),
        }
    }

    fn capabilities(&self) -> Capabilities {
        xfs_capabilities()
    }

    fn root(&self) -> NodeId {
        self.sb.rootino
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        Ok(self.live_inode(node)?.metadata(self.sb.block_size))
    }

    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let i = self.live_inode(node)?;
        self.dir_entries(&i)
    }

    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let i = self.live_inode(node)?;
        match i.file_type() {
            FileType::Regular => self.read_file(&i, offset, buf),
            FileType::Symlink => {
                let t = self.symlink_target(&i)?;
                let start = (offset.min(t.len() as u64)) as usize;
                let n = buf.len().min(t.len() - start);
                buf[..n].copy_from_slice(&t[start..start + n]);
                Ok(n)
            }
            FileType::Directory => Err(FsError::IsADirectory(format!("inode {node}"))),
            _ => Ok(0),
        }
    }

    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        let i = self.live_inode(node)?;
        if i.file_type() != FileType::Symlink {
            return Err(FsError::NotASymlink(format!("inode {node}")));
        }
        self.symlink_target(&i)
    }

    fn xattrs(&self, node: NodeId) -> Result<Vec<Xattr>> {
        let i = self.live_inode(node)?;
        let (raw, ext) = self.raw_attrs(&i)?;
        let mut out = Vec::new();
        for a in raw {
            let Some(name) = a.full_name() else { continue };
            let mut value = match a.value {
                attr::Value::Local(ref v) => v.clone(),
                attr::Value::Remote { blk, len } => {
                    let ext = ext.as_deref().map(Vec::as_slice).unwrap_or(&[]);
                    self.remote_value(ext, blk, len, i.ino)?
                }
            };
            if a.is_acl() {
                value = attr::acl_xfs_to_vfs(&value)?;
            }
            out.push(Xattr { name, value });
        }
        Ok(out)
    }

    fn data_ranges(&self, node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        let i = self.live_inode(node)?;
        if i.file_type() != FileType::Regular || !matches!(i.format, fmt::EXTENTS | fmt::BTREE) {
            return Ok(None);
        }
        self.check_readable(&i)?;
        let bs = self.bs();
        let mut out: Vec<(u64, u64)> = Vec::new();
        for e in self
            .extents(&i, ForkKind::Data)?
            .iter()
            .filter(|e| !e.unwritten)
        {
            let Some(start) = e.off.checked_mul(bs).filter(|&s| s < i.size) else {
                break;
            };
            let end = (e.off + e.len).saturating_mul(bs).min(i.size);
            match out.last_mut() {
                Some(last) if last.0 + last.1 == start => last.1 += end - start,
                _ => out.push((start, end - start)),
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

    fn put16(d: &mut [u8], o: usize, v: u16) {
        d[o..o + 2].copy_from_slice(&v.to_be_bytes());
    }
    fn put32(d: &mut [u8], o: usize, v: u32) {
        d[o..o + 4].copy_from_slice(&v.to_be_bytes());
    }
    fn put64(d: &mut [u8], o: usize, v: u64) {
        d[o..o + 8].copy_from_slice(&v.to_be_bytes());
    }

    /// A plausible superblock + root inode over random bytes: v4 with 512 B
    /// blocks/256 B inodes, or v5 with 1 KiB blocks/512 B inodes.
    fn synth(mut d: Vec<u8>, v5: bool, fmt: u8, afmt: u8, forkoff: u8, ftype: bool) -> Vec<u8> {
        let (bs, isz, blog, ilog) = if v5 {
            (1024u32, 512u16, 10u8, 9u8)
        } else {
            (512, 256, 9, 8)
        };
        let agblocks = 64u32;
        let dblocks = (d.len() as u64 / u64::from(bs)).min(128);
        let agcount = dblocks.div_ceil(u64::from(agblocks)) as u32;
        d[..512].fill(0);
        put32(&mut d, 0, sb::XFS_SB_MAGIC);
        put32(&mut d, 4, bs);
        put64(&mut d, 8, dblocks);
        d[0x20..0x30].copy_from_slice(&[7u8; 16]);
        let inopblog = blog - ilog;
        let rootino = 8u64 << inopblog;
        put64(&mut d, 0x38, rootino);
        put32(&mut d, 0x54, agblocks);
        put32(&mut d, 0x58, agcount);
        let ver = if v5 { 5 } else { 4 } | sb::version::DIRV2 | sb::version::MOREBITS;
        put16(&mut d, 0x64, ver);
        put16(&mut d, 0x66, 512);
        put16(&mut d, 0x68, isz);
        put16(&mut d, 0x6A, (bs / u32::from(isz)) as u16);
        d[0x78] = blog;
        d[0x79] = 9;
        d[0x7A] = ilog;
        d[0x7B] = inopblog;
        d[0x7C] = 6;
        put32(&mut d, 0xC8, if ftype { sb::features2::FTYPE } else { 0 });
        if v5 && ftype {
            put32(&mut d, 0xD8, sb::incompat::FTYPE);
        }
        let ioff = 8 * bs as usize;
        put16(&mut d, ioff, inode::INODE_MAGIC);
        put16(&mut d, ioff + 2, 0x41ED);
        d[ioff + 4] = if v5 { 3 } else { 2 };
        d[ioff + 5] = fmt;
        d[ioff + 82] = forkoff;
        d[ioff + 83] = afmt;
        if v5 {
            put64(&mut d, ioff + 152, rootino);
            d[ioff + 160..ioff + 176].copy_from_slice(&[7u8; 16]);
        }
        d
    }

    fn walk(fs: &XfsFs) {
        let mut stack = vec![(fs.root(), 0)];
        let mut n = 0;
        while let Some((node, depth)) = stack.pop() {
            if depth > 6 || n > 300 {
                break;
            }
            let _ = fs.xattrs(node);
            if let Ok(es) = fs.read_dir(node) {
                for e in es.into_iter().take(30) {
                    n += 1;
                    let _ = fs.metadata(e.node);
                    let mut b = [0u8; 4096];
                    let _ = fs.read_at(e.node, 0, &mut b);
                    let _ = fs.read_at(e.node, 1 << 40, &mut b);
                    let _ = fs.read_link(e.node);
                    let _ = fs.xattrs(e.node);
                    let _ = fs.data_ranges(e.node);
                    stack.push((e.node, depth + 1));
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(600))]
        /// Hostile images with a valid-looking superblock and root inode
        /// must never panic, whatever the rest contains.
        #[test]
        fn garbage_never_panics(
            data in proptest::collection::vec(any::<u8>(), 65536..131072),
            v5 in any::<bool>(),
            fmt in 0u8..5,
            afmt in 0u8..5,
            forkoff in 0u8..40,
            ftype in any::<bool>(),
        ) {
            let d = synth(data, v5, fmt, afmt, forkoff, ftype);
            let dev: DeviceRef = Arc::new(MemDevice::new(d));
            if let Ok(fs) = XfsFs::open_with(dev, XfsOptions { verify_checksums: false, cache_pages: 16 }) {
                let _ = fs.info();
                walk(&fs);
            }
        }

        /// Arbitrary bytes after the magic never panic at open.
        #[test]
        fn random_superblock_never_panics(mut data in proptest::collection::vec(any::<u8>(), 512..16384)) {
            data[..4].copy_from_slice(b"XFSB");
            let dev: DeviceRef = Arc::new(MemDevice::new(data));
            if let Ok(fs) = XfsFs::open(dev) {
                walk(&fs);
            }
        }
    }

    #[test]
    fn synthetic_root_opens() {
        // Sanity check that the generator reaches the inode parsers: a
        // shortform root with zero entries lists as empty.
        let mut d = synth(vec![0u8; 65536], false, inode::fmt::LOCAL, 0, 0, true);
        let ioff = 8 * 512;
        put64(&mut d, ioff + 56, 6); // di_size: shortform header only
        let fs = XfsFs::open_with(
            Arc::new(MemDevice::new(d)),
            XfsOptions {
                verify_checksums: false,
                cache_pages: 0,
            },
        )
        .unwrap();
        assert_eq!(fs.read_dir(fs.root()).unwrap(), vec![]);
        assert!(fs.info().warnings.iter().any(|w| w.contains("v4")));
    }
}
