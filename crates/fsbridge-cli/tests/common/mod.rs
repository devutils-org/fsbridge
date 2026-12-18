//! Shared helpers for lab integration tests.
#![allow(dead_code)]

use fsbridge_core::{FileType, FilesystemReader, NodeId, VPath};
use fsbridge_testkit::images::{self, Ext4Variant};
use fsbridge_testkit::manifest::{path_key, Entry, Manifest};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub fn have_e2fsprogs() -> bool {
    std::process::Command::new("mke2fs")
        .arg("-V")
        .output()
        .is_ok()
        && std::process::Command::new("debugfs")
            .arg("-V")
            .output()
            .is_ok()
}

/// Walk a FilesystemReader into a manifest comparable with the std::fs one.
pub fn manifest_of_reader(r: &dyn FilesystemReader, skip_root: &[&[u8]]) -> Manifest {
    let mut m = Manifest::default();
    let mut groups: HashMap<u64, Vec<String>> = HashMap::new();
    let mut stack: Vec<(Vec<u8>, NodeId)> = vec![(vec![], r.root())];
    while let Some((rel, node)) = stack.pop() {
        for e in r.read_dir(node).expect("read_dir") {
            if rel.is_empty() && skip_root.contains(&e.name.as_bytes()) {
                continue;
            }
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

/// Lab fixture: dataset + images, built once per test binary in a temp dir.
pub struct Lab {
    pub dir: tempfile::TempDir,
    pub src: PathBuf,
    pub reference: Manifest,
}

pub fn lab(many: u32, big_mib: u32) -> Lab {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let p = fsbridge_testkit::dataset::Profile {
        many_files: many,
        big_file_mib: big_mib,
        ..Default::default()
    };
    fsbridge_testkit::dataset::generate(&src, &p).unwrap();
    let reference = fsbridge_testkit::manifest::of_dir(&src).unwrap();
    Lab {
        dir,
        src,
        reference,
    }
}

/// Patches applied with `debugfs -w` (image only) to exercise decoding of
/// nanoseconds, post-2038 and pre-1970 dates and foreign ownership.
pub const PATCHES: &[(&str, &str, &str)] = &[
    ("/times/ns.txt", "mtime_extra", "493827156"), // 123456789 ns
    ("/times/y2040.txt", "mtime", "0x83AA7E80"),
    ("/times/y2040.txt", "mtime_extra", "3999999997"), // epoch 1 + 999999999 ns
    ("/times/pre1970.txt", "mtime_extra", "20"),       // 5 ns
    ("/modes/private", "uid", "1234"),
    ("/modes/private", "gid", "5678"),
];

pub fn build_image(lab: &Lab, v: &Ext4Variant) -> PathBuf {
    let img = lab.dir.path().join(format!("{}.img", v.name));
    images::mkfs_ext(&lab.src, &img, 96, v).unwrap();
    for (path, field, val) in PATCHES {
        if v.small_inodes && field.ends_with("_extra") {
            continue;
        }
        let out = std::process::Command::new("debugfs")
            .arg("-w")
            .arg("-R")
            .arg(format!("sif {path} {field} {val}"))
            .arg(&img)
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    img
}

/// What the image should contain given mke2fs's own behaviour (it drops
/// nanoseconds and clamps dates to 2038) plus our debugfs patches.
pub fn expected_for(lab: &Lab, v: &Ext4Variant) -> Manifest {
    let mut m = lab.reference.clone();
    for e in m.entries.values_mut() {
        if let Some((s, _)) = e.mtime {
            e.mtime = Some((s.min(i32::MAX as i64), 0));
        }
    }
    let set = |m: &mut Manifest, k: &str, f: &dyn Fn(&mut Entry)| f(m.entries.get_mut(k).unwrap());
    if !v.small_inodes {
        set(&mut m, "times/ns.txt", &|e| {
            e.mtime = Some((1_700_000_000, 123_456_789))
        });
        set(&mut m, "times/y2040.txt", &|e| {
            e.mtime = Some((2_208_988_800, 999_999_999))
        });
        set(&mut m, "times/pre1970.txt", &|e| {
            e.mtime = Some((-31_536_000, 5))
        });
    } else {
        set(&mut m, "times/y2040.txt", &|e| {
            e.mtime = Some((0x83AA7E80u32 as i32 as i64, 0))
        });
    }
    set(&mut m, "modes/private", &|e| {
        e.uid = Some(1234);
        e.gid = Some(5678);
    });
    m
}

pub fn root_path(p: &Path) -> String {
    p.display().to_string()
}

pub fn vroot() -> VPath {
    VPath::root()
}
