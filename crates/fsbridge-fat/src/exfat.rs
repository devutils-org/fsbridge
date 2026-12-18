//! exFAT.

use crate::common::{dos_time, le16, le32, le64, ChainCache, Node, NodeTable};
use fsbridge_block::{BlockDeviceExt, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::{NameEncoding, NameRules},
    Capabilities, CaseSensitivity, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, VolumeInfo,
};
use std::sync::Arc;

pub struct ExfatFs {
    dev: DeviceRef,
    cluster_size: u64,
    fat_offset: u64,
    heap_offset: u64,
    cluster_count: u32,
    serial: u32,
    label: Option<String>,
    nodes: NodeTable<Node>,
    chains: ChainCache,
    warnings: Vec<String>,
    volume_dirty: bool,
}

impl ExfatFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        let dev: DeviceRef = Arc::new(CachedDevice::new(dev, 4096, 4096));
        let b = dev.read_vec(0, 512)?;
        let bad = |m: &str| FsError::corrupt(format!("exfat: {m}"));
        if &b[3..11] != b"EXFAT   " {
            return Err(bad("bad signature"));
        }
        if b[11..64].iter().any(|&x| x != 0) {
            return Err(bad("MustBeZero region is not zero"));
        }
        let bps_shift = u32::from(b[108]);
        let spc_shift = u32::from(b[109]);
        if !(9..=12).contains(&bps_shift) || bps_shift + spc_shift > 25 {
            return Err(bad("invalid sector/cluster size"));
        }
        let bps = 1u64 << bps_shift;
        let cluster_size = bps << spc_shift;
        let fat_offset = u64::from(le32(&b, 80)) * bps; // < 2^32 * 2^12: no overflow
        let heap_offset = u64::from(le32(&b, 88)) * bps;
        let cluster_count = le32(&b, 92);
        let root = le32(&b, 96);
        let vol_len = le64(&b, 72)
            .checked_mul(bps)
            .ok_or_else(|| bad("volume length overflows"))?;
        if cluster_count == 0
            || root < 2
            || u64::from(root) >= u64::from(cluster_count) + 2
            || heap_offset == 0
            || fat_offset == 0
        {
            return Err(bad("invalid geometry"));
        }
        let flags = le16(&b, 106);
        let mut warnings = Vec::new();
        if flags & 0x2 != 0 {
            warnings.push("volume is marked dirty (not cleanly unmounted)".into());
        }
        if dev.size() < vol_len {
            warnings.push(format!(
                "device smaller than volume ({} < {vol_len}): truncated image?",
                dev.size()
            ));
        }
        let mut rmd = Metadata::new(FileType::Directory, 0);
        rmd.dos_attributes = Some(0x10);
        let fs = Self {
            dev,
            cluster_size,
            fat_offset,
            heap_offset,
            cluster_count,
            serial: le32(&b, 100),
            label: None,
            nodes: NodeTable::new(Node {
                md: rmd,
                first_cluster: root,
                valid: 0,
                contiguous: false,
                fixed_root: false,
            }),
            chains: ChainCache::new(),
            warnings,
            volume_dirty: flags & 0x2 != 0,
        };
        // Volume label lives in the root directory.
        let label = fs.root_label().unwrap_or(None);
        Ok(Self { label, ..fs })
    }

    fn root_label(&self) -> Result<Option<String>> {
        let root = self.nodes.get(0).expect("root");
        for (_, buf) in self.dir_runs(&root)? {
            for e in buf.chunks_exact(32) {
                if e[0] == 0 {
                    return Ok(None);
                }
                if e[0] == 0x83 {
                    let n = (e[1] as usize).min(11);
                    let units: Vec<u16> = (0..n).map(|k| le16(e, 2 + 2 * k)).collect();
                    return Ok(Some(String::from_utf16_lossy(&units)));
                }
            }
        }
        Ok(None)
    }

    fn cluster_offset(&self, c: u32) -> u64 {
        self.heap_offset + u64::from(c - 2) * self.cluster_size
    }

    fn chain(&self, first: u32, len_bytes: u64, contiguous: bool) -> Result<Arc<Vec<u32>>> {
        let needed = len_bytes.div_ceil(self.cluster_size);
        if first == 0 {
            return Ok(Arc::new(Vec::new()));
        }
        if first < 2 || u64::from(first) >= u64::from(self.cluster_count) + 2 {
            return Err(FsError::corrupt(format!(
                "exfat: invalid first cluster {first}"
            )));
        }
        if contiguous {
            if u64::from(first) + needed > u64::from(self.cluster_count) + 2 {
                return Err(FsError::corrupt(
                    "exfat: contiguous allocation beyond the cluster heap",
                ));
            }
            if needed > 1 << 26 {
                return Err(FsError::corrupt("exfat: allocation too large"));
            }
            return Ok(Arc::new((0..needed as u32).map(|i| first + i).collect()));
        }
        self.chains.get_or(first, || {
            let mut v = vec![first];
            let mut c = first;
            loop {
                let raw = self.dev.read_vec(
                    self.fat_offset
                        .checked_add(u64::from(c) * 4)
                        .ok_or_else(|| FsError::corrupt("exfat: FAT offset overflow"))?,
                    4,
                )?;
                let n = le32(&raw, 0);
                if n >= 0xFFFF_FFF8 {
                    break;
                }
                if n == 0xFFFF_FFF7 || n < 2 || u64::from(n) >= u64::from(self.cluster_count) + 2 {
                    return Err(FsError::corrupt(format!(
                        "exfat: invalid FAT entry {n:#x} after {c}"
                    )));
                }
                v.push(n);
                if v.len() > self.cluster_count as usize {
                    return Err(FsError::corrupt("exfat: cluster chain loop"));
                }
                c = n;
            }
            Ok(v)
        })
    }

    fn dir_runs(&self, n: &Node) -> Result<Vec<(u64, Vec<u8>)>> {
        // The root directory always uses a FAT chain and has no recorded size;
        // sub-directories use DataLength and may be contiguous (NoFatChain).
        let chain = if n.md.size == 0 {
            self.chain(n.first_cluster, 0, false)?
        } else {
            self.chain(n.first_cluster, n.md.size, n.contiguous)?
        };
        if chain.len() as u64 * self.cluster_size > 256 << 20 {
            return Err(FsError::corrupt("exfat: directory too large"));
        }
        chain
            .iter()
            .map(|&c| {
                let o = self.cluster_offset(c);
                Ok((o, self.dev.read_vec(o, self.cluster_size as usize)?))
            })
            .collect()
    }

    fn entries(&self, n: &Node) -> Result<Vec<DirEntry>> {
        // Concatenate the directory so entry sets crossing clusters are contiguous here.
        let runs = self.dir_runs(n)?;
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for (o, b) in runs {
            offsets.push((data.len(), o));
            data.extend_from_slice(&b);
        }
        let dev_off = |i: usize| -> u64 {
            let (start, o) = offsets
                .iter()
                .rev()
                .find(|(s, _)| *s <= i)
                .copied()
                .unwrap_or((0, 0));
            o + (i - start) as u64
        };
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 32 <= data.len() {
            let t = data[i];
            if t == 0x00 {
                break;
            }
            if t != 0x85 {
                i += 32;
                continue;
            }
            let secondary = data[i + 1] as usize;
            let set_len = (secondary + 1) * 32;
            if !(2..=18).contains(&secondary) || i + set_len > data.len() {
                return Err(FsError::corrupt(
                    "exfat: truncated or invalid file entry set",
                ));
            }
            let set = &data[i..i + set_len];
            // Set checksum over all entries, skipping bytes 2..4 of the first.
            let mut sum: u16 = 0;
            for (k, &byte) in set.iter().enumerate() {
                if k == 2 || k == 3 {
                    continue;
                }
                sum = sum.rotate_right(1).wrapping_add(u16::from(byte));
            }
            if sum != le16(set, 2) {
                return Err(FsError::corrupt(format!(
                    "exfat: entry set checksum mismatch at {:#x}",
                    dev_off(i)
                )));
            }
            let stream = &set[32..64];
            if stream[0] != 0xC0 {
                return Err(FsError::corrupt("exfat: missing stream extension entry"));
            }
            let name_len = stream[3] as usize;
            let mut units = Vec::with_capacity(name_len);
            for k in 2..=secondary {
                let ne = &set[k * 32..k * 32 + 32];
                if ne[0] != 0xC1 {
                    continue;
                }
                for c in 0..15 {
                    if units.len() < name_len {
                        units.push(le16(ne, 2 + 2 * c));
                    }
                }
            }
            if units.len() != name_len || name_len == 0 {
                return Err(FsError::corrupt("exfat: file name length mismatch"));
            }
            let name = String::from_utf16_lossy(&units);
            let attrs = le16(set, 4);
            let is_dir = attrs & 0x10 != 0;
            let flags = stream[1];
            let valid = le64(stream, 8);
            let size = le64(stream, 24);
            if valid > size {
                return Err(FsError::corrupt("exfat: ValidDataLength > DataLength"));
            }
            let first = le32(stream, 20);
            let tz = |b: u8| -> i32 {
                if b & 0x80 != 0 {
                    ((b << 1) as i8 >> 1) as i32
                } else {
                    0
                }
            };
            let ts = |off: usize, ms10: Option<usize>, tzoff: usize| {
                let raw = le32(set, off);
                let centis = ms10.map(|m| u32::from(set[m])).unwrap_or(0);
                dos_time((raw >> 16) as u16, raw as u16, centis, tz(set[tzoff]))
            };
            let mut md = Metadata::new(
                if is_dir {
                    FileType::Directory
                } else {
                    FileType::Regular
                },
                size,
            );
            md.btime = ts(8, Some(20), 22);
            md.mtime = ts(12, Some(21), 23);
            md.atime = ts(16, None, 24);
            md.dos_attributes = Some(u32::from(attrs));
            md.nlink = Some(1);
            if is_dir {
                md.size = size; // directory DataLength drives chain length
            }
            let node = Node {
                md,
                first_cluster: first,
                valid,
                contiguous: flags & 0x2 != 0,
                fixed_root: false,
            };
            if let Some(fname) = FsName::new(name.into_bytes()) {
                let id = self.nodes.intern(dev_off(i), node);
                out.push(DirEntry {
                    name: fname,
                    node: id,
                    file_type: Some(if is_dir {
                        FileType::Directory
                    } else {
                        FileType::Regular
                    }),
                });
            }
            i += set_len;
        }
        Ok(out)
    }

    fn node(&self, id: NodeId) -> Result<Arc<Node>> {
        self.nodes
            .get(id)
            .ok_or_else(|| FsError::NotFound(format!("node {id}")))
    }
}

