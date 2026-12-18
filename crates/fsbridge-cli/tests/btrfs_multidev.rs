//! `--btrfs-device`, `--btrfs-subvol` and `subvolumes` on the committed
//! kernel-written RAID1 fixture of fsbridge-btrfs (tests/fixtures/multidev:
//! subvolume `sv` (256) and its read-only snapshot `snap` (257), see
//! fsbridge-btrfs/tests/multidev.rs), plus the transfer journal recording
//! them for `resume`/`verify`.

#[path = "../../fsbridge-fat/tests/common/case_tz.rs"]
mod case_tz;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Unpack `[u64 size][u64 count]([u64 index][4096 bytes])*` (zlib) into a
/// sparse image file.
fn unpack(name: &str, dir: &Path) -> PathBuf {
    use std::io::{Seek, SeekFrom, Write};
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fsbridge-btrfs/tests/fixtures/multidev")
        .join(format!("{name}.zz"));
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&std::fs::read(src).unwrap()).unwrap();
    let u = |o: usize| u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
    let p = dir.join(format!("{name}.img"));
    let mut f = std::fs::File::create(&p).unwrap();
    f.set_len(u(0)).unwrap();
    let mut pos = 16;
    for _ in 0..u(8) {
        f.seek(SeekFrom::Start(u(pos) * 4096)).unwrap();
        f.write_all(&raw[pos + 8..pos + 8 + 4096]).unwrap();
        pos += 8 + 4096;
    }
    p
}

fn fsb(state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fsbridge"))
        .env("FSBRIDGE_STATE_DIR", state)
        .args(args)
        .output()
        .unwrap()
}

