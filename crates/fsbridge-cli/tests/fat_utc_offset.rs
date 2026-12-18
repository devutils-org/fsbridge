//! `--fat-utc-offset`: parsing, exit codes and effect on FAT / exFAT
//! timestamps, on the committed case/tz fixtures of fsbridge-fat (whose
//! expected values come from the kernel vfat/exfat drivers, see
//! fsbridge-fat/tests/case_tz.rs).

#[path = "../../fsbridge-fat/tests/common/case_tz.rs"]
mod case_tz;

use std::path::{Path, PathBuf};
use std::process::Command;

fn image(dir: &Path, name: &str) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fsbridge-fat/tests/fixtures/case-tz")
        .join(format!("{name}.sparse"));
    let p = dir.join(name);
    std::fs::write(&p, case_tz::sparse_decode(&std::fs::read(src).unwrap())).unwrap();
    p
}

fn mtime(img: &Path, path: &str, flag: Option<&str>) -> (Option<i32>, Option<i64>) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fsbridge"));
    c.arg("--json");
    if let Some(f) = flag {
        c.args(["--fat-utc-offset", f]);
    }
    let o = c
        .args(["stat", &format!("{}:{path}", img.display())])
        .output()
        .unwrap();
    let v: Option<serde_json::Value> = serde_json::from_slice(&o.stdout).ok();
    (
        o.status.code(),
        v.and_then(|v| v["metadata"]["mtime"]["secs"].as_i64()),
    )
}

#[test]
fn fat_utc_offset_flag() {
    let d = tempfile::tempdir().unwrap();
    let fat = image(d.path(), "fat.img");
    let exfat = image(d.path(), "exfat.img");
    // Recorded local time 2024-07-15 13:18:16 (kernel vfat, time_offset=0).
    let local = 1_721_049_496;
    let p = "/PLAIN_README.TXT"; // case-insensitive lookup through the CLI too
    assert_eq!(mtime(&fat, p, None), (Some(0), Some(local)));
    assert_eq!(mtime(&fat, p, Some("0")), (Some(0), Some(local)));
    assert_eq!(
        mtime(&fat, p, Some("+02:00")),
        (Some(0), Some(local - 7200))
    );
    assert_eq!(
        mtime(&fat, p, Some("-05:30")),
        (Some(0), Some(local + 19_800))
    );
    // exFAT stamps written by Linux carry a UTC offset: the flag does not move them.
    let (c0, e0) = mtime(&exfat, p, None);
    assert_eq!(c0, Some(0));
    assert_eq!(mtime(&exfat, p, Some("+02:00")), (Some(0), e0));
    // Invalid values are usage errors (exit 64), before anything is opened.
    for bad in ["2", "+25:00", "+02:60", "abc"] {
        assert_eq!(mtime(&fat, p, Some(bad)).0, Some(64), "{bad}");
    }
    // The offset is visible in `info`.
    let o = Command::new(env!("CARGO_BIN_EXE_fsbridge"))
        .args(["--fat-utc-offset", "+05:45", "info", fat.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("utc_offset=+05:45"),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
}
