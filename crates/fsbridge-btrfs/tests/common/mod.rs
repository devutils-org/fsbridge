//! Shared helpers for the btrfs tests.
#![allow(dead_code)]

pub mod multidev;

use fsbridge_core::{FileType, FilesystemReader, NodeId, ReaderExt, VPath};
use fsbridge_testkit::manifest::{path_key, Entry, Manifest};
use std::collections::{BTreeMap, HashMap};

/// Walk a reader into a manifest comparable with `manifest::of_dir`.
/// Also checks, for every entry, that the hashed DIR_ITEM lookup agrees
/// with the DIR_INDEX listing and that path resolution works.
pub fn manifest_of_reader(r: &dyn FilesystemReader) -> Manifest {
    let mut m = Manifest::default();
    let mut groups: HashMap<u64, Vec<String>> = HashMap::new();
    let mut stack: Vec<(Vec<u8>, NodeId)> = vec![(vec![], r.root())];
    while let Some((rel, node)) = stack.pop() {
        for e in r.read_dir(node).expect("read_dir") {
            let looked = r.lookup_in(node, &e.name).expect("lookup_in");
            assert_eq!(
                looked.as_ref().map(|l| l.node),
                Some(e.node),
                "lookup {:?}",
                e.name
            );
            let mut p = rel.clone();
            if !p.is_empty() {
                p.push(b'/');
            }
            p.extend_from_slice(e.name.as_bytes());
            let key = path_key(&p);
            let md = r.metadata(e.node).expect("metadata");
            let kind = match md.file_type {
                FileType::Regular => "file",
                FileType::Directory => "dir",
                FileType::Symlink => "symlink",
                _ => "special",
            };
            let blake3 = (md.file_type == FileType::Regular).then(|| {
                let mut h = blake3::Hasher::new();
                let mut buf = vec![0u8; 1 << 20];
                let mut off = 0;
                while off < md.size {
                    let n = r.read_at(e.node, off, &mut buf).expect("read");
                    assert!(n > 0, "short read on {key}");
                    h.update(&buf[..n]);
                    off += n as u64;
                }
                h.finalize().to_hex().to_string()
            });
            let link_target = (md.file_type == FileType::Symlink)
                .then(|| path_key(&r.read_link(e.node).unwrap()));
            let xattrs: BTreeMap<String, String> = r
                .xattrs(e.node)
                .unwrap()
                .into_iter()
                .filter(|x| x.name.starts_with("user."))
                .map(|x| (x.name, x.value.iter().map(|b| format!("{b:02x}")).collect()))
                .collect();
            if md.file_type == FileType::Regular && md.nlink.unwrap_or(1) > 1 {
                groups
                    .entry(md.file_id.unwrap())
                    .or_default()
                    .push(key.clone());
            }
            if let Some(vp) = std::str::from_utf8(&p)
                .ok()
                .and_then(|s| VPath::parse(s).ok())
            {
                assert_eq!(r.resolve(&vp, false).expect("resolve"), e.node);
            }
            m.entries.insert(
                key,
                Entry {
                    kind: kind.into(),
                    size: if md.is_dir() { 0 } else { md.size },
                    mode: md.mode,
                    uid: md.uid,
                    gid: md.gid,
                    mtime: md.mtime.map(|t| (t.secs, t.nanos)),
                    blake3,
                    link_target,
                    xattrs,
                    link_group: None,
                },
            );
            if md.is_dir() {
                stack.push((p, e.node));
            }
        }
    }
    for (_, mut ps) in groups {
        ps.sort();
        let f = ps[0].clone();
        for p in ps {
            m.entries.get_mut(&p).unwrap().link_group = Some(f.clone());
        }
    }
    m
}

/// In-memory device holding only the non-zero 4 KiB blocks of an image
/// (fixtures are stored this way, zlib-compressed).
#[derive(Debug, Clone)]
pub struct SparseDevice {
    pub size: u64,
    pub blocks: BTreeMap<u64, Vec<u8>>,
}

pub const PACK_BLOCK: usize = 4096;

impl SparseDevice {
    pub fn from_image(img: &[u8]) -> Self {
        let mut blocks = BTreeMap::new();
        for (i, b) in img.chunks(PACK_BLOCK).enumerate() {
            if b.iter().any(|&x| x != 0) {
                let mut v = b.to_vec();
                v.resize(PACK_BLOCK, 0);
                blocks.insert(i as u64, v);
            }
        }
        Self {
            size: img.len() as u64,
            blocks,
        }
    }
    /// `[u64 size][u64 count]([u64 index][4096 bytes])*`, zlib-compressed.
    pub fn pack(&self) -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&self.size.to_le_bytes());
        raw.extend_from_slice(&(self.blocks.len() as u64).to_le_bytes());
        for (i, b) in &self.blocks {
            raw.extend_from_slice(&i.to_le_bytes());
            raw.extend_from_slice(b);
        }
        miniz_oxide::deflate::compress_to_vec_zlib(&raw, 10)
    }
    pub fn unpack(z: &[u8]) -> Self {
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(z).expect("fixture inflate");
        let u = |o: usize| u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
        let size = u(0);
        let n = u(8) as usize;
        let mut blocks = BTreeMap::new();
        let mut pos = 16;
        for _ in 0..n {
            let i = u(pos);
            blocks.insert(i, raw[pos + 8..pos + 8 + PACK_BLOCK].to_vec());
            pos += 8 + PACK_BLOCK;
        }
        Self { size, blocks }
    }
}

impl fsbridge_block::BlockDevice for SparseDevice {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        fsbridge_block::check_bounds(offset, buf.len() as u64, self.size)?;
        let bs = PACK_BLOCK as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let (bi, inb) = (pos / bs, (pos % bs) as usize);
            let n = (PACK_BLOCK - inb).min(buf.len() - done);
            match self.blocks.get(&bi) {
                Some(b) => buf[done..done + n].copy_from_slice(&b[inb..inb + n]),
                None => buf[done..done + n].fill(0),
            }
            done += n;
        }
        Ok(())
    }
    fn describe(&self) -> String {
        "sparse btrfs fixture".into()
    }
}
