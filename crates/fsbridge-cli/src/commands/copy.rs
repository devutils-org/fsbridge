use super::open_location;
use super::R;
use crate::exit;
use crate::output::{human_size, CliError, Out};
use fsbridge_core::{FilesystemReader, FilesystemWriter, FsName, ReaderExt, VPath};
use fsbridge_engine::{open_location_with, Location};
use fsbridge_native::NativeWriter;
use fsbridge_transfer::journal::{new_id, ResumeState, TransferHeader};
use fsbridge_transfer::{
    build_plan, execute, Action, Journal, Progress, TransferOptions, TransferReport, TransferStatus,
};
use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(clap::Args)]
pub struct CopyArgs {
    /// Source location (`disk.img:/path`, `disk.img@N:/path`, or host path).
    pub source: String,
    /// Destination host directory or file path.
    pub destination: String,
    /// Metadata policy: strict | compatible | preserve.
    #[arg(long, default_value = "compatible")]
    pub metadata: String,
    /// Verification level: fast | verified | strict, or a hash algorithm name (implies verified).
    #[arg(long, default_value = "verified")]
    pub verify: String,
    /// Hash algorithm: blake3 | sha256.
    #[arg(long, default_value = "blake3")]
    pub hash: String,
    /// Plan only; print what would happen.
    #[arg(long)]
    pub dry_run: bool,
    /// Concurrent file workers.
    #[arg(short, long, default_value_t = 4)]
    pub jobs: usize,
    /// I/O chunk size in KiB.
    #[arg(long, default_value_t = 1024)]
    pub chunk_kib: usize,
    /// Bandwidth limit (e.g. 50M, 1G, 500K bytes per second).
    #[arg(long)]
    pub bwlimit: Option<String>,
    /// Collision handling: fail | skip | rename.
    #[arg(long, default_value = "fail")]
    pub on_collision: String,
    /// Try to preserve uid/gid (requires root).
    #[arg(long)]
    pub preserve_owner: bool,
    /// Write holes as zeros instead of reproducing sparse files.
    #[arg(long)]
    pub no_sparse: bool,
    /// Skip the free-space check.
    #[arg(long)]
    pub no_space_check: bool,
    /// Do not record a journal (disables resume/verify by id).
    #[arg(long)]
    pub no_journal: bool,
    /// Print every planned entry (dry-run) / every outcome.
    #[arg(short, long)]
    pub verbose: bool,
    /// MiB of plan records (and of outcome records) kept in memory before
    /// they are moved to a temporary file (0 = always on disk).
    #[arg(long, default_value_t = fsbridge_transfer::DEFAULT_SPILL_THRESHOLD >> 20)]
    pub spill_threshold_mib: u64,
    /// Directory for those temporary files (default: <state dir>/spill).
    #[arg(long)]
    pub spill_dir: Option<PathBuf>,
    /// Kernel-side copy for host -> host transfers: never | auto
    /// (copy_file_range, may share extents on Btrfs/XFS) | reflink (clone:
    /// the copy shares the source's extents). Falls back to the normal copy
    /// when the kernel refuses; verification is unchanged (ADR 0011).
    #[arg(long, default_value = "never", value_name = "MODE")]
    pub fast_copy: String,
}

fn parse_rate(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mul) = match s.chars().last() {
        Some('K' | 'k') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M' | 'm') => (&s[..s.len() - 1], 1 << 20),
        Some('G' | 'g') => (&s[..s.len() - 1], 1 << 30),
        _ => (s, 1),
    };
    num.parse::<f64>()
        .map(|v| (v * mul as f64) as u64)
        .map_err(|_| format!("invalid rate '{s}'"))
}

