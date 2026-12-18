//! Read-only HFS+ / HFSX backend (pure Rust, written from Apple TN1150).
//!
//! * Volume location: directly at offset 0, inside an HFS standard wrapper,
//!   or inside an Apple Partition Map (minimal APM reader in [`volume`],
//!   since `fsbridge-partition` only handles MBR/GPT).
//! * Catalog, extents-overflow and attributes B-trees ([`btree`]); every
//!   node is validated and every walk bounded.
//! * Names are exposed as stored (normally NFD), UTF-16 converted to UTF-8
//!   with `/` shown as `:` and U+0000 as U+2400, like macOS / Linux.
//! * Lookups use FastUnicodeCompare (HFS+, HFSX `0xCF`) or binary order
//!   (HFSX `0xBC`); a linear scan is the fallback if the on-disk order of a
//!   foreign writer disagrees, so a name is never reported missing because
//!   of an ordering difference.
//! * BSD info (mode/uid/gid) is reported only when recorded (TN1150: a zero
//!   file type in `fileMode` means "not set").
//! * Hard links (`hlnk`/`hfs+` → `iNode<n>` in the private data folder) and
//!   directory hard links (`fdrp`/`MACS` → `dir_<n>`) are resolved; the
//!   private folders (and the journal files of a journaled volume) are
//!   hidden from the root listing.
//! * Extended attributes: inline and fork-data attributes of the attributes
//!   B-tree, the Finder info (when non-zero) and the resource fork, as
//!   `user.*` names (`user.com.apple.ResourceFork`, ...).
//! * decmpfs (HFS+ transparent compression) is refused with `Unsupported`.
//! * The journal is never replayed; a non-empty journal is reported.

#![forbid(unsafe_code)]

mod be;
pub mod btree;
pub mod catalog;
pub mod fork;
pub mod names;
pub mod volume;

use be::{be16, be32, be64};
use btree::BTree;
use catalog::{hfs_time, key_parent, parse_key, parse_record, parse_thread, Record, ROOT_FOLDER};
use fork::{parse_extent_record, ForkData, Mapped, Vol};
use fsbridge_block::{BlockDevice, BlockDeviceExt, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::{NameEncoding, NameRules},
    Capabilities, CaseSensitivity, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, VolumeInfo, Xattr,
};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
pub use volume::{apm_partitions, detect, locate, ApmPartition, Location, VolumeHeader};

const FORK_DATA: u8 = 0x00;
const FORK_RSRC: u8 = 0xFF;
const CNID_EXTENTS: u32 = 3;
const CNID_CATALOG: u32 = 4;
const CNID_ATTRIBUTES: u32 = 8;
/// Largest extended attribute (or resource fork) returned in memory.
pub const MAX_XATTR: u64 = 64 << 20;
const MAX_SYMLINK: u64 = 64 << 10;
const CACHE_MAX: usize = 1 << 18;

const PRIV_FILES: &str = "\0\0\0\0HFS+ Private Data";
const PRIV_DIRS: &str = ".HFS+ Private Directory Data\r";

