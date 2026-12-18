//! Builder of small, synthetic APFS containers, written from Apple's *Apple
//! File System Reference*. Used to cover layouts absent from the macOS
//! fixture (hard links, plain `j_drec_key_t` names, multi-level fs trees)
//! and to craft hostile images. Because the builder shares our reading of
//! the spec, its images are also checked against libfsapfs (an independent
//! implementation) by the docker-gated test in `tests/synthetic.rs`.
//!
//! Layout: 0 NXSB, 1 container omap, 2 its tree, 3 APSB (virtual oid
//! `VOL_OID`), 4 volume omap, 5 its tree, then data blocks, then fs-tree
//! nodes (virtual oids `NODE_OID_BASE..`, mapped by the volume omap).

use fsbridge_apfs::fix_checksum;
use std::collections::BTreeMap;

pub const BS: usize = 4096;
pub const VOL_OID: u64 = 1026;
pub const NODE_OID_BASE: u64 = 0x500;
const DATA_BASE: u64 = 6;
const NODE_HDR: usize = 56;
const INFO: usize = 40;

const T_NX: u32 = 0x8000_0001;
const T_BTREE_PHYS: u32 = 0x4000_0002;
const T_BTREE_NODE_PHYS: u32 = 0x4000_0003;
const T_BTREE: u32 = 0x2;
const T_BTREE_NODE: u32 = 0x3;
const T_OMAP_PHYS: u32 = 0x4000_000b;
const T_FS: u32 = 0xd;
const ST_OMAP: u32 = 0xb;
const ST_FSTREE: u32 = 0xe;

pub const J_INODE: u64 = 3;
pub const J_XATTR: u64 = 4;
pub const J_DSTREAM_ID: u64 = 6;
pub const J_FILE_EXTENT: u64 = 8;
pub const J_DIR_REC: u64 = 9;

pub const T0: u64 = 1_700_000_000_123_456_789;

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

pub fn hdr(oid: u64, ty: u64) -> Vec<u8> {
    ((ty << 60) | oid).to_le_bytes().to_vec()
}

/// One B-tree node before serialisation.
#[derive(Clone)]
pub struct NodeSpec {
    pub oid: u64,
    pub level: u16,
    pub root: bool,
    pub entries: Vec<(Vec<u8>, Vec<u8>)>,
}

#[derive(Clone)]
pub struct Inode {
    pub parent: u64,
    pub mode: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub time: u64,
    pub size: Option<u64>,
    /// BSD flags (`UF_COMPRESSED` = 0x20).
    pub bsd_flags: u32,
}

/// File-system model: inodes + extra records (dir entries, xattrs,
/// extents) + data blocks.
pub struct Fs {
    pub inodes: BTreeMap<u64, Inode>,
    pub extra: Vec<(Vec<u8>, Vec<u8>)>,
    pub data: Vec<Vec<u8>>,
    next: u64,
    /// Volume incompatible features (0 = case-sensitive, plain names).
    pub incompat: u64,
    /// Container block count override (hostile images).
    pub block_count: Option<u64>,
}

impl Default for Fs {
    fn default() -> Self {
        Self::new()
    }
}

impl Fs {
    pub fn new() -> Self {
        let mut inodes = BTreeMap::new();
        inodes.insert(
            2,
            Inode {
                parent: 1,
                mode: 0o040755,
                nlink: 0,
                uid: 0,
                gid: 0,
                time: T0,
                size: None,
                bsd_flags: 0,
            },
        );
        Self {
            inodes,
            extra: Vec::new(),
            data: Vec::new(),
            next: 16,
            incompat: 0,
            block_count: None,
        }
    }

    fn new_inode(&mut self, parent: u64, mode: u16, size: Option<u64>) -> u64 {
        let id = self.next;
        self.next += 1;
        self.inodes.insert(
            id,
            Inode {
                parent,
                mode,
                nlink: 1,
                uid: 501,
                gid: 20,
                time: T0 + id * 1_000_001,
                size,
                bsd_flags: 0,
            },
        );
        id
    }

