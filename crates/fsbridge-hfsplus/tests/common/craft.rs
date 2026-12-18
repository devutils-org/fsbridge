//! Build HFS+ structures that no available writer produces from Linux
//! (fragmented files using the extents-overflow B-tree, fork-data extended
//! attributes, file and directory hard links) by editing a copy of a real
//! volume (the dfvfs `hfsplus.raw` image, written by macOS).
//!
//! The edited image is then read by hfsfuse (an independent HFS+
//! implementation) to produce the oracle, and checked with fsck.hfsplus:
//! a wrong layout or key order here shows up there as a lookup failure or
//! a difference, not as a silent agreement with our own reader.

use fsbridge_hfsplus::names::fast_unicode_compare;
use std::cmp::Ordering;

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}
fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}

const VH: usize = 1024;
pub const EXTENTS: usize = 192;
pub const CATALOG: usize = 272;
pub const ATTRIBUTES: usize = 352;

pub struct Img {
    pub d: Vec<u8>,
    bs: usize,
}

/// A raw leaf record: key bytes (with their length field) and data.
#[derive(Clone, Debug)]
pub struct Rec {
    pub key: Vec<u8>,
    pub data: Vec<u8>,
}

impl Rec {
    /// Catalog key parts.
    pub fn cat(&self) -> (u32, Vec<u16>) {
        let n = usize::from(be16(&self.key, 6));
        let units = (0..n).map(|i| be16(&self.key, 8 + 2 * i)).collect();
        (be32(&self.key, 2), units)
    }
    pub fn kind(&self) -> u16 {
        be16(&self.data, 0)
    }
    pub fn cnid(&self) -> u32 {
        be32(&self.data, 8)
    }
}

pub fn cat_key(parent: u32, name: &str) -> Vec<u8> {
    let u: Vec<u16> = name.encode_utf16().collect();
    let mut k = vec![0u8; 8 + 2 * u.len()];
    put16(&mut k, 0, (6 + 2 * u.len()) as u16);
    put32(&mut k, 2, parent);
    put16(&mut k, 6, u.len() as u16);
    for (i, c) in u.iter().enumerate() {
        put16(&mut k, 8 + 2 * i, *c);
    }
    k
}

pub fn thread(kind: u16, parent: u32, name: &str) -> Vec<u8> {
    let k = cat_key(parent, name);
    let mut d = vec![0u8; 2 + 2 + 4];
    put16(&mut d, 0, kind);
    put32(&mut d, 4, parent);
    d.extend_from_slice(&k[6..]); // HFSUniStr255
    d
}

fn cat_order(a: &Rec, b: &Rec) -> Ordering {
    let (pa, na) = a.cat();
    let (pb, nb) = b.cat();
    pa.cmp(&pb).then_with(|| fast_unicode_compare(&na, &nb))
}

fn attr_order(a: &Rec, b: &Rec) -> Ordering {
    let name = |k: &[u8]| -> Vec<u16> {
        let n = usize::from(be16(k, 12));
        (0..n).map(|i| be16(k, 14 + 2 * i)).collect()
    };
    be32(&a.key, 4)
        .cmp(&be32(&b.key, 4))
        .then_with(|| name(&a.key).cmp(&name(&b.key)))
        .then_with(|| be32(&a.key, 8).cmp(&be32(&b.key, 8)))
}

impl Img {
    pub fn new(d: Vec<u8>) -> Self {
        let bs = be32(&d, VH + 40) as usize;
        Self { d, bs }
    }

    fn vh32(&self, o: usize) -> u32 {
        be32(&self.d, VH + o)
    }

    /// Byte offset of a special file (single-extent), node size, total nodes.
    fn tree(&self, fork: usize) -> (usize, usize, usize) {
        let start = self.vh32(fork + 16) as usize * self.bs;
        let ns = usize::from(be16(&self.d, start + 32));
        let total = be32(&self.d, start + 36) as usize;
        (start, ns, total)
    }

    pub fn records(&self, fork: usize) -> Vec<Rec> {
        let (start, ns, _) = self.tree(fork);
        let mut out = vec![];
        let mut n = be32(&self.d, start + 24) as usize; // first leaf
        while n != 0 {
            let node = &self.d[start + n * ns..start + (n + 1) * ns];
            let num = usize::from(be16(node, 10));
            for i in 0..num {
                let s = usize::from(be16(node, ns - 2 * (i + 1)));
                let e = usize::from(be16(node, ns - 2 * (i + 2)));
                let kl = usize::from(be16(node, s)) + 2;
                out.push(Rec {
                    key: node[s..s + kl].to_vec(),
                    data: node[s + kl..e].to_vec(),
                });
            }
            n = be32(node, 0) as usize;
        }
        out
    }

