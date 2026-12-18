//! Checks on the committed fixture images (tests/fixtures, see its
//! README.md) against independent oracles recorded when they were built:
//! hfsfuse manifests, The Sleuth Kit listings, and the expected values of
//! the dfvfs test-suite for its own images.

#[path = "common/mod.rs"]
mod common;

use common::craft;
use common::*;
use fsbridge_core::{FileType, FilesystemReader, FsError, FsName, ReaderExt, VPath};
use fsbridge_hfsplus::HfsPlusFs;

fn open_fixture(name: &str) -> HfsPlusFs {
    open_mem(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn tsk(name: &str) -> String {
    std::fs::read_to_string(fixture_dir().join(format!("{name}.tsk.txt"))).unwrap()
}

fn path(fs: &dyn FilesystemReader, p: &str) -> fsbridge_core::Result<u64> {
    fs.resolve(&VPath::parse(p).unwrap(), false)
}

#[test]
fn images_match_hfsfuse() {
    let mut total = 0;
    for name in ["dfvfs-hfsplus.raw", "dfvfs-apm.dmg", "xorriso-mini.iso"] {
        total += check_hfsfuse_reader(&open_fixture(name), oracle(name), name);
    }
    eprintln!("{total} entries compared with hfsfuse, 0 differences");
    assert!(total > 500);
}

#[test]
fn images_match_sleuthkit() {
    let mut total = 0;
    for name in ["dfvfs-hfsplus.raw", "dfvfs-apm.dmg"] {
        total += check_tsk_reader(&open_fixture(name), &tsk(name), PRIVATE, true, name);
    }
    // TSK stops early on parts of libisofs catalogs: subset comparison.
    total += check_tsk_reader(
        &open_fixture("xorriso-mini.iso"),
        &tsk("xorriso-mini.iso"),
        PRIVATE,
        false,
        "xorriso-mini.iso",
    );
    let journal: Vec<&str> = PRIVATE
        .iter()
        .copied()
        .chain([".journal", ".journal_info_block"])
        .collect();
    for name in ["mkfs-plain.img", "mkfs-jnl.img", "mkfs-hfsx.img"] {
        let t = tsk(name);
        if name != "mkfs-plain.img" {
            // TSK shows the journal files; macOS and this reader hide them.
            assert!(t.contains(".journal_info_block"), "{name}");
        }
        total += check_tsk_reader(&open_fixture(name), &t, &journal, true, name);
    }
    eprintln!("{total} entries compared with The Sleuth Kit, 0 differences");
}

/// Expected values from dfvfs' own tests (tests/vfs/hfs_file_entry.py),
/// computed there with libfshfs.
#[test]
fn dfvfs_expected_values() {
    let fs = open_fixture("dfvfs-hfsplus.raw");
    let info = fs.info();
    assert_eq!(info.label.as_deref(), Some("hfsplus_test"));
    assert_eq!(info.filesystem, "hfsplus");
    let mut root: Vec<String> = fs
        .read_dir(fs.root())
        .unwrap()
        .into_iter()
        .map(|e| e.name.to_string_lossy())
        .collect();
    root.sort();
    // dfvfs lists 6 entries including the two private folders, hidden here.
    assert_eq!(
        root,
        [".fseventsd", "a_directory", "a_link", "passwords.txt"]
    );
    let dir = path(&fs, "/a_directory").unwrap();
    assert_eq!(dir, 18);
    assert_eq!(fs.read_dir(dir).unwrap().len(), 3);
    assert_eq!(path(&fs, "/a_directory/a_file").unwrap(), 19);
    let f = path(&fs, "/a_directory/another_file").unwrap();
    assert_eq!(f, 21);
    let md = fs.metadata(f).unwrap();
    assert_eq!(md.file_type, FileType::Regular);
    assert_eq!(md.size, 22);
    assert_eq!(md.mode, Some(0o644));
    assert_eq!(md.uid, Some(501));
    assert_eq!(md.gid, Some(20));
    assert_eq!(md.nlink, Some(1));
    assert_eq!(md.file_id, Some(21));
    for t in [md.atime, md.mtime, md.ctime, md.btime] {
        assert!(t.is_some());
    }
    let l = path(&fs, "/a_link").unwrap();
    assert_eq!(l, 22);
    assert_eq!(fs.read_link(l).unwrap(), b"a_directory/another_file");
    let x = fs.xattrs(19).unwrap();
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].name, "user.myxattr");
    assert_eq!(x[0].value, b"My extended attribute");
    let r = path(&fs, "/a_directory/a_resourcefork").unwrap();
    assert_eq!(r, 25);
    let x = fs.xattrs(r).unwrap();
    assert_eq!(x[0].name, "user.com.apple.ResourceFork");
    assert_eq!(x[0].value, b"My resource fork\n");
    // Same volume content inside an Apple Partition Map.
    let apm = open_fixture("dfvfs-apm.dmg");
    assert!(apm
        .info()
        .features
        .iter()
        .any(|f| f.starts_with("apm-entry-2:Apple_HFS")));
    assert_eq!(apm.location().offset, 64 * 512);
}

