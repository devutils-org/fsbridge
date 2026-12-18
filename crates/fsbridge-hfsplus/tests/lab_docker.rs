//! Validation against independent HFS+ implementations, on images written by
//! independent writers (built in a throw-away container by
//! scripts/make-hfsplus-fixtures.sh):
//!
//! * writers: libisofs (xorriso `-hfsplus` hybrid ISO, in an Apple Partition
//!   Map), hfsprogs `mkfs.hfsplus` (plain, journaled, HFSX case-sensitive),
//!   macOS (the dfvfs test images, Apache-2.0, shipped in tests/fixtures),
//!   and a variant of the dfvfs volume edited by tests/common/craft.rs
//!   (extents overflow, fork-data xattr, file and directory hard links);
//! * readers used as oracles: hfsfuse (FUSE, inside the container) and The
//!   Sleuth Kit (`fsstat`, `fls`).
//!
//! Run with `cargo test -p fsbridge-hfsplus --test lab_docker -- --ignored --nocapture`.
#![cfg(unix)]

#[path = "common/mod.rs"]
mod common;

use common::craft;
use common::*;
use fsbridge_core::FilesystemReader;
use fsbridge_testkit::manifest::{compare, of_dir, CompareOptions};
use std::path::Path;

/// Check every image of a lab output directory.
fn check_lab(out: &Path, src: &Path) {
    let mut total = 0;
    // libisofs hybrid: hfsfuse (full metadata) and TSK (paths, CNIDs).
    total += check_hfsfuse(&out.join("hybrid.iso"), &out.join("hybrid.oracle.json"));
    total += check_tsk(
        &out.join("hybrid.iso"),
        &out.join("hybrid.tsk.txt"),
        PRIVATE,
        false,
    );
    // mkfs.hfsplus volumes: TSK lists the journal files, macOS hides them.
    for v in ["plain", "jnl", "hfsx"] {
        let fsck = std::fs::read_to_string(out.join(format!("{v}.fsck.txt"))).unwrap();
        // hfsprogs' fsck flags its own HFSX root folder for a missing
        // HasFolderCount bit (cosmetic); anything else is a real problem.
        let benign = fsck.contains("HasFolderCount flag needs to be set")
            && fsck.matches("needs").count() == 2;
        assert!(fsck.contains("appears to be OK") || benign, "{v}: {fsck}");
        let hidden: Vec<&str> = PRIVATE
            .iter()
            .copied()
            .chain([".journal", ".journal_info_block"])
            .collect();
        total += check_tsk(
            &out.join(format!("{v}.img")),
            &out.join(format!("{v}.tsk.txt")),
            &hidden,
            true,
        );
        let fs = open_file(&out.join(format!("{v}.img")));
        let info = fs.info();
        assert_eq!(
            info.features.iter().any(|f| f == "journaled"),
            v != "plain",
            "{v}: journaled flag"
        );
        if v != "plain" {
            assert!(
                info.warnings.iter().any(|w| w.contains("never replayed")),
                "{v}: {:?}",
                info.warnings
            );
        }
        assert_eq!(
            fs.info().filesystem,
            if v == "hfsx" { "hfsx" } else { "hfsplus" }
        );
    }
    // dfvfs images (written by macOS) and the crafted variant, when present.
    for n in ["hfsplus", "apm", "crafted"] {
        let img = out.join(format!("extra/{n}"));
        if img.exists() {
            total += check_hfsfuse(&img, &out.join(format!("extra-{n}.oracle.json")));
            // TSK lists hard-link records unresolved: compared for the
            // unmodified images only.
            if n != "crafted" {
                total += check_tsk(&img, &out.join(format!("extra-{n}.tsk.txt")), PRIVATE, true);
            }
        }
    }
    eprintln!("total entries compared with independent readers: {total}");

    // The hybrid against the source tree itself: every file libisofs kept
    // under its original name has the same content and size; every
    // difference is listed (informative: libisofs mangles names that
    // collide case-insensitively, normalizes to NFD, stores hard links as
    // copies and drops user xattrs).
    let fs = open_file(&out.join("hybrid.iso"));
    let got = manifest_of_reader(&fs);
    let src_m = of_dir(src).unwrap();
    let mut same = 0;
    for (k, e) in &src_m.entries {
        if let Some(g) = got.entries.get(k) {
            if e.kind == "file" {
                assert_eq!(e.blake3, g.blake3, "{k}: content differs from the source");
                assert_eq!(e.size, g.size, "{k}");
                same += 1;
            }
        }
    }
    let d = compare(
        &src_m,
        &got,
        &CompareOptions {
            xattrs: false,
            ..strict()
        },
    );
    eprintln!(
        "source vs hybrid: {same} files with identical content; {} differences (informative):\n{}",
        d.len(),
        d.iter().take(60).cloned().collect::<Vec<_>>().join("\n")
    );
    assert!(same > 3000, "too few files compared: {same}");
}

#[test]
#[ignore = "needs docker (alpine: xorriso, hfsprogs, hfsfuse, sleuthkit)"]
fn hfsplus_matches_independent_oracles() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let p = fsbridge_testkit::dataset::Profile {
        many_files: 3000,
        big_file_mib: 3,
        git: false,
        ..Default::default()
    };
    fsbridge_testkit::dataset::generate(&src, &p).unwrap();
    // dfvfs images from the committed fixtures (no network needed).
    let extra = dir.path().join("extra-in");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(extra.join("hfsplus.raw"), fixture("dfvfs-hfsplus.raw")).unwrap();
    std::fs::write(extra.join("apm.dmg"), fixture("dfvfs-apm.dmg")).unwrap();
    std::fs::write(
        extra.join("crafted.raw"),
        craft::craft_dfvfs(fixture("dfvfs-hfsplus.raw")),
    )
    .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let st = std::process::Command::new(env!("CARGO"))
        .current_dir(&root)
        .args([
            "build",
            "-q",
            "--release",
            "-p",
            "fsbridge-testkit",
            "--target",
            "x86_64-unknown-linux-musl",
        ])
        .status()
        .unwrap();
    assert!(st.success(), "musl build of fsbridge-lab failed");
    let lab = root.join("target/x86_64-unknown-linux-musl/release/fsbridge-lab");
    let out = dir.path().join("out");
    let st = std::process::Command::new(root.join("scripts/make-hfsplus-fixtures.sh"))
        .arg(&src)
        .arg(&out)
        .arg(&lab)
        .arg(&extra)
        .status()
        .unwrap();
    assert!(st.success(), "fixture build failed");
    std::fs::create_dir_all(out.join("extra")).unwrap();
    std::fs::rename(extra.join("hfsplus.raw"), out.join("extra/hfsplus")).unwrap();
    std::fs::rename(extra.join("apm.dmg"), out.join("extra/apm")).unwrap();
    std::fs::rename(extra.join("crafted.raw"), out.join("extra/crafted")).unwrap();
    check_lab(&out, &src);
}

/// Re-check an existing lab directory (`HFSPLUS_LAB_DIR=<out> HFSPLUS_LAB_SRC=<dataset>`).
#[test]
#[ignore = "needs HFSPLUS_LAB_DIR / HFSPLUS_LAB_SRC"]
fn existing_lab_dir() {
    let (Ok(out), Ok(src)) = (
        std::env::var("HFSPLUS_LAB_DIR"),
        std::env::var("HFSPLUS_LAB_SRC"),
    ) else {
        eprintln!("SKIPPED existing_lab_dir: set HFSPLUS_LAB_DIR and HFSPLUS_LAB_SRC");
        return;
    };
    check_lab(Path::new(&out), Path::new(&src));
}