    /// Rewrite a B-tree from its sorted leaf records (one index level if
    /// they need more than one leaf).
    pub fn write_tree(&mut self, fork: usize, mut recs: Vec<Rec>) {
        let catalog = fork == CATALOG;
        recs.sort_by(if catalog { cat_order } else { attr_order });
        let (start, ns, total) = self.tree(fork);
        // Pack leaves.
        let mut leaves: Vec<Vec<Rec>> = vec![vec![]];
        let mut used = 14 + 2;
        for r in &recs {
            let len = r.key.len() + r.data.len();
            if used + len + 2 > ns {
                leaves.push(vec![]);
                used = 14 + 2;
            }
            used += len + 2;
            leaves.last_mut().unwrap().push(r.clone());
        }
        let nleaves = leaves.len();
        let index = nleaves > 1;
        assert!(1 + nleaves + usize::from(index) <= total, "tree too small");
        let write_node = |d: &mut [u8],
                          n: usize,
                          kind: u8,
                          height: u8,
                          flink: u32,
                          blink: u32,
                          rs: &[Vec<u8>]| {
            let node = &mut d[start + n * ns..start + (n + 1) * ns];
            node.fill(0);
            put32(node, 0, flink);
            put32(node, 4, blink);
            node[8] = kind;
            node[9] = height;
            put16(node, 10, rs.len() as u16);
            let mut off = 14;
            for (i, r) in rs.iter().enumerate() {
                put16(node, ns - 2 * (i + 1), off as u16);
                node[off..off + r.len()].copy_from_slice(r);
                off += r.len();
            }
            put16(node, ns - 2 * (rs.len() + 1), off as u16);
        };
        for (i, l) in leaves.iter().enumerate() {
            let n = 1 + i;
            let flink = if i + 1 < nleaves { n as u32 + 1 } else { 0 };
            let blink = if i > 0 { n as u32 - 1 } else { 0 };
            let raw: Vec<Vec<u8>> = l
                .iter()
                .map(|r| [r.key.clone(), r.data.clone()].concat())
                .collect();
            write_node(&mut self.d, n, 0xFF, 1, flink, blink, &raw);
        }
        let root = if index {
            let n = nleaves + 1;
            let raw: Vec<Vec<u8>> = leaves
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let mut k = l[0].key.clone();
                    k.extend_from_slice(&(1 + i as u32).to_be_bytes());
                    k
                })
                .collect();
            write_node(&mut self.d, n, 0, 2, 0, 0, &raw);
            n
        } else {
            1
        };
        let h = &mut self.d[start..start + ns];
        put16(h, 14, if index { 2 } else { 1 });
        put32(h, 16, root as u32);
        put32(h, 20, recs.len() as u32);
        put32(h, 24, 1);
        put32(h, 28, nleaves as u32);
        let used_nodes = 1 + nleaves + usize::from(index);
        put32(h, 40, (total - used_nodes) as u32);
        // Map record (third record of the header node): nodes in use.
        let map = usize::from(be16(h, ns - 6));
        for n in 0..total {
            let bit = 0x80u8 >> (n % 8);
            if n < used_nodes {
                h[map + n / 8] |= bit;
            } else {
                h[map + n / 8] &= !bit;
            }
        }
    }

    fn bitmap(&self) -> usize {
        self.vh32(112 + 16) as usize * self.bs
    }

    fn is_free(&self, b: u32) -> bool {
        let m = self.bitmap();
        self.d[m + (b / 8) as usize] & (0x80 >> (b % 8)) == 0
    }

    /// Allocate `n` free, pairwise non-adjacent blocks from the end.
    pub fn alloc(&mut self, n: usize) -> Vec<u32> {
        let total = self.vh32(44);
        let mut out = vec![];
        let mut b = total - 2;
        while out.len() < n {
            if self.is_free(b) && self.is_free(b + 1) && (b == 0 || self.is_free(b - 1)) {
                out.push(b);
                b -= 1;
            }
            b -= 1;
        }
        let m = self.bitmap();
        for &x in &out {
            self.d[m + (x / 8) as usize] |= 0x80 >> (x % 8);
        }
        let free = self.vh32(48) - n as u32;
        put32(&mut self.d, VH + 48, free);
        out
    }

    /// Release `n` blocks starting at `b` in the allocation bitmap.
    pub fn free(&mut self, b: u32, n: u32) {
        let m = self.bitmap();
        for x in b..b + n {
            self.d[m + (x / 8) as usize] &= !(0x80 >> (x % 8));
        }
        let free = self.vh32(48) + n;
        put32(&mut self.d, VH + 48, free);
    }

    /// Allocate `n` contiguous free blocks; returns the first.
    pub fn alloc_run(&mut self, n: u32) -> u32 {
        let total = self.vh32(44);
        let mut start = 1;
        while start + n <= total {
            match (start..start + n).find(|&b| !self.is_free(b)) {
                Some(used) => start = used + 1,
                None => {
                    let m = self.bitmap();
                    for x in start..start + n {
                        self.d[m + (x / 8) as usize] |= 0x80 >> (x % 8);
                    }
                    let free = self.vh32(48) - n;
                    put32(&mut self.d, VH + 48, free);
                    return start;
                }
            }
        }
        panic!("no run of {n} free blocks");
    }

    /// Write `data` from block `b` on (any length).
    pub fn write_at_block(&mut self, b: u32, data: &[u8]) {
        let o = b as usize * self.bs;
        self.d[o..o + data.len()].copy_from_slice(data);
    }

    pub fn write_block(&mut self, b: u32, data: &[u8]) {
        let o = b as usize * self.bs;
        self.d[o..o + data.len()].copy_from_slice(data);
    }

    pub fn next_cnid(&mut self) -> u32 {
        let c = self.vh32(64);
        put32(&mut self.d, VH + 64, c + 1);
        c
    }

    pub fn bump_counts(&mut self, files: u32, folders: u32) {
        let f = self.vh32(32) + files;
        let d = self.vh32(36) + folders;
        put32(&mut self.d, VH + 32, f);
        put32(&mut self.d, VH + 36, d);
    }

    pub fn block_size(&self) -> usize {
        self.bs
    }
}