    /// Directory record: plain `j_drec_key_t` when the volume is neither
    /// case- nor normalization-insensitive, else `j_drec_hashed_key_t`
    /// (set `incompat` before adding entries). Hashes are only valid for
    /// names that are already NFD and need no case folding (e.g. ASCII on a
    /// case-sensitive, normalization-insensitive volume).
    pub fn drec(&mut self, parent: u64, name: &str, id: u64, dt: u16) {
        let mut k = hdr(parent, J_DIR_REC);
        let n = format!("{name}\0");
        if self.incompat & 0x9 != 0 {
            let len_hash = n.len() as u32 | (name_hash(name) << 10);
            k.extend_from_slice(&len_hash.to_le_bytes());
        } else {
            k.extend_from_slice(&(n.len() as u16).to_le_bytes());
        }
        k.extend_from_slice(n.as_bytes());
        let mut v = id.to_le_bytes().to_vec();
        v.extend_from_slice(&T0.to_le_bytes());
        v.extend_from_slice(&dt.to_le_bytes());
        self.extra.push((k, v));
        if let Some(p) = self.inodes.get_mut(&parent) {
            p.nlink += 1; // nchildren for directories
        }
    }

    pub fn dir(&mut self, parent: u64, name: &str) -> u64 {
        let id = self.new_inode(parent, 0o040755, None);
        self.inodes.get_mut(&id).unwrap().nlink = 0;
        self.drec(parent, name, id, 4);
        id
    }

    /// Add raw extent `(logical, len, phys)` for data stream `oid`.
    pub fn extent(&mut self, oid: u64, logical: u64, len: u64, phys: u64) {
        let mut k = hdr(oid, J_FILE_EXTENT);
        k.extend_from_slice(&logical.to_le_bytes());
        let mut v = len.to_le_bytes().to_vec();
        v.extend_from_slice(&phys.to_le_bytes());
        v.extend_from_slice(&0u64.to_le_bytes());
        self.extra.push((k, v));
    }

    /// Store `content` in fresh data blocks and map it with one extent.
    pub fn file(&mut self, parent: u64, name: &str, content: &[u8]) -> u64 {
        let id = self.new_inode(parent, 0o100644, Some(content.len() as u64));
        self.drec(parent, name, id, 8);
        let k = hdr(id, J_DSTREAM_ID);
        self.extra.push((k, 1u32.to_le_bytes().to_vec()));
        if !content.is_empty() {
            let phys = DATA_BASE + self.data.len() as u64;
            for c in content.chunks(BS) {
                let mut b = c.to_vec();
                b.resize(BS, 0);
                self.data.push(b);
            }
            let len = content.len().div_ceil(BS) * BS;
            self.extent(id, 0, len as u64, phys);
        }
        id
    }

    /// Store `content` in fresh data blocks as a data stream of a new object
    /// id (with its `j_dstream_id` record); returns the object id.
    pub fn stream(&mut self, content: &[u8]) -> u64 {
        let oid = self.next;
        self.next += 1;
        self.extra
            .push((hdr(oid, J_DSTREAM_ID), 1u32.to_le_bytes().to_vec()));
        if !content.is_empty() {
            let phys = DATA_BASE + self.data.len() as u64;
            for c in content.chunks(BS) {
                let mut b = c.to_vec();
                b.resize(BS, 0);
                self.data.push(b);
            }
            let len = content.len().div_ceil(BS) * BS;
            self.extent(oid, 0, len as u64, phys);
        }
        oid
    }

    /// Extended attribute stored in a data stream (`j_xattr_dstream_t`).
    pub fn xattr_stream(&mut self, id: u64, name: &str, content: &[u8]) {
        let oid = self.stream(content);
        let size = content.len() as u64;
        let mut d = oid.to_le_bytes().to_vec();
        d.extend_from_slice(&size.to_le_bytes()); // j_dstream_t.size
        d.extend_from_slice(&(size.div_ceil(BS as u64) * BS as u64).to_le_bytes());
        d.extend_from_slice(&[0u8; 24]); // crypto id, bytes written / read
        self.xattr_raw(id, name, 0x1, &d);
    }

