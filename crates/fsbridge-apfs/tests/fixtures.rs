//! Validation against real, macOS-written APFS images from the dfvfs project
//! (Apache-2.0). Two independent references:
//!
//! 1. the expectations hard-coded in dfvfs's own test-suite
//!    (tests/vfs/apfs_file_entry.py, tests/file_io/test_lib.py, ...);
//! 2. a manifest produced by libfsapfs (pyfsapfs), a separate C
//!    implementation, through `scripts/apfs-oracle.sh`.
//!
//! Fixtures are fetched by `scripts/fetch-apfs-fixtures.sh`; tests print SKIP
//! and pass when they are absent, unless `FSBRIDGE_REQUIRE_FIXTURES=1`.
//! Fixture-independent coverage lives in `tests/synthetic.rs`.

mod common;

use common::*;
use fsbridge_apfs::{list_volumes, ApfsFs};
use fsbridge_core::{FileType, FilesystemReader, FsError, FsName, ReaderExt, VPath};

fn open() -> Option<ApfsFs> {
    Some(ApfsFs::open(mem(fixture("apfs.raw")?)).expect("open apfs.raw"))
}

fn names(fs: &ApfsFs, node: u64) -> Vec<String> {
    let mut v: Vec<String> = fs
        .read_dir(node)
        .unwrap()
        .into_iter()
        .map(|e| e.name.to_string_lossy())
        .collect();
    v.sort();
    v
}

#[test]
fn dfvfs_documented_contents() {
    let Some(fs) = open() else { return };
    // apfs_container_file_system.py: one volume "apfs_test" with this UUID.
    let info = fs.info();
    assert_eq!(info.filesystem, "apfs");
    assert_eq!(info.label.as_deref(), Some("apfs_test"));
    assert_eq!(
        info.uuid.as_deref(),
        Some("458ed10d-8ac3-4af1-8dfd-3954d151a3f3")
    );
    assert_eq!(info.block_size, 4096);
    // apfs_file_entry.py testSubFileEntries.
    assert_eq!(
        names(&fs, fs.root()),
        [".fseventsd", "a_directory", "a_link", "passwords.txt"]
    );
    let dir = fs
        .resolve(&VPath::parse("/a_directory").unwrap(), false)
        .unwrap();
    assert_eq!(dir, 16); // _IDENTIFIER_A_DIRECTORY
    assert_eq!(fs.read_dir(dir).unwrap().len(), 3);
    assert!(fs.metadata(dir).unwrap().is_dir());
    assert!(fs.data_ranges(dir).unwrap().is_none());

    // testGetStatAttribute on another_file (identifier 19).
    let af = fs
        .resolve(&VPath::parse("/a_directory/another_file").unwrap(), false)
        .unwrap();
    assert_eq!(af, 19);
    let md = fs.metadata(af).unwrap();
    assert_eq!(md.file_type, FileType::Regular);
    assert_eq!((md.mode, md.uid, md.gid), (Some(0o644), Some(99), Some(99)));
    assert_eq!((md.size, md.nlink, md.file_id), (22, Some(1), Some(19)));
    assert!(md.mtime.is_some() && md.atime.is_some() && md.ctime.is_some());
    assert!(md.btime.is_some());
    // testGetExtents: one 4096-byte data extent at byte offset 393216.
    assert_eq!(fs.file_extents(af).unwrap(), vec![(0, 4096, Some(393_216))]);
    // file_io test_lib _TestSeek: content of another_file.
    assert_eq!(
        fs.read_all(af, 1 << 20).unwrap(),
        b"This is another file.\n"
    );
    let mut b = [0u8; 5];
    assert_eq!(fs.read_at(af, 10, &mut b).unwrap(), 5);
    assert_eq!(&b, b"other");
    assert_eq!(fs.read_at(af, 12, &mut b).unwrap(), 5);
    assert_eq!(&b, b"her f");
    assert_eq!(fs.read_at(af, 300, &mut b).unwrap(), 0);

    // testGetAttributes: a_file (17) has exactly one xattr "myxattr".
    let a = fs
        .resolve(&VPath::parse("/a_directory/a_file").unwrap(), false)
        .unwrap();
    assert_eq!(a, 17);
    let x = fs.xattrs(a).unwrap();
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].name, "user.myxattr");
    assert_eq!(x[0].value, b"My extended attribute");

    // testGetLinkedFileEntry: a_link (20) -> another_file.
    let l = fs
        .resolve(&VPath::parse("/a_link").unwrap(), false)
        .unwrap();
    assert_eq!(l, 20);
    assert!(fs.metadata(l).unwrap().is_symlink());
    assert_eq!(fs.read_link(l).unwrap(), b"a_directory/another_file");
    assert!(
        fs.xattrs(l).unwrap().is_empty(),
        "symlink target xattr hidden"
    );
    assert_eq!(
        fs.resolve(&VPath::parse("/a_link").unwrap(), true).unwrap(),
        19
    );

    // apfs_file_io.py testRead: passwords.txt (116 bytes).
    let p = fs
        .resolve(&VPath::parse("/passwords.txt").unwrap(), false)
        .unwrap();
    assert_eq!(
        fs.read_all(p, 1 << 20).unwrap(),
        b"place,user,password\nbank,joesmith,superrich\nalarm system,-,1234\n\
treasure chest,-,1111\nuber secret laire,admin,admin\n"
    );

    // test_lib _TestReadResourceFork: the resource fork is an xattr.
    let rf = fs
        .resolve(&VPath::parse("/a_directory/a_resourcefork").unwrap(), false)
        .unwrap();
    let x = fs.xattrs(rf).unwrap();
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].name, "user.com.apple.ResourceFork");
    assert!(x[0].value.starts_with(b"My resource fork"));
    assert!(x[0].value.ends_with(b"ce fork\n"));

    // Errors are typed, not panics.
    assert!(matches!(fs.read_link(af), Err(FsError::NotASymlink(_))));
    assert!(matches!(fs.read_dir(af), Err(FsError::NotADirectory(_))));
    assert!(matches!(
        fs.read_at(dir, 0, &mut b),
        Err(FsError::IsADirectory(_))
    ));
    assert!(matches!(fs.metadata(999_999), Err(FsError::NotFound(_))));
    assert!(fs
        .lookup_in(fs.root(), &FsName::new("bogus.txt").unwrap())
        .unwrap()
        .is_none());

    let vols = list_volumes(mem(fixture("apfs.raw").unwrap())).unwrap();
    assert_eq!(vols.len(), 1);
    assert!(!vols[0].encrypted);
    assert!(matches!(
        ApfsFs::open_volume(mem(fixture("apfs.raw").unwrap()), 1),
        Err(FsError::NotFound(_))
    ));
}

