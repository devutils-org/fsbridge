//! Transfer engine validation: ext4 image -> host directory.
// These scenarios use Unix-only tools and APIs (e2fsprogs, xattrs, modes).
#![cfg(unix)]

mod common;

use common::*;
use fsbridge_block::{DeviceRef, FaultyDevice, FileDevice};
use fsbridge_core::{
    Capabilities, FileSink, FilesystemReader, FilesystemWriter, Metadata, VPath, WriteOptions,
    Xattr,
};
use fsbridge_ext4::Ext4Fs;
use fsbridge_metadata::Policy;
use fsbridge_native::NativeWriter;
use fsbridge_testkit::images::EXT4_VARIANTS;
use fsbridge_testkit::manifest::{compare, of_dir, CompareOptions, Manifest};
use fsbridge_transfer::journal::ResumeState;
use fsbridge_transfer::{
    build_plan, exec_labels, execute, OnCollision, OutcomeStatus, Progress, TransferOptions,
    TransferReport, TransferStatus,
};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

fn open(img: &Path) -> Ext4Fs {
    Ext4Fs::open(Arc::new(FileDevice::open(img).unwrap())).unwrap()
}

fn run(
    reader: &dyn FilesystemReader,
    src: &str,
    writer: &dyn FilesystemWriter,
    opts: &TransferOptions,
) -> TransferReport {
    let plan = build_plan(
        reader,
        &VPath::parse(src).unwrap(),
        writer,
        &VPath::root(),
        opts,
        &HashSet::new(),
    )
    .unwrap();
    let p = Progress::default();
    execute(
        reader,
        writer,
        &plan,
        opts,
        &p,
        None,
        &ResumeState::default(),
        &exec_labels("img", "dst", "ext4", "native"),
    )
}

/// What a non-root copy to a POSIX host should produce.
fn expected_copy(lab: &Lab) -> Manifest {
    let mut m = expected_for(lab, &EXT4_VARIANTS[0]);
    m.entries.get_mut("modes/setuid").unwrap().mode = Some(0o755); // setuid dropped without ownership
    m
}

fn lab_with_image() -> Option<(Lab, std::path::PathBuf)> {
    if !have_e2fsprogs() {
        eprintln!("SKIPPED: e2fsprogs not available");
        return None;
    }
    let l = lab(150, 6);
    let img = build_image(&l, &EXT4_VARIANTS[0]);
    Some((l, img))
}

#[test]
fn full_copy_compatible_verified() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    let fs = open(&img);
    let dst = lab.dir.path().join("out");
    let w = NativeWriter::new(&dst).unwrap();
    let r = run(
        &fs,
        "/",
        &w,
        &TransferOptions {
            workers: 6,
            chunk_size: 256 << 10,
            ..Default::default()
        },
    );
    let bad: Vec<_> = r.failures().collect();
    assert!(bad.is_empty(), "{bad:#?}");
    assert_eq!(r.status, TransferStatus::Success, "{:?}", r.reason);
    let got = of_dir(&dst).unwrap();
    let d = compare(
        &expected_copy(&lab),
        &got,
        &CompareOptions {
            ignore: vec!["lost+found".into()],
            ..Default::default()
        },
    );
    assert!(d.is_empty(), "{d:#?}");
    // Sparse file stays sparse.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(dst.join("sparse/sparse.bin")).unwrap();
        assert_eq!(m.len(), 32 << 20);
        assert!(
            m.blocks() * 512 < 1 << 20,
            "sparse file was densified ({} bytes allocated)",
            m.blocks() * 512
        );
    }
    // No temporary files left behind.
    let leftovers: Vec<_> = walk_names(&dst)
        .into_iter()
        .filter(|n| n.contains(".fsbridge-") && n.ends_with(".part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

fn walk_names(p: &Path) -> Vec<String> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(p).unwrap().flatten() {
        v.push(e.file_name().to_string_lossy().into_owned());
        if e.file_type().unwrap().is_dir() {
            v.extend(walk_names(&e.path()));
        }
    }
    v
}

#[test]
fn dry_run_writes_nothing_and_collisions_refuse() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    let fs = open(&img);
    let dst = lab.dir.path().join("out");
    let w = NativeWriter::new(&dst).unwrap();
    let r = run(
        &fs,
        "/text",
        &w,
        &TransferOptions {
            dry_run: true,
            ..Default::default()
        },
    );
    assert_eq!(r.status, TransferStatus::DryRun);
    assert!(
        std::fs::read_dir(&dst).unwrap().next().is_none(),
        "dry-run wrote something"
    );
    // Real copy, then a second copy into the same place must be refused untouched.
    let r = run(&fs, "/text", &w, &TransferOptions::default());
    assert_eq!(r.status, TransferStatus::Success);
    std::fs::write(dst.join("hello.txt"), b"user modified").unwrap();
    let r = run(&fs, "/text", &w, &TransferOptions::default());
    assert_eq!(r.status, TransferStatus::Refused);
    assert!(r.blocking.iter().any(|b| b.contains("already exists")));
    assert_eq!(
        std::fs::read(dst.join("hello.txt")).unwrap(),
        b"user modified"
    );
    // skip policy: nothing overwritten either.
    let r = run(
        &fs,
        "/text",
        &w,
        &TransferOptions {
            on_collision: OnCollision::Skip,
            ..Default::default()
        },
    );
    assert_eq!(r.status, TransferStatus::Success);
    assert_eq!(
        std::fs::read(dst.join("hello.txt")).unwrap(),
        b"user modified"
    );
}

