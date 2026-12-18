//! A host source is only ever read: `copy` (and `--dry-run`, which writes
//! nothing at all) must not create, even briefly, any entry in the source
//! tree or in the destination's parent. Before the fix the capability probe
//! created `.fsbridge-probe-*` files in the source root, which changed its
//! mtime.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

fn snapshot(dir: &Path) -> (Vec<String>, std::time::SystemTime) {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    (names, dir.metadata().unwrap().modified().unwrap())
}

fn fsbridge(state: &Path, args: &[&str]) {
    let st = Command::new(env!("CARGO_BIN_EXE_fsbridge"))
        .env("FSBRIDGE_STATE_DIR", state)
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "fsbridge {args:?}: {st}");
}

#[test]
fn copy_and_dry_run_leave_source_and_parent_untouched() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.txt"), b"hello").unwrap();
    std::fs::write(src.join("sub/b.txt"), b"world").unwrap();
    let parent = t.path().join("out");
    std::fs::create_dir(&parent).unwrap();
    let state = t.path().join("state");
    // Make any later write visible in the mtime even on coarse clocks.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let before_src = snapshot(&src);
    let before_parent = snapshot(&parent);

    let s = src.to_str().unwrap();
    let dry = parent.join("dry");
    fsbridge(&state, &["copy", "--dry-run", s, dry.to_str().unwrap()]);
    assert_eq!(
        snapshot(&parent),
        before_parent,
        "dry-run wrote into the destination parent"
    );
    assert!(!dry.exists());

    let dest = parent.join("copy");
    fsbridge(&state, &["copy", s, dest.to_str().unwrap()]);
    assert_eq!(snapshot(&src), before_src, "copy changed the source root");
    assert_eq!(std::fs::read(dest.join("sub/b.txt")).unwrap(), b"world");
}
