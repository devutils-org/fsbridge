//! Crash-consistency of the transfer journal: a real `fsbridge copy` process
//! is SIGKILLed at several points, `fsbridge resume` must then complete and
//! the result must be identical to an uninterrupted copy.
//!
//! The non-ignored test runs on the host (temporary directories only). The
//! `#[ignore]` lab runs the same loop in a throw-away Alpine container and
//! checks the trees with `rsync --checksum --itemize-changes` and `diff -r`
//! as independent oracles (run by scripts/lab.sh).
#![cfg(target_os = "linux")]

use fsbridge_testkit::manifest::{compare, of_dir, CompareOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn fsb(state: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fsbridge"));
    c.env("FSBRIDGE_STATE_DIR", state);
    c
}

fn count_entries(p: &Path) -> usize {
    let mut n = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            n += 1;
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(e.path());
            }
        }
    }
    n
}

fn only_transfer_id(state: &Path) -> String {
    let ids: Vec<String> = std::fs::read_dir(state.join("transfers"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids[0].clone()
}

fn dataset(root: &Path) -> PathBuf {
    let src = root.join("src");
    let p = fsbridge_testkit::dataset::Profile {
        many_files: 400,
        big_file_mib: 3,
        depth: 8,
        git: false,
        ..Default::default()
    };
    fsbridge_testkit::dataset::generate(&src, &p).unwrap();
    src
}

/// Leftover temporary files of the writer (`.fsbridge-*.part`).
fn part_files(p: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".fsbridge-") && name.ends_with(".part") {
                out.push(e.path());
            }
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            }
        }
    }
    out
}

