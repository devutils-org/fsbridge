//! Tests on a small committed image (tests/fixtures/small-lzo.btrfs.zz):
//! mkfs.btrfs 7.3 `--compress lzo -n 4096 --rootdir --shrink`, stored as
//! its non-zero 4 KiB blocks. Regenerate with the lab test
//! (FSBRIDGE_BTRFS_REGEN_FIXTURE=1). Expected content: the source tree's
//! manifest recorded by std::fs when the image was built.

mod common;

use common::SparseDevice;
use fsbridge_block::DeviceRef;
use fsbridge_btrfs::{BtrfsFs, BtrfsOptions, CsumType};
use fsbridge_core::{FileType, FilesystemReader, FsError, NodeId, ReaderExt, VPath};
use fsbridge_testkit::manifest::{compare, CompareOptions, Manifest};
use proptest::prelude::*;
use std::sync::Arc;

const SB: usize = 0x10000;
const NODESIZE: usize = 4096;

fn fixture() -> SparseDevice {
    SparseDevice::unpack(include_bytes!("fixtures/small-lzo.btrfs.zz"))
}

fn expected() -> Manifest {
    let mut m: Manifest =
        serde_json::from_slice(include_bytes!("fixtures/small.source.json")).unwrap();
    // mkfs.btrfs --rootdir stores whole seconds only.
    for e in m.entries.values_mut() {
        if let Some((s, _)) = e.mtime {
            e.mtime = Some((s, 0));
        }
    }
    m
}

fn strict() -> CompareOptions {
    CompareOptions {
        mode: true,
        owner: true,
        mtime_granularity_ns: 1,
        xattrs: true,
        hard_links: true,
        dir_mtime: true,
        ignore: vec![],
    }
}

fn open_dev(d: SparseDevice, opts: BtrfsOptions) -> fsbridge_core::Result<BtrfsFs> {
    let dev: DeviceRef = Arc::new(d);
    BtrfsFs::open_with(dev, opts)
}

fn open(d: SparseDevice) -> BtrfsFs {
    open_dev(d, BtrfsOptions::default()).unwrap()
}

fn node(fs: &BtrfsFs, p: &str) -> NodeId {
    fs.resolve(&VPath::parse(p).unwrap(), false).unwrap()
}

fn get(d: &SparseDevice, off: usize, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    fsbridge_block::BlockDevice::read_at(d, off as u64, &mut v).unwrap();
    v
}

fn put(d: &mut SparseDevice, off: usize, data: &[u8]) {
    for (i, b) in data.iter().enumerate() {
        let p = off + i;
        let blk = d
            .blocks
            .entry((p / common::PACK_BLOCK) as u64)
            .or_insert_with(|| vec![0u8; common::PACK_BLOCK]);
        blk[p % common::PACK_BLOCK] = *b;
    }
}

/// Patch the primary superblock and fix its crc32c.
fn patch_sb(d: &mut SparseDevice, f: impl FnOnce(&mut Vec<u8>)) {
    let mut sb = get(d, SB, 4096);
    f(&mut sb);
    let c = CsumType::Crc32c.compute(&sb[0x20..]);
    sb[..32].copy_from_slice(&c);
    put(d, SB, &sb);
}

/// Offsets of all tree blocks (every copy) on the device.
fn tree_blocks(d: &SparseDevice) -> Vec<usize> {
    let fsid = get(d, SB + 0x20, 16);
    d.blocks
        .iter()
        .filter(|(i, b)| {
            **i as usize * common::PACK_BLOCK != SB
                && b[0x20..0x30] == fsid[..]
                && CsumType::Crc32c.matches(&b[0x20..], &b[..32])
        })
        .map(|(i, _)| *i as usize * common::PACK_BLOCK)
        .collect()
}

#[test]
fn fixture_matches_source_manifest() {
    let fs = open(fixture());
    let info = fs.info();
    assert_eq!(info.filesystem, "btrfs");
    assert!(info.warnings.is_empty(), "{:?}", info.warnings);
    let got = common::manifest_of_reader(&fs);
    let exp = expected();
    let d = compare(&exp, &got, &strict());
    assert!(d.is_empty(), "{d:#?}");
    assert!(exp.entries.len() >= 30);
    assert!(
        got.entries.values().any(|e| e.link_group.is_some()),
        "fixture should contain hard links"
    );
}