fn options(a: &CopyArgs) -> Result<TransferOptions, CliError> {
    let mut o = TransferOptions {
        policy: a.metadata.parse()?,
        hash: a.hash.parse()?,
        workers: a.jobs.max(1),
        chunk_size: a.chunk_kib.clamp(4, 64 * 1024) * 1024,
        rate_limit: a
            .bwlimit
            .as_deref()
            .map(parse_rate)
            .transpose()?
            .unwrap_or(0),
        dry_run: a.dry_run,
        on_collision: a.on_collision.parse()?,
        preserve_owner: a.preserve_owner,
        sparse: !a.no_sparse,
        no_space_check: a.no_space_check,
        spill_threshold: a.spill_threshold_mib.saturating_mul(1 << 20),
        spill_dir: a.spill_dir.clone(),
        fast_copy: a.fast_copy.parse()?,
        ..Default::default()
    };
    match a.verify.parse::<fsbridge_integrity::VerifyLevel>() {
        Ok(v) => o.verify = v,
        Err(_) => {
            o.hash = a.verify.parse()?;
            o.verify = fsbridge_integrity::VerifyLevel::Verified;
        }
    }
    Ok(o)
}

/// cp-like destination semantics (see docs/cli.md):
/// * source dir, destination exists as dir -> copied *into* it as `dest/<name>`;
/// * source dir, destination missing       -> destination becomes the copy;
/// * source volume root (`img:/`)          -> contents merged into destination;
/// * source file, destination is a dir     -> `dest/<name>`; otherwise dest is the file path.
fn resolve_dest(src: &VPath, src_is_dir: bool, dest: &Path) -> Result<(PathBuf, VPath), CliError> {
    let dest_is_dir = dest.is_dir();
    if src_is_dir {
        match (dest_is_dir, src.file_name()) {
            (true, Some(n)) => Ok((dest.to_path_buf(), VPath::root().join(n))),
            _ => Ok((dest.to_path_buf(), VPath::root())),
        }
    } else if dest_is_dir {
        let n = src.file_name().cloned().ok_or("source has no file name")?;
        Ok((dest.to_path_buf(), VPath::root().join(&n)))
    } else {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = dest.file_name().ok_or("invalid destination")?;
        let n = FsName::new(name.to_string_lossy().as_bytes().to_vec())
            .ok_or("invalid destination name")?;
        Ok((parent.to_path_buf(), VPath::root().join(&n)))
    }
}

