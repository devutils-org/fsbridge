//! Edge cases built by editing the crafted dfvfs volume (see
//! tests/common/craft.rs): amplified extended attributes, directory hard
//! links seen through several paths (and a cycle), and names that the
//! `/`→`:` / NUL→U+2400 mapping would make collide.

#[path = "common/mod.rs"]
mod common;

use common::craft::{self, cat_key, thread, Img, Rec, ATTRIBUTES, CATALOG};
use common::*;
use fsbridge_core::{FileType, FilesystemReader, FsError, FsName, NodeId, ReaderExt, VPath};
use std::collections::HashSet;

fn path(fs: &dyn FilesystemReader, p: &str) -> fsbridge_core::Result<u64> {
    fs.resolve(&VPath::parse(p).unwrap(), false)
}

fn crafted() -> Img {
    Img::new(craft::craft_dfvfs(fixture("dfvfs-hfsplus.raw")))
}

fn attr_key(cnid: u32, name: &str) -> Vec<u8> {
    let u: Vec<u16> = name.encode_utf16().collect();
    let mut k = vec![0u8; 14 + 2 * u.len()];
    k[0..2].copy_from_slice(&((12 + 2 * u.len()) as u16).to_be_bytes());
    k[4..8].copy_from_slice(&cnid.to_be_bytes());
    k[12..14].copy_from_slice(&(u.len() as u16).to_be_bytes());
    for (i, c) in u.iter().enumerate() {
        k[14 + 2 * i..16 + 2 * i].copy_from_slice(&c.to_be_bytes());
    }
    k
}

fn inline_attr(value: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 16];
    d[0..4].copy_from_slice(&0x10u32.to_be_bytes());
    d[12..16].copy_from_slice(&(value.len() as u32).to_be_bytes());
    d.extend_from_slice(value);
    d
}

fn attr_name(r: &Rec) -> String {
    let n = usize::from(u16::from_be_bytes([r.key[12], r.key[13]]));
    let u: Vec<u16> = (0..n)
        .map(|i| u16::from_be_bytes([r.key[14 + 2 * i], r.key[15 + 2 * i]]))
        .collect();
    String::from_utf16(&u).unwrap()
}

/// The fork-data attribute `com.example.fork` of CNID 19 in the crafted image.
fn fork_attr(attrs: &[Rec]) -> Rec {
    attrs
        .iter()
        .find(|r| attr_name(r) == "com.example.fork")
        .unwrap()
        .clone()
}

/// Many attribute records pointing at the same blocks must not multiply
/// the memory returned (the reviewer's probe: 42 entries, 246 021 bytes
/// from 8 KiB on disk).
#[test]
fn attributes_sharing_blocks_are_corrupt() {
    let mut img = crafted();
    let mut attrs = img.records(ATTRIBUTES);
    let f = fork_attr(&attrs);
    for i in 0..40 {
        attrs.push(Rec {
            key: attr_key(19, &format!("dup{i:02}")),
            data: f.data.clone(),
        });
    }
    img.write_tree(ATTRIBUTES, attrs);
    let fs = open_mem(img.d).unwrap();
    let e = fs.xattrs(19).unwrap_err();
    assert!(matches!(e, FsError::Corrupt(_)), "{e}");
    assert!(e.to_string().contains("share"), "{e}");
}

/// The total returned by one xattrs() call is capped.
#[test]
fn xattr_total_budget() {
    let img = crafted();
    let mut fs = open_mem(img.d).unwrap();
    assert_eq!(fs.xattrs(19).unwrap().len(), 2);
    fs.set_xattr_budget(5000);
    let e = fs.xattrs(19).unwrap_err();
    assert!(matches!(e, FsError::Unsupported(_)), "{e}");
    fs.set_xattr_budget(6000 + 64);
    assert_eq!(fs.xattrs(19).unwrap().len(), 2);
}

