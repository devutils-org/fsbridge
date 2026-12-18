//! Lab validation of the ext4 backend against images produced by e2fsprogs.
//!
//! Requires `mke2fs`, `debugfs`, `e2fsck`, `sfdisk` on the host; skipped
//! (with a message) otherwise.
// These scenarios use Unix-only tools and APIs (e2fsprogs, xattrs, modes).
#![cfg(unix)]

mod common;

use common::*;
use fsbridge_block::{DeviceRef, FileDevice};
use fsbridge_testkit::images::{self, Table, EXT4_VARIANTS};
use fsbridge_testkit::manifest::{compare, CompareOptions};
use std::sync::Arc;

#[test]
fn ext4_variants_match_reference() {
    if !have_e2fsprogs() {
        eprintln!("SKIPPED: e2fsprogs not available");
        return;
    }
    let lab = lab(300, 4);
    let mut failures = Vec::new();
    for v in EXT4_VARIANTS {
        let img = build_image(&lab, v);
        let dev: DeviceRef = Arc::new(FileDevice::open(&img).unwrap());
        let fs =
            fsbridge_ext4::Ext4Fs::open(dev).unwrap_or_else(|e| panic!("{}: open: {e}", v.name));
        let got = manifest_of_reader(&fs, &[b"lost+found"]);
        let expected = expected_for(&lab, v);
        let opts = CompareOptions {
            owner: true,
            ..Default::default()
        };
        let diffs = compare(&expected, &got, &opts);
        // Report a per-variant summary even on success.
        eprintln!(
            "{:<20} entries={} diffs={}",
            v.name,
            got.entries.len(),
            diffs.len()
        );
        for d in diffs.iter().take(10) {
            eprintln!("    {d}");
        }
        if !diffs.is_empty() {
            failures.push(v.name);
        }
        // e2fsck must still consider the image clean (we never write to it).
        let st = std::process::Command::new("e2fsck")
            .arg("-fn")
            .arg(&img)
            .output()
            .unwrap();
        assert!(st.status.success(), "{}: e2fsck reports problems", v.name);
    }
    assert!(
        failures.is_empty(),
        "variants with differences: {failures:?}"
    );
}

#[test]
fn partitioned_images_gpt_and_mbr() {
    if !have_e2fsprogs() {
        eprintln!("SKIPPED: e2fsprogs not available");
        return;
    }
    let lab = lab(20, 1);
    let a = build_image(&lab, &EXT4_VARIANTS[0]);
    let b = build_image(&lab, &EXT4_VARIANTS[10]); // ext2
    for table in [Table::Gpt, Table::Mbr] {
        let disk = lab.dir.path().join(format!("disk-{table:?}.img"));
        images::partitioned(&[&a, &b], table, &disk).unwrap();
        let rep = fsbridge_engine::probe_device(&disk).unwrap();
        assert_eq!(rep.partitions.len(), 2, "{table:?}");
        assert_eq!(
            rep.partitions[0].filesystems[0].kind,
            fsbridge_probe::FsKind::Ext4
        );
        assert_eq!(
            rep.partitions[1].filesystems[0].kind,
            fsbridge_probe::FsKind::Ext2
        );
        // Ambiguous without a partition index.
        assert!(fsbridge_engine::open_volume(&disk, None).is_err());
        for (i, expected_kind) in [(1u32, "ext4"), (2, "ext2")] {
            let vol = fsbridge_engine::open_volume(&disk, Some(i)).unwrap();
            assert_eq!(vol.reader.info().filesystem, expected_kind);
            let got = manifest_of_reader(vol.reader.as_ref(), &[b"lost+found"]);
            let exp = expected_for(&lab, &EXT4_VARIANTS[if i == 1 { 0 } else { 10 }]);
            let d = compare(
                &exp,
                &got,
                &CompareOptions {
                    owner: true,
                    ..Default::default()
                },
            );
            assert!(d.is_empty(), "{table:?}@{i}: {d:?}");
        }
    }
}