#[test]
fn strict_policy_refuses_unrepresentable_metadata() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    let fs = open(&img);
    let w = NativeWriter::new(lab.dir.path().join("strict")).unwrap();
    let r = run(
        &fs,
        "/modes",
        &w,
        &TransferOptions {
            policy: Policy::Strict,
            ..Default::default()
        },
    );
    assert_eq!(r.status, TransferStatus::Refused);
    let joined = r.blocking.join("\n");
    assert!(
        joined.contains("/modes/private") && joined.contains("ownership"),
        "{joined}"
    );
    assert!(joined.contains("/modes/setuid"), "{joined}");
    assert!(std::fs::read_dir(lab.dir.path().join("strict"))
        .unwrap()
        .next()
        .is_none());
    // A subtree without such metadata passes strict, with strict verification.
    let r = run(
        &fs,
        "/text",
        &w,
        &TransferOptions {
            policy: Policy::Strict,
            verify: fsbridge_integrity::VerifyLevel::Strict,
            ..Default::default()
        },
    );
    assert_eq!(
        r.status,
        TransferStatus::Success,
        "{:#?}",
        r.failures().collect::<Vec<_>>()
    );
}

/// Writer wrapper simulating a Windows-like (case-insensitive, restricted
/// names, no symlinks/xattrs/hard links, 100 ns) destination on top of a
/// real directory, to exercise translation and collision logic.
struct WindowsLike(NativeWriter);
impl FilesystemWriter for WindowsLike {
    fn capabilities(&self) -> Capabilities {
        let mut c = self.0.capabilities();
        c.names = fsbridge_core::NameRules::windows();
        c.symlinks = fsbridge_core::Support::No;
        c.hard_links = fsbridge_core::Support::No;
        c.extended_attributes = fsbridge_core::Support::No;
        c.posix_mode = false;
        c.timestamp_granularity_ns = 100;
        c
    }
    fn exists(&self, p: &VPath) -> fsbridge_core::Result<Option<Metadata>> {
        self.0.exists(p)
    }
    fn create_dir(&self, p: &VPath) -> fsbridge_core::Result<()> {
        self.0.create_dir(p)
    }
    fn create_file(&self, p: &VPath, o: &WriteOptions) -> fsbridge_core::Result<Box<dyn FileSink>> {
        self.0.create_file(p, o)
    }
    fn symlink(&self, p: &VPath, t: &[u8]) -> fsbridge_core::Result<()> {
        self.0.symlink(p, t)
    }
    fn hard_link(&self, a: &VPath, b: &VPath) -> fsbridge_core::Result<()> {
        self.0.hard_link(a, b)
    }
    fn apply_metadata(
        &self,
        p: &VPath,
        m: &Metadata,
        o: bool,
    ) -> fsbridge_core::Result<Vec<String>> {
        self.0.apply_metadata(p, m, o)
    }
    fn set_xattr(&self, p: &VPath, x: &Xattr) -> fsbridge_core::Result<()> {
        self.0.set_xattr(p, x)
    }
    fn open_read(&self, p: &VPath) -> fsbridge_core::Result<Box<dyn std::io::Read + Send>> {
        self.0.open_read(p)
    }
    fn available_space(&self) -> Option<u64> {
        self.0.available_space()
    }
    fn read_link(&self, p: &VPath) -> fsbridge_core::Result<Vec<u8>> {
        self.0.read_link(p)
    }
    fn remove_file(&self, p: &VPath) -> fsbridge_core::Result<()> {
        self.0.remove_file(p)
    }
}