/// Set a fork (80-byte HFSPlusForkData at `o` in `d`) to `extents`.
pub fn set_fork(d: &mut [u8], o: usize, logical: u64, extents: &[(u32, u32)]) {
    d[o..o + 80].fill(0);
    put64(d, o, logical);
    let blocks: u32 = extents.iter().map(|e| e.1).sum();
    put32(d, o + 12, blocks);
    for (i, (s, c)) in extents.iter().take(8).enumerate() {
        put32(d, o + 16 + 8 * i, *s);
        put32(d, o + 20 + 8 * i, *c);
    }
}

fn pattern(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

/// Edit the dfvfs volume:
/// * `a_directory/another_file` (CNID 21) becomes a 10-block fragmented
///   file: 8 extents in the catalog, 2 in an extents-overflow record;
/// * `a_directory/a_file` (CNID 19) gets a 6000-byte fork-data attribute
///   `com.example.fork` (2 extents) next to its inline `myxattr`;
/// * `passwords.txt` (CNID 20) becomes a hard link to a new `iNode777`
///   (link count 2) with a second link `a_directory/hardlink2`;
/// * `.fseventsd` (CNID 23) becomes a directory hard link target
///   (`dir_23` in the private directory folder) with links `.fseventsd`
///   and `a_directory/fsevents_link`.
pub fn craft_dfvfs(src: Vec<u8>) -> Vec<u8> {
    let mut img = Img::new(src);
    let bs = img.block_size();
    let mut cat = img.records(CATALOG);
    let find = |cat: &[Rec], cnid: u32, kind: u16| -> usize {
        cat.iter()
            .position(|r| r.kind() == kind && r.cnid() == cnid)
            .unwrap_or_else(|| panic!("record {cnid}"))
    };

    // 1. Fragmented file through the extents-overflow B-tree.
    let blocks = img.alloc(10);
    let logical = (10 * bs - 123) as u64;
    let content = pattern(21, logical as usize);
    for (i, b) in blocks.iter().enumerate() {
        let end = ((i + 1) * bs).min(content.len());
        img.write_block(*b, &content[i * bs..end]);
    }
    let i = find(&cat, 21, 2);
    // Its previous single extent is released.
    img.free(be32(&cat[i].data, 88 + 16), be32(&cat[i].data, 88 + 20));
    let ext: Vec<(u32, u32)> = blocks.iter().map(|&b| (b, 1)).collect();
    set_fork(&mut cat[i].data, 88, logical, &ext);
    put32(&mut cat[i].data, 88 + 12, 10);
    let mut key = vec![0u8; 12];
    put16(&mut key, 0, 10);
    put32(&mut key, 4, 21);
    put32(&mut key, 8, 8);
    let mut data = vec![0u8; 64];
    for (j, b) in blocks[8..].iter().enumerate() {
        put32(&mut data, 8 * j, *b);
        put32(&mut data, 8 * j + 4, 1);
    }
    img.write_tree(EXTENTS, vec![Rec { key, data }]);

    // 2. Fork-data extended attribute.
    let ab = img.alloc(2);
    let val = pattern(19, 6000);
    img.write_block(ab[0], &val[..bs]);
    img.write_block(ab[1], &val[bs..]);
    let mut attrs = img.records(ATTRIBUTES);
    let name: Vec<u16> = "com.example.fork".encode_utf16().collect();
    let mut key = vec![0u8; 14 + 2 * name.len()];
    put16(&mut key, 0, (12 + 2 * name.len()) as u16);
    put32(&mut key, 4, 19);
    put16(&mut key, 12, name.len() as u16);
    for (j, c) in name.iter().enumerate() {
        put16(&mut key, 14 + 2 * j, *c);
    }
    let mut data = vec![0u8; 88];
    put32(&mut data, 0, 0x20);
    set_fork(&mut data, 8, 6000, &[(ab[0], 1), (ab[1], 1)]);
    attrs.push(Rec { key, data });
    img.write_tree(ATTRIBUTES, attrs);

    // 3. File hard link: passwords.txt -> iNode777 (+ a second link).
    let pw = find(&cat, 20, 2);
    let inode = img.next_cnid();
    let mut irec = cat[pw].clone();
    irec.key = cat_key(16, "iNode777");
    put32(&mut irec.data, 8, inode);
    put32(&mut irec.data, 32 + 12, 2); // bsd.special = link count
    let fl = be16(&irec.data, 2) | 0x20; // kHFSHasLinkChainMask
    put16(&mut irec.data, 2, fl);
    put32(&mut irec.data, 48, 0); // plain Finder type/creator
    put32(&mut irec.data, 52, 0);
    let mut link = cat[pw].clone();
    put32(&mut link.data, 48, u32::from_be_bytes(*b"hlnk"));
    put32(&mut link.data, 52, u32::from_be_bytes(*b"hfs+"));
    put32(&mut link.data, 32 + 12, 777); // bsd.special = iNodeNum
    set_fork(&mut link.data, 88, 0, &[]);
    cat[pw] = link.clone();
    let link2 = img.next_cnid();
    let mut l2 = link.clone();
    l2.key = cat_key(18, "hardlink2");
    put32(&mut l2.data, 8, link2);
    cat.push(irec);
    cat.push(Rec {
        key: cat_key(inode, ""),
        data: thread(4, 16, "iNode777"),
    });
    cat.push(l2);
    cat.push(Rec {
        key: cat_key(link2, ""),
        data: thread(4, 18, "hardlink2"),
    });

    // 4. Directory hard link: .fseventsd -> dir_23.
    let fe = find(&cat, 23, 1);
    let mut folder = cat[fe].clone();
    folder.key = cat_key(17, "dir_23");
    let fl = be16(&folder.data, 2) | 0x20; // kHFSHasLinkChainMask
    put16(&mut folder.data, 2, fl);
    let th = cat
        .iter()
        .position(|r| r.cat() == (23, vec![]))
        .expect("thread of 23");
    cat[th].data = thread(3, 17, "dir_23");
    let mut dlink = cat[pw].clone(); // a file record as template
    put32(&mut dlink.data, 48, u32::from_be_bytes(*b"fdrp"));
    put32(&mut dlink.data, 52, u32::from_be_bytes(*b"MACS"));
    put32(&mut dlink.data, 32 + 12, 23);
    let d1 = img.next_cnid();
    put32(&mut dlink.data, 8, d1);
    dlink.key = cat_key(2, ".fseventsd");
    let d2 = img.next_cnid();
    let mut dlink2 = dlink.clone();
    put32(&mut dlink2.data, 8, d2);
    dlink2.key = cat_key(18, "fsevents_link");
    cat[fe] = folder;
    cat.push(dlink);
    cat.push(Rec {
        key: cat_key(d1, ""),
        data: thread(4, 2, ".fseventsd"),
    });
    cat.push(dlink2);
    cat.push(Rec {
        key: cat_key(d2, ""),
        data: thread(4, 18, "fsevents_link"),
    });
    img.bump_counts(4, 0);
    // Folder valences: private folders +1 each, a_directory +2.
    for (cnid, delta) in [(16u32, 1u32), (17, 1), (18, 2)] {
        let i = find(&cat, cnid, 1);
        let v = be32(&cat[i].data, 4) + delta;
        put32(&mut cat[i].data, 4, v);
    }
    img.write_tree(CATALOG, cat);
    img.d
}

/// Inline attribute key (`HFSPlusAttrKey`).
pub fn attr_key(cnid: u32, name: &str) -> Vec<u8> {
    let u: Vec<u16> = name.encode_utf16().collect();
    let mut k = vec![0u8; 14 + 2 * u.len()];
    put16(&mut k, 0, (12 + 2 * u.len()) as u16);
    put32(&mut k, 4, cnid);
    put16(&mut k, 12, u.len() as u16);
    for (i, c) in u.iter().enumerate() {
        put16(&mut k, 14 + 2 * i, *c);
    }
    k
}

/// Inline attribute data (`HFSPlusAttrData`, kHFSPlusAttrInlineData),
/// padded to an even length as macOS writes it (records are 2-byte aligned
/// in a node; hfsfuse refuses a record at an odd offset).
pub fn inline_attr(value: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 16];
    put32(&mut d, 0, 0x10);
    put32(&mut d, 12, value.len() as u32);
    d.extend_from_slice(value);
    if d.len() % 2 == 1 {
        d.push(0);
    }
    d
}