    /// Extended attribute embedded when it fits (at most 3804 bytes, as
    /// `XATTR_MAX_EMBEDDED_SIZE`), else in a data stream.
    pub fn xattr_auto(&mut self, id: u64, name: &str, content: &[u8]) {
        if content.len() <= 3804 {
            self.xattr(id, name, content);
        } else {
            self.xattr_stream(id, name, content);
        }
    }

    /// A transparently compressed file: `UF_COMPRESSED`, no data stream,
    /// `com.apple.decmpfs` and (optionally) `com.apple.ResourceFork`.
    pub fn compressed(
        &mut self,
        parent: u64,
        name: &str,
        decmpfs: &[u8],
        rsrc: Option<&[u8]>,
    ) -> u64 {
        let id = self.new_inode(parent, 0o100644, None);
        self.inodes.get_mut(&id).unwrap().bsd_flags = 0x20;
        self.drec(parent, name, id, 8);
        self.xattr_auto(id, "com.apple.decmpfs", decmpfs);
        if let Some(r) = rsrc {
            self.xattr_auto(id, "com.apple.ResourceFork", r);
        }
        id
    }

    /// A second directory entry for an existing inode.
    pub fn hard_link(&mut self, parent: u64, name: &str, id: u64) {
        self.inodes.get_mut(&id).unwrap().nlink += 1;
        self.drec(parent, name, id, 8);
    }

    pub fn xattr_raw(&mut self, id: u64, name: &str, flags: u16, data: &[u8]) {
        let mut k = hdr(id, J_XATTR);
        let n = format!("{name}\0");
        k.extend_from_slice(&(n.len() as u16).to_le_bytes());
        k.extend_from_slice(n.as_bytes());
        let mut v = flags.to_le_bytes().to_vec();
        v.extend_from_slice(&(data.len() as u16).to_le_bytes());
        v.extend_from_slice(data);
        self.extra.push((k, v));
    }

    pub fn xattr(&mut self, id: u64, name: &str, value: &[u8]) {
        self.xattr_raw(id, name, 0x2, value);
    }

    pub fn symlink(&mut self, parent: u64, name: &str, target: &str) -> u64 {
        let id = self.new_inode(parent, 0o120755, None);
        self.drec(parent, name, id, 10);
        // XATTR_DATA_EMBEDDED | XATTR_FILE_SYSTEM_OWNED
        self.xattr_raw(
            id,
            "com.apple.fs.symlink",
            0x2 | 0x8,
            format!("{target}\0").as_bytes(),
        );
        id
    }

    fn inode_record(id: u64, i: &Inode) -> (Vec<u8>, Vec<u8>) {
        let mut v = vec![0u8; 92];
        put64(&mut v, 0, i.parent);
        put64(&mut v, 8, id); // private_id
        put64(&mut v, 16, i.time); // create
        put64(&mut v, 24, i.time + 1); // mod
        put64(&mut v, 32, i.time + 2); // change
        put64(&mut v, 40, i.time + 3); // access
        put32(&mut v, 56, i.nlink);
        put32(&mut v, 68, i.bsd_flags);
        put32(&mut v, 72, i.uid);
        put32(&mut v, 76, i.gid);
        put16(&mut v, 80, i.mode);
        if let Some(size) = i.size {
            // xf_blob: one INO_EXT_TYPE_DSTREAM field (j_dstream_t, 40 bytes)
            let mut x = vec![0u8; 8 + 40];
            put16(&mut x, 0, 1);
            put16(&mut x, 2, 40);
            x[4] = 8;
            x[5] = 0x20; // XF_SYSTEM_FIELD
            put16(&mut x, 6, 40);
            put64(&mut x, 8, size);
            put64(&mut x, 16, size.div_ceil(BS as u64) * BS as u64);
            v.extend_from_slice(&x);
        }
        (hdr(id, J_INODE), v)
    }