#[test]
fn windows_like_destination_translation_and_preserve_sidecar() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    let fs = open(&img);
    let dst = lab.dir.path().join("win");
    let w = WindowsLike(NativeWriter::new(&dst).unwrap());
    // Default collision policy: README vs readme refuses the whole plan.
    let r = run(&fs, "/hostile", &w, &TransferOptions::default());
    assert_eq!(r.status, TransferStatus::Refused);
    assert!(
        r.blocking.iter().any(|b| b.contains("collides")),
        "{:?}",
        r.blocking
    );
    // Rename policy + preserve: everything lands, names translated, sidecar written.
    let r = run(
        &fs,
        "/",
        &w,
        &TransferOptions {
            on_collision: OnCollision::Rename,
            policy: Policy::Preserve,
            ..Default::default()
        },
    );
    assert!(
        matches!(r.status, TransferStatus::Success),
        "{:?} {:#?}",
        r.status,
        r.failures().collect::<Vec<_>>()
    );
    let names: HashSet<String> = std::fs::read_dir(dst.join("hostile"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for n in [
        "con_.txt",
        "AUX_",
        "a\u{FF1A}b.txt",
        "what\u{FF1F}.txt",
        "trailing\u{FF0E}",
        "trailing\u{2420}",
        "latin1_%E9t%E9.txt",
    ] {
        assert!(
            names.contains(n),
            "missing translated name {n:?} in {names:?}"
        );
    }
    assert!(
        names.contains("README") && names.iter().any(|n| n.starts_with("readme (fsbridge-")),
        "{names:?}"
    );
    // Symlinks were not created but are recorded in the sidecar.
    assert!(std::fs::symlink_metadata(dst.join("links/rel_link")).is_err());
    let sc_path = r.sidecar.clone().expect("sidecar");
    let sc = fsbridge_metadata::sidecar::Sidecar::parse(
        &std::fs::read(dst.join(sc_path.trim_start_matches('/'))).unwrap(),
    )
    .unwrap();
    let link = sc
        .entries
        .iter()
        .find(|e| e.dest_path == "/links/rel_link")
        .expect("symlink recorded");
    assert!(link.not_created);
    assert_eq!(
        link.symlink_target_hex.as_deref(),
        Some(fsbridge_metadata::sidecar::hex(b"target.txt").as_str())
    );
    let x = sc
        .entries
        .iter()
        .find(|e| e.dest_path == "/xattr/tagged.txt")
        .unwrap();
    assert!(x.xattrs.iter().any(|x| x.name == "user.comment"));
    // Round trip: restore on a POSIX host (this directory really is POSIX).
    let bin = env!("CARGO_BIN_EXE_fsbridge");
    let out = std::process::Command::new(bin)
        .args(["restore-metadata", "--names"])
        .arg(&dst)
        .output()
        .unwrap();
    let restore_log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let st = out.status;
    assert!(
        st.code() == Some(0) || st.code() == Some(1),
        "{restore_log}"
    );
    assert_eq!(
        std::fs::read_link(dst.join("links/rel_link"))
            .unwrap()
            .to_string_lossy(),
        "target.txt"
    );
    assert!(dst.join("hostile/a:b.txt").exists(), "name not restored");
    assert_eq!(
        xattr_get(&dst.join("xattr/tagged.txt"), "user.comment").as_deref(),
        Some(&b"hello xattr"[..]),
        "restore output:\n{restore_log}"
    );
}

fn xattr_get(p: &Path, n: &str) -> Option<Vec<u8>> {
    // `getfattr` may be absent (e.g. CI runners): a spawn error must fall
    // through to the fallback, not return None (bug found by CI).
    let out = std::process::Command::new("getfattr")
        .args(["--only-values", "-n", n])
        .arg(p)
        .output();
    if let Some(out) = out.ok().filter(|o| o.status.success()) {
        Some(out.stdout)
    } else {
        // getfattr may be missing: fall back to our own reader.
        let r = fsbridge_native::NativeReader::new(p.parent()?).ok()?;
        let entries = r.read_dir(r.root()).ok()?;
        let fname = p.file_name()?.as_encoded_bytes().to_vec();
        let e = entries
            .iter()
            .find(|e| e.name.as_bytes() == fname.as_slice())?;
        r.xattrs(e.node)
            .ok()?
            .into_iter()
            .find(|x| x.name == n)
            .map(|x| x.value)
    }
}

#[test]
fn resume_after_interruption() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    let fs = open(&img);
    let dst = lab.dir.path().join("resume");
    let w = NativeWriter::new(&dst).unwrap();
    std::env::set_var("FSBRIDGE_STATE_DIR", lab.dir.path().join("state"));
    let opts = TransferOptions {
        workers: 1,
        chunk_size: 64 << 10,
        checkpoint_bytes: 1 << 20,
        rate_limit: 8 << 20,
        ..Default::default()
    };
    let header = fsbridge_transfer::journal::TransferHeader {
        id: "test-resume".into(),
        source: "img".into(),
        destination: "dst".into(),
        writer_root: dst.display().to_string(),
        dest_root: "/".into(),
        options: opts.clone(),
        created: String::new(),
        fsbridge_version: "test".into(),
        fat_utc_offset_minutes: 0,
        btrfs_devices: vec![],
        btrfs_subvolume: None,
    };
    let j = fsbridge_transfer::Journal::create(header).unwrap();
    let plan = build_plan(
        &fs,
        &VPath::parse("/binary").unwrap(),
        &w,
        &VPath::root(),
        &opts,
        &HashSet::new(),
    )
    .unwrap();
    let p = Arc::new(Progress::default());
    let p2 = p.clone();
    // Cancel once ~3 MiB of the 6 MiB big.bin went through (rate-limited to 8 MiB/s).
    let killer = std::thread::spawn(move || {
        while p2.bytes_done.load(std::sync::atomic::Ordering::Relaxed) < 3 << 20 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        p2.cancel();
    });
    let r1 = execute(
        &fs,
        &w,
        &plan,
        &opts,
        &p,
        Some(&j),
        &ResumeState::default(),
        &exec_labels("img", "dst", "ext4", "native"),
    );
    killer.join().unwrap();
    assert_eq!(r1.status, TransferStatus::Cancelled);
    assert!(
        !dst.join("big.bin").exists(),
        "partial file visible under final name"
    );
    drop(j);
    let (j, recs) = fsbridge_transfer::Journal::open("test-resume").unwrap();
    let st = ResumeState::from_records(&recs);
    assert!(
        st.checkpoints
            .get(&fsbridge_transfer::journal::key(
                &VPath::parse("/big.bin").unwrap()
            ))
            .copied()
            .unwrap_or(0)
            >= 1 << 20,
        "no checkpoint recorded: {recs:?}"
    );
    let done: HashSet<String> = st.done.keys().collect();
    let plan = build_plan(
        &fs,
        &VPath::parse("/binary").unwrap(),
        &w,
        &VPath::root(),
        &opts,
        &done,
    )
    .unwrap();
    assert!(plan.blocking.is_empty(), "{:?}", plan.blocking);
    let opts2 = TransferOptions {
        rate_limit: 0,
        ..opts
    };
    let r2 = execute(
        &fs,
        &w,
        &plan,
        &opts2,
        &Progress::default(),
        Some(&j),
        &st,
        &exec_labels("img", "dst", "ext4", "native"),
    );
    assert_eq!(
        r2.status,
        TransferStatus::Success,
        "{:#?}",
        r2.failures().collect::<Vec<_>>()
    );
    let big = r2
        .entries
        .iter()
        .find(|e| e.destination == "/big.bin")
        .unwrap();
    assert!(
        big.notes.iter().any(|n| n.starts_with("resumed at byte")),
        "{:?}",
        big.notes
    );
    let exp = expected_copy(&lab);
    let got = of_dir(&dst).unwrap();
    for (k, e) in &got.entries {
        assert_eq!(e.blake3, exp.entries[&format!("binary/{k}")].blake3, "{k}");
    }
}