fn corrupt(m: impl Into<String>) -> FsError {
    FsError::Corrupt(format!("hfsplus: {}", m.into()))
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

pub struct HfsPlusFs {
    vol: Vol,
    hdr: VolumeHeader,
    location: Location,
    extents: BTree,
    catalog: BTree,
    attributes: Option<BTree>,
    /// HFSX with binary key comparison.
    case_sensitive: bool,
    journaled: bool,
    label: Option<String>,
    warnings: Vec<String>,
    priv_files: Option<u32>,
    priv_dirs: Option<u32>,
    records: Mutex<HashMap<u32, Arc<Record>>>,
    forks: Mutex<HashMap<(u32, u8), Arc<Mapped>>>,
}

impl HfsPlusFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        let dev: DeviceRef = Arc::new(CachedDevice::new(dev, 4096, 4096));
        let location = volume::locate(dev.as_ref())?;
        let hb = dev.read_vec(
            location
                .offset
                .checked_add(1024)
                .ok_or_else(|| corrupt("offset overflow"))?,
            512,
        )?;
        let hdr = VolumeHeader::parse(&hb)?;
        let vol = Vol {
            dev: dev.clone(),
            offset: location.offset,
            block_size: u64::from(hdr.block_size),
            total_blocks: hdr.total_blocks,
        };
        let mut warnings = Vec::new();
        let vol_len = u64::from(hdr.total_blocks) * u64::from(hdr.block_size);
        if dev.size().saturating_sub(location.offset) < vol_len {
            warnings.push(format!(
                "device smaller than the volume ({} < {vol_len} bytes): truncated image?",
                dev.size().saturating_sub(location.offset)
            ));
        }
        // Extents overflow file: may not itself use overflow extents.
        let ext_map = map_inline(&vol, &hdr.extents_file, "extents overflow file")?;
        let extents = BTree::open(&vol, "extents", ext_map)?;
        let mut fs = Self {
            vol,
            location,
            extents,
            // Placeholder replaced right below (needs `fs` to map overflow extents).
            catalog: BTree {
                name: "catalog",
                fork: Mapped::default(),
                node_size: 512,
                root: 0,
                depth: 0,
                total_nodes: 0,
                max_key_len: 0,
                big_keys: true,
                var_index_keys: true,
                compare_type: 0,
            },
            attributes: None,
            case_sensitive: false,
            journaled: hdr.attributes & volume::ATTR_JOURNALED != 0,
            label: None,
            warnings,
            priv_files: None,
            priv_dirs: None,
            records: Mutex::new(HashMap::new()),
            forks: Mutex::new(HashMap::new()),
            hdr,
        };
        let cat_map = fs.map_fork(CNID_CATALOG, FORK_DATA, &fs.hdr.catalog_file.clone())?;
        fs.catalog = BTree::open(&fs.vol, "catalog", cat_map)?;
        if !fs.catalog.big_keys {
            return Err(corrupt("catalog B-tree without big keys (not HFS+)"));
        }
        if fs.hdr.attributes_file.logical_size > 0 {
            let m = fs.map_fork(CNID_ATTRIBUTES, FORK_DATA, &fs.hdr.attributes_file.clone())?;
            fs.attributes = Some(BTree::open(&fs.vol, "attributes", m)?);
        }
        fs.case_sensitive = fs.hdr.is_hfsx() && fs.catalog.compare_type == 0xBC;
        let a = fs.hdr.attributes;
        if a & volume::ATTR_UNMOUNTED == 0 {
            fs.warnings
                .push("volume was not cleanly unmounted (it may be inconsistent)".into());
        }
        if a & volume::ATTR_INCONSISTENT != 0 {
            fs.warnings
                .push("volume is marked inconsistent (needs fsck)".into());
        }
        if fs.journaled {
            fs.warnings.push(fs.journal_state());
        }
        let root = fs
            .thread(ROOT_FOLDER)?
            .ok_or_else(|| corrupt("root folder thread record missing"))?;
        fs.label = Some(String::from_utf8_lossy(&names::to_bytes(&root.1)).into_owned());
        let root_rec = fs
            .lookup_exact(root.0, &root.1)?
            .ok_or_else(|| corrupt("root folder record missing"))?;
        if !root_rec.is_folder || root_rec.cnid != ROOT_FOLDER {
            return Err(corrupt("root folder record is not a folder"));
        }
        fs.cache(Arc::new(root_rec));
        fs.priv_files = fs
            .lookup_exact(ROOT_FOLDER, &utf16(PRIV_FILES))?
            .filter(|r| r.is_folder)
            .map(|r| r.cnid);
        fs.priv_dirs = fs
            .lookup_exact(ROOT_FOLDER, &utf16(PRIV_DIRS))?
            .filter(|r| r.is_folder)
            .map(|r| r.cnid);
        Ok(fs)
    }

    /// Where the volume was found (offset, APM entry, wrapper).
    pub fn location(&self) -> &Location {
        &self.location
    }

    pub fn header(&self) -> &VolumeHeader {
        &self.hdr
    }

    /// Journal summary (the journal is never replayed).
    fn journal_state(&self) -> String {
        let base = "journaled volume: the journal is never replayed";
        let r = (|| -> Result<Option<String>> {
            let jib_off = u64::from(self.hdr.journal_info_block) * self.vol.block_size;
            let jib = self.vol.dev.read_vec(
                self.vol
                    .offset
                    .checked_add(jib_off)
                    .ok_or_else(|| corrupt(""))?,
                52,
            )?;
            let flags = be32(&jib, 0);
            if flags & 2 != 0 {
                return Ok(Some(format!(
                    "{base}; journal on another device (not checked)"
                )));
            }
            if flags & 1 == 0 {
                return Ok(None);
            }
            if flags & 4 != 0 {
                return Ok(Some(format!("{base} (journal not yet initialized: empty)")));
            }
            let joff = be64(&jib, 36);
            let jh = self.vol.dev.read_vec(
                self.vol
                    .offset
                    .checked_add(joff)
                    .ok_or_else(|| corrupt(""))?,
                24,
            )?;
            // The journal header is written in the host's byte order.
            let le = u32::from_le_bytes([jh[0], jh[1], jh[2], jh[3]]) == 0x4A4E_4C78;
            let be = be32(&jh, 0) == 0x4A4E_4C78;
            if !le && !be {
                return Ok(Some(format!("{base}; journal header unreadable")));
            }
            let rd = |o: usize| {
                let mut a = [0u8; 8];
                a.copy_from_slice(&jh[o..o + 8]);
                if le {
                    u64::from_le_bytes(a)
                } else {
                    u64::from_be_bytes(a)
                }
            };
            let (start, end) = (rd(8), rd(16));
            Ok(Some(if start == end {
                format!("{base} (journal is empty)")
            } else {
                format!(
                    "{base}; the journal contains transactions that were not replayed: \
                     recent changes may be missing or the volume inconsistent"
                )
            }))
        })();
        match r {
            Ok(Some(s)) => s,
            Ok(None) => format!("{base}; no journal present"),
            Err(e) => format!("{base}; journal state unknown ({e})"),
        }
    }

    // ---- forks -------------------------------------------------------

    /// Map a fork, using the extents-overflow B-tree when its 8 inline
    /// extents do not cover the logical size.
    fn map_fork(&self, cnid: u32, fork: u8, fd: &ForkData) -> Result<Mapped> {
        let bs = self.vol.block_size;
        let needed = fd.logical_size.div_ceil(bs);
        if needed > u64::from(self.vol.total_blocks) {
            return Err(corrupt(format!(
                "fork of CNID {cnid} larger than the volume ({} bytes)",
                fd.logical_size
            )));
        }
        let mut m = Mapped {
            logical_size: fd.logical_size,
            ..Default::default()
        };
        if self.vol.push_extents(&mut m, &fd.extents, needed)? {
            return Ok(m);
        }
        if cnid == CNID_EXTENTS {
            return Err(corrupt("extents overflow file is itself fragmented"));
        }
        let target = (cnid, fork);
        let mut err = None;
        let ext_key = |k: &[u8]| -> Option<(u32, u8, u32)> {
            (k.len() >= 10).then(|| (be32(k, 2), k[0], be32(k, 6)))
        };
        let start = m.blocks;
        self.extents.scan(
            &self.vol,
            &|k| match ext_key(k) {
                Some((id, f, sb)) => (id, f, sb).cmp(&(cnid, fork, start as u32)),
                None => Ordering::Less,
            },
            &mut |k, d| {
                let Some((id, f, sb)) = ext_key(k) else {
                    return Err(corrupt("extents key too short"));
                };
                if (id, f) != target {
                    return Ok(false);
                }
                if u64::from(sb) != m.blocks || d.len() < 64 {
                    err = Some(corrupt(format!(
                        "extents overflow record for CNID {cnid} out of sequence"
                    )));
                    return Ok(false);
                }
                Ok(!self
                    .vol
                    .push_extents(&mut m, &parse_extent_record(d), needed)?)
            },
        )?;
        if let Some(e) = err {
            return Err(e);
        }
        if m.blocks < needed {
            return Err(corrupt(format!(
                "fork of CNID {cnid}: extents cover {} of {needed} blocks",
                m.blocks
            )));
        }
        Ok(m)
    }

    fn fork(&self, cnid: u32, fork: u8, fd: &ForkData) -> Result<Arc<Mapped>> {
        if let Some(m) = lock(&self.forks).get(&(cnid, fork)) {
            return Ok(m.clone());
        }
        let m = Arc::new(self.map_fork(cnid, fork, fd)?);
        let mut g = lock(&self.forks);
        if g.len() >= 4096 {
            g.clear();
        }
        g.insert((cnid, fork), m.clone());
        Ok(m)
    }

    // ---- catalog -----------------------------------------------------

    fn name_cmp(&self, a: &[u16], b: &[u16]) -> Ordering {
        if self.case_sensitive {
            names::binary_compare(a, b)
        } else {
            names::fast_unicode_compare(a, b)
        }
    }

    /// Visit the folder/file records whose parent is `parent`.
    fn children(&self, parent: u32, f: &mut dyn FnMut(Record) -> Result<bool>) -> Result<()> {
        self.catalog.scan(
            &self.vol,
            &|k| match key_parent(k) {
                Some((p, empty)) => p.cmp(&parent).then(if empty {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }),
                None => Ordering::Less,
            },
            &mut |k, d| {
                let (p, name) = parse_key(k)?;
                if p != parent {
                    return Ok(false);
                }
                match parse_record(p, name, d)? {
                    Some(r) => f(r),
                    None => Ok(true),
                }
            },
        )
    }

    /// Thread record of `cnid`: `(parent, name)`.
    fn thread(&self, cnid: u32) -> Result<Option<(u32, Vec<u16>)>> {
        let mut out = None;
        self.catalog.scan(
            &self.vol,
            &|k| match key_parent(k) {
                Some((p, empty)) => p.cmp(&cnid).then(if empty {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }),
                None => Ordering::Less,
            },
            &mut |k, d| {
                if key_parent(k) == Some((cnid, true)) {
                    out = parse_thread(d)?;
                }
                Ok(false)
            },
        )?;
        Ok(out)
    }

    /// Find the record `(parent, name)` with the volume's key order, `exact`
    /// requiring identical code units (otherwise: equal under the volume's
    /// comparison, i.e. case-insensitively on HFS+). Falls back to a scan.
    fn lookup(&self, parent: u32, name: &[u16], exact: bool) -> Result<Option<Record>> {
        let mut found = None;
        self.catalog.scan(
            &self.vol,
            &|k| match parse_key(k) {
                Ok((p, n)) => p.cmp(&parent).then_with(|| self.name_cmp(&n, name)),
                Err(_) => Ordering::Less,
            },
            &mut |k, d| {
                let (p, n) = parse_key(k)?;
                if p == parent
                    && self.name_cmp(&n, name) == Ordering::Equal
                    && (!exact || n == name)
                {
                    found = parse_record(p, n, d)?;
                }
                Ok(false)
            },
        )?;
        if found.is_some() {
            return Ok(found);
        }
        // Fallback: linear scan (tolerates writers whose ordering differs).
        self.children(parent, &mut |r| {
            let hit = if exact {
                r.name == name
            } else {
                self.name_cmp(&r.name, name) == Ordering::Equal
            };
            if hit {
                found = Some(r);
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(found)
    }

    fn lookup_exact(&self, parent: u32, name: &[u16]) -> Result<Option<Record>> {
        self.lookup(parent, name, true)
    }

    fn cache(&self, r: Arc<Record>) {
        let mut g = lock(&self.records);
        if g.len() >= CACHE_MAX {
            g.clear();
        }
        g.insert(r.cnid, r);
    }

    /// Catalog record of `cnid` (cache, else thread record + lookup).
    fn record(&self, cnid: u32) -> Result<Arc<Record>> {
        if let Some(r) = lock(&self.records).get(&cnid) {
            return Ok(r.clone());
        }
        let (parent, name) = self
            .thread(cnid)?
            .ok_or_else(|| FsError::NotFound(format!("CNID {cnid}")))?;
        let r = self
            .lookup_exact(parent, &name)?
            .ok_or_else(|| corrupt(format!("thread of CNID {cnid} points to a missing record")))?;
        if r.cnid != cnid {
            return Err(corrupt(format!(
                "thread of CNID {cnid} points to CNID {}",
                r.cnid
            )));
        }
        let r = Arc::new(r);
        self.cache(r.clone());
        Ok(r)
    }

    /// Follow file and directory hard links to their target record.
    fn resolve(&self, r: Arc<Record>) -> Result<Arc<Record>> {
        let (dir, prefix, want_folder) = if r.is_file_hard_link() {
            (self.priv_files, "iNode", false)
        } else if r.is_dir_hard_link() {
            (self.priv_dirs, "dir_", true)
        } else {
            return Ok(r);
        };
        let dir = dir.ok_or_else(|| {
            corrupt(format!(
                "hard link CNID {} but no private data folder",
                r.cnid
            ))
        })?;
        let name = format!("{prefix}{}", r.bsd.special);
        let t = self
            .lookup_exact(dir, &utf16(&name))?
            .ok_or_else(|| corrupt(format!("hard link CNID {} targets missing {name}", r.cnid)))?;
        if t.is_folder != want_folder || t.is_file_hard_link() || t.is_dir_hard_link() {
            return Err(corrupt(format!(
                "hard link target {name} has the wrong type"
            )));
        }
        let t = Arc::new(t);
        self.cache(t.clone());
        Ok(t)
    }

    /// Directory entry for a child record. Hard links are resolved to
    /// their target's CNID; a link that cannot be resolved keeps its own
    /// CNID so the error surfaces on that entry only (metadata/read fail).
    fn entry(&self, name: FsName, c: Arc<Record>) -> DirEntry {
        match self.resolve(c.clone()) {
            Ok(t) => DirEntry {
                name,
                node: NodeId::from(t.cnid),
                file_type: Some(Self::file_type(&t)),
            },
            Err(_) => DirEntry {
                name,
                node: NodeId::from(c.cnid),
                file_type: None,
            },
        }
    }

    fn node(&self, node: NodeId) -> Result<Arc<Record>> {
        let cnid = u32::try_from(node).map_err(|_| FsError::NotFound(format!("node {node}")))?;
        if cnid < ROOT_FOLDER {
            return Err(FsError::NotFound(format!("node {node}")));
        }
        self.resolve(self.record(cnid)?)
    }

    fn hidden_in_root(&self, r: &Record) -> bool {
        let n = String::from_utf16_lossy(&r.name);
        (r.is_folder && (n == PRIV_FILES || n == PRIV_DIRS))
            || (self.journaled && !r.is_folder && (n == ".journal" || n == ".journal_info_block"))
    }

    fn file_type(r: &Record) -> FileType {
        if r.is_folder {
            return FileType::Directory;
        }
        match r.bsd.mode & 0xF000 {
            0x8000 => FileType::Regular,
            0xA000 => FileType::Symlink,
            0x1000 => FileType::Fifo,
            0x2000 => FileType::CharDevice,
            0x6000 => FileType::BlockDevice,
            0xC000 => FileType::Socket,
            0 if r.file_type() == catalog::T_SLNK && r.creator() == catalog::C_RHAP => {
                FileType::Symlink
            }
            0 => FileType::Regular,
            _ => FileType::Unknown,
        }
    }

    // ---- attributes --------------------------------------------------

    /// Raw attributes of `cnid` from the attributes B-tree: `(name, value)`.
    fn attributes(&self, cnid: u32) -> Result<Vec<(String, Vec<u8>)>> {
        let Some(t) = &self.attributes else {
            return Ok(Vec::new());
        };
        enum Val {
            Inline(Vec<u8>),
            Fork(ForkData, Vec<[fork::Extent; 8]>),
        }
        let mut list: Vec<(Vec<u16>, Val)> = Vec::new();
        t.scan(
            &self.vol,
            &|k| {
                if k.len() < 12 {
                    return Ordering::Less;
                }
                be32(k, 2).cmp(&cnid).then(Ordering::Greater)
            },
            &mut |k, d| {
                if k.len() < 12 {
                    return Err(corrupt("attribute key too short"));
                }
                if be32(k, 2) != cnid {
                    return Ok(false);
                }
                let n = usize::from(be16(k, 10));
                if n > 255 || 12 + 2 * n > k.len() {
                    return Err(corrupt("attribute name length out of range"));
                }
                let name = names::units_be(&k[12..12 + 2 * n]);
                if d.len() < 4 {
                    return Err(corrupt("attribute record too short"));
                }
                match be32(d, 0) {
                    0x10 => {
                        if d.len() < 16 {
                            return Err(corrupt("inline attribute too short"));
                        }
                        let size = be32(d, 12) as usize;
                        if 16 + size > d.len() {
                            return Err(corrupt("inline attribute larger than its record"));
                        }
                        list.push((name, Val::Inline(d[16..16 + size].to_vec())));
                    }
                    0x20 => {
                        if d.len() < 88 {
                            return Err(corrupt("fork attribute too short"));
                        }
                        list.push((name, Val::Fork(ForkData::parse(&d[8..88]), vec![])));
                    }
                    0x30 => {
                        if d.len() < 72 {
                            return Err(corrupt("attribute extents record too short"));
                        }
                        match list.last_mut() {
                            Some((ln, Val::Fork(_, more))) if *ln == name => {
                                if more.len() >= 1 << 16 {
                                    return Err(corrupt("too many attribute extents"));
                                }
                                more.push(parse_extent_record(&d[8..72]));
                            }
                            _ => {
                                return Err(corrupt(
                                    "attribute extents record without its fork record",
                                ))
                            }
                        }
                    }
                    t => return Err(corrupt(format!("unknown attribute record type {t:#x}"))),
                }
                if list.len() > 1 << 16 {
                    return Err(corrupt("too many attributes"));
                }
                Ok(true)
            },
        )?;
        let mut out = Vec::with_capacity(list.len());
        for (name, v) in list {
            let name = String::from_utf16_lossy(&name);
            let value = match v {
                Val::Inline(b) => b,
                Val::Fork(fd, more) => {
                    if fd.logical_size > MAX_XATTR {
                        return Err(FsError::Unsupported(format!(
                            "extended attribute {name:?} of CNID {cnid} is larger than {MAX_XATTR} bytes"
                        )));
                    }
                    let needed = fd.logical_size.div_ceil(self.vol.block_size);
                    let mut m = Mapped {
                        logical_size: fd.logical_size,
                        ..Default::default()
                    };
                    let mut done = self.vol.push_extents(&mut m, &fd.extents, needed)?;
                    for e in &more {
                        if done {
                            break;
                        }
                        done = self.vol.push_extents(&mut m, e, needed)?;
                    }
                    if m.blocks < needed {
                        return Err(corrupt(format!(
                            "extended attribute {name:?}: extents shorter than its size"
                        )));
                    }
                    self.vol.read_exact(&m, 0, fd.logical_size as usize)?
                }
            };
            out.push((name, value));
        }
        Ok(out)
    }

    /// decmpfs header of a compressed file: `(type, uncompressed size)`.
    fn decmpfs(&self, r: &Record) -> Result<Option<(u32, u64)>> {
        if !r.compressed() {
            return Ok(None);
        }
        for (n, v) in self.attributes(r.cnid)? {
            if n == "com.apple.decmpfs" && v.len() >= 16 && &v[0..4] == b"fpmc" {
                let t = u32::from_le_bytes([v[4], v[5], v[6], v[7]]);
                let mut s = [0u8; 8];
                s.copy_from_slice(&v[8..16]);
                return Ok(Some((t, u64::from_le_bytes(s))));
            }
        }
        Ok(Some((0, r.data.logical_size)))
    }

    fn metadata_of(&self, r: &Record) -> Result<Metadata> {
        let ft = Self::file_type(r);
        let size = match ft {
            FileType::Directory => 0,
            _ => match self.decmpfs(r)? {
                Some((_, s)) => s,
                None => r.data.logical_size,
            },
        };
        let mut md = Metadata::new(ft, size);
        if r.bsd.mode & 0xF000 != 0 {
            md.mode = Some(u32::from(r.bsd.mode & 0o7777));
            md.uid = Some(r.bsd.owner);
            md.gid = Some(r.bsd.group);
        }
        md.btime = hfs_time(r.dates[0]);
        md.mtime = hfs_time(r.dates[1]);
        md.ctime = hfs_time(r.dates[2]);
        md.atime = hfs_time(r.dates[3]);
        md.file_id = Some(u64::from(r.cnid));
        if !r.is_folder {
            md.nlink = Some(if Some(r.parent) == self.priv_files && r.bsd.special > 0 {
                r.bsd.special
            } else {
                1
            });
            md.allocated = Some(u64::from(r.data.total_blocks) * self.vol.block_size);
        }
        if matches!(ft, FileType::CharDevice | FileType::BlockDevice) {
            // macOS dev_t: major in the top 8 bits, minor in the low 24.
            let raw = r.bsd.special;
            md.rdev = Some((u64::from(raw >> 24) << 32) | u64::from(raw & 0x00FF_FFFF));
        }
        Ok(md)
    }

    /// Finder info as exposed by hfsfuse: the 16-byte userInfo minus its
    /// reserved field, plus the extended Finder flags; dates added,
    /// document ids and put-away folder are zeroed (macOS hides them too).
    fn finder_info(r: &Record) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[..14].copy_from_slice(&r.finder[..14]);
        out[24..26].copy_from_slice(&r.finder[24..26]);
        out
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Map a fork from its inline extents only.
fn map_inline(vol: &Vol, fd: &ForkData, what: &str) -> Result<Mapped> {
    let needed = fd.logical_size.div_ceil(vol.block_size);
    let mut m = Mapped {
        logical_size: fd.logical_size,
        ..Default::default()
    };
    if needed > u64::from(vol.total_blocks) || !vol.push_extents(&mut m, &fd.extents, needed)? {
        return Err(corrupt(format!("{what}: extents do not cover its size")));
    }
    Ok(m)
}

fn xattr_name(n: &str) -> String {
    if n.starts_with("user.") {
        n.to_string()
    } else {
        format!("user.{n}")
    }
}

/// Capability matrix row for this backend (HFS+ defaults; an opened HFSX
/// case-sensitive volume reports case-sensitive names).
pub fn hfsplus_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "hfsplus".into(),
        backend: "fsbridge-hfsplus (pure Rust)".into(),
        detection: Support::Full,
        metadata: Support::partial(
            "BSD mode/owner when recorded (absent on volumes written by classic Mac OS); \
             1 s timestamps; BSD flags not exposed",
        ),
        directory_listing: Support::Full,
        file_reading: Support::partial("decmpfs-compressed files are refused"),
        random_access: Support::Full,
        symlinks: Support::Full,
        hard_links: Support::partial(
            "file (iNode) and directory (dir_) hard links resolved per TN1150; validated with \
             hfsfuse on an edited volume only, not on hard links written by macOS",
        ),
        extended_attributes: Support::partial(
            "attributes B-tree (inline and fork data, \"user.\" prefix added), Finder info and \
             resource fork exposed as user.* xattrs; fork-data attributes validated on an \
             edited volume only",
        ),
        acl: Support::No,
        sparse_files: Support::NotApplicable,
        compression: Support::No,
        encryption: Support::NotApplicable,
        write: Support::No,
        posix_mode: true,
        ownership: true,
        mtime: true,
        atime: true,
        btime: true,
        timestamp_granularity_ns: 1_000_000_000,
        dos_attributes: false,
        max_file_size: Some(i64::MAX as u64),
        names: NameRules {
            case: CaseSensitivity::InsensitivePreserving,
            encoding: NameEncoding::Utf16,
            normalization: "nfd".into(),
            forbidden_chars: vec![],
            forbid_control: false,
            reserved_names: false,
            no_trailing_dot_space: false,
            max_name_len: 255,
            max_path_len: None,
        },
        notes: vec![
            "journal never replayed (warning when it holds transactions)".into(),
            "decmpfs (transparent compression) refused: unsupported".into(),
            "ACLs (com.apple.system.Security) only as a raw xattr, not translated".into(),
            "HFS standard volumes refused; HFS+ in an HFS wrapper or an Apple Partition Map is found"
                .into(),
            "device numbers decoded with the macOS dev_t layout (8-bit major)".into(),
        ],
    }
}

impl FilesystemReader for HfsPlusFs {
    fn info(&self) -> VolumeInfo {
        let mut features = vec![];
        if self.hdr.is_hfsx() {
            features.push("hfsx".to_string());
        }
        features.push(if self.case_sensitive {
            "case-sensitive".into()
        } else {
            "case-insensitive".into()
        });
        if self.journaled {
            features.push("journaled".into());
        }
        features.extend(self.location.notes.iter().cloned());
        features.push(format!("last-mounted-by={}", self.hdr.last_mounted()));
        let mut warnings = self.warnings.clone();
        warnings.extend(self.location.warnings.iter().cloned());
        VolumeInfo {
            filesystem: if self.hdr.is_hfsx() {
                "hfsx"
            } else {
                "hfsplus"
            }
            .into(),
            label: self.label.clone(),
            uuid: self.hdr.volume_id().map(|v| format!("{v:016X}")),
            block_size: self.hdr.block_size,
            total_bytes: Some(u64::from(self.hdr.total_blocks) * self.vol.block_size),
            free_bytes: Some(u64::from(self.hdr.free_blocks) * self.vol.block_size),
            total_inodes: None,
            free_inodes: None,
            features,
            warnings,
        }
    }

    fn capabilities(&self) -> Capabilities {
        let mut c = hfsplus_capabilities();
        if self.hdr.is_hfsx() {
            c.filesystem = "hfsx".into();
        }
        if self.case_sensitive {
            c.names.case = CaseSensitivity::Sensitive;
        }
        c
    }

    fn root(&self) -> NodeId {
        NodeId::from(ROOT_FOLDER)
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let r = self.node(node)?;
        self.metadata_of(&r)
    }

    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let r = self.node(node)?;
        if !r.is_folder {
            return Err(FsError::NotADirectory(format!("node {node}")));
        }
        let mut recs = Vec::new();
        self.children(r.cnid, &mut |c| {
            if recs.len() >= 1 << 24 {
                return Err(corrupt("directory too large"));
            }
            recs.push(c);
            Ok(true)
        })?;
        let mut out = Vec::with_capacity(recs.len());
        for c in recs {
            if r.cnid == ROOT_FOLDER && self.hidden_in_root(&c) {
                continue;
            }
            let name = FsName::new(names::to_bytes(&c.name))
                .ok_or_else(|| corrupt(format!("invalid name in folder CNID {}", r.cnid)))?;
            let c = Arc::new(c);
            self.cache(c.clone());
            out.push(self.entry(name, c));
        }
        Ok(out)
    }

    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let r = self.node(node)?;
        match Self::file_type(&r) {
            FileType::Directory => return Err(FsError::IsADirectory(format!("node {node}"))),
            FileType::Regular => {}
            t => {
                return Err(FsError::Unsupported(format!(
                    "reading content of a {t:?} (node {node})"
                )))
            }
        }
        if let Some((t, _)) = self.decmpfs(&r)? {
            return Err(FsError::Unsupported(format!(
                "HFS+ compressed file (decmpfs type {t}, node {node}): decompression not implemented"
            )));
        }
        let m = self.fork(r.cnid, FORK_DATA, &r.data)?;
        self.vol.read(&m, offset, buf)
    }

    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        let r = self.node(node)?;
        if Self::file_type(&r) != FileType::Symlink {
            return Err(FsError::NotASymlink(format!("node {node}")));
        }
        if r.compressed() {
            return Err(FsError::Unsupported(format!(
                "compressed symlink target (node {node})"
            )));
        }
        if r.data.logical_size > MAX_SYMLINK {
            return Err(corrupt(format!("symlink target of node {node} too long")));
        }
        let m = self.fork(r.cnid, FORK_DATA, &r.data)?;
        self.vol.read_exact(&m, 0, r.data.logical_size as usize)
    }

    fn xattrs(&self, node: NodeId) -> Result<Vec<Xattr>> {
        let r = self.node(node)?;
        let ft = Self::file_type(&r);
        let mut out = Vec::new();
        if matches!(ft, FileType::Regular | FileType::Directory) {
            let fi = Self::finder_info(&r);
            if fi.iter().any(|&b| b != 0) {
                out.push(Xattr {
                    name: "user.com.apple.FinderInfo".into(),
                    value: fi.to_vec(),
                });
            }
        }
        let compressed = r.compressed();
        if !r.is_folder && r.rsrc.logical_size > 0 && !compressed {
            if r.rsrc.logical_size > MAX_XATTR {
                return Err(FsError::Unsupported(format!(
                    "resource fork of node {node} is larger than {MAX_XATTR} bytes"
                )));
            }
            let m = self.fork(r.cnid, FORK_RSRC, &r.rsrc)?;
            out.push(Xattr {
                name: "user.com.apple.ResourceFork".into(),
                value: self.vol.read_exact(&m, 0, r.rsrc.logical_size as usize)?,
            });
        }
        for (n, v) in self.attributes(r.cnid)? {
            if compressed && n == "com.apple.decmpfs" {
                continue;
            }
            out.push(Xattr {
                name: xattr_name(&n),
                value: v,
            });
        }
        Ok(out)
    }

    fn lookup_in(&self, dir: NodeId, name: &FsName) -> Result<Option<DirEntry>> {
        let r = self.node(dir)?;
        if !r.is_folder {
            return Err(FsError::NotADirectory(format!("node {dir}")));
        }
        let mut hit = None;
        if let Some(units) = names::from_bytes(name.as_bytes()) {
            if units.len() <= 255 {
                // Case-insensitive on HFS+ / HFSX 0xCF, like macOS.
                hit = self.lookup(r.cnid, &units, false)?;
            }
        } else {
            // Not UTF-8 (WTF-8 surrogates): compare converted names.
            self.children(r.cnid, &mut |c| {
                if names::to_bytes(&c.name) == name.as_bytes() {
                    hit = Some(c);
                    return Ok(false);
                }
                Ok(true)
            })?;
        }
        let Some(c) = hit else {
            return Ok(None);
        };
        if r.cnid == ROOT_FOLDER && self.hidden_in_root(&c) {
            return Ok(None);
        }
        let fname = FsName::new(names::to_bytes(&c.name))
            .ok_or_else(|| corrupt("invalid name in catalog"))?;
        let c = Arc::new(c);
        self.cache(c.clone());
        Ok(Some(self.entry(fname, c)))
    }
}

/// Quick check used by probes: is there an HFS+ / HFSX volume on `dev`?
pub fn probe(dev: &dyn BlockDevice) -> bool {
    volume::detect(dev)
}