    /// All fs-tree records in key order.
    pub fn records(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut all: Vec<_> = self
            .inodes
            .iter()
            .map(|(id, i)| Self::inode_record(*id, i))
            .collect();
        all.extend(self.extra.iter().cloned());
        all.sort_by(|a, b| {
            let h = |k: &[u8]| {
                let x = u64::from_le_bytes(k[..8].try_into().unwrap());
                (x & 0x0FFF_FFFF_FFFF_FFFF, x >> 60)
            };
            // Sub-keys: names after their u16 length, extents by logical.
            let sub = |k: &[u8]| match h(k).1 {
                J_DIR_REC if self.incompat & 0x9 != 0 => {
                    // hashed: (hash, name)
                    let lh = u32::from_le_bytes(k[8..12].try_into().unwrap());
                    let mut s = (lh >> 10).to_be_bytes().to_vec();
                    s.extend_from_slice(&k[12..]);
                    s
                }
                J_DIR_REC | J_XATTR => k[10..].to_vec(),
                J_FILE_EXTENT => k[8..16].iter().rev().copied().collect(),
                _ => k[8..].to_vec(),
            };
            (h(&a.0), sub(&a.0)).cmp(&(h(&b.0), sub(&b.0)))
        });
        all
    }

    /// Lay the records out as a tree of at most `per_node` entries per node.
    pub fn build(&self, per_node: usize) -> Vec<u8> {
        let (nodes, root) = layout(self.records(), per_node);
        assemble(self, &nodes, root)
    }
}

/// APFS directory-entry name hash: CRC-32C (no final xor) of the name's
/// UTF-32LE code points (name assumed NFD, no case folding), low 22 bits.
pub fn name_hash(name: &str) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for c in name.chars() {
        for b in (c as u32).to_le_bytes() {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0x82F6_3B78
                } else {
                    crc >> 1
                };
            }
        }
    }
    // CRC-32C with seed !0 and no final xor (checked against macOS-written
    // hashes in tests/synthetic.rs).
    crc & 0x3F_FFFF
}

/// Pack sorted records into leaves and index levels; returns (nodes, root).
pub fn layout(recs: Vec<(Vec<u8>, Vec<u8>)>, per_node: usize) -> (Vec<NodeSpec>, u64) {
    assert!(per_node >= 2);
    let mut nodes = Vec::new();
    let mut next = NODE_OID_BASE;
    let mut level_items: Vec<(Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>)> = Vec::new();
    // leaves, also limited by space
    let mut cur: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut used = 0;
    for r in recs {
        let sz = r.0.len() + r.1.len() + 8;
        if !cur.is_empty() && (cur.len() == per_node || used + sz > BS - NODE_HDR - INFO - 64) {
            level_items.push((cur[0].0.clone(), std::mem::take(&mut cur)));
            used = 0;
        }
        used += sz;
        cur.push(r);
    }
    if !cur.is_empty() || level_items.is_empty() {
        let k = cur.first().map(|r| r.0.clone()).unwrap_or_default();
        level_items.push((k, cur));
    }
    let mut level = 0u16;
    loop {
        let single = level_items.len() == 1;
        let mut ptrs = Vec::new();
        for (first, entries) in level_items {
            let oid = next;
            next += 1;
            nodes.push(NodeSpec {
                oid,
                level,
                root: single,
                entries,
            });
            ptrs.push((first, oid.to_le_bytes().to_vec()));
        }
        if single {
            return (nodes, next - 1);
        }
        level += 1;
        level_items = ptrs
            .chunks(per_node)
            .map(|c| (c[0].0.clone(), c.to_vec()))
            .collect();
    }
}

