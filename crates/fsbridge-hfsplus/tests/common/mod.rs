//! Shared helpers: walk a reader into a manifest comparable with the one
//! `fsbridge-lab manifest` computes with plain `std::fs` on a mounted tree.
#![allow(dead_code)]

pub mod craft;

use fsbridge_block::{DeviceRef, FileDevice, MemDevice};
use fsbridge_core::{FileType, FilesystemReader, NodeId};
use fsbridge_hfsplus::HfsPlusFs;
use fsbridge_testkit::manifest::{compare, path_key, CompareOptions, Entry, Manifest};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

pub fn open_file(p: &Path) -> HfsPlusFs {
    let dev: DeviceRef = Arc::new(FileDevice::open(p).unwrap());
    HfsPlusFs::open(dev).unwrap()
}

pub fn open_mem(data: Vec<u8>) -> fsbridge_core::Result<HfsPlusFs> {
    let dev: DeviceRef = Arc::new(MemDevice::new(data));
    HfsPlusFs::open(dev)
}

pub fn manifest_of_reader(r: &dyn FilesystemReader) -> Manifest {
    let mut m = Manifest::default();
    let mut groups: HashMap<u64, Vec<String>> = HashMap::new();
    let mut stack: Vec<(Vec<u8>, NodeId)> = vec![(vec![], r.root())];
    while let Some((rel, node)) = stack.pop() {
        for e in r.read_dir(node).expect("read_dir") {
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

/// Bounded walk that must never panic (fuzzing): errors are fine.
pub fn walk_lenient(fs: &dyn FilesystemReader) -> usize {
    let mut stack = vec![(fs.root(), 0)];
    let mut n = 0;
    while let Some((node, depth)) = stack.pop() {
        if depth > 12 || n > 2000 {
            break;
        }
        let _ = fs.metadata(node);
        let _ = fs.xattrs(node);
        if let Ok(es) = fs.read_dir(node) {
            for e in es.into_iter().take(200) {
                n += 1;
                let _ = fs.metadata(e.node);
                let _ = fs.xattrs(e.node);
                let _ = fs.read_link(e.node);
                let mut b = [0u8; 4096];
                let _ = fs.read_at(e.node, 0, &mut b);
                let _ = fs.read_at(e.node, 70_000, &mut b);
                let _ = fs.lookup_in(node, &e.name);
                stack.push((e.node, depth + 1));
            }
        }
    }
    let _ = fs.info();
    n
}

/// Compact fixture format (zero sectors omitted):
/// `b"FSBSPRS1"`, total size (u64 LE), then runs of
/// `(offset u64 LE, len u32 LE, bytes)`.
pub fn sparse_encode(data: &[u8]) -> Vec<u8> {
    let mut out = b"FSBSPRS1".to_vec();
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    let mut i = 0;
    while i < data.len() {
        let end = (i + 512).min(data.len());
        if data[i..end].iter().all(|&b| b == 0) {
            i = end;
            continue;
        }
        let start = i;
        while i < data.len() {
            let end = (i + 512).min(data.len());
            if data[i..end].iter().all(|&b| b == 0) {
                break;
            }
            i = end;
        }
        out.extend_from_slice(&(start as u64).to_le_bytes());
        out.extend_from_slice(&((i - start) as u32).to_le_bytes());
        out.extend_from_slice(&data[start..i]);
    }
    out
}

pub fn sparse_decode(b: &[u8]) -> Vec<u8> {
    assert_eq!(&b[..8], b"FSBSPRS1");
    let size = u64::from_le_bytes(b[8..16].try_into().unwrap()) as usize;
    let mut out = vec![0u8; size];
    let mut i = 16;
    while i < b.len() {
        let off = u64::from_le_bytes(b[i..i + 8].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(b[i + 8..i + 12].try_into().unwrap()) as usize;
        out[off..off + len].copy_from_slice(&b[i + 12..i + 12 + len]);
        i += 12 + len;
    }
    out
}

pub fn fixture_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Load `tests/fixtures/<name>.sparse` into memory.
pub fn fixture(name: &str) -> Vec<u8> {
    sparse_decode(&std::fs::read(fixture_dir().join(format!("{name}.sparse"))).unwrap())
}

pub fn oracle(name: &str) -> Manifest {
    serde_json::from_slice(
        &std::fs::read(fixture_dir().join(format!("{name}.oracle.json"))).unwrap(),
    )
    .unwrap()
}

/// hfsfuse adds synthetic `user.hfsfuse.record.*` attributes: not on-disk data.
pub fn strip_hfsfuse(m: &mut Manifest) {
    for e in m.entries.values_mut() {
        e.xattrs.retain(|k, _| !k.starts_with("user.hfsfuse."));
    }
}

/// Root names TSK lists but macOS (and this reader) hide.
pub const PRIVATE: &[&str] = &["^^^^HFS+ Private Data", ".HFS+ Private Directory Data^"];

/// `fls -a -r -p` listing: path -> (type char, inode). Metadata files,
/// `..` entries and deleted entries are skipped.
pub fn tsk_listing(txt: &str) -> BTreeMap<String, (char, u64)> {
    let mut out = BTreeMap::new();
    let fls = txt.split("=== fls").nth(1).unwrap_or("");
    for l in fls.lines() {
        let Some((head, path)) = l.split_once(":\t") else {
            continue;
        };
        let mut it = head.split_whitespace();
        let ty = it.next().unwrap_or("");
        let rest: Vec<&str> = it.collect();
        if rest.contains(&"*") {
            continue;
        }
        let Some(ino) = rest.last().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if path == ".." || path.ends_with("/..") || path.starts_with('$') {
            continue;
        }
        let t = ty.chars().nth(2).unwrap_or('?');
        out.insert(path.to_string(), (t, ino));
    }
    out
}

pub fn tsk_field<'a>(txt: &'a str, name: &str) -> Option<&'a str> {
    txt.lines().find_map(|l| {
        l.strip_prefix(name)
            .map(|v| v.trim_start_matches(':').trim())
    })
}

/// Our listing in the same shape as TSK's (control characters shown as `^`).
pub fn our_listing(fs: &dyn FilesystemReader) -> BTreeMap<String, (char, u64)> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<(String, NodeId)> = vec![(String::new(), fs.root())];
    while let Some((rel, node)) = stack.pop() {
        for e in fs.read_dir(node).unwrap() {
            let name: String = e
                .name
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_control() { '^' } else { c })
                .collect();
            let p = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let md = fs.metadata(e.node).unwrap();
            let t = match md.file_type {
                FileType::Directory => 'd',
                FileType::Symlink => 'l',
                FileType::Regular => 'r',
                FileType::Fifo => 'p',
                FileType::CharDevice => 'c',
                FileType::BlockDevice => 'b',
                FileType::Socket => 'h',
                FileType::Unknown => '?',
            };
            out.insert(p.clone(), (t, md.file_id.unwrap()));
            if md.is_dir() {
                stack.push((p, e.node));
            }
        }
    }
    out
}

