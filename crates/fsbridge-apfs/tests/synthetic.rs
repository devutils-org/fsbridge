//! Tests on synthetic containers built in memory (`common::synth`): they run
//! without any downloaded fixture. They cover layouts the macOS fixture
//! lacks (hard links, plain `j_drec_key_t` names, multi-level fs trees) and
//! hostile images found in review (shared B-tree children, xattr streams
//! amplified by many records, overflowing block arithmetic).
//!
//! `synthetic_vs_libfsapfs` (docker) checks the same image with libfsapfs,
//! so the builder's reading of the spec is not the only reference.

mod common;

use common::synth::*;
use common::*;
use fsbridge_apfs::{fix_checksum, ApfsFs};
use fsbridge_core::{FileType, FilesystemReader, FsError, ReaderExt, VPath};

fn content(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// A small tree: nested dirs, a multi-block file, a hard link pair, a
/// symlink, xattrs. Plain (non-hashed) directory records.
fn sample() -> Fs {
    sample_with(0)
}

fn sample_with(incompat: u64) -> Fs {
    let mut fs = Fs::new();
    fs.incompat = incompat;
    let docs = fs.dir(2, "docs");
    let deep = fs.dir(docs, "deep");
    let big = fs.file(docs, "big.bin", &content(10_000, 7));
    fs.xattr(big, "user.note", b"hello xattr");
    fs.file(2, "a.txt", b"alpha\n");
    let shared = fs.file(deep, "shared.txt", b"one inode, two names\n");
    fs.hard_link(2, "shared-link.txt", shared);
    fs.symlink(2, "to-big", "docs/big.bin");
    for i in 0..12 {
        fs.file(deep, &format!("f{i:02}"), &content(100 + i, i as u8));
    }
    fs.file(2, "empty", b"");
    fs
}

fn open(img: Vec<u8>) -> ApfsFs {
    ApfsFs::open(mem(img)).expect("open synthetic image")
}

fn path(fs: &ApfsFs, p: &str) -> u64 {
    fs.resolve(&VPath::parse(p).unwrap(), false).unwrap()
}

/// The builder's name hash matches the hashes macOS wrote in the fixture.
#[test]
fn name_hash_matches_macos() {
    for (n, h) in [
        ("a_directory", 0x1f_e6f2),
        ("passwords.txt", 0x16_68a3),
        ("a_link", 0x1c_9b06),
        ("another_file", 0x25_a6a6),
    ] {
        assert_eq!(name_hash(n), h, "{n}");
    }
}

#[test]
fn multi_level_tree_with_hashed_names() {
    let model = sample_with(0x8); // normalization-insensitive: hashed keys
    let fs = open(model.build(3));
    let flat = open(sample().build(1000));
    assert_eq!(walk(&fs), walk(&flat));
}

#[test]
fn multi_level_tree_with_plain_names_and_hard_links() {
    let model = sample();
    let (nodes, _) = layout(model.records(), 3);
    let depth = nodes.iter().map(|n| n.level).max().unwrap();
    assert!(depth >= 3, "tree only {depth} levels deep");
    let fs = open(model.build(3));
    assert_eq!(fs.info().label.as_deref(), Some("synth"));

    let mut root: Vec<String> = fs
        .read_dir(fs.root())
        .unwrap()
        .into_iter()
        .map(|e| e.name.to_string_lossy())
        .collect();
    root.sort();
    assert_eq!(
        root,
        ["a.txt", "docs", "empty", "shared-link.txt", "to-big"]
    );
    assert_eq!(fs.read_dir(path(&fs, "/docs/deep")).unwrap().len(), 13);

    let big = path(&fs, "/docs/big.bin");
    assert_eq!(fs.read_all(big, 1 << 20).unwrap(), content(10_000, 7));
    let mut b = [0u8; 100];
    assert_eq!(fs.read_at(big, 9_950, &mut b).unwrap(), 50);
    assert_eq!(&b[..50], &content(10_000, 7)[9_950..]);
    let x = fs.xattrs(big).unwrap();
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].name, "user.user.note");
    assert_eq!(x[0].value, b"hello xattr");

    // Hard link: both names resolve to the same inode, nlink 2, same bytes.
    let a = path(&fs, "/docs/deep/shared.txt");
    let b2 = path(&fs, "/shared-link.txt");
    assert_eq!(a, b2);
    let md = fs.metadata(a).unwrap();
    assert_eq!(md.nlink, Some(2));
    assert_eq!(md.file_type, FileType::Regular);
    assert_eq!(fs.read_all(b2, 1 << 20).unwrap(), b"one inode, two names\n");

    let l = path(&fs, "/to-big");
    assert_eq!(fs.read_link(l).unwrap(), b"docs/big.bin");
    assert!(fs.xattrs(l).unwrap().is_empty());
    assert_eq!(
        fs.resolve(&VPath::parse("/to-big").unwrap(), true).unwrap(),
        big
    );
    for i in 0..12usize {
        let f = path(&fs, &format!("/docs/deep/f{i:02}"));
        assert_eq!(fs.read_all(f, 1 << 20).unwrap(), content(100 + i, i as u8));
    }
    let e = path(&fs, "/empty");
    assert_eq!(fs.metadata(e).unwrap().size, 0);
    assert!(fs.read_all(e, 16).unwrap().is_empty());
    // Single-node layout of the same records reads identically.
    let flat = open(model.build(1000));
    assert_eq!(walk(&flat), walk(&fs));
}