/// Serialise a variable-size-key node (fs tree).
pub fn fs_node(
    n: &NodeSpec,
    fixed: Option<(usize, usize)>,
    subtype: u32,
    physical: bool,
) -> Vec<u8> {
    let mut b = vec![0u8; BS];
    put64(&mut b, 8, n.oid);
    put64(&mut b, 16, 1);
    let ty = match (n.root, physical) {
        (true, false) => T_BTREE,
        (false, false) => T_BTREE_NODE,
        (true, true) => T_BTREE_PHYS,
        (false, true) => T_BTREE_NODE_PHYS,
    };
    put32(&mut b, 24, ty);
    put32(&mut b, 28, subtype);
    let flags =
        u16::from(n.root) | (u16::from(n.level == 0) << 1) | (u16::from(fixed.is_some()) << 2);
    put16(&mut b, 32, flags);
    put16(&mut b, 34, n.level);
    put32(&mut b, 36, n.entries.len() as u32);
    let esz = if fixed.is_some() { 4 } else { 8 };
    let toc_len = esz * n.entries.len();
    put16(&mut b, 40, 0);
    put16(&mut b, 42, toc_len as u16);
    let kstart = NODE_HDR + toc_len;
    let vend = if n.root { BS - INFO } else { BS };
    let (mut kpos, mut vpos) = (0usize, 0usize);
    let (mut lk, mut lv) = (0, 0);
    for (i, (k, v)) in n.entries.iter().enumerate() {
        vpos += v.len();
        let t = NODE_HDR + esz * i;
        if fixed.is_some() {
            put16(&mut b, t, kpos as u16);
            put16(&mut b, t + 2, vpos as u16);
        } else {
            put16(&mut b, t, kpos as u16);
            put16(&mut b, t + 2, k.len() as u16);
            put16(&mut b, t + 4, vpos as u16);
            put16(&mut b, t + 6, v.len() as u16);
        }
        b[kstart + kpos..kstart + kpos + k.len()].copy_from_slice(k);
        b[vend - vpos..vend - vpos + v.len()].copy_from_slice(v);
        kpos += k.len();
        lk = lk.max(k.len());
        lv = lv.max(v.len());
    }
    assert!(kstart + kpos <= vend - vpos, "node overflow");
    // btn_table_space (off,len) already set; free space (off,len)
    put16(&mut b, 44, kpos as u16);
    put16(&mut b, 46, (vend - vpos - kstart - kpos) as u16);
    put16(&mut b, 48, 0xFFFF);
    put16(&mut b, 52, 0xFFFF);
    if n.root {
        let i = BS - INFO;
        put32(&mut b, i, if physical { 0x10 } else { 0 });
        put32(&mut b, i + 4, BS as u32);
        if let Some((k, v)) = fixed {
            put32(&mut b, i + 8, k as u32);
            put32(&mut b, i + 12, v as u32);
        }
        put32(&mut b, i + 16, lk as u32);
        put32(&mut b, i + 20, lv as u32);
    }
    b
}

fn omap_leaf(paddr: u64, maps: &[(u64, u64)], count: u64) -> Vec<u8> {
    let entries = maps
        .iter()
        .map(|(oid, p)| {
            let mut k = oid.to_le_bytes().to_vec();
            k.extend_from_slice(&1u64.to_le_bytes());
            let mut v = 0u32.to_le_bytes().to_vec();
            v.extend_from_slice(&(BS as u32).to_le_bytes());
            v.extend_from_slice(&p.to_le_bytes());
            (k, v)
        })
        .collect();
    let mut b = fs_node(
        &NodeSpec {
            oid: paddr,
            level: 0,
            root: true,
            entries,
        },
        Some((16, 16)),
        ST_OMAP,
        true,
    );
    put64(&mut b, BS - INFO + 24, count);
    put64(&mut b, BS - INFO + 32, 1);
    b
}

fn omap_phys(paddr: u64, tree: u64) -> Vec<u8> {
    let mut b = vec![0u8; BS];
    put64(&mut b, 8, paddr);
    put64(&mut b, 16, 1);
    put32(&mut b, 24, T_OMAP_PHYS);
    put32(&mut b, 40, T_BTREE_PHYS);
    put32(&mut b, 44, T_BTREE_PHYS);
    put64(&mut b, 48, tree);
    b
}

