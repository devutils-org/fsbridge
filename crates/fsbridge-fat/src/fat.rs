//! FAT12 / FAT16 / FAT32 with VFAT long file names.

use crate::common::{
    dos_time, format_utc_offset, le16, le32, lookup_forms, ChainCache, FatOptions, Node, NodeTable,
};
use crate::upcase::UpcaseTable;
use fsbridge_block::{BlockDeviceExt, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::{NameEncoding, NameRules},
    Capabilities, CaseSensitivity, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, VolumeInfo,
};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatType {
    Fat12,
    Fat16,
    Fat32,
}

pub struct FatFs {
    dev: DeviceRef,
    kind: FatType,
    bytes_per_sector: u64,
    cluster_size: u64,
    fat_offset: u64,
    fat_bytes: u64,
    root_offset: u64,
    root_entries: u64,
    data_offset: u64,
    cluster_count: u32,
    root_cluster: u32,
    label: Option<String>,
    serial: u32,
    nodes: NodeTable<Node>,
    chains: ChainCache,
    warnings: Vec<String>,
    opts: FatOptions,
}

/// A directory entry with what case-insensitive lookup needs.
struct RawEntry {
    entry: DirEntry,
    /// Long name as recorded (UTF-16 code units), if the entry has one.
    long: Option<Vec<u16>>,
    /// The 8.3 name as stored (upper case, code page 437), e.g. `PROGRA~1.TXT`.
    alias: String,
}

const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_LFN: u8 = 0x0F;

