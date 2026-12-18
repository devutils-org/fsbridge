//! Multi-device volumes on small committed fixtures (tests/fixtures/multidev):
//! RAID1 data+metadata over 2 devices and RAID10 data / RAID1 metadata over
//! 4 devices, populated through the Linux kernel driver (a subvolume, a
//! read-only snapshot of it, a file crossing many 64 KiB stripes), with
//! what the kernel showed when mounted read-only (top level and each
//! subvolume alone) and `btrfs subvolume list`. Regenerate with the lab
//! test lab_btrfs_multidev (FSBRIDGE_BTRFS_REGEN_FIXTURE=1).

mod common;

use common::multidev::{check_list, strict};
use common::SparseDevice;
use fsbridge_block::DeviceRef;
use fsbridge_btrfs::{BtrfsFs, BtrfsOptions};
use fsbridge_core::{FilesystemReader, FsError, ReaderExt, VPath};
use fsbridge_testkit::manifest::{compare, Manifest};
use std::sync::Arc;

macro_rules! fx {
    ($f:literal) => {
        include_bytes!(concat!("fixtures/multidev/", $f))
    };
}

fn raid1() -> Vec<SparseDevice> {
    [fx!("tiny-raid1.1.zz").as_slice(), fx!("tiny-raid1.2.zz")]
        .iter()
        .map(|z| SparseDevice::unpack(z))
        .collect()
}

fn raid10() -> Vec<SparseDevice> {
    [
        fx!("tiny-raid10.1.zz").as_slice(),
        fx!("tiny-raid10.2.zz"),
        fx!("tiny-raid10.3.zz"),
        fx!("tiny-raid10.4.zz"),
    ]
    .iter()
    .map(|z| SparseDevice::unpack(z))
    .collect()
}

fn manifest(b: &[u8]) -> Manifest {
    serde_json::from_slice(b).unwrap()
}

fn open(devs: &[SparseDevice], opts: BtrfsOptions) -> fsbridge_core::Result<BtrfsFs> {
    BtrfsFs::open_devices(
        devs.iter()
            .map(|d| Arc::new(d.clone()) as DeviceRef)
            .collect(),
        opts,
    )
}

fn check(fs: &BtrfsFs, exp: &Manifest) {
    let got = common::manifest_of_reader(fs);
    let d = compare(exp, &got, &strict());
    assert!(d.is_empty(), "{d:#?}");
    assert!(!exp.entries.is_empty());
}

fn seq(fs: &BtrfsFs) -> Vec<u8> {
    let n = fs
        .resolve(&VPath::parse("/seq.txt").unwrap(), false)
        .unwrap();
    fs.read_all(n, 8 << 20).unwrap()
}

fn expected_seq() -> Vec<u8> {
    (1..=60_000)
        .flat_map(|i| format!("{i}\n").into_bytes())
        .collect()
}

/// Damage every 4 KiB block of `d` holding one of the sectors of `data`.
fn damage(d: &mut SparseDevice, data: &[u8]) -> usize {
    let secs: std::collections::HashSet<&[u8]> =
        data.chunks(4096).filter(|c| c.len() == 4096).collect();
    let mut n = 0;
    for b in d.blocks.values_mut() {
        if secs.contains(b.as_slice()) {
            b[7] ^= 0xFF;
            n += 1;
        }
    }
    n
}