#[test]
fn lookups_are_case_insensitive_on_hfsplus() {
    let fs = open_fixture("xorriso-mini.iso");
    let a = path(&fs, "/case/Readme").unwrap();
    assert_eq!(path(&fs, "/CASE/README").unwrap(), a);
    assert_eq!(path(&fs, "/case/readme").unwrap(), a);
    // The entry name reported is the stored one.
    let e = fs
        .lookup_in(path(&fs, "/case").unwrap(), &FsName::new("rEADME").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(e.name.as_bytes(), b"Readme");
    // Ignorable code points are skipped by FastUnicodeCompare.
    assert_eq!(path(&fs, "/case/Read\u{200D}me").unwrap(), a);
    assert!(matches!(
        path(&fs, "/case/missing"),
        Err(FsError::NotFound(_))
    ));
    // Names are stored decomposed (NFD) by the writer and returned as stored.
    let u = fs.read_dir(path(&fs, "/unicode").unwrap()).unwrap();
    assert!(u
        .iter()
        .any(|e| e.name.as_bytes() == "cafe\u{301}_nfc.txt".as_bytes()));
    // ':' in a POSIX name is stored as '/' by libisofs and shown as ':'.
    assert!(path(&fs, "/unicode/colon:name").is_ok());
    // Private folders are hidden, also from lookups.
    assert!(path(&fs, "/\u{2400}\u{2400}\u{2400}\u{2400}HFS+ Private Data").is_err());
    // Multi-level catalog: 500 entries in one folder.
    assert_eq!(
        fs.read_dir(path(&fs, "/empties").unwrap()).unwrap().len(),
        500
    );
    assert!(path(&fs, "/empties/E0321").is_ok());
}

#[test]
fn hfsx_and_journal_reporting() {
    let fs = open_fixture("mkfs-hfsx.img");
    let info = fs.info();
    assert_eq!(info.filesystem, "hfsx");
    assert!(info.features.iter().any(|f| f == "case-sensitive"));
    assert_eq!(
        fs.capabilities().names.case,
        fsbridge_core::CaseSensitivity::Sensitive
    );
    assert!(info.warnings.iter().any(|w| w.contains("never replayed")));
    assert!(fs.read_dir(fs.root()).unwrap().is_empty());
    let fs = open_fixture("mkfs-jnl.img");
    assert!(fs.info().features.iter().any(|f| f == "journaled"));
    assert_eq!(
        fs.capabilities().names.case,
        fsbridge_core::CaseSensitivity::InsensitivePreserving
    );
    // The journal files exist in the catalog but are hidden.
    assert!(fs.read_dir(fs.root()).unwrap().is_empty());
    assert!(path(&fs, "/.journal").is_err());
    let fs = open_fixture("mkfs-plain.img");
    assert!(!fs.info().features.iter().any(|f| f == "journaled"));
    assert_eq!(fs.info().label.as_deref(), Some("Plain"));
}

#[test]
fn random_access_reads() {
    let fs = open_fixture("xorriso-mini.iso");
    let n = path(&fs, "/text/random.bin").unwrap();
    let all = fs.read_all(n, 1 << 20).unwrap();
    assert_eq!(all.len(), 40_000);
    for (off, len) in [
        (0usize, 1usize),
        (2047, 2),
        (2048, 4096),
        (39_990, 100),
        (12_345, 7),
    ] {
        let mut b = vec![0u8; len];
        let k = fs.read_at(n, off as u64, &mut b).unwrap();
        let end = (off + len).min(all.len());
        assert_eq!(&b[..k], &all[off..end]);
    }
    assert_eq!(fs.read_at(n, 40_000, &mut [0u8; 4]).unwrap(), 0);
    let d = path(&fs, "/text").unwrap();
    assert!(matches!(
        fs.read_at(d, 0, &mut [0u8; 4]),
        Err(FsError::IsADirectory(_))
    ));
    let fifo = path(&fs, "/modes/fifo").unwrap();
    assert_eq!(fs.metadata(fifo).unwrap().file_type, FileType::Fifo);
    assert!(fs.read_at(fifo, 0, &mut [0u8; 4]).is_err());
}

/// An HFS+ volume embedded in an HFS standard wrapper is found; a plain
/// HFS standard volume is refused as unsupported.
#[test]
fn hfs_wrapper_and_hfs_standard() {
    let inner = fixture("dfvfs-hfsplus.raw");
    let mut img = vec![0u8; 8192];
    img.extend_from_slice(&inner);
    let mdb = &mut img[1024..1024 + 162];
    mdb[0..2].copy_from_slice(b"BD");
    mdb[20..24].copy_from_slice(&4096u32.to_be_bytes()); // drAlBlkSiz
    mdb[28..30].copy_from_slice(&0u16.to_be_bytes()); // drAlBlSt
    mdb[124..126].copy_from_slice(b"H+"); // drEmbedSigWord
    mdb[126..128].copy_from_slice(&2u16.to_be_bytes()); // drEmbedExtent.startBlock
    mdb[128..130].copy_from_slice(&((inner.len() / 4096) as u16).to_be_bytes());
    let fs = open_mem(img.clone()).unwrap();
    assert_eq!(fs.location().offset, 8192);
    assert_eq!(
        manifest_of_reader(&fs).entries,
        manifest_of_reader(&open_fixture("dfvfs-hfsplus.raw")).entries
    );
    // Not embedded: HFS standard.
    img[1024 + 124..1024 + 126].copy_from_slice(&[0, 0]);
    assert!(matches!(open_mem(img), Err(FsError::Unsupported(_))));
}

/// Find the unique catalog file record of `cnid` in an image.
fn find_file_record(img: &[u8], cnid: u32) -> usize {
    let mut pat = vec![0u8, 2];
    let hits: Vec<usize> = (0..img.len() - 12)
        .filter(|&i| {
            img[i..i + 2] == pat[..]
                && img[i + 4..i + 8] == [0, 0, 0, 0]
                && img[i + 8..i + 12] == cnid.to_be_bytes()
        })
        .collect();
    pat.clear();
    assert_eq!(hits.len(), 1, "record of CNID {cnid}");
    hits[0]
}

/// decmpfs-compressed files are refused, never returned as empty or raw.
#[test]
fn compressed_files_are_refused() {
    let mut img = fixture("dfvfs-hfsplus.raw");
    let r = find_file_record(&img, 19);
    img[r + 32 + 9] |= 0x20; // bsd.ownerFlags |= UF_COMPRESSED
    let fs = open_mem(img).unwrap();
    let e = fs.read_at(19, 0, &mut [0u8; 16]).unwrap_err();
    assert!(matches!(e, FsError::Unsupported(_)), "{e}");
    assert!(e.to_string().contains("decmpfs"));
}

/// Hostile catalog value: a fork whose extents point outside the volume.
#[test]
fn extents_beyond_volume_are_corrupt() {
    let mut img = fixture("dfvfs-hfsplus.raw");
    let r = find_file_record(&img, 21);
    // dataFork.extents[0].startBlock
    img[r + 88 + 16..r + 88 + 20].copy_from_slice(&0xFFFF_FF00u32.to_be_bytes());
    let fs = open_mem(img).unwrap();
    let e = fs.read_at(21, 0, &mut [0u8; 16]).unwrap_err();
    assert!(matches!(e, FsError::Corrupt(_)), "{e}");
}

/// Structures no Linux tool writes (extents-overflow records, fork-data
/// attributes, file and directory hard links), built by editing the dfvfs
/// volume (tests/common/craft.rs) and read back by hfsfuse for the oracle.
#[test]
fn crafted_structures_match_hfsfuse() {
    let fs = open_mem(craft::craft_dfvfs(fixture("dfvfs-hfsplus.raw"))).unwrap();
    let n = check_hfsfuse_reader(&fs, oracle("dfvfs-crafted"), "dfvfs-crafted");
    assert_eq!(n, 15);
    // Fragmented file: 10 one-block extents, 2 of them in the overflow tree.
    let f = path(&fs, "/a_directory/another_file").unwrap();
    assert_eq!(fs.metadata(f).unwrap().size, 10 * 4096 - 123);
    // File hard link: both names, one file id, link count 2.
    let a = path(&fs, "/passwords.txt").unwrap();
    let b = path(&fs, "/a_directory/hardlink2").unwrap();
    assert_eq!(a, b);
    let md = fs.metadata(a).unwrap();
    assert_eq!(md.nlink, Some(2));
    assert_eq!(md.size, 116);
    // Directory hard link: both names resolve to the dir_23 folder (one
    // view node per path, file id 23; see crafted_edge_cases.rs).
    for p in ["/.fseventsd", "/a_directory/fsevents_link"] {
        let n = path(&fs, p).unwrap();
        assert_eq!(fs.metadata(n).unwrap().file_id, Some(23));
        assert_eq!(fs.read_dir(n).unwrap().len(), 3);
    }
    assert_eq!(fs.read_dir(23).unwrap().len(), 3);
    // Fork-data attribute next to the inline one.
    let x = fs.xattrs(19).unwrap();
    let names: Vec<&str> = x.iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names, ["user.com.example.fork", "user.myxattr"]);
    assert_eq!(x[0].value.len(), 6000);
    // fsck_hfs accepts the edited B-trees (extents, catalog order,
    // attributes); it only disputes hard-link bookkeeping fields.
    let fsck = std::fs::read_to_string(fixture_dir().join("dfvfs-crafted.fsck.txt")).unwrap();
    for bad in [
        "Invalid node",
        "Invalid key",
        "Invalid sibling",
        "Invalid record",
        "Invalid extent",
    ] {
        assert!(!fsck.contains(bad), "{bad}: {fsck}");
    }
}