pub fn strict() -> CompareOptions {
    CompareOptions {
        mode: true,
        owner: true,
        mtime_granularity_ns: 1_000_000_000,
        xattrs: true,
        hard_links: true,
        dir_mtime: true,
        ignore: vec![],
    }
}

/// Compare an image with its hfsfuse oracle; returns the number of entries.
pub fn check_hfsfuse(img: &Path, oracle: &Path) -> usize {
    let exp: Manifest = serde_json::from_slice(&std::fs::read(oracle).unwrap()).unwrap();
    check_hfsfuse_reader(&open_file(img), exp, &img.display().to_string())
}

pub fn check_hfsfuse_reader(fs: &dyn FilesystemReader, mut exp: Manifest, what: &str) -> usize {
    let got = manifest_of_reader(fs);
    strip_hfsfuse(&mut exp);
    let d = compare(&exp, &got, &strict());
    assert!(d.is_empty(), "{what} vs hfsfuse: {d:#?}");
    eprintln!(
        "{what}: {} entries identical to hfsfuse (content, size, type, mode, uid/gid, mtime, xattrs, symlink targets)",
        exp.entries.len()
    );
    exp.entries.len()
}

/// Compare an image with TSK's listing (paths, types, CNIDs); `hidden` are
/// root names TSK lists but macOS (and this reader) hide.
pub fn check_tsk(img: &Path, tsk_txt: &Path, hidden: &[&str], exact: bool) -> usize {
    let txt = std::fs::read_to_string(tsk_txt).unwrap();
    check_tsk_reader(
        &open_file(img),
        &txt,
        hidden,
        exact,
        &img.display().to_string(),
    )
}

pub fn check_tsk_reader(
    fs: &dyn FilesystemReader,
    txt: &str,
    hidden: &[&str],
    exact: bool,
    what: &str,
) -> usize {
    let mut exp = tsk_listing(txt);
    exp.retain(|k, _| {
        !hidden
            .iter()
            .any(|h| k == h || k.starts_with(&format!("{h}/")))
    });
    let got = our_listing(fs);
    // On the libisofs hybrid TSK skips whole sub-trees (deeper than ~10
    // levels, and the folders whose catalog nodes it rejects with
    // "nodesize value out of bounds"): there, only what it listed is
    // compared and the rest is reported.
    let partial = !exact;
    let mut diffs = vec![];
    for (k, v) in &exp {
        match got.get(k) {
            None => diffs.push(format!("missing {k}")),
            Some(g) if g != v => diffs.push(format!("{k}: {g:?} != tsk {v:?}")),
            _ => {}
        }
    }
    let extra = got.keys().filter(|k| !exp.contains_key(*k)).count();
    if !partial {
        for k in got.keys() {
            if !exp.contains_key(k) {
                diffs.push(format!("unexpected {k}"));
            }
        }
    }
    assert!(diffs.is_empty(), "{what} vs TSK: {diffs:#?}");
    let info = fs.info();
    assert_eq!(
        info.label.as_deref(),
        tsk_field(txt, "Volume Name"),
        "volume name"
    );
    let tsk_cs = tsk_field(txt, "Case Sensitive") == Some("yes");
    assert_eq!(
        info.features.iter().any(|f| f == "case-sensitive"),
        tsk_cs,
        "case sensitivity"
    );
    eprintln!(
        "{what}: {} entries identical to TSK (path, type, CNID){}; label and case sensitivity match",
        exp.len(),
        if partial {
            format!(
                " [TSK listing incomplete: {extra} of our {} entries not listed by TSK]",
                got.len()
            )
        } else {
            String::new()
        }
    );
    exp.len()
}
