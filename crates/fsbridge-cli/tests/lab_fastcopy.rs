//! `--fast-copy` on real filesystems (ADR 0011), in a throw-away Alpine
//! container (scripts/fastcopy-lab.sh): tmpfs, ext4, Btrfs and XFS mounted
//! from disposable images inside the container, plus a tmpfs -> Btrfs copy.
//!
//! Oracles independent from FSBridge: `sha256sum` of every copied file
//! against the source, `cp --reflink=always` (coreutils) for "can this
//! filesystem clone?", and `filefrag -v` (FIEMAP "shared" flag) for extent
//! sharing. Filesystems the running kernel has not registered are skipped
//! (the script refuses to trigger a module auto-load) and reported.
//!
//! Run with `cargo test -p fsbridge-cli --test lab_fastcopy -- --ignored --nocapture`;
//! FSBRIDGE_FASTCOPY_MIB sets the size of the big file (default 256).
#![cfg(target_os = "linux")]

use std::path::Path;

#[derive(Debug)]
struct Row {
    fs: String,
    mode: String,
    verify: String,
    seconds: f64,
    cloned: u64,
    kernel: u64,
    streamed: u64,
    with_data: u64,
    data_ok: bool,
    shared: u64,
    cp_reflink: bool,
}

fn parse(tsv: &str) -> (Vec<Row>, Vec<String>) {
    let mut rows = Vec::new();
    let mut skipped = Vec::new();
    for l in tsv.lines() {
        let f: Vec<&str> = l.split('\t').collect();
        assert_eq!(f.len(), 11, "bad row: {l}");
        if f[1] == "SKIPPED" {
            skipped.push(f[0].to_string());
            continue;
        }
        let n = |i: usize| f[i].parse::<u64>().unwrap_or_else(|_| panic!("{l}"));
        rows.push(Row {
            fs: f[0].into(),
            mode: f[1].into(),
            verify: f[2].into(),
            seconds: f[3].parse().unwrap(),
            cloned: n(4),
            kernel: n(5),
            streamed: n(6),
            with_data: n(7),
            data_ok: n(8) == 1,
            shared: n(9),
            cp_reflink: n(10) == 1,
        });
    }
    (rows, skipped)
}

#[test]
#[ignore = "needs docker (--privileged, loop devices on disposable images)"]
fn fast_copy_on_real_filesystems() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let st = std::process::Command::new(env!("CARGO"))
        .current_dir(&root)
        .args([
            "build",
            "-q",
            "--release",
            "-p",
            "fsbridge-cli",
            "--target",
            "x86_64-unknown-linux-musl",
        ])
        .status()
        .unwrap();
    assert!(st.success(), "musl build of fsbridge failed");
    let fsb = root.join("target/x86_64-unknown-linux-musl/release/fsbridge");
    let dir = tempfile::tempdir().unwrap();
    let mib = std::env::var("FSBRIDGE_FASTCOPY_MIB").unwrap_or_else(|_| "256".into());
    let st = std::process::Command::new(root.join("scripts/fastcopy-lab.sh"))
        .arg(&fsb)
        .arg(dir.path())
        .arg(&mib)
        .status()
        .unwrap();
    assert!(st.success(), "fastcopy lab failed");
    let tsv = std::fs::read_to_string(dir.path().join("results.tsv")).unwrap();
    let kernel = std::fs::read_to_string(dir.path().join("kernel.txt")).unwrap_or_default();
    let (rows, skipped) = parse(&tsv);
    eprintln!(
        "kernel {} ; big file {mib} MiB + 200 small files + 1 empty; warm page cache",
        kernel.trim()
    );
    eprintln!(
        "{:15} {:8} {:9} {:>8} {:>7} {:>7} {:>8} {:>7} {:>11}",
        "fs", "mode", "verify", "seconds", "cloned", "kernel", "streamed", "shared", "cp-reflink"
    );
    for r in &rows {
        eprintln!(
            "{:15} {:8} {:9} {:>8.3} {:>7} {:>7} {:>8} {:>7} {:>11}",
            r.fs,
            r.mode,
            r.verify,
            r.seconds,
            r.cloned,
            r.kernel,
            r.streamed,
            r.shared,
            r.cp_reflink
        );
    }
    for s in &skipped {
        eprintln!("SKIPPED: {s} (not registered in the running kernel)");
    }
    assert!(rows.iter().any(|r| r.fs == "ext4"), "ext4 row missing");
    assert!(rows.iter().any(|r| r.fs == "tmpfs"), "tmpfs row missing");
    for r in &rows {
        // Content identical to the source, by coreutils.
        assert!(r.data_ok, "content differs: {r:?}");
        let total = r.cloned + r.kernel + r.streamed;
        let cross = r.fs.contains("-to-");
        match r.mode.as_str() {
            "never" => assert_eq!(total, 0, "{r:?}"),
            "auto" => {
                assert_eq!(total, r.with_data + 1, "{r:?}");
                assert_eq!(r.cloned, 0, "{r:?}");
                if !cross {
                    // copy_file_range works inside one local filesystem.
                    assert_eq!(r.kernel, r.with_data, "{r:?}");
                }
            }
            "reflink" => {
                assert_eq!(total, r.with_data + 1, "{r:?}");
                assert_eq!(r.kernel, 0, "{r:?}");
                // FSBridge clones exactly where coreutils can.
                assert_eq!(r.cloned > 0, r.cp_reflink, "{r:?}");
                if r.cloned > 0 {
                    assert_eq!(r.cloned, r.with_data, "{r:?}");
                    assert!(r.shared > 0, "clone without shared extents: {r:?}");
                }
            }
            m => panic!("unknown mode {m}"),
        }
        if cross {
            assert!(!r.cp_reflink && r.cloned == 0, "{r:?}");
        }
    }
}