#[test]
fn sparse_ranges_and_random_access() {
    let fs = open(fixture());
    let n = node(&fs, "/sparse/mid.bin");
    let md = fs.metadata(n).unwrap();
    assert_eq!(md.size, 1 << 20);
    let ranges = fs.data_ranges(n).unwrap().unwrap();
    let total: u64 = ranges.iter().map(|r| r.1).sum();
    assert!(total <= 8192, "holes not preserved: {ranges:?}");
    assert!(ranges.iter().any(|&(o, l)| o <= 524_288 && 524_288 < o + l));
    let mut b = [0u8; 40];
    assert_eq!(fs.read_at(n, 524_280, &mut b).unwrap(), 40);
    assert_eq!(&b[..8], &[0u8; 8]);
    assert_eq!(&b[8..36], b"data in the middle of a hole");
    let all_hole = node(&fs, "/sparse/all_hole.bin");
    assert_eq!(fs.data_ranges(all_hole).unwrap(), Some(vec![]));
    // Reads past EOF and of directories.
    assert_eq!(fs.read_at(n, 1 << 20, &mut b).unwrap(), 0);
    assert!(matches!(
        fs.read_at(fs.root(), 0, &mut b),
        Err(FsError::IsADirectory(_))
    ));
    // Compressed regular extent: unaligned reads match a whole read.
    let lorem = node(&fs, "/text/lorem.txt");
    let whole = fs.read_all(lorem, 1 << 20).unwrap();
    for (off, len) in [
        (1usize, 7usize),
        (4095, 2),
        (40_000, 15_000),
        (whole.len() - 3, 10),
    ] {
        let mut v = vec![0u8; len];
        let k = fs.read_at(lorem, off as u64, &mut v).unwrap();
        assert_eq!(&v[..k], &whole[off..(off + len).min(whole.len())]);
    }
    let link = node(&fs, "/links/slow_symlink_over_60_bytes");
    assert_eq!(fs.metadata(link).unwrap().file_type, FileType::Symlink);
    assert!(fs.read_link(link).unwrap().ends_with(b"text/hello.txt"));
}

#[test]
fn refuses_multi_device_and_unknown_features() {
    let mut d = fixture();
    patch_sb(&mut d, |s| {
        s[0x88..0x90].copy_from_slice(&2u64.to_le_bytes())
    });
    assert!(
        matches!(open_dev(d, Default::default()), Err(FsError::Unsupported(m)) if m.contains("devices"))
    );

    let mut d = fixture();
    patch_sb(&mut d, |s| {
        let v = u64::from_le_bytes(s[0xBC..0xC4].try_into().unwrap()) | (1 << 13);
        s[0xBC..0xC4].copy_from_slice(&v.to_le_bytes());
    });
    assert!(
        matches!(open_dev(d, Default::default()), Err(FsError::Unsupported(m)) if m.contains("extent_tree_v2"))
    );

    let mut d = fixture();
    patch_sb(&mut d, |s| {
        s[0x38..0x40].copy_from_slice(&(1u64 << 34).to_le_bytes())
    });
    assert!(
        matches!(open_dev(d, Default::default()), Err(FsError::Unsupported(m)) if m.contains("metadump"))
    );

    // RAID0 profile on the system chunk.
    let mut d = fixture();
    patch_sb(&mut d, |s| {
        let t = 0x32B + 17 + 24;
        let v = u64::from_le_bytes(s[t..t + 8].try_into().unwrap()) | (1 << 3);
        s[t..t + 8].copy_from_slice(&v.to_le_bytes());
    });
    assert!(
        matches!(open_dev(d, Default::default()), Err(FsError::Unsupported(m)) if m.contains("RAID0"))
    );

    // Unknown checksum type.
    let mut d = fixture();
    patch_sb(&mut d, |s| s[0xC4] = 9);
    assert!(matches!(
        open_dev(d, Default::default()),
        Err(FsError::Unsupported(_))
    ));

    // Bad superblock checksum: Corrupt (no mirror at 64 MiB in this image? then error).
    let mut d = fixture();
    let mut sb = get(&d, SB, 4096);
    sb[0x100] ^= 1;
    put(&mut d, SB, &sb);
    assert!(
        open_dev(d.clone(), Default::default()).is_err() || {
            // The 64 MiB mirror exists: the fallback must be reported.
            let fs = open(d);
            fs.info().warnings.iter().any(|w| w.contains("superblock"))
        }
    );
}

#[test]
fn encrypted_extent_is_refused() {
    let mut d = fixture();
    let mut patched = 0;
    for off in tree_blocks(&d) {
        let mut b = get(&d, off, NODESIZE);
        if b[0x64] != 0 {
            continue;
        }
        let n = u32::from_le_bytes(b[0x60..0x64].try_into().unwrap()) as usize;
        for i in 0..n {
            let e = 101 + i * 25;
            if b[e + 8] != 108 {
                continue;
            }
            let o = 101 + u32::from_le_bytes(b[e + 17..e + 21].try_into().unwrap()) as usize;
            b[o + 17] = 1; // encryption
            patched += 1;
        }
        let c = CsumType::Crc32c.compute(&b[0x20..]);
        b[..32].copy_from_slice(&c);
        put(&mut d, off, &b);
    }
    assert!(patched > 0);
    let fs = open(d);
    let n = node(&fs, "/text/hello.txt");
    let mut buf = [0u8; 16];
    assert!(
        matches!(fs.read_at(n, 0, &mut buf), Err(FsError::Unsupported(m)) if m.contains("encrypt"))
    );
}