impl FatFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        Self::open_with(dev, FatOptions::default())
    }

    /// Open with explicit options (UTC offset of the recorded local times).
    pub fn open_with(dev: DeviceRef, opts: FatOptions) -> Result<Self> {
        opts.validate()?;
        let dev: DeviceRef = Arc::new(CachedDevice::new(dev, 4096, 4096));
        let b = dev.read_vec(0, 512)?;
        let bad = |m: &str| FsError::corrupt(format!("fat: {m}"));
        if b[510] != 0x55 || b[511] != 0xAA {
            return Err(bad("missing boot signature"));
        }
        let bps = u64::from(le16(&b, 11));
        let spc = u64::from(b[13]);
        let reserved = u64::from(le16(&b, 14));
        let nfats = u64::from(b[16]);
        let root_entries = u64::from(le16(&b, 17));
        let total16 = u64::from(le16(&b, 19));
        let fat16 = u64::from(le16(&b, 22));
        let total32 = u64::from(le32(&b, 32));
        if !matches!(bps, 512 | 1024 | 2048 | 4096)
            || spc == 0
            || !spc.is_power_of_two()
            || reserved == 0
            || nfats == 0
            || nfats > 4
        {
            return Err(bad("invalid BPB geometry"));
        }
        let fat_sz = if fat16 != 0 {
            fat16
        } else {
            u64::from(le32(&b, 36))
        };
        let total = if total16 != 0 { total16 } else { total32 };
        let root_secs = (root_entries * 32).div_ceil(bps);
        let meta = reserved + nfats * fat_sz + root_secs;
        if fat_sz == 0 || total <= meta {
            return Err(bad("invalid FAT size / total sectors"));
        }
        let clusters = (total - meta) / spc;
        let kind = if clusters < 4085 {
            FatType::Fat12
        } else if clusters < 65525 {
            FatType::Fat16
        } else {
            FatType::Fat32
        };
        let mut warnings = Vec::new();
        let need = total * bps;
        if dev.size() < need {
            warnings.push(format!(
                "device smaller than filesystem ({} < {need} bytes): truncated image?",
                dev.size()
            ));
        }
        let (serial, label_off) = if kind == FatType::Fat32 {
            (le32(&b, 67), 71)
        } else {
            (le32(&b, 39), 43)
        };
        let label = String::from_utf8_lossy(&b[label_off..label_off + 11])
            .trim_end()
            .to_string();
        // FAT32: use the active FAT if mirroring is disabled.
        let mut active = 0;
        if kind == FatType::Fat32 && le16(&b, 40) & 0x80 != 0 {
            active = u64::from(le16(&b, 40) & 0xF).min(nfats - 1);
        }
        let fat_offset = (reserved + active * fat_sz) * bps;
        let root_cluster = if kind == FatType::Fat32 {
            le32(&b, 44)
        } else {
            0
        };
        if kind == FatType::Fat32
            && (root_cluster < 2
                || u64::from(root_cluster) >= clusters + 2
                || clusters > u64::from(u32::MAX - 16))
        {
            return Err(bad("invalid root cluster"));
        }
        let mut root = Metadata::new(FileType::Directory, 0);
        root.dos_attributes = Some(u32::from(ATTR_DIR));
        let root_node = Node {
            md: root,
            first_cluster: root_cluster,
            valid: 0,
            contiguous: false,
            fixed_root: kind != FatType::Fat32,
        };
        Ok(Self {
            dev,
            kind,
            bytes_per_sector: bps,
            cluster_size: bps * spc,
            fat_offset,
            fat_bytes: fat_sz * bps,
            root_offset: (reserved + nfats * fat_sz) * bps,
            root_entries,
            data_offset: meta * bps,
            cluster_count: clusters as u32,
            root_cluster,
            label: (!label.is_empty() && label != "NO NAME").then_some(label),
            serial,
            nodes: NodeTable::new(root_node),
            chains: ChainCache::new(),
            warnings,
            opts,
        })
    }

    pub fn fat_type(&self) -> FatType {
        self.kind
    }

    fn next_cluster(&self, c: u32) -> Result<Option<u32>> {
        let (off, eoc_min, bad) = match self.kind {
            FatType::Fat12 => (u64::from(c) * 3 / 2, 0xFF8, 0xFF7),
            FatType::Fat16 => (u64::from(c) * 2, 0xFFF8, 0xFFF7),
            FatType::Fat32 => (u64::from(c) * 4, 0x0FFF_FFF8, 0x0FFF_FFF7),
        };
        let width = if self.kind == FatType::Fat32 { 4 } else { 2 };
        if off + width > self.fat_bytes {
            return Err(FsError::corrupt("fat: cluster index beyond FAT"));
        }
        let raw = self.dev.read_vec(
            self.fat_offset + off,
            if self.kind == FatType::Fat32 { 4 } else { 2 },
        )?;
        let v = match self.kind {
            FatType::Fat12 => {
                let w = u32::from(le16(&raw, 0));
                if c & 1 == 1 {
                    w >> 4
                } else {
                    w & 0xFFF
                }
            }
            FatType::Fat16 => u32::from(le16(&raw, 0)),
            FatType::Fat32 => le32(&raw, 0) & 0x0FFF_FFFF,
        };
        if v >= eoc_min {
            Ok(None)
        } else if v == bad {
            Err(FsError::corrupt(format!(
                "fat: bad cluster marker in chain at {c}"
            )))
        } else if v < 2 || u64::from(v) >= u64::from(self.cluster_count) + 2 {
            Err(FsError::corrupt(format!(
                "fat: invalid next cluster {v} after {c}"
            )))
        } else {
            Ok(Some(v))
        }
    }

    fn chain(&self, first: u32) -> Result<Arc<Vec<u32>>> {
        self.chains.get_or(first, || {
            let mut v = Vec::new();
            if first == 0 {
                return Ok(v);
            }
            if first < 2 || u64::from(first) >= u64::from(self.cluster_count) + 2 {
                return Err(FsError::corrupt(format!(
                    "fat: invalid first cluster {first}"
                )));
            }
            let mut c = first;
            loop {
                v.push(c);
                if v.len() > self.cluster_count as usize {
                    return Err(FsError::corrupt("fat: cluster chain loop"));
                }
                match self.next_cluster(c)? {
                    Some(n) => c = n,
                    None => break,
                }
            }
            Ok(v)
        })
    }

    fn cluster_offset(&self, c: u32) -> u64 {
        self.data_offset + u64::from(c - 2) * self.cluster_size
    }

    fn dir_bytes(&self, n: &Node) -> Result<Vec<(u64, Vec<u8>)>> {
        // Returns (device offset, bytes) runs; one run per cluster.
        if n.fixed_root {
            let len = self.root_entries * 32;
            return Ok(vec![(
                self.root_offset,
                self.dev.read_vec(self.root_offset, len as usize)?,
            )]);
        }
        let ch = self.chain(n.first_cluster)?;
        if ch.len() as u64 * self.cluster_size > 256 << 20 {
            return Err(FsError::corrupt("fat: directory too large"));
        }
        ch.iter()
            .map(|&c| {
                let o = self.cluster_offset(c);
                Ok((o, self.dev.read_vec(o, self.cluster_size as usize)?))
            })
            .collect()
    }

    fn entries(&self, n: &Node) -> Result<Vec<DirEntry>> {
        Ok(self.scan(n)?.into_iter().map(|r| r.entry).collect())
    }

    /// Case-insensitive lookup, as Windows and Linux vfat resolve names:
    /// 1. the exact name `read_dir` returns (so every listed name resolves,
    ///    including on-disk names ending with dots, which Linux lists but
    ///    cannot open);
    /// 2. otherwise long names (or, for 8.3-only entries, the displayed
    ///    name) compared after up-casing every UTF-16 code unit with the
    ///    exFAT recommended up-case table;
    /// 3. and the 8.3 alias of long-named entries (`PROGRA~1.TXT`), compared
    ///    the same way.
    ///
    /// Steps 2 and 3 first try the name without its trailing dots (Linux
    /// and Win32 strip them), then the name as given: see
    /// [`lookup_forms`].
    ///
    /// Several case-insensitive candidates (possible on volumes written by
    /// a driver that folds fewer characters) are refused, never guessed.
    fn lookup_impl(&self, dir: NodeId, name: &FsName) -> Result<Option<DirEntry>> {
        let n = self.node(dir)?;
        if !n.md.is_dir() {
            return Err(FsError::NotADirectory(format!("node {dir}")));
        }
        let all = self.scan(&n)?;
        if let Some(r) = all.iter().find(|r| &r.entry.name == name) {
            return Ok(Some(r.entry.clone()));
        }
        let Ok(s) = std::str::from_utf8(name.as_bytes()) else {
            return Ok(None);
        };
        let full: Vec<u16> = s.encode_utf16().collect();
        let t = UpcaseTable::recommended();
        for target in lookup_forms(&full) {
            let hits: Vec<&RawEntry> = all
                .iter()
                .filter(|r| {
                    let shown = match &r.long {
                        Some(l) => t.eq_ignore_case(l, target),
                        None => {
                            let u: Vec<u16> = String::from_utf8_lossy(r.entry.name.as_bytes())
                                .encode_utf16()
                                .collect();
                            t.eq_ignore_case(&u, target)
                        }
                    };
                    let alias = r.long.is_some() && {
                        let u: Vec<u16> = r.alias.encode_utf16().collect();
                        t.eq_ignore_case(&u, target)
                    };
                    shown || alias
                })
                .collect();
            match hits.as_slice() {
                [] => continue,
                [one] => return Ok(Some(one.entry.clone())),
                many => {
                    return Err(FsError::Unsupported(format!(
                        "fat: `{s}` matches {} entries case-insensitively ({}); use the exact name",
                        many.len(),
                        many.iter()
                            .map(|r| String::from_utf8_lossy(r.entry.name.as_bytes()).into_owned())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )))
                }
            }
        }
        Ok(None)
    }

    fn scan(&self, n: &Node) -> Result<Vec<RawEntry>> {
        let mut out = Vec::new();
        let mut lfn: Vec<(u8, [u16; 13])> = Vec::new();
        let mut lfn_sum: Option<u8> = None;
        'outer: for (base, buf) in self.dir_bytes(n)? {
            for i in 0..buf.len() / 32 {
                let e = &buf[i * 32..i * 32 + 32];
                match e[0] {
                    0x00 => break 'outer,
                    0xE5 => {
                        lfn.clear();
                        continue;
                    }
                    _ => {}
                }
                let attr = e[11];
                if attr & 0x3F == ATTR_LFN {
                    let ord = e[0] & 0x3F;
                    if e[0] & 0x40 != 0 {
                        lfn.clear();
                        lfn_sum = Some(e[13]);
                    }
                    let mut chars = [0u16; 13];
                    for (k, o) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                        .iter()
                        .enumerate()
                    {
                        chars[k] = le16(e, *o);
                    }
                    lfn.push((ord, chars));
                    continue;
                }
                if attr & ATTR_VOLUME != 0 {
                    lfn.clear();
                    continue;
                }
                let short = &e[0..11];
                if short == b".          " || short == b"..         " {
                    lfn.clear();
                    continue;
                }
                let sum = short
                    .iter()
                    .fold(0u8, |s, &c| s.rotate_right(1).wrapping_add(c));
                let (name, long) = if !lfn.is_empty() && lfn_sum == Some(sum) {
                    lfn.sort_by_key(|x| x.0);
                    let units: Vec<u16> = lfn
                        .iter()
                        .flat_map(|x| x.1)
                        .take_while(|&u| u != 0 && u != 0xFFFF)
                        .collect();
                    (String::from_utf16_lossy(&units), Some(units))
                } else {
                    (short_name(e, true), None)
                };
                lfn.clear();
                let Some(fname) = FsName::new(name.into_bytes()) else {
                    continue;
                };
                let first = (u32::from(le16(e, 20)) << 16) | u32::from(le16(e, 26));
                let first = if self.kind == FatType::Fat32 {
                    first
                } else {
                    first & 0xFFFF
                };
                let is_dir = attr & ATTR_DIR != 0;
                let mut md = Metadata::new(
                    if is_dir {
                        FileType::Directory
                    } else {
                        FileType::Regular
                    },
                    if is_dir { 0 } else { u64::from(le32(e, 28)) },
                );
                let tz = self.opts.utc_offset_minutes;
                md.mtime = dos_time(le16(e, 24), le16(e, 22), 0, tz);
                md.btime = dos_time(le16(e, 16), le16(e, 14), u32::from(e[13]), tz);
                md.atime = dos_time(le16(e, 18), 0, 0, tz);
                md.dos_attributes = Some(u32::from(attr));
                md.nlink = Some(1);
                md.allocated = None;
                let node = Node {
                    valid: md.size,
                    md,
                    first_cluster: first,
                    contiguous: false,
                    fixed_root: false,
                };
                let key = base + (i as u64) * 32;
                let id = self.nodes.intern(key, node);
                out.push(RawEntry {
                    entry: DirEntry {
                        name: fname,
                        node: id,
                        file_type: Some(if is_dir {
                            FileType::Directory
                        } else {
                            FileType::Regular
                        }),
                    },
                    long,
                    alias: short_name(e, false),
                });
            }
        }
        Ok(out)
    }

    fn node(&self, id: NodeId) -> Result<Arc<Node>> {
        self.nodes
            .get(id)
            .ok_or_else(|| FsError::NotFound(format!("node {id}")))
    }
}