#[test]
fn source_faults_are_isolated_and_disconnection_aborts() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    // Find the physical location of big.bin from its first extent via debugfs.
    let out = fsbridge_testkit::images::debugfs(&img, "bmap /binary/big.bin 0").unwrap();
    let blk: u64 = out.trim().parse().unwrap();
    let base: DeviceRef = Arc::new(FileDevice::open(&img).unwrap());
    let faulty: DeviceRef = Arc::new(FaultyDevice::bad_range(
        base.clone(),
        blk * 4096 + 8192,
        blk * 4096 + 12288,
    ));
    let fs = Ext4Fs::open_with(
        faulty,
        fsbridge_ext4::Ext4Options {
            cache_pages: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let dst = lab.dir.path().join("faults");
    let w = NativeWriter::new(&dst).unwrap();
    let r = run(&fs, "/binary", &w, &TransferOptions::default());
    assert_eq!(r.status, TransferStatus::Partial);
    let f: Vec<_> = r.failures().collect();
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].source, "/binary/big.bin");
    assert_eq!(f[0].error_code.as_deref(), Some("device_error"));
    assert!(!dst.join("big.bin").exists());
    assert!(dst.join("random_1m.bin").exists());
    assert!(walk_names(&dst).iter().all(|n| !n.ends_with(".part")));
    // Disconnection: every read fails after a while -> transfer aborts with a reason.
    let gone: DeviceRef = Arc::new(FaultyDevice::disconnect_after(base, 400));
    let fs = Ext4Fs::open_with(
        gone,
        fsbridge_ext4::Ext4Options {
            cache_pages: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let w = NativeWriter::new(lab.dir.path().join("gone")).unwrap();
    let r = run(
        &fs,
        "/",
        &w,
        &TransferOptions {
            workers: 2,
            ..Default::default()
        },
    );
    assert!(
        matches!(
            r.status,
            TransferStatus::Partial | TransferStatus::Cancelled
        ),
        "{:?}",
        r.status
    );
    assert!(r.failures().count() > 0);
}

/// Sink wrapper that flips one bit of the data written (simulated silent corruption).
struct CorruptingWriter(NativeWriter);
struct CorruptSink(Box<dyn FileSink>, bool);
impl std::io::Write for CorruptSink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if !self.1 && !b.is_empty() {
            self.1 = true;
            let mut v = b.to_vec();
            v[0] ^= 1;
            return self.0.write(&v);
        }
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
impl FileSink for CorruptSink {
    fn skip_hole(&mut self, l: u64) -> std::io::Result<()> {
        self.0.skip_hole(l)
    }
    fn commit(self: Box<Self>) -> fsbridge_core::Result<()> {
        self.0.commit()
    }
    fn abort(self: Box<Self>) {
        self.0.abort()
    }
    fn temp_path(&self) -> &Path {
        self.0.temp_path()
    }
    fn existing_len(&self) -> u64 {
        self.0.existing_len()
    }
    fn truncate_to(&mut self, l: u64) -> std::io::Result<()> {
        self.0.truncate_to(l)
    }
    fn checkpoint(&mut self) -> std::io::Result<()> {
        self.0.checkpoint()
    }
    fn read_back(&mut self, c: bool) -> std::io::Result<Box<dyn std::io::Read + '_>> {
        self.0.read_back(c)
    }
}
impl FilesystemWriter for CorruptingWriter {
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
    fn exists(&self, p: &VPath) -> fsbridge_core::Result<Option<Metadata>> {
        self.0.exists(p)
    }
    fn create_dir(&self, p: &VPath) -> fsbridge_core::Result<()> {
        self.0.create_dir(p)
    }
    fn create_file(&self, p: &VPath, o: &WriteOptions) -> fsbridge_core::Result<Box<dyn FileSink>> {
        let s = self.0.create_file(p, o)?;
        Ok(if p.to_string().ends_with("random_1m.bin") {
            Box::new(CorruptSink(s, false))
        } else {
            s
        })
    }
    fn symlink(&self, p: &VPath, t: &[u8]) -> fsbridge_core::Result<()> {
        self.0.symlink(p, t)
    }
    fn hard_link(&self, a: &VPath, b: &VPath) -> fsbridge_core::Result<()> {
        self.0.hard_link(a, b)
    }
    fn apply_metadata(
        &self,
        p: &VPath,
        m: &Metadata,
        o: bool,
    ) -> fsbridge_core::Result<Vec<String>> {
        self.0.apply_metadata(p, m, o)
    }
    fn set_xattr(&self, p: &VPath, x: &Xattr) -> fsbridge_core::Result<()> {
        self.0.set_xattr(p, x)
    }
    fn open_read(&self, p: &VPath) -> fsbridge_core::Result<Box<dyn std::io::Read + Send>> {
        self.0.open_read(p)
    }
    fn available_space(&self) -> Option<u64> {
        self.0.available_space()
    }
    fn read_link(&self, p: &VPath) -> fsbridge_core::Result<Vec<u8>> {
        self.0.read_link(p)
    }
    fn remove_file(&self, p: &VPath) -> fsbridge_core::Result<()> {
        self.0.remove_file(p)
    }
}

