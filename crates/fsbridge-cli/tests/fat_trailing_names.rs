//! Names ending with dots or spaces on FAT / exFAT (written by other tools:
//! Linux and Windows never create them), on the committed case/tz fixtures
//! of fsbridge-fat. The Linux drivers list them but cannot open those
//! ending with dots (see fsbridge-fat/tests/case_tz.rs); `ls`, `stat` and
//! `copy` reach every one of them under its exact name, and `foo` and
//! `foo.` stay two distinct files.
// Destination names ending with dots or spaces are translated on Windows.
#![cfg(unix)]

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

fn fsbridge(state: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_fsbridge"))
        .env("FSBRIDGE_STATE_DIR", state)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn trailing_dot_and_space_names_are_listed_resolved_and_copied_exactly() {
    let d = tempfile::tempdir().unwrap();
    let state = d.path().join("state");
    // On-disk name -> its unique mtime (identifies the file reached).
    let want: Vec<(String, i64)> = case_tz::extras()
        .into_iter()
        .filter_map(|e| Some((e.disk.strip_prefix("trail/")?.to_string(), e.epoch)))
        .collect();
    assert_eq!(want.len(), case_tz::TRAIL.len());
    for img in ["fat.img", "exfat.img"] {
        let p = image(d.path(), img);
        let src = |path: &str| format!("{}:{path}", p.display());

        let o = fsbridge(&state, &["--json", "ls", &src("/trail")]);
        assert_eq!(o.status.code(), Some(0), "{img} ls");
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        let mut listed: Vec<String> = v
            .as_array()
            .or_else(|| v["entries"].as_array())
            .unwrap_or_else(|| panic!("{img}: ls output {v}"))
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_string())
            .collect();
        listed.sort();
        let mut names: Vec<String> = want.iter().map(|w| w.0.clone()).collect();
        names.sort();
        assert_eq!(listed, names, "{img}");

        for (name, epoch) in &want {
            let o = fsbridge(&state, &["--json", "stat", &src(&format!("/trail/{name}"))]);
            assert_eq!(o.status.code(), Some(0), "{img} stat {name:?}");
            let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
            assert_eq!(
                v["metadata"]["mtime"]["secs"].as_i64(),
                Some(*epoch),
                "{img} stat {name:?}"
            );
        }
        // As Linux and Win32: `FOO.` names `foo`, not `foo.`.
        let o = fsbridge(&state, &["--json", "stat", &src("/trail/FOO.")]);
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["metadata"]["mtime"]["secs"].as_i64(), Some(want[0].1));

        let dst = d.path().join(format!("copy-{img}"));
        let o = fsbridge(&state, &["copy", &src("/trail"), dst.to_str().unwrap()]);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{img} copy: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        let root = if dst.join("trail").is_dir() {
            dst.join("trail")
        } else {
            dst.clone()
        };
        for (name, epoch) in &want {
            use std::os::unix::fs::MetadataExt;
            let md = std::fs::metadata(root.join(name))
                .unwrap_or_else(|e| panic!("{img}: {name:?} not copied: {e}"));
            assert_eq!(
                md.mtime(),
                *epoch,
                "{img}: {name:?} has another file's mtime"
            );
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), want.len());
    }
}