#[test]
fn raid1_and_raid10_match_the_kernel() {
    for (devs, top, all, ro, svs, profile) in [
        (
            raid1(),
            manifest(fx!("tiny-raid1.top.json")),
            include_str!("fixtures/multidev/tiny-raid1.subvols.txt"),
            include_str!("fixtures/multidev/tiny-raid1.subvols-ro.txt"),
            [
                (256u64, manifest(fx!("tiny-raid1.sv-256.json"))),
                (257, manifest(fx!("tiny-raid1.sv-257.json"))),
            ],
            "profile_raid1",
        ),
        (
            raid10(),
            manifest(fx!("tiny-raid10.top.json")),
            include_str!("fixtures/multidev/tiny-raid10.subvols.txt"),
            include_str!("fixtures/multidev/tiny-raid10.subvols-ro.txt"),
            [
                (256u64, manifest(fx!("tiny-raid10.sv-256.json"))),
                (257, manifest(fx!("tiny-raid10.sv-257.json"))),
            ],
            "profile_raid10",
        ),
    ] {
        let mut rev = devs.clone();
        rev.reverse();
        let fs = open(&rev, BtrfsOptions::default()).unwrap();
        let info = fs.info();
        assert!(info.warnings.is_empty(), "{:?}", info.warnings);
        assert!(
            info.features.iter().any(|f| f == profile),
            "{:?}",
            info.features
        );
        check(&fs, &top);
        assert_eq!(seq(&fs), expected_seq());
        assert_eq!(check_list(&fs, all, ro), 2);
        for (id, exp) in &svs {
            let path = common::multidev::parse_list(all)
                .into_iter()
                .find(|s| s.id == *id)
                .unwrap()
                .path;
            for opts in [
                BtrfsOptions {
                    subvolume: Some(*id),
                    ..Default::default()
                },
                BtrfsOptions {
                    subvolume_path: Some(path.clone()),
                    ..Default::default()
                },
                BtrfsOptions {
                    subvolume_path: Some(format!("//{path}/")),
                    ..Default::default()
                },
            ] {
                let fs = open(&devs, opts).unwrap();
                assert_eq!(fs.root_subvolume_id(), *id);
                check(&fs, exp);
            }
        }
        // `/` and `` are the top level.
        for p in ["/", ""] {
            let fs = open(
                &devs,
                BtrfsOptions {
                    subvolume_path: Some(p.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(fs.root_subvolume_id(), 5);
        }
        for bad in ["nope", "sv/..", "../sv"] {
            assert!(open(
                &devs,
                BtrfsOptions {
                    subvolume_path: Some(bad.into()),
                    ..Default::default()
                },
            )
            .is_err());
        }
    }
}

#[test]
fn degraded_volumes_read_the_remaining_copies() {
    let top = manifest(fx!("tiny-raid1.top.json"));
    for keep in [0, 1] {
        let devs = vec![raid1()[keep].clone()];
        let fs = open(&devs, BtrfsOptions::default()).unwrap();
        assert!(fs.info().warnings.iter().any(|w| w.contains("degraded")));
        assert_eq!(fs.devices().len(), 2);
        assert_eq!(
            fs.devices().iter().filter(|d| d.source.is_none()).count(),
            1
        );
        check(&fs, &top);
    }
    let top10 = manifest(fx!("tiny-raid10.top.json"));
    let mut refused = 0;
    let mut accepted = 0;
    for drop in [[0usize, 1], [0, 2], [0, 3], [1, 2], [1, 3], [2, 3]] {
        let devs: Vec<SparseDevice> = raid10()
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !drop.contains(i))
            .map(|(_, d)| d)
            .collect();
        match open(&devs, BtrfsOptions::default()) {
            Ok(fs) => {
                check(&fs, &top10);
                // One copy of each stripe group left, on different members
                // for the two groups: unverified reads (NODATASUM files take
                // this path too) must also pick the copy piece by piece.
                let unverified = BtrfsOptions {
                    verify_data_checksums: false,
                    ..Default::default()
                };
                check(&open(&devs, unverified).unwrap(), &top10);
                accepted += 1;
            }
            Err(FsError::NotFound(m)) => {
                assert!(
                    m.contains("missing") && m.contains("no complete copy"),
                    "{m}"
                );
                refused += 1;
            }
            Err(e) => panic!("{e}"),
        }
    }
    // Two members of the same RAID10 mirror pair cannot both be missing;
    // one member of each pair can.
    assert!(refused > 0 && accepted > 0, "{refused} {accepted}");
    for drop in 0..4 {
        let devs: Vec<SparseDevice> = raid10()
            .into_iter()
            .enumerate()
            .filter(|(i, _)| *i != drop)
            .map(|(_, d)| d)
            .collect();
        check(&open(&devs, BtrfsOptions::default()).unwrap(), &top10);
        // Unverified reads (NODATASUM files take this path too) also go
        // around the missing member, piece by piece across stripes.
        let unverified = BtrfsOptions {
            verify_data_checksums: false,
            ..Default::default()
        };
        check(&open(&devs, unverified).unwrap(), &top10);
    }
}

#[test]
fn damaged_copies_fall_back_to_the_mirror() {
    let want = expected_seq();
    for (name, devs) in [("raid1", raid1()), ("raid10", raid10())] {
        let mut fell_back = 0;
        for m in 0..devs.len() {
            let mut d = devs.clone();
            let hits = damage(&mut d[m], &want);
            assert!(hits > 0, "{name}: no data block on member {m}");
            let fs = open(&d, BtrfsOptions::default()).unwrap();
            assert_eq!(seq(&fs), want, "{name}: member {m} damaged ({hits} blocks)");
            if fs
                .info()
                .warnings
                .iter()
                .any(|w| w.contains("another copy"))
            {
                fell_back += 1;
            }
        }
        // The first copy of each block lives on some members: damaging
        // those forces the fallback (half of the members here).
        assert_eq!(fell_back, devs.len() / 2, "{name}");
        // Every copy damaged: explicit corruption error.
        let mut d = devs.clone();
        for x in d.iter_mut() {
            damage(x, &want);
        }
        let fs = open(&d, BtrfsOptions::default()).unwrap();
        let n = fs
            .resolve(&VPath::parse("/seq.txt").unwrap(), false)
            .unwrap();
        let e = fs.read_all(n, 8 << 20).unwrap_err();
        assert!(
            matches!(&e, FsError::Corrupt(m) if m.contains("all 2 copies failed") && m.contains("checksum mismatch")),
            "{name}: {e}"
        );
        // Unverified, the damage shows: it really is what gets read.
        let fs = open(
            &d,
            BtrfsOptions {
                verify_data_checksums: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(seq(&fs), want);
    }
    // Copies damaged in different sectors: repaired sector by sector.
    let mut d = raid1();
    let secs: Vec<&[u8]> = want.chunks(4096).collect();
    let even: Vec<u8> = secs.iter().step_by(2).flat_map(|s| s.to_vec()).collect();
    let odd: Vec<u8> = secs
        .iter()
        .skip(1)
        .step_by(2)
        .flat_map(|s| s.to_vec())
        .collect();
    assert!(damage(&mut d[0], &even) > 0);
    assert!(damage(&mut d[1], &odd) > 0);
    assert_eq!(seq(&open(&d, BtrfsOptions::default()).unwrap()), want);
}

#[test]
fn metadata_mirror_is_used_when_one_copy_is_bad() {
    let top = manifest(fx!("tiny-raid1.top.json"));
    let mut d = raid1();
    let sb = d[0].blocks[&16].clone();
    let fsid = sb[0x20..0x30].to_vec();
    let mut n = 0;
    for (&i, b) in d[0].blocks.iter_mut() {
        // Tree blocks (nodesize 4096) of this filesystem, superblocks aside.
        if i != 16 && i != 16384 && b[0x20..0x30] == fsid[..] {
            b[300] ^= 0xFF;
            n += 1;
        }
    }
    assert!(n > 5, "{n}");
    let fs = open(&d, BtrfsOptions::default()).unwrap();
    check(&fs, &top);
    assert!(fs
        .info()
        .warnings
        .iter()
        .any(|w| w.contains("another copy")));
}

#[test]
fn foreign_repeated_and_stale_members_are_handled() {
    let a = raid1();
    let b = raid10();
    let e = open(&[a[0].clone(), b[0].clone()], BtrfsOptions::default()).unwrap_err();
    assert!(
        matches!(&e, FsError::InvalidPath(m) if m.contains("another filesystem")),
        "{e}"
    );
    let e = open(&[a[0].clone(), a[0].clone()], BtrfsOptions::default()).unwrap_err();
    assert!(
        matches!(&e, FsError::InvalidPath(m) if m.contains("given twice")),
        "{e}"
    );
    let e = open(
        &a,
        BtrfsOptions {
            subvolume: Some(5),
            subvolume_path: Some("/".into()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(e, FsError::InvalidPath(_)));
    // A member whose superblock is one generation behind is left out (as
    // stale) rather than mixed in; the volume reads from the other copy.
    let mut s = a.clone();
    let blk = s[1].blocks.get_mut(&16).unwrap();
    let g = u64::from_le_bytes(blk[0x48..0x50].try_into().unwrap()) - 1;
    blk[0x48..0x50].copy_from_slice(&g.to_le_bytes());
    let c = fsbridge_btrfs::CsumType::Crc32c.compute(&blk[0x20..]);
    blk[..32].copy_from_slice(&c);
    let fs = open(&s, BtrfsOptions::default()).unwrap();
    let w = fs.info().warnings;
    assert!(w.iter().any(|w| w.contains("stale")), "{w:?}");
    assert!(w.iter().any(|w| w.contains("degraded")), "{w:?}");
    check(&fs, &manifest(fx!("tiny-raid1.top.json")));
    // The device uuid recorded for a devid must match.
    let mut u = a.clone();
    let blk = u[1].blocks.get_mut(&16).unwrap();
    blk[0xC9 + 66] ^= 1;
    let c = fsbridge_btrfs::CsumType::Crc32c.compute(&blk[0x20..]);
    blk[..32].copy_from_slice(&c);
    let e = open(&u, BtrfsOptions::default()).unwrap_err();
    assert!(
        matches!(&e, FsError::InvalidPath(m) if m.contains("uuid")),
        "{e}"
    );
}

fn walk(fs: &BtrfsFs) {
    use fsbridge_core::FileType;
    let mut stack = vec![(fs.root(), 0usize)];
    let mut seen = 0usize;
    while let Some((n, depth)) = stack.pop() {
        let Ok(entries) = fs.read_dir(n) else {
            continue;
        };
        for e in entries {
            seen += 1;
            if seen > 300 {
                return;
            }
            let _ = fs.lookup_in(n, &e.name);
            let Ok(md) = fs.metadata(e.node) else {
                continue;
            };
            let _ = fs.xattrs(e.node);
            match md.file_type {
                FileType::Directory if depth < 8 => stack.push((e.node, depth + 1)),
                FileType::Regular => {
                    let _ = fs.read_all(e.node, 1 << 20);
                }
                _ => {}
            }
        }
    }
    let _ = fs.subvolume_list();
}

use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Mutated (and checksum-resealed) superblocks and tree blocks of the
    /// RAID10 members: chunk geometry, device items and back references
    /// are hostile input; never a panic.
    #[test]
    fn mutated_members_never_panic(
        muts in proptest::collection::vec((0usize..4, any::<prop::sample::Index>(), 0usize..4096, 1u8..=255), 1..10),
        verify in any::<bool>(),
    ) {
        let mut devs = raid10();
        let fsid = devs[0].blocks[&16][0x20..0x30].to_vec();
        for (m, idx, off, x) in muts {
            let keys: Vec<u64> = devs[m]
                .blocks
                .iter()
                .filter(|(_, b)| b[0x20..0x30] == fsid[..])
                .map(|(&k, _)| k)
                .collect();
            let k = keys[idx.index(keys.len())];
            let b = devs[m].blocks.get_mut(&k).unwrap();
            b[off.max(0x20)] ^= x;
            let c = fsbridge_btrfs::CsumType::Crc32c.compute(&b[0x20..]);
            b[..32].copy_from_slice(&c);
        }
        let opts = BtrfsOptions {
            verify_checksums: verify,
            verify_data_checksums: verify,
            cache_pages: 64,
            ..Default::default()
        };
        if let Ok(fs) = open(&devs, opts) {
            let _ = fs.info();
            walk(&fs);
        }
    }
}