/// Review finding: a node referenced by several parents (a DAG) multiplied
/// the records returned and the nodes read. It is now rejected.
#[test]
fn shared_btree_children_are_rejected() {
    let mut m = Fs::new();
    for i in 0..10 {
        m.file(2, &format!("{i:02}-{}", "x".repeat(100)), b"z");
    }
    let recs = m.records();
    let is_root_drec = |k: &[u8]| k[..8] == hdr(2, J_DIR_REC)[..];
    let root_ino: Vec<_> = recs.iter().take(1).cloned().collect();
    let drecs: Vec<_> = recs
        .iter()
        .filter(|r| is_root_drec(&r.0))
        .cloned()
        .collect();
    let rest: Vec<_> = recs
        .iter()
        .skip(1)
        .filter(|r| !is_root_drec(&r.0))
        .cloned()
        .collect();
    assert_eq!(1 + drecs.len() + rest.len(), recs.len());
    let ptr = |k: &[u8], oid: u64| (k.to_vec(), oid.to_le_bytes().to_vec());
    let b = NODE_OID_BASE;
    let n = |oid, level, root, entries| NodeSpec {
        oid,
        level,
        root,
        entries,
    };
    let nodes = vec![
        n(b, 0, false, root_ino.clone()),
        n(b + 1, 0, false, drecs.clone()),
        n(b + 2, 0, false, rest.clone()),
        n(b + 3, 1, false, vec![ptr(&root_ino[0].0, b)]),
        // the same leaf twice
        n(
            b + 4,
            1,
            false,
            vec![ptr(&drecs[0].0, b + 1), ptr(&drecs[0].0, b + 1)],
        ),
        n(b + 5, 1, false, vec![ptr(&rest[0].0, b + 2)]),
        // and the same index node twice
        n(
            b + 6,
            2,
            true,
            vec![
                ptr(&root_ino[0].0, b + 3),
                ptr(&drecs[0].0, b + 4),
                ptr(&drecs[0].0, b + 4),
                ptr(&rest[0].0, b + 5),
            ],
        ),
    ];
    let fs = open(assemble(&m, &nodes, b + 6));
    match fs.read_dir(fs.root()) {
        Err(FsError::Corrupt(msg)) => assert!(msg.contains("referenced more than once"), "{msg}"),
        Err(e) => panic!("unexpected error {e}"),
        Ok(v) => panic!("DAG accepted: {} entries for 10 names", v.len()),
    }
}

/// Review finding: many xattr records pointing at one large (hole-only)
/// stream made `xattrs()` allocate size x records. The per-inode total is
/// now capped before allocating.
#[test]
fn xattr_streams_are_capped_per_inode() {
    let mut m = Fs::new();
    let f = m.file(2, "f", b"data");
    let size: u64 = 40 << 20; // under the per-attribute cap, 2 exceed the total
    let mut d = 0x999u64.to_le_bytes().to_vec();
    d.extend_from_slice(&size.to_le_bytes());
    d.extend_from_slice(&[0u8; 32]);
    m.xattr_raw(f, "a", 0x1, &d);
    m.extent(0x999, 0, size, 0);
    let one = open(m.build(64));
    let fnode = path(&one, "/f");
    let x = one.xattrs(fnode).expect("one 40 MiB attribute is fine");
    assert_eq!(x[0].value.len() as u64, size);
    drop(x);
    for i in 0..3 {
        m.xattr_raw(f, &format!("b{i}"), 0x1, &d);
    }
    let fs = open(m.build(64));
    match fs.xattrs(fnode) {
        Err(FsError::Unsupported(msg)) => assert!(msg.contains("limit"), "{msg}"),
        Err(e) => panic!("unexpected error {e}"),
        Ok(v) => panic!("{} attributes materialised", v.len()),
    }
    // The file itself stays readable.
    assert_eq!(fs.read_all(fnode, 16).unwrap(), b"data");
}