#[test]
fn destination_corruption_is_detected_and_never_committed() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    let fs = open(&img);
    let dst = lab.dir.path().join("corrupt");
    let w = CorruptingWriter(NativeWriter::new(&dst).unwrap());
    for algo in [
        fsbridge_integrity::HashAlgo::Blake3,
        fsbridge_integrity::HashAlgo::Sha256,
    ] {
        let _ = std::fs::remove_dir_all(&dst);
        let w = CorruptingWriter(NativeWriter::new(&dst).unwrap());
        let r = run(
            &fs,
            "/binary",
            &w,
            &TransferOptions {
                hash: algo,
                ..Default::default()
            },
        );
        assert_eq!(r.status, TransferStatus::IntegrityFailure);
        let f: Vec<_> = r.failures().collect();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].status, OutcomeStatus::IntegrityFailed);
        assert_eq!(f[0].destination, "/random_1m.bin");
        assert!(
            !dst.join("random_1m.bin").exists(),
            "corrupt file committed"
        );
        assert!(dst.join("big.bin").exists());
    }
    drop(w);
    // `fast` only checks sizes: the bit flip goes unnoticed (documented limitation).
    let _ = std::fs::remove_dir_all(&dst);
    let w = CorruptingWriter(NativeWriter::new(&dst).unwrap());
    let r = run(
        &fs,
        "/binary",
        &w,
        &TransferOptions {
            verify: fsbridge_integrity::VerifyLevel::Fast,
            ..Default::default()
        },
    );
    assert_eq!(r.status, TransferStatus::Success);
}