fn ok(o: &Output) -> String {
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn seq(a: u32, b: u32) -> String {
    (a..=b).map(|i| format!("{i}\n")).collect()
}

#[test]
fn btrfs_device_and_subvol_flags() {
    let d = tempfile::tempdir().unwrap();
    let st = d.path().join("state");
    let a = unpack("tiny-raid1.1", d.path());
    let b = unpack("tiny-raid1.2", d.path());
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());

    // Both members: no warning; the subvolume list.
    let v: serde_json::Value = serde_json::from_str(&ok(&fsb(
        &st,
        &["--json", "subvolumes", a, "--btrfs-device", b],
    )))
    .unwrap();
    let devs = v["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 2);
    assert!(devs.iter().all(|d| d["source"].is_string()));
    let svs = v["subvolumes"].as_array().unwrap();
    let paths: Vec<(&str, u64, bool)> = svs
        .iter()
        .map(|s| {
            (
                s["path"].as_str().unwrap(),
                s["id"].as_u64().unwrap(),
                s["read_only"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        paths,
        vec![("", 5, false), ("sv", 256, false), ("snap", 257, true)]
    );
    assert_eq!(svs[0]["default"], true);
    assert_eq!(svs[0]["selected"], true);
    assert_eq!(svs[2]["parent_uuid"], svs[1]["uuid"]);
    let info = ok(&fsb(&st, &["info", a, "--btrfs-device", b]));
    assert!(!info.contains("warning"), "{info}");
    assert!(
        info.contains("profile_raid1") && info.contains("devices_2"),
        "{info}"
    );
    let human = ok(&fsb(
        &st,
        &[
            "subvolumes",
            a,
            "--btrfs-device",
            b,
            "--btrfs-subvol",
            "snap",
        ],
    ));
    assert!(human.contains("ro,snapshot,selected"), "{human}");

    // Subvolume by path and by id; the snapshot predates sv/after.txt.
    let snap_seq = format!("{a}:/seq2.txt");
    for sel in ["snap", "/snap/", "257"] {
        let out = ok(&fsb(
            &st,
            &["--btrfs-device", b, "--btrfs-subvol", sel, "cat", &snap_seq],
        ));
        assert_eq!(out, seq(200_000, 202_000), "{sel}");
        let o = fsb(
            &st,
            &[
                "--btrfs-device",
                b,
                "--btrfs-subvol",
                sel,
                "stat",
                &format!("{a}:/after.txt"),
            ],
        );
        assert_eq!(o.status.code(), Some(10), "{sel}");
    }
    ok(&fsb(
        &st,
        &["--btrfs-subvol", "sv", "stat", &format!("{a}:/after.txt")],
    ));
    // The default view still shows the subvolumes as directories.
    assert_eq!(
        ok(&fsb(
            &st,
            &["cat", &format!("{a}:/snap/seq2.txt"), "--btrfs-device", b]
        )),
        seq(200_000, 202_000)
    );
    let o = fsb(&st, &["--btrfs-subvol", "nope", "ls", a]);
    assert_eq!(o.status.code(), Some(10));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no subvolume at path"));

    // One member only: RAID1 keeps a full copy -> readable, reported degraded.
    let info = ok(&fsb(&st, &["info", b]));
    assert!(info.contains("degraded"), "{info}");
    assert_eq!(
        ok(&fsb(&st, &["cat", &format!("{b}:/seq.txt")])),
        seq(1, 60_000)
    );

    // Another filesystem as member, a missing member path, and Btrfs
    // options on a non-Btrfs volume: explicit errors.
    let other = unpack("tiny-raid10.1", d.path());
    let o = fsb(&st, &["ls", a, "--btrfs-device", other.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(10));
    assert!(String::from_utf8_lossy(&o.stderr).contains("another filesystem"));
    let o = fsb(&st, &["ls", a, "--btrfs-device", "/nonexistent/member.img"]);
    assert_eq!(o.status.code(), Some(10));
    let fat = d.path().join("fat.img");
    std::fs::write(
        &fat,
        case_tz::sparse_decode(
            &std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../fsbridge-fat/tests/fixtures/case-tz/fat.img.sparse"),
            )
            .unwrap(),
        ),
    )
    .unwrap();
    let o = fsb(&st, &["--btrfs-subvol", "5", "ls", fat.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(10));
    assert!(String::from_utf8_lossy(&o.stderr).contains("Btrfs device/subvolume options"));
    let o = fsb(&st, &["subvolumes", fat.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(10));
}

/// The member devices and subvolume of a copy are journaled: `verify`
/// reuses them without flags and refuses different ones.
#[test]
fn btrfs_options_are_journaled() {
    let d = tempfile::tempdir().unwrap();
    let st = d.path().join("state");
    let a = unpack("tiny-raid1.1", d.path());
    let b = unpack("tiny-raid1.2", d.path());
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
    let dst = d.path().join("out");
    let rep: serde_json::Value = serde_json::from_str(&ok(&fsb(
        &st,
        &[
            "--json",
            "--btrfs-device",
            b,
            "--btrfs-subvol",
            "snap",
            "copy",
            &format!("{a}:/"),
            dst.to_str().unwrap(),
        ],
    )))
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dst.join("seq2.txt")).unwrap(),
        seq(200_000, 202_000)
    );
    assert!(!dst.join("after.txt").exists());
    let id = rep["id"].as_str().unwrap();
    let header: serde_json::Value = serde_json::from_slice(
        &std::fs::read(st.join("transfers").join(id).join("header.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(header["btrfs_devices"][0], b, "{header}");
    assert_eq!(header["btrfs_subvolume"], "snap", "{header}");
    // Recorded options reused: verify passes with no flag at all.
    ok(&fsb(&st, &["--json", "verify", id]));
    // A different subvolume or member list is refused (usage error).
    let o = fsb(&st, &["--btrfs-subvol", "sv", "verify", id]);
    assert_eq!(o.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&o.stderr).contains("--btrfs-subvol"));
    let o = fsb(&st, &["--btrfs-device", a, "verify", id]);
    assert_eq!(o.status.code(), Some(64));
}