#[test]
fn libfsapfs_recorded_manifest() {
    let Some(fs) = open() else { return };
    let p = fixture_dir().join("apfs.raw.oracle.json");
    let Ok(j) = std::fs::read(&p) else {
        assert!(!require_fixtures(), "{} absent", p.display());
        eprintln!(
            "SKIP: {} absent; run scripts/fetch-apfs-fixtures.sh --oracle",
            p.display()
        );
        return;
    };
    let oracle: serde_json::Value = serde_json::from_slice(&j).unwrap();
    assert_eq!(oracle["volume_name"], "apfs_test");
    assert_eq!(
        oracle["libfsapfs_version"].as_str(),
        Some(LIBFSAPFS_VERSION),
        "recorded oracle from an unpinned libfsapfs: re-run scripts/fetch-apfs-fixtures.sh --oracle"
    );
    let (n, fields, diffs) = compare_with_oracle(&walk(&fs), &oracle);
    eprintln!(
        "apfs.raw vs libfsapfs: {n} entries, {fields} fields compared, {} differences",
        diffs.len()
    );
    assert!(diffs.is_empty(), "{diffs:#?}");
    assert_eq!(n, 10);
}

/// Re-run libfsapfs now (fresh container) and compare.
#[test]
#[ignore = "needs docker"]
fn libfsapfs_live_oracle() {
    let Some(fs) = open() else { return };
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/apfs-oracle.sh");
    let out = std::process::Command::new(script)
        .arg(fixture_dir().join("apfs.raw"))
        .output()
        .expect("run apfs-oracle.sh");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let oracle: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        oracle["libfsapfs_version"].as_str(),
        Some(LIBFSAPFS_VERSION)
    );
    let (n, fields, diffs) = compare_with_oracle(&walk(&fs), &oracle);
    eprintln!(
        "apfs.raw vs live libfsapfs: {n} entries, {fields} fields compared, {} differences",
        diffs.len()
    );
    assert!(diffs.is_empty(), "{diffs:#?}");
    assert!(n >= 10);
}

#[test]
fn encrypted_volume_is_refused() {
    let Some(img) = fixture("apfs_encrypted.dmg") else {
        return;
    };
    let dev = mem(img);
    let t = fsbridge_partition::discover(&*dev).unwrap();
    let part = t.open(&dev, 1).expect("GPT partition 1");
    let vols = list_volumes(part.clone()).unwrap();
    assert_eq!(vols.len(), 1);
    assert!(vols[0].encrypted, "{vols:?}");
    match ApfsFs::open(part) {
        Err(FsError::Unsupported(m)) => assert!(m.contains("encrypted"), "{m}"),
        Err(e) => panic!("expected Unsupported, got {e}"),
        Ok(_) => panic!("encrypted volume opened"),
    }
}

#[test]
fn non_apfs_and_truncated_inputs_fail_cleanly() {
    assert!(ApfsFs::open(mem(vec![0u8; 8192])).is_err());
    assert!(ApfsFs::open(mem(vec![0u8; 100])).is_err());
    let Some(img) = fixture("apfs.raw") else {
        return;
    };
    for len in [4096usize, 8192, 65536, 400_000, 1 << 20] {
        let r = ApfsFs::open(mem(img[..len].to_vec()));
        if let Ok(fs) = r {
            // Whatever opened must not panic while walking.
            let _ = fs.read_dir(fs.root());
        }
    }
}
