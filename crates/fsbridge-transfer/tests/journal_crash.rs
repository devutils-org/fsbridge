//! Crash consistency of the transfer journal, at the exact windows a
//! SIGKILL can hit: torn last record, entry put in place before its `done`
//! record was written.
#![cfg(unix)]

use fsbridge_core::VPath;
use fsbridge_native::{NativeReader, NativeWriter};
use fsbridge_transfer::journal::{key, ResumeState, TransferHeader};
use fsbridge_transfer::{
    build_plan, exec_labels, execute, Journal, JournalRecord, OutcomeStatus, Progress,
    TransferOptions, TransferStatus,
};
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

/// The state directory is process-wide: one for all tests of this binary.
fn state() -> &'static Path {
    static S: OnceLock<tempfile::TempDir> = OnceLock::new();
    let d = S.get_or_init(|| tempfile::tempdir().unwrap());
    std::env::set_var("FSBRIDGE_STATE_DIR", d.path());
    d.path()
}

fn header(id: &str, dst: &Path, opts: &TransferOptions) -> TransferHeader {
    TransferHeader {
        id: id.into(),
        source: "src".into(),
        destination: dst.display().to_string(),
        writer_root: dst.display().to_string(),
        dest_root: "/".into(),
        options: opts.clone(),
        created: String::new(),
        fsbridge_version: "test".into(),
        fat_utc_offset_minutes: 0,
        btrfs_devices: Vec::new(),
        btrfs_subvolume: None,
    }
}

fn started(p: &str) -> JournalRecord {
    let v = VPath::parse(p).unwrap();
    JournalRecord::Started {
        dest: p.into(),
        key: key(&v),
    }
}

fn done(p: &str) -> JournalRecord {
    let v = VPath::parse(p).unwrap();
    JournalRecord::Done {
        dest: p.into(),
        key: key(&v),
        src_hex: String::new(),
        size: 1,
        hash: None,
    }
}

#[test]
fn torn_last_record_is_dropped_and_appends_stay_parsable() {
    let st = state();
    let opts = TransferOptions::default();
    let j = Journal::create(header("torn", Path::new("/nowhere"), &opts)).unwrap();
    j.record(&done("/a")).unwrap();
    j.record(&started("/b")).unwrap();
    drop(j);
    let path = st.join("transfers/torn/journal.jsonl");
    let good = std::fs::metadata(&path).unwrap().len();
    // A killed append: half a line, no newline.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    f.write_all(br#"{"event":"done","dest":"/b","ke"#).unwrap();
    drop(f);
    // Read-only readers ignore it.
    let mut n = 0;
    let (_, torn) = Journal::read("torn", |_| n += 1).unwrap();
    assert_eq!((n, torn), (2, 31));
    // Reopening for append cuts it off: the next record is a line of its own.
    let (j, s) = Journal::open_state("torn").unwrap();
    assert_eq!(j.torn_tail, 31);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), good);
    assert_eq!((s.done.len(), s.pending.len()), (1, 1));
    j.record(&done("/b")).unwrap();
    drop(j);
    let (_, s) = Journal::open_state("torn").unwrap();
    assert_eq!((s.done.len(), s.pending.len()), (2, 0));

    // Garbage at the end (power loss: zero-filled tail) is a torn tail too.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    f.write_all(&[0u8; 100]).unwrap();
    f.write_all(b"\n\0\0\0").unwrap();
    drop(f);
    let (j, s) = Journal::open_state("torn").unwrap();
    assert_eq!(j.torn_tail, 104);
    assert_eq!(s.done.len(), 2);
    drop(j);

    // Corruption *followed by valid records* is refused, not skipped: a
    // skipped `failed` record would make a failed file look complete.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    f.write_all(b"{not json}\n").unwrap();
    f.write_all(&serde_json::to_vec(&done("/c")).unwrap())
        .unwrap();
    f.write_all(b"\n").unwrap();
    drop(f);
    let e = Journal::open_state("torn").err().unwrap();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    assert!(e.to_string().contains("corrupt"), "{e}");
}

