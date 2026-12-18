//! Read-only FUSE mount, end to end: the mounted tree must be identical to a
//! direct read of the image, writes and exec must be refused, and the mount
//! must carry ro,nosuid,nodev,noexec. Skipped when FUSE or e2fsprogs is
//! unavailable (the skip is printed, not silent).
#![cfg(target_os = "linux")]

mod common;
use common::*;
use fsbridge_testkit::images::EXT4_VARIANTS;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn mount_is_read_only_and_faithful() {
    let fuse_ok = std::path::Path::new("/dev/fuse").exists()
        && Command::new("fusermount3").arg("-V").output().is_ok();
    if !fuse_ok || !have_e2fsprogs() {
        eprintln!("SKIPPED: needs /dev/fuse, fusermount3 and e2fsprogs");
        return;
    }
    let lab = lab(20, 2);
    let img = build_image(&lab, &EXT4_VARIANTS[0]);
    let mp = lab.dir.path().join("mnt");
    std::fs::create_dir(&mp).unwrap();
    let bin = env!("CARGO_BIN_EXE_fsbridge");
    let mut child = Command::new(bin)
        .args(["mount", img.to_str().unwrap(), mp.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    let mounted = || {
        std::fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .lines()
            .find(|l| l.contains(mp.to_str().unwrap()))
            .map(str::to_string)
    };
    while mounted().is_none() {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "mount did not appear"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let line = mounted().unwrap();
    let result = std::panic::catch_unwind(|| {
        for opt in ["ro", "nosuid", "nodev", "noexec"] {
            assert!(
                line.split([' ', ',']).any(|o| o == opt),
                "{opt} missing in {line}"
            );
        }
        let o = Command::new(bin)
            .args([
                "compare",
                &format!("{}:/", img.display()),
                mp.to_str().unwrap(),
                "--mtime-granularity",
                "1",
            ])
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&o.stdout)
        );
        let e = std::fs::write(mp.join("new"), b"x").unwrap_err();
        assert_eq!(e.raw_os_error(), Some(30), "expected EROFS, got {e}");
        let e = Command::new(mp.join("modes/exec.sh")).output().unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    });
    let o = Command::new(bin)
        .args(["unmount", mp.to_str().unwrap()])
        .output()
        .unwrap();
    let st = child.wait().unwrap();
    assert!(
        o.status.success(),
        "unmount: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(st.success(), "mount process exit: {st}");
    assert!(mounted().is_none());
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}