#[test]
fn corrupted_inode_is_reported_per_file() {
    let Some((lab, img)) = lab_with_image() else {
        return;
    };
    // Flip a byte inside the inode of /text/hello.txt (checksum must catch it).
    let ino: u64 = fsbridge_testkit::images::debugfs(&img, "stat /text/hello.txt")
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let loc = fsbridge_testkit::images::debugfs(&img, &format!("imap <{ino}>")).unwrap();
    // "Inode N is part of block group G\n\tlocated at block B, offset 0xOOOO"
    let blk: u64 = loc
        .split("located at block ")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let off = u64::from_str_radix(loc.split("offset 0x").nth(1).unwrap().trim(), 16).unwrap();
    let bad = lab.dir.path().join("bad.img");
    std::fs::copy(&img, &bad).unwrap();
    {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&bad)
            .unwrap();
        let pos = blk * 4096 + off + 0x10; // mtime field
        let mut b = [0u8; 1];
        f.read_exact_at(&mut b, pos).unwrap();
        b[0] ^= 0xFF;
        f.write_all_at(&b, pos).unwrap();
    }
    let fs = open(&bad);
    let w = NativeWriter::new(lab.dir.path().join("badout")).unwrap();
    let r = run(&fs, "/text", &w, &TransferOptions::default());
    assert_eq!(r.status, TransferStatus::Partial);
    let f: Vec<_> = r.failures().collect();
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].error_code.as_deref(), Some("corrupt"));
    assert!(
        f[0].error.as_deref().unwrap().contains("checksum"),
        "{:?}",
        f[0].error
    );
}