#[test]
fn started_but_not_done_entries_are_reverified_never_overwritten() {
    let _ = state();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("same.txt"), b"same content").unwrap();
    std::fs::write(src.join("changed.txt"), b"source content").unwrap();
    std::fs::write(src.join("todo.txt"), b"not copied yet").unwrap();
    std::fs::write(src.join("hl_a"), b"linked").unwrap();
    std::fs::hard_link(src.join("hl_a"), src.join("hl_b")).unwrap();
    std::os::unix::fs::symlink("same.txt", src.join("link")).unwrap();
    std::os::unix::fs::symlink("same.txt", src.join("badlink")).unwrap();
    // What a killed run left: entries in place, `started` journaled, no `done`.
    std::fs::write(dst.join("same.txt"), b"same content").unwrap();
    std::fs::write(dst.join("changed.txt"), b"other content!").unwrap();
    std::fs::write(dst.join("hl_a"), b"linked").unwrap();
    std::fs::hard_link(dst.join("hl_a"), dst.join("hl_b")).unwrap();
    std::os::unix::fs::symlink("same.txt", dst.join("link")).unwrap();
    std::os::unix::fs::symlink("elsewhere", dst.join("badlink")).unwrap();

    let opts = TransferOptions {
        workers: 2,
        ..Default::default()
    };
    let j = Journal::create(header("pending", &dst, &opts)).unwrap();
    for p in [
        "/same.txt",
        "/changed.txt",
        "/hl_a",
        "/hl_b",
        "/link",
        "/badlink",
    ] {
        j.record(&started(p)).unwrap();
    }
    drop(j);
    let (j, st) = Journal::open_state("pending").unwrap();
    assert_eq!(st.pending.len(), 6);

    let reader = NativeReader::new(&src).unwrap();
    let writer = NativeWriter::new(&dst).unwrap();
    // Pending entries are not collisions.
    let plan = build_plan(&reader, &VPath::root(), &writer, &VPath::root(), &opts, &st).unwrap();
    assert!(plan.blocking.is_empty(), "{:?}", plan.blocking);
    // Without the journal they would be.
    let plan0 = build_plan(
        &reader,
        &VPath::root(),
        &writer,
        &VPath::root(),
        &opts,
        &ResumeState::default(),
    )
    .unwrap();
    assert_eq!(plan0.blocking.len(), 6, "{:?}", plan0.blocking);

    let r = execute(
        &reader,
        &writer,
        &plan,
        &opts,
        &Progress::default(),
        Some(&j),
        &st,
        &exec_labels("src", "dst", "native", "native"),
    );
    let by = |d: &str| r.entries.iter().find(|e| e.destination == d).unwrap();
    for d in ["/same.txt", "/hl_a", "/link"] {
        let e = by(d);
        assert_eq!(e.status, OutcomeStatus::Ok, "{d}: {e:?}");
        assert!(
            e.notes.iter().any(|n| n.contains("interrupted run")),
            "{d}: {:?}",
            e.notes
        );
    }
    assert_eq!(by("/hl_b").status, OutcomeStatus::Ok);
    assert_eq!(by("/todo.txt").status, OutcomeStatus::Ok);
    for d in ["/changed.txt", "/badlink"] {
        let e = by(d);
        assert_eq!(e.status, OutcomeStatus::IntegrityFailed, "{d}: {e:?}");
        assert!(
            e.error.as_deref().unwrap().contains("not overwritten"),
            "{e:?}"
        );
    }
    assert_eq!(r.status, TransferStatus::IntegrityFailure);
    // Never overwritten.
    assert_eq!(
        std::fs::read(dst.join("changed.txt")).unwrap(),
        b"other content!"
    );
    assert_eq!(
        std::fs::read_link(dst.join("badlink")).unwrap(),
        Path::new("elsewhere")
    );
    drop(j);

    // The verified ones are now `done`; the mismatches stay pending, so the
    // next resume reports them again instead of trusting them.
    let (_, st) = Journal::open_state("pending").unwrap();
    assert!(st
        .done
        .contains_key(&key(&VPath::parse("/same.txt").unwrap())));
    assert!(st.done.contains_key(&key(&VPath::parse("/hl_b").unwrap())));
    let mut pend: Vec<String> = st.pending.keys().collect();
    pend.sort();
    let mut want = vec![
        key(&VPath::parse("/changed.txt").unwrap()),
        key(&VPath::parse("/badlink").unwrap()),
    ];
    want.sort();
    assert_eq!(pend, want);
}