fn spawn_progress(
    p: Arc<Progress>,
    out: &Out,
) -> Option<(
    std::thread::JoinHandle<()>,
    Arc<std::sync::atomic::AtomicBool>,
)> {
    if out.quiet || !std::io::stderr().is_terminal() {
        return None;
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = stop.clone();
    let h = std::thread::spawn(move || {
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            let s = p.snapshot();
            let pct = if s.bytes_total > 0 {
                s.bytes_done as f64 * 100.0 / s.bytes_total as f64
            } else {
                100.0
            };
            eprint!(
                "\r\x1b[K[{pct:5.1}%] {} / {}  {}/s  files {}/{}  ETA {}",
                human_size(s.bytes_done),
                human_size(s.bytes_total),
                human_size(s.throughput_bps as u64),
                s.files_done,
                s.files_total,
                s.eta_s
                    .map(|e| format!("{e:.0}s"))
                    .unwrap_or_else(|| "-".into())
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        eprint!("\r\x1b[K");
    });
    Some((h, stop))
}

fn install_ctrlc(p: Arc<Progress>) {
    let _ = ctrlc::set_handler(move || {
        if p.is_cancelled() {
            std::process::exit(130);
        }
        eprintln!("\ninterrupt: stopping after in-flight chunks (press again to force); the transfer can be resumed");
        p.cancel();
    });
}

fn print_report(r: &TransferReport, out: &Out, verbose: bool) {
    if out.json {
        out.emit(r);
        return;
    }
    for i in &r.negotiation {
        out.line(format!(
            "negotiation: [{}] {:?}: {}",
            i.field, i.severity, i.detail
        ));
    }
    for b in r.blocking.iter().take(50) {
        out.line(format!("blocking: {b}"));
    }
    if r.blocking.len() > 50 {
        out.line(format!("blocking: ... and {} more", r.blocking.len() - 50));
    }
    let mut issues = 0;
    for e in r.entries.iter() {
        let interesting = verbose
            || !matches!(
                e.status,
                fsbridge_transfer::OutcomeStatus::Ok
                    | fsbridge_transfer::OutcomeStatus::AlreadyDone
                    | fsbridge_transfer::OutcomeStatus::NotAttempted
            )
            || e.issues
                .iter()
                .any(|i| i.severity >= fsbridge_metadata::Severity::Transformed);
        if !interesting {
            continue;
        }
        issues += 1;
        if issues > 200 && !verbose {
            continue;
        }
        let mut l = format!("{:?}: {}", e.status, e.source);
        if e.destination != e.source {
            l.push_str(&format!(" -> {}", e.destination));
        }
        if let Some(err) = &e.error {
            l.push_str(&format!(
                " [{}] {err}",
                e.error_code.as_deref().unwrap_or("")
            ));
        }
        out.line(l);
        for i in &e.issues {
            out.line(format!("    {:?} {}: {}", i.severity, i.field, i.detail));
        }
        for n in &e.notes {
            out.line(format!("    note: {n}"));
        }
    }
    if issues > 200 && !verbose {
        out.line(format!(
            "... {} more entries with issues (use --json or --verbose)",
            issues - 200
        ));
    }
    let t = &r.totals;
    out.line(format!(
        "{:?}: {} files, {} dirs, {} symlinks, {} hard links, {} skipped, {} failed, {} integrity failures; {} in {:.2}s ({:.1} MiB/s)",
        r.status, t.files, t.dirs, t.symlinks, t.hard_links, t.skipped, t.failed, t.integrity_failures,
        human_size(t.bytes_copied), r.duration_s, r.throughput_mib_s
    ));
    if let Some(f) = &t.fast_copy {
        out.line(format!(
            "fast copy ({}): {} cloned, {} copied by the kernel, {} copied by FSBridge",
            format!("{:?}", r.options.fast_copy).to_lowercase(),
            f.cloned,
            f.kernel_copied,
            f.streamed
        ));
    }
    if let Some(reason) = &r.reason {
        out.line(format!("reason: {reason}"));
    }
    if let Some(s) = &r.sidecar {
        out.line(format!("sidecar: {s}"));
    }
    if let Some(id) = &r.id {
        out.line(format!(
            "transfer id: {id}  (fsbridge resume {id} | fsbridge verify {id})"
        ));
    }
}

fn code_for(s: TransferStatus) -> u8 {
    s.exit_code() as u8
}

pub fn copy(a: &CopyArgs, out: &Out) -> R {
    let opts = options(a)?;
    let src_loc = Location::parse(&a.source)?;
    let dst_loc = Location::parse(&a.destination)?;
    if dst_loc.is_image() {
        return Err(CliError {
            code: "unsupported".into(),
            message: "writing into a disk image / foreign filesystem is not supported: FSBridge backends are read-only. Choose a host directory as destination.".into(),
        });
    }
    let (reader, src_path, src_fs) = open_location(&src_loc)?;
    let src_node = reader.resolve(&src_path, false)?;
    let src_is_dir = reader.metadata(src_node)?.is_dir();
    let (writer_root, dest_root) = resolve_dest(&src_path, src_is_dir, Path::new(&a.destination))?;
    if opts.dry_run && !writer_root.exists() {
        // Do not create anything in dry-run: plan against a non-existent dir.
        return dry_run_missing(
            reader.as_ref(),
            &src_path,
            &writer_root,
            &dest_root,
            &opts,
            out,
            a.verbose,
        );
    }
    let writer = NativeWriter::new(&writer_root)?;
    let journal = if opts.dry_run || a.no_journal {
        None
    } else {
        Some(Journal::create(TransferHeader {
            id: new_id(),
            source: a.source.clone(),
            destination: a.destination.clone(),
            writer_root: std::fs::canonicalize(&writer_root)
                .unwrap_or(writer_root.clone())
                .display()
                .to_string(),
            dest_root: dest_root.to_string(),
            options: opts.clone(),
            created: fsbridge_core::Timestamp::from_system_time(std::time::SystemTime::now())
                .to_rfc3339(),
            fsbridge_version: env!("CARGO_PKG_VERSION").into(),
            fat_utc_offset_minutes: super::cli_open_options().fat_utc_offset_minutes,
            btrfs_devices: super::cli_open_options()
                .btrfs_devices
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            btrfs_subvolume: super::cli_open_options().btrfs_subvolume,
        })?)
    };
    run_transfer(
        reader.as_ref(),
        &src_path,
        &writer,
        &dest_root,
        &opts,
        journal.as_ref(),
        &ResumeState::default(),
        &a.source,
        &a.destination,
        &src_fs,
        out,
        a.verbose,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_transfer(
    reader: &dyn FilesystemReader,
    src_path: &VPath,
    writer: &NativeWriter,
    dest_root: &VPath,
    opts: &TransferOptions,
    journal: Option<&Journal>,
    resume: &ResumeState,
    source: &str,
    destination: &str,
    src_fs: &str,
    out: &Out,
    verbose: bool,
) -> R {
    out.log("info", format!("planning {source} -> {destination}"));
    let plan = build_plan(reader, src_path, writer, dest_root, opts, resume)?;
    if opts.dry_run && !out.json {
        for e in plan.entries() {
            let e = e?;
            if verbose
                || !matches!(e.action, Action::CopyFile | Action::CreateDir)
                || !e.issues.is_empty()
            {
                out.line(format!(
                    "{:<10} {} -> {}",
                    action_name(&e.action),
                    e.src,
                    e.dest
                ));
                for i in &e.issues {
                    out.line(format!("    {:?} {}: {}", i.severity, i.field, i.detail));
                }
            }
        }
        out.line(format!(
            "plan: {} files ({}), {} dirs, {} symlinks, {} hard links, {} skipped, {} unreadable; free space at destination: {}",
            plan.files, human_size(plan.bytes_total), plan.dirs, plan.symlinks, plan.hard_links, plan.skipped, plan.errors,
            plan.available_space.map(human_size).unwrap_or_else(|| "unknown".into())
        ));
    }
    let progress = Arc::new(Progress::default());
    install_ctrlc(progress.clone());
    let pr = if opts.dry_run || !plan.blocking.is_empty() {
        None
    } else {
        spawn_progress(progress.clone(), out)
    };
    let labels = fsbridge_transfer::exec_labels(
        source,
        destination,
        src_fs,
        &writer.capabilities().filesystem,
    );
    let report = execute(
        reader, writer, &plan, opts, &progress, journal, resume, &labels,
    );
    if let Some((h, stop)) = pr {
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = h.join();
    }
    if let Some(j) = journal {
        if let Ok(p) = j.write_report(&report) {
            out.log("info", format!("report written to {}", p.display()));
        }
    }
    if opts.dry_run && !out.json {
        for b in &report.blocking {
            out.line(format!("blocking: {b}"));
        }
        out.line(if report.blocking.is_empty() {
            "dry-run: plan is executable".to_string()
        } else {
            "dry-run: plan would be REFUSED".to_string()
        });
        return Ok(if report.blocking.is_empty() {
            exit::OK
        } else {
            exit::REFUSED
        });
    }
    print_report(&report, out, verbose);
    Ok(code_for(report.status))
}

fn action_name(a: &Action) -> &'static str {
    match a {
        Action::CreateDir => "mkdir",
        Action::CopyFile => "copy",
        Action::Symlink { .. } => "symlink",
        Action::HardLink { .. } => "hardlink",
        Action::Special => "special",
        Action::Skip { .. } => "skip",
        Action::Error { .. } => "ERROR",
    }
}

fn dry_run_missing(
    reader: &dyn FilesystemReader,
    src: &VPath,
    root: &Path,
    dest_root: &VPath,
    opts: &TransferOptions,
    out: &Out,
    verbose: bool,
) -> R {
    // Probe capabilities on the nearest existing ancestor, read-only planning.
    let mut anc = root.to_path_buf();
    while !anc.exists() {
        if !anc.pop() {
            anc = PathBuf::from(".");
            break;
        }
    }
    let writer = DryWriter {
        caps: fsbridge_native::probe_capabilities_readonly(&anc), // dry-run writes nothing
        space: None,
    };
    let plan = build_plan(reader, src, &writer, dest_root, opts, &HashSet::new())?;
    if out.json {
        out.emit(&plan);
    } else {
        for e in plan.entries() {
            let e = e?;
            if verbose
                || !matches!(e.action, Action::CopyFile | Action::CreateDir)
                || !e.issues.is_empty()
            {
                out.line(format!(
                    "{:<10} {} -> {}",
                    action_name(&e.action),
                    e.src,
                    e.dest
                ));
                for i in &e.issues {
                    out.line(format!("    {:?} {}: {}", i.severity, i.field, i.detail));
                }
            }
        }
        for b in &plan.blocking {
            out.line(format!("blocking: {b}"));
        }
        out.line(format!("plan: {} files ({}), {} dirs, {} symlinks, {} hard links, {} skipped, {} unreadable (destination {} does not exist yet)",
            plan.files, human_size(plan.bytes_total), plan.dirs, plan.symlinks, plan.hard_links, plan.skipped, plan.errors, root.display()));
    }
    Ok(if plan.blocking.is_empty() {
        exit::OK
    } else {
        exit::REFUSED
    })
}

/// Writer stand-in for dry-runs into a destination that does not exist.
struct DryWriter {
    caps: fsbridge_core::Capabilities,
    space: Option<u64>,
}

impl FilesystemWriter for DryWriter {
    fn capabilities(&self) -> fsbridge_core::Capabilities {
        self.caps.clone()
    }
    fn exists(&self, _: &VPath) -> fsbridge_core::Result<Option<fsbridge_core::Metadata>> {
        Ok(None)
    }
    fn create_dir(&self, _: &VPath) -> fsbridge_core::Result<()> {
        Err(fsbridge_core::FsError::ReadOnly("dry-run".into()))
    }
    fn create_file(
        &self,
        _: &VPath,
        _: &fsbridge_core::WriteOptions,
    ) -> fsbridge_core::Result<Box<dyn fsbridge_core::FileSink>> {
        Err(fsbridge_core::FsError::ReadOnly("dry-run".into()))
    }
    fn symlink(&self, _: &VPath, _: &[u8]) -> fsbridge_core::Result<()> {
        Err(fsbridge_core::FsError::ReadOnly("dry-run".into()))
    }
    fn hard_link(&self, _: &VPath, _: &VPath) -> fsbridge_core::Result<()> {
        Err(fsbridge_core::FsError::ReadOnly("dry-run".into()))
    }
    fn apply_metadata(
        &self,
        _: &VPath,
        _: &fsbridge_core::Metadata,
        _: bool,
    ) -> fsbridge_core::Result<Vec<String>> {
        Ok(vec![])
    }
    fn set_xattr(&self, _: &VPath, _: &fsbridge_core::Xattr) -> fsbridge_core::Result<()> {
        Ok(())
    }
    fn open_read(&self, p: &VPath) -> fsbridge_core::Result<Box<dyn std::io::Read + Send>> {
        Err(fsbridge_core::FsError::NotFound(p.to_string()))
    }
    fn available_space(&self) -> Option<u64> {
        self.space
    }
    fn read_link(&self, p: &VPath) -> fsbridge_core::Result<Vec<u8>> {
        Err(fsbridge_core::FsError::NotFound(p.to_string()))
    }
    fn remove_file(&self, _: &VPath) -> fsbridge_core::Result<()> {
        Ok(())
    }
}

pub fn resume(id: &str, jobs: Option<usize>, out: &Out) -> R {
    // Records are folded as they are read: memory is the resume state only.
    let (journal, state) = Journal::open_state(id)?;
    let h = journal.header.clone();
    let Some(open_opts) = super::journaled_open_options(&h, id, out) else {
        return Ok(exit::USAGE);
    };
    if journal.torn_tail > 0 {
        out.log(
            "warn",
            format!(
                "journal of {id}: dropped a torn last record ({} bytes) left by an interrupted run",
                journal.torn_tail
            ),
        );
    }
    out.log(
        "info",
        format!(
            "resuming {id}: {} entries already done, {} partial file(s), {} to re-verify (interrupted while being put in place)",
            state.done.len(),
            state.checkpoints.len(),
            state.pending.len()
        ),
    );
    let mut opts = h.options.clone();
    if let Some(j) = jobs {
        opts.workers = j;
    }
    let src_loc = Location::parse(&h.source)?;
    let (reader, src_path, src_fs) = open_location_with(&src_loc, &open_opts)?;
    let writer = NativeWriter::new(&h.writer_root)?;
    let dest_root = VPath::parse(&h.dest_root)?;
    run_transfer(
        reader.as_ref(),
        &src_path,
        &writer,
        &dest_root,
        &opts,
        Some(&journal),
        &state,
        &h.source,
        &h.destination,
        &src_fs,
        out,
        false,
    )
}

pub fn verify(id: &str, out: &Out) -> R {
    // The journal is streamed by `verify_transfer`: only the header here.
    let (h, _) = Journal::read_header(id)?;
    let Some(open_opts) = super::journaled_open_options(&h, id, out) else {
        return Ok(exit::USAGE);
    };
    let (reader, _, _) = open_location_with(&Location::parse(&h.source)?, &open_opts)?;
    let writer = NativeWriter::new(&h.writer_root)?;
    let progress = Arc::new(Progress::default());
    install_ctrlc(progress.clone());
    let res = fsbridge_transfer::verify_transfer(reader.as_ref(), &writer, &h, &progress)?;
    if res.torn_tail > 0 {
        out.log(
            "warn",
            format!(
                "journal of {id}: ignored a torn last record ({} bytes) left by an interrupted run",
                res.torn_tail
            ),
        );
    }
    let mut integrity = false;
    if out.json {
        out.emit(&serde_json::json!({
            "id": id,
            "checked": res.checked,
            "ok": res.ok,
            "not_verified": res.not_verified,
            "cancelled": res.cancelled,
            "failures": &res.failures,
        }));
        for b in res.failures.iter() {
            integrity |= b?.status == fsbridge_transfer::OutcomeStatus::IntegrityFailed;
        }
    } else {
        for b in res.failures.iter() {
            let b = b?;
            integrity |= b.status == fsbridge_transfer::OutcomeStatus::IntegrityFailed;
            out.line(format!(
                "{:?}: {} [{}] {}",
                b.status,
                b.destination,
                b.error_code.as_deref().unwrap_or(""),
                b.error.as_deref().unwrap_or("")
            ));
        }
        out.line(format!(
            "verified {} entries: {} ok, {} failed{}{}",
            res.checked,
            res.ok,
            res.checked - res.ok,
            if res.not_verified > 0 {
                format!(
                    "; {} started but never completed (not verified, run `fsbridge resume {id}`)",
                    res.not_verified
                )
            } else {
                String::new()
            },
            if res.cancelled { "; CANCELLED" } else { "" }
        ));
    }
    Ok(if integrity {
        exit::INTEGRITY
    } else if res.cancelled {
        exit::CANCELLED
    } else if !res.failures.is_empty() {
        exit::PARTIAL
    } else {
        exit::OK
    })
}

pub fn list(out: &Out) -> R {
    let dir = fsbridge_transfer::state_dir().join("transfers");
    let mut rows = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            let mut status = None;
            let mut st = ResumeState::default();
            // Read-only: listing never rewrites a journal.
            let opened = Journal::read(&id, |r| {
                if let fsbridge_transfer::JournalRecord::Finished { status: s } = &r {
                    status = Some(s.clone());
                }
                st.apply(r);
            });
            match opened {
                Ok((h, _)) => {
                    let done = st.done.len();
                    rows.push(serde_json::json!({"id": id, "created": h.created, "source": h.source,
                        "destination": h.destination, "status": status.unwrap_or_else(|| "interrupted".into()), "entries_done": done}));
                }
                Err(e) => out.log("warn", format!("transfer {id}: journal unreadable: {e}")),
            }
        }
    }
    rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    if out.json {
        out.emit(&rows);
    } else {
        for r in rows {
            out.line(format!(
                "{}  {:<12} {} -> {} ({} done)",
                r["id"].as_str().unwrap_or(""),
                r["status"].as_str().unwrap_or(""),
                r["source"].as_str().unwrap_or(""),
                r["destination"].as_str().unwrap_or(""),
                r["entries_done"]
            ));
        }
    }
    Ok(exit::OK)
}
