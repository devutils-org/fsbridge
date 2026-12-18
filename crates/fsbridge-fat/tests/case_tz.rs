//! Case-insensitive lookup and UTC-offset interpretation, checked against
//! answers recorded from independent oracles (Linux kernel vfat/exfat
//! drivers with `time_offset=`, mtools, fsck.exfat) for committed images:
//! `tests/fixtures/case-tz/{fat,exfat}.img.sparse` and `oracle.tsv`.
//! Regenerate with
//! `FSBRIDGE_UPDATE_FIXTURES=1 cargo test -p fsbridge-cli --test lab_foreign fat_exfat_case -- --ignored`.

mod common {
    pub mod case_tz;
}
use common::case_tz;

use fsbridge_block::{DeviceRef, MemDevice};
use fsbridge_core::{FilesystemReader, FsError, FsName, ReaderExt, VPath};
use fsbridge_fat::{ExfatFs, FatFs, FatOptions};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

fn fixture(name: &str) -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/case-tz")
        .join(name);
    case_tz::sparse_decode(&std::fs::read(p).unwrap())
}

struct Images(BTreeMap<String, Vec<u8>>);

impl Images {
    fn load() -> Self {
        let mut m = BTreeMap::new();
        m.insert("fat.img".to_string(), fixture("fat.img.sparse"));
        let base = fixture("exfat.img.sparse");
        for (n, d) in case_tz::exfat_variants(&base) {
            m.insert(n.to_string(), d);
        }
        m.insert("exfat.img".to_string(), base);
        Self(m)
    }
    fn open(&self, img: &str, off: i32) -> Arc<dyn FilesystemReader> {
        let dev: DeviceRef = Arc::new(MemDevice::new(self.0[img].clone()));
        let o = FatOptions {
            utc_offset_minutes: off,
        };
        if img == "fat.img" {
            Arc::new(FatFs::open_with(dev, o).unwrap())
        } else {
            Arc::new(ExfatFs::open_with(dev, o).unwrap())
        }
    }
}

#[test]
fn lookups_and_timestamps_match_recorded_oracles() {
    let imgs = Images::load();
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/case-tz/oracle.tsv"),
    )
    .unwrap();
    let oracle = case_tz::Oracle::parse(&text);
    let report = case_tz::check(&oracle, &|img, off| imgs.open(img, off));
    eprintln!("{report}");
}

#[test]
fn read_dir_keeps_exact_names_and_lookup_finds_each() {
    let imgs = Images::load();
    for img in [
        "fat.img",
        "exfat.img",
        "exfat-custom.img",
        "exfat-badsum.img",
    ] {
        let r = imgs.open(img, 0);
        let mut stack = vec![r.root()];
        let mut n = 0;
        while let Some(d) = stack.pop() {
            for e in r.read_dir(d).unwrap() {
                let s = String::from_utf8(e.name.as_bytes().to_vec()).unwrap();
                // Names are shown exactly as recorded, never up-cased.
                assert!(
                    case_tz::FILES.iter().any(|f| f.1.ends_with(&s))
                        || ["Dir_Ünïcode", "É_clash.txt", "wide", "trail"].contains(&s.as_str())
                        || case_tz::extras()
                            .iter()
                            .any(|e| e.disk.rsplit('/').next() == Some(s.as_str())),
                    "{img}: unexpected name {s}"
                );
                let hit = r.lookup_in(d, &e.name).unwrap().expect("exact lookup");
                assert_eq!(hit.node, e.node, "{img}: {s}");
                n += 1;
                if e.file_type == Some(fsbridge_core::FileType::Directory) {
                    stack.push(e.node);
                }
            }
        }
        assert!(n >= 500, "{img}: {n} entries");
    }
}

#[test]
fn ambiguous_and_corrupt_cases_are_reported_not_guessed() {
    let imgs = Images::load();
    let fat = imgs.open("fat.img", 0);
    let e = fat
        .resolve(&VPath::parse("/É_CLASH.TXT").unwrap(), false)
        .unwrap_err();
    assert!(
        matches!(e, FsError::Unsupported(ref m) if m.contains("2 entries")),
        "{e}"
    );
    // The NameHash of plain_Readme.TXT was damaged: the entry is listed but
    // looking it up reports corruption.
    let h = imgs.open("exfat-hash.img", 0);
    let name = FsName::new("plain_Readme.TXT").unwrap();
    assert!(h.read_dir(h.root()).unwrap().iter().any(|e| e.name == name));
    let e = h.lookup_in(h.root(), &name).unwrap_err();
    assert!(
        matches!(e, FsError::Corrupt(ref m) if m.contains("NameHash")),
        "{e}"
    );
    // Without a usable up-case table: exact names and ASCII-only variants
    // work, other variants are refused, absent names are absent.
    let b = imgs.open("exfat-badsum.img", 0);
    let w = b.info().warnings.join("\n");
    assert!(w.contains("checksum mismatch"), "{w}");
    let q = |s: &str| b.resolve(&VPath::parse(s).unwrap(), false);
    assert!(q("/Latin_Ébène.txt").is_ok());
    assert!(q("/PLAIN_README.TXT").is_ok());
    assert!(matches!(
        q("/LATIN_éBÈNE.TXT"),
        Err(FsError::Unsupported(_))
    ));
    assert!(matches!(q("/missing.txt"), Err(FsError::NotFound(_))));
}

#[test]
fn utc_offset_option_and_exfat_recorded_offsets() {
    let imgs = Images::load();
    let p = VPath::parse("/plain_Readme.TXT").unwrap();
    let mt = |img: &str, off: i32| {
        let r = imgs.open(img, off);
        r.stat_path(&p, false).unwrap().mtime.unwrap().secs
    };
    // FAT: the recorded local time 2024-07-15 13:18:16 (mdir) read as UTC,
    // then as UTC+02:00 and UTC-05:30.
    assert_eq!(mt("fat.img", 0), 1_721_049_496);
    assert_eq!(mt("fat.img", 120), 1_721_049_496 - 7200);
    assert_eq!(mt("fat.img", -330), 1_721_049_496 + 19_800);
    // exFAT stamps carry their own offset: the option does not move them.
    assert_eq!(mt("exfat.img", 0), mt("exfat.img", 120));
    // ...unless OffsetValid is clear.
    assert_eq!(mt("exfat-localtime.img", 120), mt("exfat.img", 0) - 7200);
    let r = imgs.open("fat.img", 120);
    assert!(r.info().features.iter().any(|f| f == "utc_offset=+02:00"));
    assert!(matches!(
        FatFs::open_with(
            Arc::new(MemDevice::new(imgs.0["fat.img"].clone())),
            FatOptions {
                utc_offset_minutes: 24 * 60 + 1
            }
        ),
        Err(FsError::Unsupported(_))
    ));
}
