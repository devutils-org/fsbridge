//! `--fast-copy` (ADR 0011): kernel-side copies for host -> host transfers.
//!
//! * every mode and verification level produces the same tree as the
//!   default streaming copy (content, modes, times, xattrs, links);
//! * a kernel refusal (`Unsupported`) falls back to the streaming copy,
//!   with a note, and any other kernel error fails the file;
//! * data written by the kernel is still verified: a kernel copy of the
//!   wrong bytes is caught at `verified`/`strict` and never committed.
//!
//! The behaviour on real filesystems (tmpfs, ext4, Btrfs reflink, XFS)
//! against coreutils `cp --reflink` is checked by the Docker lab
//! `lab_fastcopy.rs`.
#![cfg(unix)]

use fsbridge_core::{
    Capabilities, FileSink, FilesystemReader, FilesystemWriter, Metadata, VPath, WriteOptions,
    Xattr,
};
use fsbridge_integrity::VerifyLevel;
use fsbridge_native::{NativeReader, NativeWriter};
use fsbridge_testkit::manifest::{compare, of_dir, CompareOptions};
use fsbridge_transfer::journal::ResumeState;
use fsbridge_transfer::{
    build_plan, exec_labels, execute, FastCopy, Progress, TransferOptions, TransferReport,
    TransferStatus,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn run(
    reader: &dyn FilesystemReader,
    writer: &dyn FilesystemWriter,
    opts: &TransferOptions,
) -> TransferReport {
    let plan = build_plan(
        reader,
        &VPath::root(),
        writer,
        &VPath::root(),
        opts,
        &HashSet::new(),
    )
    .unwrap();
    execute(
        reader,
        writer,
        &plan,
        opts,
        &Progress::default(),
        None,
        &ResumeState::default(),
        &exec_labels("src", "dst", "native", "native"),
    )
}

fn dataset(dir: &Path) -> PathBuf {
    let src = dir.join("src");
    let p = fsbridge_testkit::dataset::Profile {
        many_files: 40,
        big_file_mib: 3,
        depth: 6,
        hostile_names: false,
        git: false,
        ..Default::default()
    };
    fsbridge_testkit::dataset::generate(&src, &p).unwrap();
    src
}

fn same_tree() -> CompareOptions {
    CompareOptions {
        dir_mtime: false,
        ..Default::default()
    }
}

#[test]
fn every_mode_and_level_matches_the_streaming_copy() {
    let d = tempfile::tempdir().unwrap();
    let src = dataset(d.path());
    let reader = NativeReader::new(&src).unwrap();
    let reference_dir = d.path().join("ref");
    let r = run(
        &reader,
        &NativeWriter::new(&reference_dir).unwrap(),
        &TransferOptions::default(),
    );
    assert_eq!(r.status, TransferStatus::Success);
    assert!(r.totals.fast_copy.is_none(), "not requested: not reported");
    let reference = of_dir(&reference_dir).unwrap();
    // Files whose data is copied (not hard-link names, not special files).
    let copied: HashSet<String> = r
        .entries
        .iter()
        .filter(|e| e.hash.is_some())
        .map(|e| e.destination.clone())
        .collect();
    assert_eq!(copied.len() as u64, r.totals.files);
    for mode in [FastCopy::Auto, FastCopy::Reflink] {
        for verify in [
            VerifyLevel::Fast,
            VerifyLevel::Verified,
            VerifyLevel::Strict,
        ] {
            let dst = d.path().join(format!("{mode:?}-{verify:?}"));
            let opts = TransferOptions {
                fast_copy: mode,
                verify,
                ..Default::default()
            };
            let r = run(&reader, &NativeWriter::new(&dst).unwrap(), &opts);
            assert_eq!(r.status, TransferStatus::Success, "{mode:?} {verify:?}");
            let diff = compare(&reference, &of_dir(&dst).unwrap(), &same_tree());
            assert!(diff.is_empty(), "{mode:?} {verify:?}: {diff:#?}");
            let f = r.totals.fast_copy.clone().expect("fast copy totals");
            let files = r.totals.files;
            // Empty files have no data for the kernel to copy.
            let with_data = r
                .entries
                .iter()
                .filter(|e| copied.contains(&e.destination) && e.size.unwrap_or(0) > 0)
                .count() as u64;
            assert_eq!(f.cloned + f.kernel_copied + f.streamed, files, "{f:?}");
            eprintln!("{mode:?} {verify:?}: {f:?}");
            // Hashes are recorded exactly as by the streaming path.
            for e in r.entries.iter() {
                let want = verify != VerifyLevel::Fast && copied.contains(&e.destination);
                assert_eq!(e.hash.is_some(), want, "{e:?}");
            }
            match mode {
                // copy_file_range works inside any local Linux filesystem.
                FastCopy::Auto if cfg!(target_os = "linux") => {
                    assert_eq!(f.kernel_copied, with_data, "{f:?}");
                    assert_eq!(f.kernel_copied + f.streamed, files, "{f:?}");
                    assert!(
                        r.entries.iter().all(|e| e.notes.is_empty()
                            || e.notes.iter().all(|n| !n.contains("copied by FSBridge"))),
                        "copy_file_range refused inside one local filesystem"
                    );
                }
                FastCopy::Reflink => {
                    // Either cloned (Btrfs, XFS, APFS) or streamed with a note.
                    for e in r
                        .entries
                        .iter()
                        .filter(|e| copied.contains(&e.destination) && e.size.unwrap_or(0) > 0)
                    {
                        assert!(
                            e.notes
                                .iter()
                                .any(|n| n.contains("cloned") || n.contains("reflink unavailable")),
                            "{e:?}"
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

/// How the test sink answers kernel-copy requests.
#[derive(Clone)]
enum Kernel {
    /// Default trait methods: always `Unsupported`.
    Refuse,
    /// Fails with EIO (a real error, not a refusal).
    Eio,
    /// Copies (with the real native sink) from this decoy file instead of
    /// the source: wrong data written by "the kernel". Only the Linux
    /// test uses it (kernel copy is `copy_file_range`).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Decoy(PathBuf),
}

struct TestWriter(NativeWriter, Kernel);
struct TestSink(Box<dyn FileSink>, Kernel);

impl std::io::Write for TestSink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
impl FileSink for TestSink {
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
    fn copy_range_from(&mut self, src: &std::fs::File, off: u64, len: u64) -> std::io::Result<u64> {
        match &self.1 {
            Kernel::Refuse => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "test: EXDEV",
            )),
            Kernel::Eio => Err(std::io::Error::other("test: EIO")),
            Kernel::Decoy(p) => {
                let _ = src;
                self.0
                    .copy_range_from(&std::fs::File::open(p).unwrap(), off, len)
            }
        }
    }
    fn clone_file_from(&mut self, src: &std::fs::File, len: u64) -> std::io::Result<&'static str> {
        match &self.1 {
            Kernel::Refuse => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "test: EOPNOTSUPP",
            )),
            Kernel::Eio => Err(std::io::Error::other("test: EIO")),
            Kernel::Decoy(p) => {
                let _ = src;
                self.0
                    .clone_file_from(&std::fs::File::open(p).unwrap(), len)
            }
        }
    }
}
impl FilesystemWriter for TestWriter {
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
        Ok(Box::new(TestSink(
            self.0.create_file(p, o)?,
            self.1.clone(),
        )))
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

fn small_tree(dir: &Path) -> PathBuf {
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let data: Vec<u8> = (0..2_500_000u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(src.join("a.bin"), &data).unwrap();
    std::fs::write(src.join("b.txt"), b"hello fast copy\n").unwrap();
    std::fs::write(src.join("empty"), b"").unwrap();
    src
}

#[test]
fn kernel_refusal_falls_back_to_streaming() {
    let d = tempfile::tempdir().unwrap();
    let src = small_tree(d.path());
    let reader = NativeReader::new(&src).unwrap();
    for mode in [FastCopy::Auto, FastCopy::Reflink] {
        let dst = d.path().join(format!("dst-{mode:?}"));
        let w = TestWriter(NativeWriter::new(&dst).unwrap(), Kernel::Refuse);
        let opts = TransferOptions {
            fast_copy: mode,
            ..Default::default()
        };
        let r = run(&reader, &w, &opts);
        assert_eq!(r.status, TransferStatus::Success);
        let f = r.totals.fast_copy.clone().unwrap();
        assert_eq!((f.cloned, f.kernel_copied, f.streamed), (0, 0, 3), "{f:?}");
        for e in r
            .entries
            .iter()
            .filter(|e| e.kind == "regular" && e.size != Some(0))
        {
            assert!(
                e.notes.iter().any(|n| n.contains("copied by FSBridge")),
                "{e:?}"
            );
            assert!(e.hash.is_some());
        }
        let diff = compare(&of_dir(&src).unwrap(), &of_dir(&dst).unwrap(), &same_tree());
        assert!(diff.is_empty(), "{diff:#?}");
    }
}

#[test]
fn kernel_io_error_fails_the_file_without_fallback() {
    let d = tempfile::tempdir().unwrap();
    let src = small_tree(d.path());
    let reader = NativeReader::new(&src).unwrap();
    for mode in [FastCopy::Auto, FastCopy::Reflink] {
        let dst = d.path().join(format!("dst-{mode:?}"));
        let w = TestWriter(NativeWriter::new(&dst).unwrap(), Kernel::Eio);
        let opts = TransferOptions {
            fast_copy: mode,
            ..Default::default()
        };
        let r = run(&reader, &w, &opts);
        assert_eq!(r.status, TransferStatus::Partial, "{mode:?}");
        let failed: Vec<_> = r.failures().collect();
        // The empty file has no data range to copy in `auto` mode.
        assert!(failed.len() >= 2, "{failed:?}");
        for e in &failed {
            assert!(e.error.as_deref().unwrap_or("").contains("EIO"), "{e:?}");
            assert!(!dst.join(e.destination.trim_start_matches('/')).exists());
        }
    }
}

/// The kernel "copies" a decoy of the same size: `verified` and `strict`
/// must catch it (the source is hashed separately) and never commit the
/// file; `fast` cannot (size only), exactly like the streaming path.
#[cfg(target_os = "linux")]
#[test]
fn wrong_kernel_data_is_detected_and_never_committed() {
    let d = tempfile::tempdir().unwrap();
    let src = small_tree(d.path());
    let decoy = d.path().join("decoy.bin");
    let mut data = std::fs::read(src.join("a.bin")).unwrap();
    data[1_234_567] ^= 0x40;
    std::fs::write(&decoy, &data).unwrap();
    let only_a = d.path().join("only-a");
    std::fs::create_dir_all(&only_a).unwrap();
    std::fs::copy(src.join("a.bin"), only_a.join("a.bin")).unwrap();
    let reader = NativeReader::new(&only_a).unwrap();
    for verify in [
        VerifyLevel::Verified,
        VerifyLevel::Strict,
        VerifyLevel::Fast,
    ] {
        let dst = d.path().join(format!("dst-{verify:?}"));
        let w = TestWriter(
            NativeWriter::new(&dst).unwrap(),
            Kernel::Decoy(decoy.clone()),
        );
        let opts = TransferOptions {
            fast_copy: FastCopy::Auto,
            verify,
            ..Default::default()
        };
        let r = run(&reader, &w, &opts);
        if verify == VerifyLevel::Fast {
            assert_eq!(r.status, TransferStatus::Success);
            continue;
        }
        assert_eq!(r.status, TransferStatus::IntegrityFailure, "{verify:?}");
        let f: Vec<_> = r.failures().collect();
        assert_eq!(f.len(), 1);
        assert_eq!(
            f[0].status,
            fsbridge_transfer::OutcomeStatus::IntegrityFailed
        );
        assert!(f[0].error.as_deref().unwrap().contains("hash mismatch"));
        assert!(!dst.join("a.bin").exists(), "corrupt file committed");
    }
}

/// A source that is not a host directory never takes the kernel path.
#[test]
fn image_sources_always_stream() {
    struct NoHost(NativeReader);
    impl FilesystemReader for NoHost {
        fn info(&self) -> fsbridge_core::VolumeInfo {
            self.0.info()
        }
        fn capabilities(&self) -> Capabilities {
            self.0.capabilities()
        }
        fn root(&self) -> u64 {
            self.0.root()
        }
        fn metadata(&self, n: u64) -> fsbridge_core::Result<Metadata> {
            self.0.metadata(n)
        }
        fn read_dir(&self, n: u64) -> fsbridge_core::Result<Vec<fsbridge_core::DirEntry>> {
            self.0.read_dir(n)
        }
        fn read_at(&self, n: u64, o: u64, b: &mut [u8]) -> fsbridge_core::Result<usize> {
            self.0.read_at(n, o, b)
        }
        fn read_link(&self, n: u64) -> fsbridge_core::Result<Vec<u8>> {
            self.0.read_link(n)
        }
        // host_file: default (None), like every image-backed reader.
    }
    let d = tempfile::tempdir().unwrap();
    let src = small_tree(d.path());
    let reader = NoHost(NativeReader::new(&src).unwrap());
    let dst = d.path().join("dst");
    let r = run(
        &reader,
        &NativeWriter::new(&dst).unwrap(),
        &TransferOptions {
            fast_copy: FastCopy::Reflink,
            ..Default::default()
        },
    );
    assert_eq!(r.status, TransferStatus::Success);
    let f = r.totals.fast_copy.clone().unwrap();
    assert_eq!((f.cloned, f.kernel_copied, f.streamed), (0, 0, 3));
}
