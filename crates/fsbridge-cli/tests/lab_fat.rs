//! FAT12/16/32 and exFAT validation against images written by mtools and by
//! the Linux kernel exfat driver (built in a container by
//! scripts/make-foreign-fixtures.sh). Needs Docker: run with
//! `cargo test -p fsbridge-cli --test lab_fat -- --ignored`.

use fsbridge_testkit::manifest::{compare, of_dir, CompareOptions, Manifest};
use std::path::Path;

fn manifest_of(img: &Path) -> Manifest {
    let vol = fsbridge_engine::open_volume(img, None).unwrap();
    // Reuse the ext4 lab walker.
    common::manifest_of_reader(vol.reader.as_ref(), &[])
}

#[path = "common/mod.rs"]
mod common;

#[test]
#[ignore = "needs docker (run by scripts/lab.sh)"]
fn fat_and_exfat_match_source() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let p = fsbridge_testkit::dataset::Profile {
        fat_safe: true,
        many_files: 100,
        big_file_mib: 3,
        depth: 12,
        ..Default::default()
    };
    fsbridge_testkit::dataset::generate(&src, &p).unwrap();
    let out = dir.path().join("img");
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/make-foreign-fixtures.sh");
    let st = std::process::Command::new(script)
        .arg(&src)
        .arg(&out)
        .status()
        .unwrap();
    assert!(st.success(), "fixture build failed");
    let reference = of_dir(&src).unwrap();
    let no_meta = CompareOptions {
        mode: false,
        owner: false,
        xattrs: false,
        hard_links: false,
        mtime_granularity_ns: 2_000_000_000,
        dir_mtime: false,
        ignore: vec![],
    };

    // exFAT: written by the kernel driver, everything representable must match (10 ms).
    let got = manifest_of(&out.join("exfat.img"));
    let d = compare(
        &reference,
        &got,
        &CompareOptions {
            mtime_granularity_ns: 10_000_000,
            ..no_meta.clone()
        },
    );
    assert!(d.is_empty(), "exfat: {d:#?}");

    // FAT16/32 via mtools: mtools truncates non-BMP code points to 16 bits
    // when writing long names (U+1F680 is stored as U+F680). The reader
    // returns what is on disk; this is a writer limitation.
    let mut fat_ref = reference.clone();
    fat_ref.entries.retain(|k, _| !k.starts_with("sparse"));
    let e = fat_ref.entries.remove("unicode/emoji_🚀.txt").unwrap();
    fat_ref
        .entries
        .insert("unicode/emoji_\u{f680}.txt".into(), e);
    for img in ["fat16.img", "fat32.img"] {
        let got = manifest_of(&out.join(img));
        let d = compare(&fat_ref, &got, &no_meta);
        assert!(d.is_empty(), "{img}: {d:#?}");
    }
    // FAT12: only text/ and small/ were copied.
    let mut r12 = reference.clone();
    r12.entries
        .retain(|k, _| k.starts_with("text") || k.starts_with("small"));
    let got = manifest_of(&out.join("fat12.img"));
    let d = compare(&r12, &got, &no_meta);
    assert!(d.is_empty(), "fat12: {d:#?}");

    // Transfer exFAT -> host and check content.
    let dst = dir.path().join("copy");
    let bin = env!("CARGO_BIN_EXE_fsbridge");
    let o = std::process::Command::new(bin)
        .env("FSBRIDGE_STATE_DIR", dir.path().join("state"))
        .args([
            "copy",
            &format!("{}:/", out.join("exfat.img").display()),
            dst.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    let d = compare(
        &reference,
        &of_dir(&dst).unwrap(),
        &CompareOptions {
            mtime_granularity_ns: 10_000_000,
            ..no_meta
        },
    );
    assert!(d.is_empty(), "exfat copy: {d:#?}");
}