/// Write the container. Fs-tree node `i` of `nodes` is stored after the
/// data blocks and mapped by the volume omap.
pub fn assemble(fs: &Fs, nodes: &[NodeSpec], root: u64) -> Vec<u8> {
    let node_base = DATA_BASE + fs.data.len() as u64;
    // Checkpoint descriptor area (map + superblock copy) and data area.
    let desc_base = node_base + nodes.len() as u64;
    let data_base = desc_base + 2;
    let nblocks = data_base + 1;
    let mut img = vec![0u8; nblocks as usize * BS];
    let blk = |img: &mut Vec<u8>, p: u64, mut b: Vec<u8>| {
        fix_checksum(&mut b);
        img[p as usize * BS..(p as usize + 1) * BS].copy_from_slice(&b);
    };
    // NXSB
    let mut nx = vec![0u8; BS];
    put64(&mut nx, 8, 1);
    put64(&mut nx, 16, 1);
    put32(&mut nx, 24, T_NX);
    nx[32..36].copy_from_slice(b"NXSB");
    put32(&mut nx, 36, BS as u32);
    put64(&mut nx, 40, fs.block_count.unwrap_or(nblocks));
    put64(&mut nx, 64, 0x2); // NX_INCOMPAT_VERSION2
    nx[72..88].copy_from_slice(&[0x11; 16]);
    put64(&mut nx, 88, NODE_OID_BASE + 0x1000); // next_oid
    put64(&mut nx, 96, 2); // next_xid
    put64(&mut nx, 160, 1); // omap
    put32(&mut nx, 180, 1); // max_file_systems
    put64(&mut nx, 184, VOL_OID);
    put32(&mut nx, 104, 2); // xp_desc_blocks
    put32(&mut nx, 108, 1); // xp_data_blocks
    put64(&mut nx, 112, desc_base);
    put64(&mut nx, 120, data_base);
    put32(&mut nx, 140, 2); // xp_desc_len (index 0, next 0 after wrap)
    put32(&mut nx, 148, 0); // xp_data_len
    let mut cpm = vec![0u8; BS];
    put64(&mut cpm, 8, desc_base);
    put64(&mut cpm, 16, 1);
    put32(&mut cpm, 24, 0x4000_000c); // checkpoint map, physical
    put32(&mut cpm, 32, 1); // CHECKPOINT_MAP_LAST, 0 mappings
    blk(&mut img, desc_base, cpm);
    let mut copy = nx.clone();
    put64(&mut copy, 8, 1);
    blk(&mut img, desc_base + 1, copy);
    blk(&mut img, 0, nx);
    blk(&mut img, 1, omap_phys(1, 2));
    blk(&mut img, 2, omap_leaf(2, &[(VOL_OID, 3)], 1));
    // APSB
    let mut sb = vec![0u8; BS];
    put64(&mut sb, 8, VOL_OID);
    put64(&mut sb, 16, 1);
    put32(&mut sb, 24, T_FS);
    sb[32..36].copy_from_slice(b"APSB");
    put64(&mut sb, 56, fs.incompat);
    put32(&mut sb, 116, T_BTREE); // root tree: virtual
    put32(&mut sb, 120, T_BTREE_PHYS);
    put32(&mut sb, 124, T_BTREE_PHYS);
    put64(&mut sb, 128, 4); // omap
    put64(&mut sb, 136, root);
    put64(&mut sb, 176, 0x1000); // next_obj_id
    let count = |m: u16| {
        fs.inodes
            .values()
            .filter(|i| i.mode & 0o170000 == m)
            .count() as u64
    };
    put64(&mut sb, 184, count(0o100000));
    put64(&mut sb, 192, count(0o040000));
    put64(&mut sb, 200, count(0o120000));
    sb[240..256].copy_from_slice(&[0x22; 16]);
    put64(&mut sb, 264, 1); // APFS_FS_UNENCRYPTED
    sb[704..709].copy_from_slice(b"synth");
    blk(&mut img, 3, sb);
    blk(&mut img, 4, omap_phys(4, 5));
    let maps: Vec<(u64, u64)> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.oid, node_base + i as u64))
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .collect();
    assert!(maps.len() <= 100, "volume omap leaf full");
    blk(&mut img, 5, omap_leaf(5, &maps, maps.len() as u64));
    for (i, d) in fs.data.iter().enumerate() {
        img[(DATA_BASE as usize + i) * BS..(DATA_BASE as usize + i + 1) * BS].copy_from_slice(d);
    }
    for (i, n) in nodes.iter().enumerate() {
        blk(
            &mut img,
            node_base + i as u64,
            fs_node(n, None, ST_FSTREE, false),
        );
    }
    img
}