/// Largest inline attribute value macOS writes with 8 KiB attribute nodes
/// (`kHFSMaxAttrInlineSize`-like bound for this tree).
pub const MAX_INLINE_ATTR: usize = 3802;

/// A compressed file to add: name, `com.apple.decmpfs` value, resource
/// fork (`None`: empty) and extra BSD owner flags.
pub struct NewCompressed<'a> {
    pub name: &'a str,
    pub decmpfs: &'a [u8],
    pub rsrc: Option<&'a [u8]>,
    /// Data fork content (normally empty for a compressed file).
    pub data: &'a [u8],
}

/// Add transparently compressed files (`UF_COMPRESSED`, decmpfs attribute,
/// resource fork in one contiguous extent) to the folder `parent`, laid out
/// as macOS does. Returns their CNIDs.
pub fn add_compressed(img: &mut Img, parent: u32, files: &[NewCompressed]) -> Vec<u32> {
    let bs = img.block_size();
    let mut cat = img.records(CATALOG);
    let mut attrs = img.records(ATTRIBUTES);
    let mut ids = vec![];
    for f in files {
        assert!(
            f.decmpfs.len() <= MAX_INLINE_ATTR,
            "{}: decmpfs too large",
            f.name
        );
        let cnid = img.next_cnid();
        let mut d = vec![0u8; 248];
        put16(&mut d, 0, 2); // kHFSPlusFileRecord
        put16(&mut d, 2, 0x02 | 0x04); // thread exists, has attributes
        put32(&mut d, 8, cnid);
        for o in [12, 16, 20, 24] {
            put32(&mut d, o, 0xD000_0000 + cnid);
        }
        d[32 + 9] = 0x20; // ownerFlags: UF_COMPRESSED
        put16(&mut d, 32 + 10, 0o100644);
        put32(&mut d, 32 + 12, 1); // link count
        let mut fork = |data: &[u8], o: usize| {
            if data.is_empty() {
                return;
            }
            let n = data.len().div_ceil(bs) as u32;
            let b = img.alloc_run(n);
            img.write_at_block(b, data);
            set_fork(&mut d, o, data.len() as u64, &[(b, n)]);
        };
        fork(f.data, 88);
        if let Some(r) = f.rsrc {
            fork(r, 168);
        }
        cat.push(Rec {
            key: cat_key(parent, f.name),
            data: d,
        });
        cat.push(Rec {
            key: cat_key(cnid, ""),
            data: thread(4, parent, f.name),
        });
        attrs.push(Rec {
            key: attr_key(cnid, "com.apple.decmpfs"),
            data: inline_attr(f.decmpfs),
        });
        ids.push(cnid);
    }
    let i = cat
        .iter()
        .position(|r| r.kind() == 1 && r.cnid() == parent)
        .expect("parent folder");
    let v = be32(&cat[i].data, 4) + files.len() as u32;
    put32(&mut cat[i].data, 4, v);
    img.bump_counts(files.len() as u32, 0);
    img.write_tree(CATALOG, cat);
    img.write_tree(ATTRIBUTES, attrs);
    ids
}
