//! Pure-Rust, read-only ext2/ext3/ext4 reader.
//!
//! Supported: extents and legacy block maps, 64bit, flex_bg, meta_bg,
//! htree directories (read linearly), inline data, fast/slow symlinks,
//! in-inode and block xattrs (incl. EA inodes), POSIX ACLs (converted to the
//! Linux VFS xattr format), nanosecond timestamps and birth time, unwritten
//! extents and holes, crc32c metadata checksums (superblock, inodes,
//! directory blocks, extent blocks).
//!
//! Not supported: the journal is **never replayed** (a volume flagged
//! `needs_recovery` is read as-is with a warning), encrypted inodes
//! (fscrypt) are refused, `compression`, `dirdata` and `journal_dev`
//! volumes are refused, and there is no write support.

#![forbid(unsafe_code)]

mod crc32c;
mod dir;
mod extent;
mod inode;
mod raw;
mod sb;
mod xattr;

use extent::Extent;
use fsbridge_block::{BlockDeviceExt, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::NameRules, Capabilities, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, VolumeInfo, Xattr,
};
use inode::{flags, Inode};
use raw::u32_at;
use sb::{incompat, ro_compat, Superblock};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub use sb::Superblock as Ext4Superblock;

#[derive(Debug, Clone)]
pub struct Ext4Options {
    /// Verify crc32c metadata checksums when the volume has metadata_csum.
    pub verify_checksums: bool,
    /// Metadata cache size in pages of 4 KiB.
    pub cache_pages: usize,
}

impl Default for Ext4Options {
    fn default() -> Self {
        Self {
            verify_checksums: true,
            cache_pages: 8192,
        }
    }
}

pub struct Ext4Fs {
    dev: DeviceRef,
    sb: Superblock,
    opts: Ext4Options,
    warnings: Vec<String>,
    extent_cache: Mutex<(HashMap<u64, Arc<Vec<Extent>>>, VecDeque<u64>)>,
}

const EXTENT_CACHE: usize = 256;
pub const ROOT_INO: u64 = 2;

impl std::fmt::Debug for Ext4Fs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ext4Fs")
            .field("dev", &self.dev.describe())
            .finish()
    }
}