/// A compressed file only reads its com.apple.decmpfs attribute: a huge
/// unrelated attribute does not make metadata() fail, and the decmpfs
/// header gives the size.
#[test]
fn decmpfs_reads_only_its_attribute() {
    let mut img = crafted();
    let mut attrs = img.records(ATTRIBUTES);
    let mut big = fork_attr(&attrs);
    big.key = attr_key(19, "com.example.huge");
    big.data[8..16].copy_from_slice(&(1u64 << 30).to_be_bytes());
    attrs.push(big);
    let mut hdr = b"fpmc".to_vec();
    hdr.extend_from_slice(&3u32.to_le_bytes());
    hdr.extend_from_slice(&12345u64.to_le_bytes());
    hdr.extend_from_slice(b"payload");
    attrs.push(Rec {
        key: attr_key(19, "com.apple.decmpfs"),
        data: inline_attr(&hdr),
    });
    img.write_tree(ATTRIBUTES, attrs);
    let mut cat = img.records(CATALOG);
    let i = cat
        .iter()
        .position(|r| r.kind() == 2 && r.cnid() == 19)
        .unwrap();
    cat[i].data[32 + 9] |= 0x20; // bsd.ownerFlags |= UF_COMPRESSED
    img.write_tree(CATALOG, cat.clone());
    let fs = open_mem(img.d.clone()).unwrap();
    assert_eq!(fs.metadata(19).unwrap().size, 12345);
    // The data fork of this file is not empty: ambiguous, refused.
    let e = fs.read_at(19, 0, &mut [0u8; 8]).unwrap_err();
    assert!(
        matches!(&e, FsError::Unsupported(m) if m.contains("data fork is not empty")),
        "{e}"
    );
    // xattrs() still refuses the oversized attribute, loudly.
    assert!(matches!(fs.xattrs(19), Err(FsError::Unsupported(_))));
    // With an empty data fork, the bogus zlib payload is reported corrupt.
    cat[i].data[88..168].fill(0);
    img.write_tree(CATALOG, cat);
    let fs = open_mem(img.d).unwrap();
    let e = fs.read_at(19, 0, &mut [0u8; 8]).unwrap_err();
    assert!(
        matches!(&e, FsError::Corrupt(m) if m.contains("zlib")),
        "{e}"
    );
}

/// Directory walk with a global "visited directory node" set, like the
/// transfer planner: returns (directories visited, repeated directory nodes).
fn walk_like_planner(fs: &dyn FilesystemReader) -> (usize, Vec<String>) {
    let mut visited: HashSet<NodeId> = HashSet::new();
    let mut repeats = vec![];
    let mut stack = vec![(String::new(), fs.root(), 0usize)];
    while let Some((p, node, depth)) = stack.pop() {
        if !visited.insert(node) {
            repeats.push(p);
            continue;
        }
        assert!(depth < 64, "walk does not terminate: {p}");
        for e in fs.read_dir(node).unwrap() {
            let md = fs.metadata(e.node).unwrap();
            if md.file_type == FileType::Directory {
                let name = String::from_utf8_lossy(e.name.as_bytes()).into_owned();
                stack.push((format!("{p}/{name}"), e.node, depth + 1));
            }
        }
    }
    (visited.len(), repeats)
}

/// Two links to one directory are two directories for a walker keyed on
/// node ids (no false "cycle"), with the same file id and content.
#[test]
fn directory_hard_links_are_distinct_nodes() {
    let fs = open_mem(crafted().d).unwrap();
    let a = path(&fs, "/.fseventsd").unwrap();
    let b = path(&fs, "/a_directory/fsevents_link").unwrap();
    assert_ne!(a, b);
    for n in [a, b] {
        let md = fs.metadata(n).unwrap();
        assert_eq!(md.file_type, FileType::Directory);
        assert_eq!(md.file_id, Some(23));
        assert_eq!(fs.read_dir(n).unwrap().len(), 3);
    }
    let (dirs, repeats) = walk_like_planner(&fs);
    assert!(repeats.is_empty(), "{repeats:?}");
    assert_eq!(dirs, 4); // root, a_directory, two views of dir_23
}