/// A hard link whose iNode is missing fails on that entry only, with a
/// `corrupt` error, never as an empty or wrong file.
#[test]
fn broken_hard_link_is_isolated() {
    let mut img = craft::craft_dfvfs(fixture("dfvfs-hfsplus.raw"));
    // Rename "iNode777" to "iNode778" in the catalog.
    let pat: Vec<u8> = "iNode777"
        .encode_utf16()
        .flat_map(|u| u.to_be_bytes())
        .collect();
    let mut n = 0;
    for i in 0..img.len() - pat.len() {
        if img[i..i + pat.len()] == pat[..] {
            img[i + pat.len() - 1] = b'8';
            n += 1;
        }
    }
    assert!(n >= 2, "key and thread");
    let fs = open_mem(img).unwrap();
    let root = fs.read_dir(fs.root()).unwrap();
    let pw = root
        .iter()
        .find(|e| e.name.as_bytes() == b"passwords.txt")
        .unwrap();
    assert_eq!(pw.file_type, None);
    assert!(matches!(fs.metadata(pw.node), Err(FsError::Corrupt(_))));
    assert!(fs.read_at(pw.node, 0, &mut [0u8; 8]).is_err());
    // Siblings are unaffected.
    assert!(fs.metadata(path(&fs, "/a_link").unwrap()).is_ok());
}