impl Ext4Fs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        Self::open_with(dev, Ext4Options::default())
    }

    pub fn open_with(dev: DeviceRef, opts: Ext4Options) -> Result<Self> {
        let dev: DeviceRef = if opts.cache_pages > 0 {
            Arc::new(CachedDevice::new(dev, 4096, opts.cache_pages))
        } else {
            dev
        };
        let raw = dev.read_vec(1024, 1024)?;
        let sb = Superblock::parse(&raw)?;
        let unsupported = sb.feature_incompat & !incompat::SUPPORTED;
        if unsupported != 0 {
            return Err(FsError::Unsupported(format!(
                "ext4: incompatible features {unsupported:#x} are not supported (compression/dirdata/journal_dev/unknown)"
            )));
        }
        let mut warnings = Vec::new();
        if sb.checksum_ok == Some(false) {
            if opts.verify_checksums {
                return Err(FsError::corrupt("ext4: superblock checksum mismatch"));
            }
            warnings.push("superblock checksum mismatch (ignored)".into());
        }
        if sb.has_incompat(incompat::RECOVER) {
            warnings.push(
                "journal needs recovery: it is NOT replayed; recently written data may be missing or stale"
                    .into(),
            );
        }
        if sb.state & 0x1 == 0 {
            warnings.push("filesystem was not cleanly unmounted".into());
        }
        if sb.state & 0x2 != 0 {
            warnings.push("filesystem has errors flagged (run e2fsck on a copy)".into());
        }
        let needed = sb.blocks_count.saturating_mul(u64::from(sb.block_size));
        if dev.size() < needed {
            warnings.push(format!(
                "device is smaller ({} bytes) than the filesystem ({needed} bytes): image truncated?",
                dev.size()
            ));
        }
        if sb.has_incompat(incompat::ENCRYPT) {
            warnings.push("volume uses fscrypt: encrypted directories/files cannot be read".into());
        }
        if sb.has_ro(ro_compat::VERITY) {
            warnings.push("fs-verity is not checked by FSBridge".into());
        }
        Ok(Self {
            dev,
            sb,
            opts,
            warnings,
            extent_cache: Mutex::new((HashMap::new(), VecDeque::new())),
        })
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    fn bs(&self) -> u64 {
        u64::from(self.sb.block_size)
    }

    fn csum_on(&self) -> bool {
        self.opts.verify_checksums && self.sb.metadata_csum()
    }

    fn read_block(&self, blk: u64) -> Result<Vec<u8>> {
        if blk >= self.sb.blocks_count {
            return Err(FsError::corrupt(format!(
                "ext4: block {blk} outside the volume"
            )));
        }
        Ok(self
            .dev
            .read_vec(blk * self.bs(), self.sb.block_size as usize)?)
    }

    fn inode_seed(&self, ino: &Inode) -> u32 {
        let c = crc32c::update(self.sb.csum_seed, &(ino.ino as u32).to_le_bytes());
        crc32c::update(c, &ino.generation.to_le_bytes())
    }

    pub fn read_inode(&self, ino: u64) -> Result<Inode> {
        if ino == 0 || ino > u64::from(self.sb.inodes_count) {
            return Err(FsError::corrupt(format!("ext4: inode {ino} out of range")));
        }
        let ipg = u64::from(self.sb.inodes_per_group);
        let group = (ino - 1) / ipg;
        let index = (ino - 1) % ipg;
        if group >= self.sb.group_count() {
            return Err(FsError::corrupt(format!(
                "ext4: inode {ino} in nonexistent group"
            )));
        }
        let gd = self
            .dev
            .read_vec(self.sb.group_desc_offset(group), self.sb.desc_size as usize)?;
        let mut table = u64::from(u32_at(&gd, 0x8));
        if self.sb.desc_size >= 64 {
            table |= u64::from(u32_at(&gd, 0x28)) << 32;
        }
        let isz = u64::from(self.sb.inode_size);
        let table_blocks = (ipg * isz).div_ceil(self.bs());
        if table == 0 || table.saturating_add(table_blocks) > self.sb.blocks_count {
            return Err(FsError::corrupt(format!(
                "ext4: inode table of group {group} out of range"
            )));
        }
        let off = table * self.bs() + index * isz;
        let raw = self.dev.read_vec(off, isz as usize)?;
        let inode = Inode::parse(
            ino,
            raw,
            self.sb.has_ro(ro_compat::HUGE_FILE),
            self.sb.block_size,
        );
        if self.csum_on() {
            self.verify_inode_csum(&inode)?;
        }
        Ok(inode)
    }

    fn verify_inode_csum(&self, inode: &Inode) -> Result<()> {
        let mut raw = inode.raw.clone();
        raw[0x7C..0x7E].fill(0);
        let has_hi = raw.len() > 128 && inode.extra_isize >= 4;
        if has_hi {
            raw[0x82..0x84].fill(0);
        }
        let calc = crc32c::update(self.inode_seed(inode), &raw);
        let lo = u32::from(raw::u16_at(&inode.raw, 0x7C));
        let stored = if has_hi {
            lo | (u32::from(raw::u16_at(&inode.raw, 0x82)) << 16)
        } else {
            lo
        };
        let calc = if has_hi { calc } else { calc & 0xFFFF };
        if calc != stored {
            return Err(FsError::corrupt(format!(
                "ext4: inode {} checksum mismatch (stored {stored:#x}, computed {calc:#x})",
                inode.ino
            )));
        }
        Ok(())
    }

    fn check_readable(&self, inode: &Inode) -> Result<()> {
        if inode.has(flags::ENCRYPT) {
            return Err(FsError::Unsupported(format!(
                "ext4: inode {} is encrypted (fscrypt)",
                inode.ino
            )));
        }
        if inode.has(flags::COMPR) {
            return Err(FsError::Unsupported(format!(
                "ext4: inode {} is compressed",
                inode.ino
            )));
        }
        Ok(())
    }

    fn extents(&self, inode: &Inode) -> Result<Arc<Vec<Extent>>> {
        {
            let c = self.extent_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = c.0.get(&inode.ino) {
                return Ok(v.clone());
            }
        }
        let nblocks = inode.size.div_ceil(self.bs());
        let seed = self.inode_seed(inode);
        let csum = self.csum_on();
        let mut read = |blk: u64| -> Result<Vec<u8>> {
            let b = self.read_block(blk)?;
            if csum {
                let h = extent::header(&b)?;
                let tail = 12 + 12 * h.max as usize;
                if tail + 4 <= b.len() && crc32c::update(seed, &b[..tail]) != u32_at(&b, tail) {
                    return Err(FsError::corrupt(format!(
                        "ext4: extent block {blk} checksum mismatch (inode {})",
                        inode.ino
                    )));
                }
            }
            Ok(b)
        };
        let ext = if inode.has(flags::EXTENTS) {
            extent::walk_extents(inode.i_block(), self.sb.blocks_count, nblocks, &mut read)?
        } else {
            extent::walk_blockmap(
                inode.i_block(),
                self.sb.block_size,
                self.sb.blocks_count,
                nblocks,
                &mut read,
            )?
        };
        let ext = Arc::new(ext);
        let mut c = self.extent_cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.1.len() >= EXTENT_CACHE {
            if let Some(old) = c.1.pop_front() {
                c.0.remove(&old);
            }
        }
        c.1.push_back(inode.ino);
        c.0.insert(inode.ino, ext.clone());
        Ok(ext)
    }

    fn raw_xattrs(&self, inode: &Inode) -> Result<Vec<xattr::RawXattr>> {
        let mut out = Vec::new();
        let start = 128 + inode.extra_isize as usize;
        if inode.raw.len() > start + 4 && u32_at(&inode.raw, start) == xattr::XATTR_MAGIC {
            xattr::parse_entries(&inode.raw, start + 4, start + 4, &mut out)?;
        }
        if inode.file_acl != 0 {
            let b = self.read_block(inode.file_acl)?;
            if u32_at(&b, 0) != xattr::XATTR_MAGIC {
                return Err(FsError::corrupt("ext4: bad xattr block magic"));
            }
            if self.csum_on() {
                // ext4_xattr_block_csum: seed, then le64 block number, then block with checksum zeroed.
                let mut z = b.clone();
                z[16..20].fill(0);
                let c = crc32c::update(self.sb.csum_seed, &inode.file_acl.to_le_bytes());
                if crc32c::update(c, &z) != u32_at(&b, 16) {
                    return Err(FsError::corrupt(format!(
                        "ext4: xattr block {} checksum mismatch",
                        inode.file_acl
                    )));
                }
            }
            xattr::parse_entries(&b, 32, 0, &mut out)?;
        }
        Ok(out)
    }

    fn xattr_value(&self, x: &xattr::RawXattr) -> Result<Vec<u8>> {
        if let Some(v) = &x.value {
            return Ok(v.clone());
        }
        if x.value_size > 64 * 1024 * 1024 {
            return Err(FsError::corrupt("ext4: EA inode value too large"));
        }
        let ea = self.read_inode(u64::from(x.value_inum))?;
        if !ea.has(flags::EA_INODE) {
            return Err(FsError::corrupt("ext4: xattr references a non-EA inode"));
        }
        let mut v = vec![0u8; x.value_size as usize];
        let n = self.read_inode_data(&ea, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }

    /// Inline data = i_block (60 bytes) followed by the `system.data` xattr.
    fn inline_data(&self, inode: &Inode) -> Result<Vec<u8>> {
        let mut v = inode.i_block().to_vec();
        for x in self.raw_xattrs(inode)? {
            if x.name == "system.data" {
                v.extend_from_slice(&self.xattr_value(&x)?);
            }
        }
        Ok(v)
    }

    fn read_inode_data(&self, inode: &Inode, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.check_readable(inode)?;
        if offset >= inode.size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(inode.size - offset) as usize;
        let buf = &mut buf[..want];
        if inode.has(flags::INLINE_DATA) {
            let data = self.inline_data(inode)?;
            for (i, b) in buf.iter_mut().enumerate() {
                *b = data.get(offset as usize + i).copied().unwrap_or(0);
            }
            return Ok(want);
        }
        let ext = self.extents(inode)?;
        let bs = self.bs();
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let lblk = pos / bs;
            let in_blk = pos % bs;
            // Binary search the extent containing lblk.
            let idx = ext.partition_point(|e| e.logical + e.len <= lblk);
            match ext.get(idx) {
                Some(e) if e.logical <= lblk => {
                    let ext_bytes_left = (e.logical + e.len - lblk) * bs - in_blk;
                    let n = (ext_bytes_left.min((want - done) as u64)) as usize;
                    if e.uninit {
                        buf[done..done + n].fill(0);
                    } else {
                        let phys = (e.phys + (lblk - e.logical)) * bs + in_blk;
                        self.dev.read_at(phys, &mut buf[done..done + n])?;
                    }
                    done += n;
                }
                next => {
                    // Hole until the next extent (or EOF).
                    let hole_end = next.map(|e| e.logical * bs).unwrap_or(u64::MAX);
                    let n = ((hole_end - pos).min((want - done) as u64)) as usize;
                    buf[done..done + n].fill(0);
                    done += n;
                }
            }
        }
        Ok(want)
    }

    fn dir_entries(&self, inode: &Inode) -> Result<Vec<DirEntry>> {
        if inode.file_type() != FileType::Directory {
            return Err(FsError::NotADirectory(format!("inode {}", inode.ino)));
        }
        self.check_readable(inode)?;
        let filetype = self.sb.has_incompat(incompat::FILETYPE);
        let mut raw = Vec::new();
        let max_ino = self.sb.inodes_count;
        if inode.has(flags::INLINE_DATA) {
            let data = self.inline_data(inode)?;
            let size = (inode.size as usize).min(data.len());
            if size < 4 {
                return Err(FsError::corrupt("ext4: inline directory too small"));
            }
            // First 4 bytes: parent inode. Then dirents within i_block, then within system.data.
            let iblk_end = 60.min(size);
            dir::parse_block(&data[4..iblk_end], filetype, 60, max_ino, &mut raw)?;
            if size > 60 {
                dir::parse_block(&data[60..size], filetype, size - 60, max_ino, &mut raw)?;
            }
        } else {
            let bs = self.bs() as usize;
            let nblocks = inode.size.div_ceil(self.bs());
            if nblocks > 1 << 32 {
                return Err(FsError::corrupt("ext4: directory too large"));
            }
            let ext = self.extents(inode)?;
            let seed = self.inode_seed(inode);
            for e in ext.iter() {
                for i in 0..e.len {
                    if e.logical + i >= nblocks {
                        break;
                    }
                    let b = self.read_block(e.phys + i)?;
                    // Leaf blocks with metadata_csum end with a 12-byte tail dirent.
                    let has_tail = u32_at(&b, bs - 12) == 0
                        && raw::u16_at(&b, bs - 8) == 12
                        && raw::u8_at(&b, bs - 5) == 0xDE;
                    if self.csum_on()
                        && has_tail
                        && crc32c::update(seed, &b[..bs - 12]) != u32_at(&b, bs - 4)
                    {
                        return Err(FsError::corrupt(format!(
                            "ext4: directory block checksum mismatch (inode {}, block {})",
                            inode.ino,
                            e.logical + i
                        )));
                    }
                    dir::parse_block(&b, filetype, bs, max_ino, &mut raw)?;
                }
            }
        }
        let mut out = Vec::with_capacity(raw.len());
        for r in raw {
            let name = FsName::new(r.name)
                .ok_or_else(|| FsError::corrupt("ext4: invalid name in directory"))?;
            out.push(DirEntry {
                name,
                node: u64::from(r.ino),
                file_type: r.ftype,
            });
        }
        Ok(out)
    }

    fn live_inode(&self, node: NodeId) -> Result<Inode> {
        let i = self.read_inode(node)?;
        if i.mode == 0 {
            return Err(FsError::corrupt(format!(
                "ext4: inode {node} is not in use"
            )));
        }
        Ok(i)
    }
}

