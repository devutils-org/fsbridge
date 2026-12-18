//! ReFS detection against volumes formatted and used by Windows.
//!
//! There is no ReFS implementation on Linux to compare with. The oracle is
//! the public forefst corpus (CC BY 4.0, DOI 10.5281/zenodo.24747110, pack
//! `refs-secondary-pre314`): raw GPT disks formatted by Windows 10 and 11,
//! whose manifest records, independently of this parser, the ReFS format
//! version and cluster size of each volume. On top of that, internal
//! consistency is checked on every volume: the FSRS checksum (algorithm
//! documented by Microsoft), the backup volume header in the last sector, the
//! superblock at metadata block 30 and both checkpoints, whose own format
//! version must match the volume header. The volume serial number and GUID
//! are only cross-checked against the backup header (no Windows output was
//! available to compare them with).
//!
//! Needs the images (2.9 GB download, about 3 GB on disk, sparse):
//! `FSBRIDGE_REFS_IMAGES=$(scripts/fetch-refs-fixtures.sh) cargo test -p fsbridge-probe --test lab_refs -- --ignored --nocapture`
#![cfg(unix)]

#[path = "../examples/probefuzz.rs"]
#[allow(dead_code)]
mod probefuzz;

use fsbridge_block::{open_device, DeviceRef, SliceDevice};
use fsbridge_probe::{Details, FsKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// (image, format, cluster bytes) as listed in the corpus' MANIFEST.md.
const MANIFEST: &[(&str, &str, u64)] = &[
    ("images/baseline/win10refsmini.raw", "3.4", 4096),
    ("images/format_options/win10refs5g64k.raw", "3.4", 65536),
    (
        "images/format_options/win10refs8gsetintegristystreams1.raw",
        "3.4",
        4096,
    ),
    ("images/windows_versions/win1121h2test.raw", "3.7", 4096),
    ("images/windows_versions/win1122h2test.raw", "3.9", 4096),
    ("images/windows_versions/win1123h2test.raw", "3.10", 4096),
    (
        "images/upgrade_3.4_to_3.14/win10to11refs4g_beforewin11mount.raw",
        "3.4",
        4096,
    ),
    (
        "images/upgrade_3.4_to_3.14/win10to11refs4g.raw",
        "3.14",
        4096,
    ),
    ("images/large_volumes/win10refs2tspecials.raw", "3.4", 4096),
];

fn images() -> PathBuf {
    let d = std::env::var("FSBRIDGE_REFS_IMAGES")
        .expect("set FSBRIDGE_REFS_IMAGES to the output of scripts/fetch-refs-fixtures.sh");
    PathBuf::from(d)
}

/// The ReFS partition of a GPT disk image (the "Microsoft basic data" one).
fn refs_partition(p: &Path) -> DeviceRef {
    let dev = open_device(p).unwrap();
    let t = fsbridge_partition::discover(dev.as_ref()).unwrap();
    for part in &t.partitions {
        let s: DeviceRef =
            Arc::new(SliceDevice::new(dev.clone(), part.start, part.size, "p").unwrap());
        if fsbridge_probe::probe(s.as_ref()).is_some_and(|r| r.kind == FsKind::Refs) {
            return s;
        }
    }
    panic!("{}: no ReFS partition", p.display());
}

#[test]
#[ignore = "needs the forefst ReFS images (scripts/fetch-refs-fixtures.sh)"]
fn refs_headers_match_windows_volumes() {
    let dir = images();
    let mut checked = 0;
    for (img, format, cluster) in MANIFEST {
        let path = dir.join(img);
        let dev = refs_partition(&path);
        let r = fsbridge_probe::probe(dev.as_ref()).unwrap();
        let Some(Details::Refs(i)) = &r.details else {
            panic!("{img}: no ReFS details");
        };
        let version = format!("{}.{}", i.version_major, i.version_minor);
        assert_eq!(&version, format, "{img}: format version");
        assert_eq!(i.cluster_size, Some(*cluster), "{img}: cluster size");
        assert!(i.header_checksum_ok, "{img}: FSRS checksum");
        assert_eq!(r.uuid.as_deref(), Some(i.serial.as_str()));
        // The upgrade to 3.14 rewrote sector 0 only: the backup still says 3.4.
        if img.ends_with("win10to11refs4g.raw") {
            assert_eq!(i.backup_header_matches, Some(false), "{img}");
            assert_eq!(i.backup_version.as_deref(), Some("3.4"), "{img}");
        } else {
            assert_eq!(i.backup_header_matches, Some(true), "{img}: backup header");
        }
        let sb = i
            .superblock
            .as_ref()
            .unwrap_or_else(|| panic!("{img}: superblock"));
        assert_eq!(sb.offset, 30 * cluster, "{img}");
        assert_eq!(sb.checkpoint_blocks.len(), 2, "{img}");
        assert_ne!(sb.volume_guid, "00000000-0000-0000-0000-000000000000");
        let cp = i
            .checkpoint
            .as_ref()
            .unwrap_or_else(|| panic!("{img}: checkpoint"));
        assert_eq!(
            format!("{}.{}", cp.version_major, cp.version_minor),
            version,
            "{img}: checkpoint version"
        );
        assert!(i.problems.is_empty(), "{img}: {:?}", i.problems);
        eprintln!(
            "{img}: ReFS {version}, cluster {cluster}, serial {}, volume id {}, checkpoint {} seq {}: as in MANIFEST, checksum and copies consistent",
            i.serial, sb.volume_guid, cp.block, cp.sequence
        );
        checked += 1;
        // Mutation pass (overlay: the image is never modified).
        let r = probefuzz::fuzz(dev, 500, 3, false);
        assert!(r.is_ok(), "{img}: panic at iteration {r:?}");
    }
    eprintln!(
        "{checked} Windows-written ReFS volumes, 0 differences; {} mutants, 0 panics",
        checked * 500
    );
}
