//! FAT12/16/32, exFAT and NTFS validation against images written by mtools,
//! the Linux kernel exfat driver and ntfs-3g (built in a container by
//! scripts/make-foreign-fixtures.sh). Needs Docker: run with
//! `cargo test -p fsbridge-cli --test lab_foreign -- --ignored`.
// These scenarios use Unix-only tools and APIs (e2fsprogs, xattrs, modes).
#![cfg(unix)]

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
fn fat_exfat_ntfs_match_references() {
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
    let full = dir.path().join("full");
    let pf = fsbridge_testkit::dataset::Profile {
        many_files: 50,
        big_file_mib: 3,
        git: false,
        ..Default::default()
    };
    fsbridge_testkit::dataset::generate(&full, &pf).unwrap();
    let out = dir.path().join("img");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Static lab binary for the Alpine container (independent NTFS oracle).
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
    let st = std::process::Command::new(root.join("scripts/make-foreign-fixtures.sh"))
        .arg(&src)
        .arg(&out)
        .arg(&full)
        .arg(&lab)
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

    // NTFS (ntfs-3g, fat-safe dataset): content and 100 ns timestamps.
    let got = manifest_of(&out.join("ntfs.img"));
    let d = compare(
        &reference,
        &got,
        &CompareOptions {
            mtime_granularity_ns: 100,
            ..no_meta.clone()
        },
    );
    assert!(d.is_empty(), "ntfs: {d:#?}");

    // NTFS full dataset vs. what ntfs-3g itself reports for the same volume:
    // symlinks, hard links, named streams as user.* xattrs, sparse files,
    // hostile names. Modes/owners are not stored by ntfs-3g without a user
    // mapping, so they are not compared.
    let oracle: Manifest =
        serde_json::from_slice(&std::fs::read(out.join("ntfs-full.oracle.json")).unwrap()).unwrap();
    let got = manifest_of(&out.join("ntfs-full.img"));
    let o = CompareOptions {
        mode: false,
        owner: false,
        xattrs: true,
        hard_links: true,
        mtime_granularity_ns: 100,
        dir_mtime: false,
        ignore: vec![],
    };
    let d = compare(&oracle, &got, &o);
    assert!(d.is_empty(), "ntfs-full vs ntfs-3g: {d:#?}");
    assert!(
        oracle.entries.len() > 150,
        "oracle too small: {}",
        oracle.entries.len()
    );
    // And the oracle itself matches the source except for what NTFS cannot hold.
    let src_m = of_dir(&full).unwrap();
    let d = compare(
        &src_m,
        &oracle,
        &CompareOptions {
            ignore: vec!["hostile/latin1_".into(), "special".into()],
            ..o.clone()
        },
    );
    eprintln!(
        "source vs ntfs-3g view ({} differences, informative):\n{}",
        d.len(),
        d.join("\n")
    );

    // Security: lower the valid data length (initialized_size) of a
    // non-resident file in a copy of the image. Bytes past it must read as
    // zeros, never as the stale on-disk content.
    ntfs_initialized_size_is_honoured(
        &out.join("ntfs-full.img"),
        &full.join("binary/random_1m.bin"),
        dir.path(),
    );

    // NTFS sparse files: holes come from the data runs and the copy to the
    // host is sparse again.
    ntfs_sparse_copy(&out.join("ntfs-full.img"), &full, dir.path());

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

fn ntfs_initialized_size_is_honoured(img: &Path, original: &Path, tmp: &Path) {
    use fsbridge_core::ReaderExt;
    let patched = tmp.join("ntfs-patched.img");
    std::fs::copy(img, &patched).unwrap();
    let vol = fsbridge_engine::open_volume(&patched, None).unwrap();
    let path = fsbridge_core::VPath::parse("/binary/random_1m.bin").unwrap();
    let rec = vol.reader.stat_path(&path, false).unwrap().file_id.unwrap();
    drop(vol);
    let mut data = std::fs::read(&patched).unwrap();
    let le64 = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let cluster = u64::from(u16::from_le_bytes([data[11], data[12]])) * u64::from(data[13]);
    let mft = (le64(&data, 0x30) * cluster) as usize;
    let r = mft + rec as usize * 1024; // fresh volume: the first MFT records are contiguous
    assert_eq!(&data[r..r + 4], b"FILE");
    let mut a = r + usize::from(u16::from_le_bytes([data[r + 0x14], data[r + 0x15]]));
    loop {
        let ty = u32::from_le_bytes(data[a..a + 4].try_into().unwrap());
        assert_ne!(ty, 0xFFFF_FFFF, "no $DATA attribute");
        if ty == 0x80 && data[a + 8] == 1 && data[a + 9] == 0 {
            break;
        }
        a += u32::from_le_bytes(data[a + 4..a + 8].try_into().unwrap()) as usize;
    }
    let size = le64(&data, a + 0x30);
    assert_eq!(size, 1 << 20);
    let init_off = a + 0x38;
    assert!((init_off % 512) < 504, "field crosses a fixup slot");
    data[init_off..init_off + 8].copy_from_slice(&(size / 2).to_le_bytes());
    std::fs::write(&patched, &data).unwrap();
    let vol = fsbridge_engine::open_volume(&patched, None).unwrap();
    let node = vol.reader.resolve(&path, false).unwrap();
    let got = vol.reader.read_all(node, 2 << 20).unwrap();
    let orig = std::fs::read(original).unwrap();
    assert_eq!(got.len(), orig.len());
    assert_eq!(&got[..orig.len() / 2], &orig[..orig.len() / 2]);
    assert!(
        got[orig.len() / 2..].iter().all(|&b| b == 0),
        "stale bytes past initialized_size leaked"
    );
}

fn ntfs_sparse_copy(img: &Path, full: &Path, tmp: &Path) {
    use fsbridge_core::ReaderExt;
    use std::os::unix::fs::MetadataExt;
    let vol = fsbridge_engine::open_volume(img, None).unwrap();
    let path = fsbridge_core::VPath::parse("/sparse/sparse.bin").unwrap();
    let node = vol.reader.resolve(&path, false).unwrap();
    let ranges = vol
        .reader
        .data_ranges(node)
        .unwrap()
        .expect("ntfs reports data ranges");
    let data: u64 = ranges.iter().map(|r| r.1).sum();
    assert!(!ranges.is_empty() && data < (4 << 20), "{ranges:?}");
    drop(vol);
    let dst = tmp.join("ntfs-sparse-copy");
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_fsbridge"))
        .env("FSBRIDGE_STATE_DIR", tmp.join("state-ntfs"))
        .args([
            "copy",
            &format!("{}:/sparse", img.display()),
            dst.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    for f in ["sparse.bin", "all_hole.bin"] {
        let got = walkdir_find(&dst, f).unwrap_or_else(|| panic!("{f} not copied"));
        let md = std::fs::metadata(&got).unwrap();
        assert_eq!(
            std::fs::read(&got).unwrap(),
            std::fs::read(full.join("sparse").join(f)).unwrap(),
            "{f}"
        );
        assert!(
            md.blocks() * 512 < md.len() / 4,
            "{f}: copy is not sparse ({} bytes allocated for {})",
            md.blocks() * 512,
            md.len()
        );
    }
}

fn walkdir_find(dir: &Path, name: &str) -> Option<std::path::PathBuf> {
    for e in std::fs::read_dir(dir).ok()? {
        let e = e.ok()?;
        if e.file_name() == name {
            return Some(e.path());
        }
        if e.file_type().ok()?.is_dir() {
            if let Some(p) = walkdir_find(&e.path(), name) {
                return Some(p);
            }
        }
    }
    None
}
