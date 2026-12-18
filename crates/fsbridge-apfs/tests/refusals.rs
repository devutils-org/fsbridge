//! Unsupported features are refused with `FsError::Unsupported`, never read
//! as wrong data. Each case patches one field of the real macOS image (and
//! re-seals the object's Fletcher-64 checksum).

mod common;

use common::*;
use fsbridge_apfs::{fix_checksum, ApfsFs};
use fsbridge_core::{FilesystemReader, FsError, ReaderExt, VPath};

const BS: usize = 4096;

fn find(img: &[u8], pat: &[u8]) -> Vec<usize> {
    img.windows(pat.len())
        .enumerate()
        .filter(|(_, w)| *w == pat)
        .map(|(i, _)| i)
        .collect()
}

fn reseal(img: &mut [u8], off: usize) {
    let b = off / BS * BS;
    fix_checksum(&mut img[b..b + BS]);
}

/// Patch every copy of a superblock with `magic` (block 0 + checkpoints).
fn patch_sb(img: &mut [u8], magic: &[u8; 4], f: impl Fn(&mut [u8])) -> usize {
    let mut n = 0;
    for b in 0..img.len() / BS {
        if &img[b * BS + 32..b * BS + 36] == magic {
            f(&mut img[b * BS..(b + 1) * BS]);
            fix_checksum(&mut img[b * BS..(b + 1) * BS]);
            n += 1;
        }
    }
    n
}

fn or64(b: &mut [u8], off: usize, v: u64) {
    let x = u64::from_le_bytes(b[off..off + 8].try_into().unwrap()) | v;
    b[off..off + 8].copy_from_slice(&x.to_le_bytes());
}

fn unsupported(r: Result<ApfsFs, FsError>, needle: &str) {
    match r {
        Err(FsError::Unsupported(m)) => assert!(m.contains(needle), "{m}"),
        Err(e) => panic!("expected Unsupported({needle}), got {e}"),
        Ok(_) => panic!("expected Unsupported({needle}), opened"),
    }
}

/// Offset of the bsd_flags field of another_file's inode (id 19, parent 16).
fn another_file_inode(img: &[u8]) -> usize {
    let mut pat = 16u64.to_le_bytes().to_vec();
    pat.extend_from_slice(&19u64.to_le_bytes());
    pat.extend_from_slice(&1_642_144_781_217_430_182u64.to_le_bytes());
    let hits = find(img, &pat);
    // The newest copy is the one reachable from the live tree: patch all.
    assert!(!hits.is_empty());
    hits[0]
}

fn patch_inode_bsd_flags(img: &mut [u8], flag: u32) {
    let mut pat = 16u64.to_le_bytes().to_vec();
    pat.extend_from_slice(&19u64.to_le_bytes());
    pat.extend_from_slice(&1_642_144_781_217_430_182u64.to_le_bytes());
    for at in find(img, &pat) {
        let o = at + 68;
        let x = u32::from_le_bytes(img[o..o + 4].try_into().unwrap()) | flag;
        img[o..o + 4].copy_from_slice(&x.to_le_bytes());
        reseal(img, at);
    }
}

#[test]
fn compressed_and_dataless_files_are_refused() {
    let Some(img) = fixture("apfs.raw") else {
        return;
    };
    let _ = another_file_inode(&img);
    for (flag, needle) in [(0x20u32, "compressed"), (0x4000_0000, "dataless")] {
        let mut m = img.clone();
        patch_inode_bsd_flags(&mut m, flag);
        let fs = ApfsFs::open(mem(m)).unwrap();
        let n = fs
            .resolve(&VPath::parse("/a_directory/another_file").unwrap(), false)
            .unwrap();
        let mut b = [0u8; 64];
        match fs.read_at(n, 0, &mut b) {
            Err(FsError::Unsupported(msg)) => assert!(msg.contains(needle), "{msg}"),
            other => panic!("flag {flag:#x}: expected Unsupported, got {other:?}"),
        }
        // Siblings stay readable.
        let p = fs
            .resolve(&VPath::parse("/passwords.txt").unwrap(), false)
            .unwrap();
        assert_eq!(fs.read_all(p, 1 << 20).unwrap().len(), 116);
    }
}

#[test]
fn volume_level_refusals() {
    let Some(img) = fixture("apfs.raw") else {
        return;
    };
    // Encrypted volume: APFS_FS_UNENCRYPTED cleared in fs_flags.
    let mut m = img.clone();
    assert!(patch_sb(&mut m, b"APSB", |b| b[264] &= !1) >= 1);
    unsupported(ApfsFs::open(mem(m)), "encrypted");
    // Sealed system volume.
    let mut m = img.clone();
    patch_sb(&mut m, b"APSB", |b| or64(b, 56, 0x20));
    unsupported(ApfsFs::open(mem(m)), "sealed");
    // Unknown volume incompatible feature.
    let mut m = img.clone();
    patch_sb(&mut m, b"APSB", |b| or64(b, 56, 0x8000));
    unsupported(ApfsFs::open(mem(m)), "unknown volume incompatible");
    // Key rolling / incomplete restore.
    let mut m = img.clone();
    patch_sb(&mut m, b"APSB", |b| or64(b, 56, 0x4));
    unsupported(ApfsFs::open(mem(m)), "encrypted");
    let mut m = img.clone();
    patch_sb(&mut m, b"APSB", |b| or64(b, 56, 0x10));
    unsupported(ApfsFs::open(mem(m)), "incomplete restore");
    // Fusion container (every NXSB copy patched).
    let mut m = img.clone();
    assert!(patch_sb(&mut m, b"NXSB", |b| or64(b, 64, 0x100)) >= 2);
    unsupported(ApfsFs::open(mem(m)), "Fusion");
    let mut m = img.clone();
    patch_sb(&mut m, b"NXSB", |b| or64(b, 64, 0x1000));
    unsupported(ApfsFs::open(mem(m)), "unknown container");
}

#[test]
fn checksum_failures_are_reported_not_ignored() {
    let Some(img) = fixture("apfs.raw") else {
        return;
    };
    // Corrupt one byte of the inode block without resealing: the inode must
    // become unreadable (Corrupt), not silently return stale or wrong data.
    let mut m = img.clone();
    let at = another_file_inode(&m);
    for o in find(&img, &img[at..at + 24]) {
        m[o + 70] ^= 0x55;
    }
    // The fixture's tree is a single leaf, so the root inode shares the
    // block and the failure may already happen at open time.
    let r = ApfsFs::open(mem(m)).and_then(|fs| {
        let n = fs.resolve(&VPath::parse("/a_directory/another_file").unwrap(), false)?;
        fs.metadata(n)
    });
    match r {
        Err(FsError::Corrupt(m)) => assert!(m.contains("checksum"), "{m}"),
        other => panic!("expected Corrupt(checksum), got {other:?}"),
    }
}