/// A directory hard link to its own target folder (a real cycle) is still
/// seen as a repeated node, so a walker terminates and reports it.
#[test]
fn directory_link_cycle_is_reported() {
    let mut img = crafted();
    let mut cat = img.records(CATALOG);
    let tmpl = cat
        .iter()
        .find(|r| r.kind() == 2 && r.cat() == (2, ".fseventsd".encode_utf16().collect()))
        .unwrap()
        .clone();
    let id = img.next_cnid();
    let mut l = tmpl.clone();
    l.key = cat_key(23, "loop");
    l.data[8..12].copy_from_slice(&id.to_be_bytes());
    cat.push(l);
    cat.push(Rec {
        key: cat_key(id, ""),
        data: thread(4, 23, "loop"),
    });
    img.write_tree(CATALOG, cat);
    let fs = open_mem(img.d).unwrap();
    let (_, repeats) = walk_like_planner(&fs);
    assert!(!repeats.is_empty());
    assert!(repeats.iter().all(|p| p.ends_with("/loop")), "{repeats:?}");
}

/// Add a copy of file CNID 21 named `name` in `a_directory` (CNID 18).
fn add_file(img: &mut Img, cat: &mut Vec<Rec>, name: &str) -> u32 {
    let tmpl = cat
        .iter()
        .find(|r| r.kind() == 2 && r.cnid() == 21)
        .unwrap()
        .clone();
    let id = img.next_cnid();
    let mut r = tmpl;
    r.key = cat_key(18, name);
    r.data[8..12].copy_from_slice(&id.to_be_bytes());
    // Empty data fork: the copy must not share blocks.
    r.data[88..168].fill(0);
    cat.push(r);
    cat.push(Rec {
        key: cat_key(id, ""),
        data: thread(4, 18, name),
    });
    id
}

/// `a/b` and `a:b` on disk would both be listed as `a:b`: refused rather
/// than one silently hiding the other. A lone on-disk `:` stays reachable.
#[test]
fn colliding_names_are_refused() {
    let mut img = crafted();
    let mut cat = img.records(CATALOG);
    add_file(&mut img, &mut cat, "x/y");
    add_file(&mut img, &mut cat, "x:y");
    let lone = add_file(&mut img, &mut cat, "only:colon");
    img.write_tree(CATALOG, cat);
    let fs = open_mem(img.d).unwrap();
    let dir = path(&fs, "/a_directory").unwrap();
    let e = fs.read_dir(dir).unwrap_err();
    assert!(matches!(e, FsError::Unsupported(_)), "{e}");
    assert!(e.to_string().contains("x:y"), "{e}");
    let e = fs
        .lookup_in(dir, &FsName::new(b"x:y".to_vec()).unwrap())
        .unwrap_err();
    assert!(matches!(e, FsError::Unsupported(_)), "{e}");
    let hit = fs
        .lookup_in(dir, &FsName::new(b"only:colon".to_vec()).unwrap())
        .unwrap()
        .expect("on-disk ':' name must be reachable");
    assert_eq!(hit.node, u64::from(lone));
}

/// On-disk attributes `foo` and `user.foo` stay distinct.
#[test]
fn colliding_xattr_names_stay_distinct() {
    let mut img = crafted();
    let mut attrs = img.records(ATTRIBUTES);
    for (n, v) in [("dup", b"1"), ("user.dup", b"2"), ("user.solo", b"3")] {
        attrs.push(Rec {
            key: attr_key(19, n),
            data: inline_attr(v),
        });
    }
    img.write_tree(ATTRIBUTES, attrs);
    let fs = open_mem(img.d).unwrap();
    let x = fs.xattrs(19).unwrap();
    let get = |n: &str| x.iter().find(|x| x.name == n).map(|x| x.value.clone());
    assert_eq!(get("user.dup"), Some(b"1".to_vec()));
    assert_eq!(get("user.user.dup"), Some(b"2".to_vec()));
    assert_eq!(get("user.solo"), Some(b"3".to_vec()));
    let names: HashSet<_> = x.iter().map(|x| &x.name).collect();
    assert_eq!(names.len(), x.len());
}