/// "resuming <id>: N entries already done, M partial file(s), K to re-verify ..."
fn reverify_count(stderr: &str) -> usize {
    stderr
        .lines()
        .find(|l| l.contains(" to re-verify"))
        .and_then(|l| l.split(" to re-verify").next())
        .and_then(|l| l.rsplit(", ").next())
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

/// Entries of the `preserve` sidecar manifest (its file name and creation
/// date carry the transfer id and time, so only the entries are compared).
fn sidecar_entries(root: &Path) -> Option<serde_json::Value> {
    let rd = std::fs::read_dir(root.join(".fsbridge")).ok()?;
    let files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    let mut e = v["entries"].clone();
    for x in e.as_array_mut()? {
        // Reading the source updates its access times between the runs.
        x["metadata"]["atime"] = serde_json::Value::Null;
        // The host reader's capability probe creates and removes entries in
        // the source root (pre-existing, see docs/limitations.md), which
        // changes its mtime/ctime from one run to the next.
        if x["dest_path"] == "/" {
            x["metadata"]["mtime"] = serde_json::Value::Null;
            x["metadata"]["ctime"] = serde_json::Value::Null;
        }
    }
    Some(e)
}

struct KillRun {
    /// Destination entries seen when the process was killed (`None`: it
    /// finished before the kill point).
    killed_at: Option<usize>,
}

/// Start a copy and SIGKILL it once the destination holds `kill_at` entries.
fn copy_and_kill(src: &Path, dst: &Path, state: &Path, kill_at: usize, extra: &[&str]) -> KillRun {
    let mut child = fsb(state)
        .args(["-q", "copy", "-j", "3", "--bwlimit", "6M"])
        .args(extra)
        .arg(src)
        .arg(dst)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    loop {
        if let Some(_st) = child.try_wait().unwrap() {
            return KillRun { killed_at: None };
        }
        let n = count_entries(dst);
        if n >= kill_at {
            child.kill().unwrap(); // SIGKILL
            child.wait().unwrap();
            return KillRun { killed_at: Some(n) };
        }
        assert!(t0.elapsed() < Duration::from_secs(120), "copy hangs");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn same_tree_options() -> CompareOptions {
    CompareOptions {
        mode: true,
        owner: false,
        xattrs: true,
        hard_links: true,
        mtime_granularity_ns: 1,
        dir_mtime: true,
        ignore: vec![],
    }
}

/// Kill a real copy at several points; every resume must succeed and give
/// the same tree as an uninterrupted copy.
fn kill_loop(extra: &[&str], kill_points: &[usize]) {
    let dir = tempfile::tempdir().unwrap();
    let src = dataset(dir.path());
    // Reference: uninterrupted copy.
    let ref_state = dir.path().join("ref-state");
    let reference = dir.path().join("reference");
    let st = fsb(&ref_state)
        .args(["-q", "copy"])
        .args(extra)
        .arg(&src)
        .arg(&reference)
        .status()
        .unwrap();
    assert!(st.success(), "reference copy failed: {st}");
    let want = of_dir(&reference).unwrap();
    let total = count_entries(&reference);

    let mut killed = 0;
    let mut reverified = 0;
    for (n, &k) in kill_points.iter().enumerate() {
        let state = dir.path().join(format!("state-{n}"));
        let dst = dir.path().join(format!("dst-{n}"));
        let run = copy_and_kill(&src, &dst, &state, k.min(total), extra);
        let Some(at) = run.killed_at else {
            eprintln!("kill point {k}: copy finished first");
            continue;
        };
        killed += 1;
        let id = only_transfer_id(&state);
        let o = fsb(&state).args(["resume", &id]).output().unwrap();
        assert_eq!(
            o.status.code(),
            Some(0),
            "kill point {k} (killed with {at}/{total} entries at destination): resume failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        let k_pending = reverify_count(&String::from_utf8_lossy(&o.stderr));
        reverified += k_pending;
        let got = of_dir(&dst).unwrap();
        let d = compare(&want, &got, &same_tree_options());
        assert!(d.is_empty(), "kill point {k}: {d:#?}");
        assert!(part_files(&dst).is_empty(), "{:?}", part_files(&dst));
        // Independent check of contents and symlink targets.
        assert_eq!(sidecar_entries(&reference), sidecar_entries(&dst));
        let o = Command::new("diff")
            .args(["-r", "--no-dereference", "-x", ".fsbridge"])
            .arg(&reference)
            .arg(&dst)
            .output();
        if let Ok(o) = o {
            let out = String::from_utf8_lossy(&o.stdout);
            // diff does not compare fifos; anything else is a difference.
            let real: Vec<&str> = out.lines().filter(|l| !l.contains("fifo")).collect();
            assert!(real.is_empty(), "kill point {k}: diff -r: {real:#?}");
        }
        let o = fsb(&state).args(["verify", &id]).output().unwrap();
        assert_eq!(
            o.status.code(),
            Some(0),
            "kill point {k}: verify failed: {}",
            String::from_utf8_lossy(&o.stdout)
        );
        eprintln!(
            "kill point {k}: killed at {at}/{total}, {k_pending} entries re-verified, resume and verify OK"
        );
    }
    eprintln!("{killed} runs killed, {reverified} entries re-verified in total");
    assert!(
        killed * 2 >= kill_points.len(),
        "only {killed} of {} runs were actually killed",
        kill_points.len()
    );
}

#[test]
fn sigkill_then_resume_gives_identical_tree() {
    kill_loop(&[], &[5, 40, 120, 250, 380, 450, 520]);
}

#[test]
fn sigkill_then_resume_strict() {
    kill_loop(&["--verify", "strict"], &[30, 200, 470]);
}

/// `preserve` also writes a sidecar manifest named after the transfer id.
#[test]
fn sigkill_then_resume_preserve() {
    kill_loop(&["--metadata", "preserve"], &[60, 300, 512]);
}

/// Same loop in a throw-away Alpine container, checked by independent
/// tools (rsync --checksum --itemize-changes, diff -r): see
/// scripts/lab-crash-resume.sh.
#[test]
#[ignore = "needs docker (run by scripts/lab.sh)"]
fn crash_resume_lab_docker() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let st = Command::new(env!("CARGO"))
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
    let bin = root.join("target/x86_64-unknown-linux-musl/release/fsbridge");
    let dir = tempfile::tempdir().unwrap();
    let src = dataset(dir.path());
    for level in ["verified", "strict"] {
        let work = dir.path().join(format!("work-{level}"));
        std::fs::create_dir_all(&work).unwrap();
        let o = Command::new(root.join("scripts/lab-crash-resume.sh"))
            .arg(&src)
            .arg(&work)
            .arg(&bin)
            .arg(level)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        for l in out.lines().filter(|l| {
            l.starts_with("kill point") || l.starts_with("reference") || l.contains("lab:")
        }) {
            eprintln!("[{level}] {l}");
        }
        assert!(
            o.status.success() && out.contains("crash-resume lab: OK"),
            "{level}:\n{out}\n{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
}