pub fn ext4_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "ext2/ext3/ext4".into(),
        backend: "fsbridge-ext4 (pure Rust)".into(),
        detection: Support::Full,
        metadata: Support::Full,
        directory_listing: Support::partial(
            "linear and htree read linearly; casefold lookups are exact-match",
        ),
        file_reading: Support::Full,
        random_access: Support::Full,
        symlinks: Support::Full,
        hard_links: Support::Full,
        extended_attributes: Support::Full,
        acl: Support::partial(
            "POSIX ACLs exposed as system.posix_acl_* xattrs (Linux VFS format); richacl raw",
        ),
        sparse_files: Support::Full,
        compression: Support::NotApplicable,
        encryption: Support::partial("fscrypt detected, encrypted inodes refused"),
        write: Support::No,
        posix_mode: true,
        ownership: true,
        mtime: true,
        atime: true,
        btime: true,
        timestamp_granularity_ns: 1,
        dos_attributes: false,
        max_file_size: Some(16 << 40),
        names: NameRules::posix(),
        notes: vec![
            "journal is never replayed (read-only)".into(),
            "crc32c checksums verified for superblock, inodes, extent, directory and xattr blocks"
                .into(),
        ],
    }
}

impl FilesystemReader for Ext4Fs {
    fn info(&self) -> VolumeInfo {
        let sb = &self.sb;
        let kind = if sb.has_incompat(incompat::EXTENTS)
            || sb.has_incompat(incompat::BIT64)
            || sb.has_incompat(incompat::FLEX_BG)
        {
            "ext4"
        } else if sb.feature_compat & 0x4 != 0 {
            "ext3"
        } else {
            "ext2"
        };
        let u = &sb.uuid;
        VolumeInfo {
            filesystem: kind.into(),
            label: (!sb.label.is_empty()).then(|| sb.label.clone()),
            uuid: Some(format!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]
            )),
            block_size: sb.block_size,
            total_bytes: Some(sb.blocks_count * u64::from(sb.block_size)),
            free_bytes: Some(sb.free_blocks * u64::from(sb.block_size)),
            total_inodes: Some(u64::from(sb.inodes_count)),
            free_inodes: Some(u64::from(sb.free_inodes)),
            features: sb.features(),
            warnings: self.warnings.clone(),
        }
    }

    fn capabilities(&self) -> Capabilities {
        ext4_capabilities()
    }

    fn root(&self) -> NodeId {
        ROOT_INO
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        Ok(self.live_inode(node)?.metadata())
    }

    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let i = self.live_inode(node)?;
        self.dir_entries(&i)
    }

    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let i = self.live_inode(node)?;
        match i.file_type() {
            FileType::Regular | FileType::Symlink => self.read_inode_data(&i, offset, buf),
            FileType::Directory => Err(FsError::IsADirectory(format!("inode {node}"))),
            _ => Ok(0),
        }
    }

    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        let i = self.live_inode(node)?;
        if i.file_type() != FileType::Symlink {
            return Err(FsError::NotASymlink(format!("inode {node}")));
        }
        if i.size > 4096 {
            return Err(FsError::corrupt("ext4: symlink target too long"));
        }
        if !i.has(flags::EXTENTS) && !i.has(flags::INLINE_DATA) && i.size < 60 {
            return Ok(i.i_block()[..i.size as usize].to_vec());
        }
        let mut v = vec![0u8; i.size as usize];
        let n = self.read_inode_data(&i, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }

    fn xattrs(&self, node: NodeId) -> Result<Vec<Xattr>> {
        let i = self.live_inode(node)?;
        let mut out = Vec::new();
        for x in self.raw_xattrs(&i)? {
            if x.name == "system.data" {
                continue; // inline data storage, not a user-visible attribute
            }
            let mut value = self.xattr_value(&x)?;
            if x.name.starts_with("system.posix_acl_") {
                value = xattr::acl_disk_to_vfs(&value)?;
            }
            out.push(Xattr {
                name: x.name,
                value,
            });
        }
        Ok(out)
    }

    fn data_ranges(&self, node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        let i = self.live_inode(node)?;
        if i.file_type() != FileType::Regular || i.has(flags::INLINE_DATA) {
            return Ok(None);
        }
        self.check_readable(&i)?;
        let bs = self.bs();
        let mut out: Vec<(u64, u64)> = Vec::new();
        for e in self.extents(&i)?.iter().filter(|e| !e.uninit) {
            let start = e.logical * bs;
            if start >= i.size {
                break;
            }
            let end = ((e.logical + e.len) * bs).min(i.size);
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

    #[test]
    fn acl_conversion() {
        // USER_OBJ rw-, USER 1000 r--, GROUP_OBJ r--, MASK r--, OTHER ---
        let mut d = 1u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 6u16, None),
            (2, 4, Some(1000u32)),
            (4, 4, None),
            (0x10, 4, None),
            (0x20, 0, None),
        ] {
            d.extend_from_slice(&tag.to_le_bytes());
            d.extend_from_slice(&perm.to_le_bytes());
            if let Some(i) = id {
                d.extend_from_slice(&i.to_le_bytes());
            }
        }
        let v = xattr::acl_disk_to_vfs(&d).unwrap();
        assert_eq!(v.len(), 4 + 5 * 8);
        assert_eq!(u32_at(&v, 4 + 8 + 4), 1000);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]
        /// Opening random bytes with a valid magic must never panic.
        #[test]
        fn garbage_superblock_never_panics(mut data in proptest::collection::vec(any::<u8>(), 2048..65536)) {
            data[1024 + 0x38] = 0x53;
            data[1024 + 0x39] = 0xEF;
            data[1024 + 0x18] %= 3;
            let dev: DeviceRef = Arc::new(MemDevice::new(data));
            if let Ok(fs) = Ext4Fs::open_with(dev, Ext4Options { verify_checksums: false, cache_pages: 16 }) {
                let _ = fs.info();
                if let Ok(entries) = fs.read_dir(ROOT_INO) {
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