#[test]
fn data_checksums_are_verified() {
    let d = fixture();
    const AT: u64 = 524_288;
    let msg = b"data in the middle of a hole";
    // mid.bin's only data block: a regular, uncompressed extent.
    let (&blk, _) = d
        .blocks
        .iter()
        .find(|(_, b)| b.starts_with(msg))
        .expect("data block");
    let mut bad = d.clone();
    bad.blocks.get_mut(&blk).unwrap()[100] ^= 0xFF;
    let fs = open(bad.clone());
    let n = node(&fs, "/sparse/mid.bin");
    let mut buf = vec![0u8; 4096];
    match fs.read_at(n, AT, &mut buf) {
        Err(FsError::Corrupt(m)) => assert!(m.contains("data checksum"), "{m}"),
        other => panic!("corruption not detected: {other:?}"),
    }
    // Holes of the same file are still readable.
    assert_eq!(fs.read_at(n, 0, &mut buf).unwrap(), 4096);
    // Without verification the (wrong) bytes are returned: verification is
    // what catches it.
    let fs = open_dev(
        bad,
        BtrfsOptions {
            verify_data_checksums: false,
            ..Default::default()
        },
    )
    .unwrap();
    let n = node(&fs, "/sparse/mid.bin");
    assert_eq!(fs.read_at(n, AT, &mut buf).unwrap(), 4096);
    assert!(buf.starts_with(msg));
    assert_eq!(buf[100], 0xFF);
}

#[test]
fn dup_metadata_copy_is_used_when_the_first_is_corrupt() {
    let d = fixture();
    let blocks = tree_blocks(&d);
    // DUP: pairs of identical blocks; damage the first copy of each pair.
    let mut bad = d.clone();
    let mut damaged = 0;
    for (i, &a) in blocks.iter().enumerate() {
        let ba = get(&d, a, NODESIZE);
        if blocks[i + 1..].iter().any(|&b| get(&d, b, NODESIZE) == ba) {
            let mut x = ba.clone();
            x[200] ^= 0x55;
            put(&mut bad, a, &x);
            damaged += 1;
        }
    }
    assert!(damaged >= 3, "fixture should have DUP metadata ({damaged})");
    let fs = open(bad);
    let d = compare(&expected(), &common::manifest_of_reader(&fs), &strict());
    assert!(d.is_empty(), "{d:#?}");
}

static OPENED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Bounded walk used by the mutation fuzzer: must never panic.
fn walk(fs: &BtrfsFs) {
    let mut stack = vec![(fs.root(), 0usize)];
    let mut seen = 0usize;
    while let Some((n, depth)) = stack.pop() {
        let Ok(entries) = fs.read_dir(n) else {
            continue;
        };
        for e in entries {
            seen += 1;
            if seen > 500 {
                return;
            }
            let _ = fs.lookup_in(n, &e.name);
            let Ok(md) = fs.metadata(e.node) else {
                continue;
            };
            let _ = fs.xattrs(e.node);
            let _ = fs.data_ranges(e.node);
            match md.file_type {
                FileType::Directory if depth < 16 => stack.push((e.node, depth + 1)),
                FileType::Symlink => {
                    let _ = fs.read_link(e.node);
                }
                FileType::Regular => {
                    let mut b = vec![0u8; 65536];
                    let mut off = 0u64;
                    while off < md.size.min(1 << 20) {
                        match fs.read_at(e.node, off, &mut b) {
                            Ok(0) | Err(_) => break,
                            Ok(k) => off += k as u64,
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn fuzz_cases() -> u32 {
    std::env::var("BTRFS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(fuzz_cases()))]
    /// Mutation fuzzing of the real image: flip bytes in metadata/data
    /// blocks (checksums off, so mutations reach the parsers), open, walk.
    #[test]
    fn mutated_fixture_never_panics(
        muts in proptest::collection::vec((any::<prop::sample::Index>(), 0usize..4096, 1u8..=255), 1..12),
        verify in any::<bool>(),
    ) {
        let mut d = fixture();
        let keys: Vec<u64> = d.blocks.keys().copied().collect();
        for (idx, off, x) in muts {
            let k = keys[idx.index(keys.len())];
            d.blocks.get_mut(&k).unwrap()[off] ^= x;
        }
        let opts = BtrfsOptions {
            verify_checksums: verify,
            verify_data_checksums: verify,
            subvolume: None,
            cache_pages: 64,
        };
        if let Ok(fs) = open_dev(d, opts) {
            let _ = fs.info();
            walk(&fs);
            OPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if std::env::var_os("BTRFS_FUZZ_STATS").is_some() {
            eprintln!("opened: {}", OPENED.load(std::sync::atomic::Ordering::Relaxed));
        }
    }
}