/// Review finding: `xp_desc_base * block_size` overflowed (debug panic)
/// with a hostile block count.
#[test]
fn checkpoint_area_address_overflow_does_not_panic() {
    let mut img = sample().build(8);
    img[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
    img[104..108].copy_from_slice(&8u32.to_le_bytes());
    img[112..120].copy_from_slice(&(1u64 << 62).to_le_bytes());
    fix_checksum(&mut img[..BS]);
    let fs = ApfsFs::open(mem(img)).expect("opens with the block-0 superblock");
    assert!(fs.info().warnings.iter().any(|w| w.contains("truncated")));
    assert_eq!(walk(&fs).len(), walk(&open(sample().build(8))).len());
}

/// Review finding: `file_extents` multiplied an on-disk block number
/// without overflow check.
#[test]
fn file_extents_address_overflow_is_an_error() {
    let mut m = Fs::new();
    m.block_count = Some(u64::MAX);
    let f = m.file(2, "f", b"");
    m.extent(f, 0, 4096, 1 << 60);
    let fs = open(m.build(64));
    let node = path(&fs, "/f");
    assert!(matches!(fs.file_extents(node), Err(FsError::Corrupt(_))));
}

/// Mutation fuzz on the multi-level synthetic image (no fixture needed;
/// runs in the test profile, i.e. with overflow checks).
#[test]
fn mutate_synthetic_image() {
    let img = sample().build(3);
    let iters: usize = std::env::var("APFS_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);
    let blocks = img.len() / BS;
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    let mut rnd = |n: usize| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s % n as u64) as usize
    };
    let mut opened = 0;
    for it in 0..iters {
        let mut m = img.clone();
        let mut touched = Vec::new();
        for _ in 0..1 + rnd(6) {
            let blk = rnd(blocks);
            let off = if rnd(2) == 0 { rnd(256) } else { rnd(BS) };
            m[blk * BS + off] = match rnd(3) {
                0 => 0xFF,
                1 => 0,
                _ => m[blk * BS + off] ^ (1 << rnd(8)),
            };
            touched.push(blk);
        }
        if it % 4 != 0 {
            for b in touched {
                fix_checksum(&mut m[b * BS..(b + 1) * BS]);
            }
        }
        let r = std::panic::catch_unwind(|| {
            ApfsFs::open(mem(m)).map(|fs| {
                // Same bounded walk as fuzz.rs, without expect().
                let mut stack = vec![(fs.root(), 0)];
                let mut n = 0;
                while let Some((node, d)) = stack.pop() {
                    if d > 12 || n > 500 {
                        break;
                    }
                    for e in fs.read_dir(node).unwrap_or_default() {
                        n += 1;
                        let _ = fs.xattrs(e.node);
                        let _ = fs.data_ranges(e.node);
                        let _ = fs.file_extents(e.node);
                        let _ = fs.read_link(e.node);
                        let mut b = vec![0u8; 5000];
                        let _ = fs.read_at(e.node, 0, &mut b);
                        if matches!(fs.metadata(e.node), Ok(m) if m.is_dir()) {
                            stack.push((e.node, d + 1));
                        }
                    }
                }
            })
        });
        match r {
            Ok(r) => opened += r.is_ok() as usize,
            Err(_) => panic!("panic on synthetic mutant #{it}"),
        }
    }
    eprintln!("synthetic mutation fuzz: {iters} mutants, {opened} opened, 0 panics");
}

/// Independent check of the synthetic image: libfsapfs must see exactly
/// what we see (identifiers, modes, times, nlink, sizes, sha256, xattrs).
#[test]
#[ignore = "needs docker"]
fn synthetic_vs_libfsapfs() {
    oracle_check("plain names", sample().build(3));
}

#[test]
#[ignore = "needs docker"]
fn synthetic_hashed_vs_libfsapfs() {
    oracle_check("hashed names", sample_with(0x8).build(3));
}

fn oracle_check(what: &str, img: Vec<u8>) {
    let dir = std::env::temp_dir().join(format!(
        "fsbridge-apfs-synth-{}-{}",
        std::process::id(),
        what.replace(' ', "-")
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("synth.apfs");
    std::fs::write(&file, &img).unwrap();
    let fs = open(img);
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/apfs-oracle.sh");
    let out = std::process::Command::new(script)
        .arg(&file)
        .output()
        .expect("run apfs-oracle.sh");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let oracle: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let seen = walk(&fs);
    let (n, fields, diffs) = compare_with_oracle(&seen, &oracle);
    eprintln!(
        "synthetic image ({what}) vs libfsapfs {}: {n} entries, {fields} fields compared, {} differences",
        oracle["libfsapfs_version"],
        diffs.len()
    );
    assert!(diffs.is_empty(), "{diffs:#?}");
    assert_eq!(n, seen.len());
    assert_eq!(
        oracle["entries"]["shared-link.txt"]["nlink"].as_u64(),
        Some(2)
    );
}
