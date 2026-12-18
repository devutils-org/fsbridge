//! Shared helpers: walk a reader into a testkit manifest (same format as
//! `fsbridge-lab manifest`, so it can be compared with an independent one).
#![allow(dead_code)]

use fsbridge_core::{FileType, FilesystemReader, NodeId};
use fsbridge_testkit::manifest::{path_key, Entry, Manifest};
use std::collections::{BTreeMap, HashMap};

/// Walk `r` into a manifest. Errors are returned (not panics) so callers
/// can report them; `xattr_prefixes` selects which xattrs are recorded.
pub fn manifest_of_reader(
    r: &dyn FilesystemReader,
    xattr_prefixes: &[&str],
) -> Result<Manifest, String> {
    let mut m = Manifest::default();
    let mut groups: HashMap<u64, Vec<String>> = HashMap::new();
    let mut stack: Vec<(Vec<u8>, NodeId)> = vec![(vec![], r.root())];
    while let Some((rel, node)) = stack.pop() {
        for e in r
            .read_dir(node)
            .map_err(|e| format!("read_dir {}: {e}", path_key(&rel)))?
        {
            let mut p = rel.clone();
            if !p.is_empty() {
                p.push(b'/');
            }
            p.extend_from_slice(e.name.as_bytes());
            let key = path_key(&p);
            let md = r
                .metadata(e.node)
                .map_err(|x| format!("metadata {key}: {x}"))?;
            if let Some(ft) = e.file_type {
                if ft != md.file_type {
                    return Err(format!(
                        "{key}: dirent type {ft:?} != inode type {:?}",
                        md.file_type
                    ));
                }
            }
            let kind = match md.file_type {
                FileType::Regular => "file",
                FileType::Directory => "dir",
                FileType::Symlink => "symlink",
                _ => "special",
            };
            let blake3 = if md.file_type == FileType::Regular {
                let mut h = blake3::Hasher::new();
                let mut buf = vec![0u8; 1 << 20];
                let mut off = 0;
                while off < md.size {
                    let n = r
                        .read_at(e.node, off, &mut buf)
                        .map_err(|x| format!("read {key}: {x}"))?;
                    if n == 0 {
                        return Err(format!("short read on {key}"));
                    }
                    h.update(&buf[..n]);
                    off += n as u64;
                }
                Some(h.finalize().to_hex().to_string())
            } else {
                None
            };
            let link_target = if md.file_type == FileType::Symlink {
                Some(path_key(
                    &r.read_link(e.node)
                        .map_err(|x| format!("readlink {key}: {x}"))?,
                ))
            } else {
                None
            };
            let xattrs: BTreeMap<String, String> = r
                .xattrs(e.node)
                .map_err(|x| format!("xattrs {key}: {x}"))?
                .into_iter()
                .filter(|x| xattr_prefixes.iter().any(|p| x.name.starts_with(p)))
                .map(|x| (x.name, x.value.iter().map(|b| format!("{b:02x}")).collect()))
                .collect();
            if md.file_type == FileType::Regular && md.nlink.unwrap_or(1) > 1 {
                groups
                    .entry(md.file_id.unwrap())
                    .or_default()
                    .push(key.clone());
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
    Ok(m)
}

pub fn open_image(path: &std::path::Path) -> fsbridge_xfs::XfsFs {
    let dev = fsbridge_block::FileDevice::open(path).expect("open image");
    fsbridge_xfs::XfsFs::open(std::sync::Arc::new(dev)).expect("open xfs")
}