pub fn exfat_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "exfat".into(),
        backend: "fsbridge-fat (pure Rust)".into(),
        detection: Support::Full,
        metadata: Support::partial(
            "10 ms timestamps with UTC offset when recorded; DOS attributes",
        ),
        directory_listing: Support::Full,
        file_reading: Support::Full,
        random_access: Support::Full,
        symlinks: Support::NotApplicable,
        hard_links: Support::NotApplicable,
        extended_attributes: Support::NotApplicable,
        acl: Support::NotApplicable,
        sparse_files: Support::partial("bytes beyond ValidDataLength read as zeros"),
        compression: Support::NotApplicable,
        encryption: Support::NotApplicable,
        write: Support::No,
        posix_mode: false,
        ownership: false,
        mtime: true,
        atime: true,
        btime: true,
        timestamp_granularity_ns: 10_000_000,
        dos_attributes: true,
        max_file_size: None,
        names: NameRules {
            case: CaseSensitivity::InsensitivePreserving,
            encoding: NameEncoding::Utf16,
            ..NameRules::windows()
        },
        notes: vec!["entry-set checksums are verified".into()],
    }
}

impl FilesystemReader for ExfatFs {
    fn info(&self) -> VolumeInfo {
        VolumeInfo {
            filesystem: "exfat".into(),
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
            features: if self.volume_dirty {
                vec!["dirty".into()]
            } else {
                vec![]
            },
            warnings: self.warnings.clone(),
        }
    }
    fn capabilities(&self) -> Capabilities {
        exfat_capabilities()
    }
    fn root(&self) -> NodeId {
        0
    }
    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let mut m = self.node(node)?.md.clone();
        if m.is_dir() {
            m.size = 0;
        }
        Ok(m)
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
        let want = (buf.len() as u64).min(n.md.size - offset) as usize;
        let ch = self.chain(n.first_cluster, n.md.size, n.contiguous)?;
        if (ch.len() as u64) * self.cluster_size < n.valid {
            return Err(FsError::corrupt(
                "exfat: cluster chain shorter than valid data length",
            ));
        }
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            if pos >= n.valid {
                buf[done..want].fill(0);
                break;
            }
            let ci = (pos / self.cluster_size) as usize;
            let within = pos % self.cluster_size;
            let mut run = 1;
            let limit = (n.valid - pos).min((want - done) as u64);
            while ci + run < ch.len()
                && u64::from(ch[ci + run]) == u64::from(ch[ci]) + run as u64
                && (run as u64) * self.cluster_size - within < limit
            {
                run += 1;
            }
            let k = ((run as u64 * self.cluster_size - within).min(limit)) as usize;
            self.dev.read_at(
                self.cluster_offset(ch[ci]) + within,
                &mut buf[done..done + k],
            )?;
            done += k;
        }
        Ok(want)
    }
    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        Err(FsError::NotASymlink(format!("node {node}")))
    }
    fn data_ranges(&self, node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        let n = self.node(node)?;
        Ok((!n.md.is_dir() && n.valid < n.md.size).then(|| vec![(0, n.valid)]))
    }
}
