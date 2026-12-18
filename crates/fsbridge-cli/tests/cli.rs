//! End-to-end tests of the `fsbridge` binary (exit codes, JSON output).
// These scenarios use Unix-only tools and APIs (e2fsprogs, xattrs, modes).
#![cfg(unix)]

mod common;

use common::*;
use fsbridge_testkit::images::EXT4_VARIANTS;
use std::process::Command;

fn fsb() -> Command {
    Command::new(env!("CARGO_BIN_EXE_fsbridge"))
}

#[test]
fn cli_end_to_end() {
    if !have_e2fsprogs() {
        eprintln!("SKIPPED: e2fsprogs not available");
        return;
    }
    let lab = lab(30, 1);
    let img = build_image(&lab, &EXT4_VARIANTS[0]);
    let state = lab.dir.path().join("state");
    let i = img.display().to_string();

    // probe / info / ls / stat / cat / hash
    let o = fsb().args(["--json", "probe", &i]).output().unwrap();
    assert!(o.status.success());
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["whole_device"][0]["kind"], "ext4");
    let o = fsb()
        .args(["cat", &format!("{i}:/text/hello.txt")])
        .output()
        .unwrap();
    assert_eq!(o.stdout, b"Hello FSBridge\n");
    let o = fsb()
        .args(["--json", "ls", "-l", &format!("{i}:/links")])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(v
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["name"] == "rel_link" && e["link_target"] == "target.txt"));
    let o = fsb()
        .args([
            "--json",
            "hash",
            "--algo",
            "sha256",
            &format!("{i}:/text/hello.txt"),
        ])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    // Independent oracle: coreutils `sha256sum` (Linux) or `shasum -a 256` (macOS).
    let f = lab.src.join("text/hello.txt");
    let expected = [("sha256sum", vec![]), ("shasum", vec!["-a", "256"])]
        .iter()
        .find_map(|(cmd, args)| {
            let o = Command::new(cmd).args(args).arg(&f).output().ok()?;
            o.status.success().then(|| {
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
        });
    match expected {
        Some(e) => assert_eq!(v["hash"], e),
        None => eprintln!("SKIPPED sha256 oracle check: neither sha256sum nor shasum found"),
    }
    // Not found -> runtime error code 10 with JSON error.
    let o = fsb()
        .args(["--json", "stat", &format!("{i}:/nope")])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(10));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["error"]["code"], "not_found");
    // Path traversal is rejected.
    let o = fsb()
        .args(["stat", &format!("{i}:/../etc/passwd")])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(10));
    // Usage error -> 64.
    assert_eq!(
        fsb().args(["copy"]).output().unwrap().status.code(),
        Some(64)
    );

    // copy (journaled), verify by id, compare, collision refusal, strict refusal.
    let dst = lab.dir.path().join("out");
    let o = fsb()
        .env("FSBRIDGE_STATE_DIR", &state)
        .args(["--json", "copy", &format!("{i}:/"), dst.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let rep: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(rep["status"], "success");
    let id = rep["id"].as_str().unwrap().to_string();
    let o = fsb()
        .env("FSBRIDGE_STATE_DIR", &state)
        .args(["verify", &id])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    let o = fsb()
        .args([
            "compare",
            &format!("{i}:/"),
            dst.to_str().unwrap(),
            "--no-mode",
        ])
        .output()
        .unwrap();
    // lost+found is copied too; everything must be identical.
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    // Tamper with destination -> verify detects integrity failure (exit 3).
    std::fs::write(dst.join("text/hello.txt"), b"tampered!!!!!!!").unwrap();
    let o = fsb()
        .env("FSBRIDGE_STATE_DIR", &state)
        .args(["verify", &id])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    // Copy again into the same directory -> refused (exit 2), nothing overwritten.
    let o = fsb()
        .env("FSBRIDGE_STATE_DIR", &state)
        .args(["copy", &format!("{i}:/text"), dst.to_str().unwrap()])
        .output()
        .unwrap();
    // cp semantics: dst exists, so the copy targets dst/text, which already exists -> refused.
    assert_eq!(
        o.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    let o = fsb()
        .env("FSBRIDGE_STATE_DIR", &state)
        .args(["copy", &format!("{i}:/"), dst.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert_eq!(
        std::fs::read(dst.join("text/hello.txt")).unwrap(),
        b"tampered!!!!!!!"
    );
    let strict = lab.dir.path().join("strict");
    let o = fsb()
        .env("FSBRIDGE_STATE_DIR", &state)
        .args([
            "copy",
            "--metadata",
            "strict",
            &format!("{i}:/modes"),
            strict.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    // dry-run creates nothing.
    let dry = lab.dir.path().join("dry");
    let o = fsb()
        .args([
            "copy",
            "--dry-run",
            &format!("{i}:/"),
            dry.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert!(!dry.exists());
    // capabilities JSON: ext4 full, NTFS/APFS partial (honest), ZFS detection-only.
    let o = fsb().args(["--json", "capabilities"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(v
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["filesystem"] == "ext2/ext3/ext4" && c["file_reading"]["status"] == "full"));
    assert!(v
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["filesystem"] == "ntfs" && c["file_reading"]["status"] == "partial"));
    assert!(v
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["filesystem"] == "apfs" && c["file_reading"]["status"] == "partial"));
    assert!(v
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["filesystem"] == "zfs" && c["file_reading"]["status"] == "no"));
}