/// The 8.3 name of a directory entry. With `nt_case`, the Windows NT
/// lower-case flags (byte 12) are applied, as `read_dir` shows the name;
/// without, the name is returned as stored (upper case).
fn short_name(e: &[u8], nt_case: bool) -> String {
    let lower_base = nt_case && e[12] & 0x08 != 0;
    let lower_ext = nt_case && e[12] & 0x10 != 0;
    let mut base: Vec<u8> = e[0..8].to_vec();
    if base[0] == 0x05 {
        base[0] = 0xE5;
    }
    // OEM bytes >= 0x80 are decoded with code page 437 (the Linux and
    // Windows-US default). Volumes written with another OEM code page will
    // show different characters in names that have no long-name entry.
    let conv = |s: &[u8], lower: bool| -> String {
        s.iter()
            .map(|&c| {
                let ch = if c < 0x80 {
                    c as char
                } else {
                    CP437_HIGH.chars().nth(usize::from(c - 0x80)).unwrap_or('?')
                };
                if lower {
                    ch.to_lowercase().next().unwrap_or(ch)
                } else {
                    ch
                }
            })
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    let b = conv(&base, lower_base);
    let x = conv(&e[8..11], lower_ext);
    if x.is_empty() {
        b
    } else {
        format!("{b}.{x}")
    }
}

const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

pub fn fat_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "fat12/16/32".into(),
        backend: "fsbridge-fat (pure Rust)".into(),
        detection: Support::Full,
        metadata: Support::partial(
            "timestamps are local time without zone (read as UTC unless a UTC offset is given); DOS attributes",
        ),
        directory_listing: Support::Full,
        file_reading: Support::Full,
        random_access: Support::Full,
        symlinks: Support::NotApplicable,
        hard_links: Support::NotApplicable,
        extended_attributes: Support::NotApplicable,
        acl: Support::NotApplicable,
        sparse_files: Support::NotApplicable,
        compression: Support::NotApplicable,
        encryption: Support::NotApplicable,
        write: Support::No,
        posix_mode: false,
        ownership: false,
        mtime: true,
        atime: true,
        btime: true,
        timestamp_granularity_ns: 2_000_000_000,
        dos_attributes: true,
        max_file_size: Some(u32::MAX as u64),
        names: NameRules {
            case: CaseSensitivity::InsensitivePreserving,
            encoding: NameEncoding::Utf16,
            ..NameRules::windows()
        },
        notes: vec![
            "8.3-only names with OEM bytes >= 0x80 are decoded as code page 437".into(),
            "case-insensitive lookup: long names up-cased with the exFAT recommended up-case table (1:1 UTF-16 mapping, no ß/SS or Turkish i rules); 8.3 aliases also match".into(),
            "names ending with dots or spaces are listed as recorded and resolve by their exact name; otherwise trailing dots of a looked-up name are ignored, as Linux does".into(),
        ],
    }
}

impl FilesystemReader for FatFs {
    fn info(&self) -> VolumeInfo {
        VolumeInfo {
            filesystem: match self.kind {
                FatType::Fat12 => "fat12",
                FatType::Fat16 => "fat16",
                FatType::Fat32 => "fat32",
            }
            .into(),
            label: self.label.clone(),
            uuid: Some(format!(
                "{:04X}-{:04X}",
                self.serial >> 16,
                self.serial & 0xFFFF
            )),
            block_size: self.cluster_size as u32,
            total_bytes: Some(u64::from(self.cluster_count) * self.cluster_size),
            free_bytes: None,
            total_inodes: None,
            free_inodes: None,
            features: {
                let mut f = vec![
                    format!("sector={}", self.bytes_per_sector),
                    format!("root_cluster={}", self.root_cluster),
                ];
                if self.opts.utc_offset_minutes != 0 {
                    f.push(format!(
                        "utc_offset={}",
                        format_utc_offset(self.opts.utc_offset_minutes)
                    ));
                }
                f
            },
            warnings: self.warnings.clone(),
        }
    }
    fn capabilities(&self) -> Capabilities {
        let mut c = fat_capabilities();
        if self.opts.utc_offset_minutes != 0 {
            c.metadata = Support::partial(format!(
                "timestamps are local time without zone, read as UTC{}; DOS attributes",
                format_utc_offset(self.opts.utc_offset_minutes)
            ));
        }
        c
    }
    fn root(&self) -> NodeId {
        0
    }
    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        Ok(self.node(node)?.md.clone())
    }
    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let n = self.node(node)?;
        if !n.md.is_dir() {
            return Err(FsError::NotADirectory(format!("node {node}")));
        }
        self.entries(&n)
    }
    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let n = self.node(node)?;
        if n.md.is_dir() {
            return Err(FsError::IsADirectory(format!("node {node}")));
        }
        if offset >= n.md.size || buf.is_empty() {
            return Ok(0);
        }
        let ch = self.chain(n.first_cluster)?;
        let want = (buf.len() as u64).min(n.md.size - offset) as usize;
        if (ch.len() as u64) * self.cluster_size < n.md.size {
            return Err(FsError::corrupt(format!(
                "fat: cluster chain shorter than file size (node {node})"
            )));
        }
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let ci = (pos / self.cluster_size) as usize;
            let within = pos % self.cluster_size;
            // Coalesce physically contiguous clusters into one read.
            let mut run = 1;
            while ci + run < ch.len()
                && u64::from(ch[ci + run]) == u64::from(ch[ci]) + run as u64
                && (run as u64) * self.cluster_size - within < (want - done) as u64
            {
                run += 1;
            }
            let n_bytes = ((run as u64 * self.cluster_size - within) as usize).min(want - done);
            self.dev.read_at(
                self.cluster_offset(ch[ci]) + within,
                &mut buf[done..done + n_bytes],
            )?;
            done += n_bytes;
        }
        Ok(want)
    }
    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        Err(FsError::NotASymlink(format!("node {node}")))
    }
    fn lookup_in(&self, dir: NodeId, name: &FsName) -> Result<Option<DirEntry>> {
        self.lookup_impl(dir, name)
    }
}
