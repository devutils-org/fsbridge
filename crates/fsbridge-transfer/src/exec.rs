//! Plan execution.

use crate::journal::{key as jkey, JournalRecord, ResumeState};
use crate::plan::{Action, Plan, PlanEntry};
use crate::rate::RateLimiter;
use crate::report::{
    outcome, EntryOutcome, OutcomeStatus, Outcomes, ReportEntries, Totals, TransferReport,
    TransferStatus,
};
use crate::store::RecordLog;
use crate::{Journal, Progress, TransferOptions};
use fsbridge_core::{
    FileSink, FileType, FilesystemReader, FilesystemWriter, FsError, ReaderExt, VPath, WriteOptions,
};
use fsbridge_integrity::{Hasher, VerifyLevel};
use fsbridge_metadata::sidecar::{hex, Sidecar, SidecarEntry, SIDECAR_DIR};
use fsbridge_metadata::{xattr_applicable, ApplyContext, Policy};
use std::io::Write;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Mutex;
use std::time::Instant;

pub struct Labels {
    pub source: String,
    pub destination: String,
    pub source_fs: String,
    pub destination_fs: String,
}

struct Ctx<'a> {
    reader: &'a dyn FilesystemReader,
    writer: &'a dyn FilesystemWriter,
    opts: &'a TransferOptions,
    progress: &'a Progress,
    journal: Option<&'a Journal>,
    resume: &'a ResumeState,
    rate: Option<RateLimiter>,
    actx: ApplyContext,
    dest_granularity: u64,
    dest_posix: bool,
    consecutive_dev_errors: AtomicU32,
    abort_reason: Mutex<Option<String>>,
}

enum CopyErr {
    /// Entry failed; continue with others.
    Failed(FsError),
    /// Content mismatch.
    Integrity(String),
    /// Whole transfer must stop.
    Fatal(FsError, String),
}

impl Ctx<'_> {
    fn abort(&self, reason: String) {
        let mut r = self.abort_reason.lock().unwrap_or_else(|e| e.into_inner());
        if r.is_none() {
            *r = Some(reason);
        }
        self.progress.cancel();
    }

    fn classify_read(&self, e: FsError) -> CopyErr {
        if matches!(e, FsError::Device(_)) {
            let n = self.consecutive_dev_errors.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= self.opts.max_consecutive_device_errors {
                let msg = format!(
                    "{n} consecutive source device errors: source unavailable (disconnected?)"
                );
                return CopyErr::Fatal(e, msg);
            }
        }
        CopyErr::Failed(e)
    }

    fn classify_write(&self, e: std::io::Error, ctx: &str) -> CopyErr {
        let fe = FsError::io(ctx.to_string(), e);
        if fe.code() == "no_space" {
            return CopyErr::Fatal(fe, "destination is full".into());
        }
        CopyErr::Failed(fe)
    }
}

/// A chunk produced by the reader side of the pipeline.
enum Chunk {
    Data(u64, Vec<u8>, usize),
    Hole(u64, u64),
    Err(CopyErr),
}

/// Segments `(offset, len, is_data)` covering `[0, size)`.
fn segments(ranges: Option<Vec<(u64, u64)>>, size: u64) -> Vec<(u64, u64, bool)> {
    let Some(r) = ranges else {
        return vec![(0, size, true)];
    };
    let mut out = Vec::new();
    let mut pos = 0;
    for (o, l) in r {
        let o = o.min(size);
        let end = (o + l).min(size);
        if o > pos {
            out.push((pos, o - pos, false));
        }
        if end > o.max(pos) {
            out.push((o.max(pos), end - o.max(pos), true));
        }
        pos = pos.max(end);
    }
    if pos < size {
        out.push((pos, size - pos, false));
    }
    out
}

fn produce(
    ctx: &Ctx,
    e: &PlanEntry,
    segs: &[(u64, u64, bool)],
    tx: SyncSender<Chunk>,
    pool: Receiver<Vec<u8>>,
) {
    let cs = ctx.opts.chunk_size as u64;
    for &(off, len, data) in segs {
        if !data {
            if tx.send(Chunk::Hole(off, len)).is_err() {
                return;
            }
            continue;
        }
        let mut pos = off;
        while pos < off + len {
            if ctx.progress.is_cancelled() {
                return;
            }
            let n = cs.min(off + len - pos) as usize;
            // Sized to the chunk actually read: a 1 KiB file does not
            // allocate (and zero) a whole `chunk_size` buffer.
            let mut buf = pool.try_recv().unwrap_or_default();
            if buf.len() < n {
                buf.resize(n, 0);
            }
            let mut got = 0;
            while got < n {
                match ctx
                    .reader
                    .read_at(e.node, pos + got as u64, &mut buf[got..n])
                {
                    Ok(0) => {
                        let _ = tx.send(Chunk::Err(CopyErr::Failed(FsError::corrupt(format!(
                            "unexpected end of file at {} (declared size {})",
                            pos + got as u64,
                            e.md.size
                        )))));
                        return;
                    }
                    Ok(k) => got += k,
                    Err(err) => {
                        let _ = tx.send(Chunk::Err(ctx.classify_read(err)));
                        return;
                    }
                }
            }
            ctx.consecutive_dev_errors.store(0, Ordering::SeqCst);
            if tx.send(Chunk::Data(pos, buf, n)).is_err() {
                return;
            }
            pos += n as u64;
        }
    }
}

fn hash_hole(h: &mut Hasher, len: u64) {
    let z = [0u8; 65536];
    let mut left = len;
    while left > 0 {
        let n = left.min(z.len() as u64) as usize;
        h.update(&z[..n]);
        left -= n as u64;
    }
}

/// Copy one regular file. Returns (bytes, hash, notes).
fn copy_file(
    ctx: &Ctx,
    e: &PlanEntry,
    allow_resume: bool,
) -> Result<(u64, Option<String>, Vec<String>), CopyErr> {
    let dest_key = jkey(&e.dest);
    let checkpoint = if allow_resume {
        ctx.resume.checkpoints.get(&dest_key).copied().unwrap_or(0)
    } else {
        0
    };
    let wopts = WriteOptions {
        durable: ctx.opts.verify == VerifyLevel::Strict,
        size_hint: Some(e.md.size),
        resume: checkpoint > 0,
    };
    let mut sink = ctx
        .writer
        .create_file(&e.dest, &wopts)
        .map_err(CopyErr::Failed)?;
    let res = copy_into(ctx, e, sink.as_mut(), checkpoint);
    match res {
        Ok((n, hash, notes)) => {
            sink.commit().map_err(|err| match err.code() {
                "no_space" => CopyErr::Fatal(err, "destination is full".into()),
                _ => CopyErr::Failed(err),
            })?;
            Ok((n, hash, notes))
        }
        Err(CopyErr::Fatal(err, why)) => {
            // Keep the partial file for resume.
            drop(sink);
            Err(CopyErr::Fatal(err, why))
        }
        Err(err) => {
            if ctx.progress.is_cancelled() {
                drop(sink); // keep .part for resume
            } else {
                sink.abort();
            }
            Err(err)
        }
    }
}

fn copy_into(
    ctx: &Ctx,
    e: &PlanEntry,
    sink: &mut dyn FileSink,
    checkpoint: u64,
) -> Result<(u64, Option<String>, Vec<String>), CopyErr> {
    let mut notes = Vec::new();
    let size = e.md.size;
    let want_hash = ctx.opts.verify != VerifyLevel::Fast;
    let mut hasher = want_hash.then(|| Hasher::new(ctx.opts.hash));
    // Resume: validate the already-written prefix against the source.
    let mut resume_from = 0u64;
    let mut prefix_check: Option<(String, Hasher)> = None;
    if checkpoint > 0 && sink.existing_len() >= checkpoint && checkpoint <= size {
        sink.truncate_to(checkpoint)
            .map_err(|x| ctx.classify_write(x, "truncate"))?;
        let mut rb = sink
            .read_back(false)
            .map_err(|x| ctx.classify_write(x, "read back"))?;
        let (dh, _) = fsbridge_integrity::hash_reader(ctx.opts.hash, &mut rb)
            .map_err(|x| ctx.classify_write(x, "read back"))?;
        drop(rb);
        prefix_check = Some((dh, Hasher::new(ctx.opts.hash)));
        resume_from = checkpoint;
        notes.push(format!("resumed at byte {checkpoint}"));
        // The prefix must also be hashed for the final hash, so force hashing.
        if hasher.is_none() {
            hasher = Some(Hasher::new(ctx.opts.hash));
        }
    } else if sink.existing_len() > 0 {
        sink.truncate_to(0)
            .map_err(|x| ctx.classify_write(x, "truncate"))?;
    }
    let ranges = if ctx.opts.sparse {
        ctx.reader
            .data_ranges(e.node)
            .map_err(|x| ctx.classify_read(x))?
    } else {
        None
    };
    let segs = segments(ranges, size);
    let mut written_to = resume_from; // logical position of the sink cursor
    let mut last_checkpoint = resume_from;
    // Files whose data fits in one chunk are read inline (no reader
    // thread): the channel then holds every chunk, at most `chunk_size`
    // bytes in total. Spawning a thread per small file costs time and, with
    // glibc, per-thread arena memory.
    let data_bytes: u64 = segs.iter().filter(|s| s.2).map(|s| s.1).sum();
    let inline = data_bytes <= ctx.opts.chunk_size as u64 && segs.len() <= 64;
    let (tx, rx) = sync_channel::<Chunk>(if inline { segs.len() + 1 } else { 2 });
    let (ptx, prx) = sync_channel::<Vec<u8>>(3);
    let mut result: Result<(), CopyErr> = Ok(());
    std::thread::scope(|s| {
        if inline {
            produce(ctx, e, &segs, tx, prx);
        } else {
            s.spawn(|| produce(ctx, e, &segs, tx, prx));
        }
        for chunk in rx.iter() {
            if ctx.progress.is_cancelled() {
                result = Err(CopyErr::Failed(FsError::Cancelled));
                break;
            }
            match chunk {
                Chunk::Err(err) => {
                    result = Err(err);
                    break;
                }
                Chunk::Hole(off, len) => {
                    if let Some(h) = hasher.as_mut() {
                        hash_hole(h, len);
                    }
                    if let Some((_, ph)) = prefix_check.as_mut() {
                        hash_hole(ph, resume_from.saturating_sub(off).min(len));
                    }
                    let start = off.max(resume_from);
                    if off + len > start {
                        let r = (|| -> std::io::Result<()> {
                            if written_to < start {
                                sink.skip_hole(start - written_to)?;
                            }
                            sink.skip_hole(off + len - start)
                        })();
                        if let Err(x) = r {
                            result = Err(ctx.classify_write(x, "write hole"));
                            break;
                        }
                        written_to = off + len;
                    }
                    ctx.progress.bytes_done.fetch_add(len, Ordering::Relaxed);
                }
                Chunk::Data(off, buf, n) => {
                    let data = &buf[..n];
                    if let Some(h) = hasher.as_mut() {
                        h.update(data);
                    }
                    if let Some((_, ph)) = prefix_check.as_mut() {
                        let take = resume_from.saturating_sub(off).min(n as u64) as usize;
                        ph.update(&data[..take]);
                    }
                    let end = off + n as u64;
                    if end > resume_from {
                        let skip = resume_from.saturating_sub(off) as usize;
                        if let Some(rl) = &ctx.rate {
                            rl.acquire(n - skip);
                        }
                        let r = (|| -> std::io::Result<()> {
                            let start = off + skip as u64;
                            if written_to < start {
                                sink.skip_hole(start - written_to)?;
                            }
                            sink.write_all(&data[skip..])
                        })();
                        if let Err(x) = r {
                            result = Err(ctx.classify_write(x, &format!("write {}", e.dest)));
                            break;
                        }
                        written_to = end;
                    }
                    ctx.progress
                        .bytes_done
                        .fetch_add(n as u64, Ordering::Relaxed);
                    // Periodic durable checkpoint for resume of large files.
                    if let Some(j) = ctx.journal {
                        if written_to - last_checkpoint >= ctx.opts.checkpoint_bytes
                            && sink.checkpoint().is_ok()
                        {
                            j.record(&JournalRecord::Checkpoint {
                                dest: e.dest.to_string(),
                                key: jkey(&e.dest),
                                offset: written_to,
                            });
                            last_checkpoint = written_to;
                        }
                    }
                    let _ = ptx.try_send(buf);
                }
            }
        }
        drop(rx);
    });
    result?;
    if let Some((dest_prefix, ph)) = prefix_check {
        if ph.finalize_hex() != dest_prefix {
            return Err(CopyErr::Failed(FsError::corrupt(
                "resume: partial destination does not match source; restarting file",
            )));
        }
    }
    // Fast: size check through read-back length; Verified/Strict: hash compare.
    let src_hash = hasher.map(|h| h.finalize_hex());
    match ctx.opts.verify {
        VerifyLevel::Fast => {
            let mut rb = sink
                .read_back(false)
                .map_err(|x| ctx.classify_write(x, "read back"))?;
            let n = std::io::copy(&mut rb, &mut std::io::sink())
                .map_err(|x| ctx.classify_write(x, "read back"))?;
            if n != size {
                return Err(CopyErr::Integrity(format!(
                    "destination size {n} != source size {size}"
                )));
            }
        }
        VerifyLevel::Verified | VerifyLevel::Strict => {
            let cold = ctx.opts.verify == VerifyLevel::Strict;
            let mut rb = sink
                .read_back(cold)
                .map_err(|x| ctx.classify_write(x, "read back"))?;
            let (dh, n) = fsbridge_integrity::hash_reader(ctx.opts.hash, &mut rb)
                .map_err(|x| ctx.classify_write(x, "read back"))?;
            if n != size {
                return Err(CopyErr::Integrity(format!(
                    "destination size {n} != source size {size}"
                )));
            }
            if Some(&dh) != src_hash.as_ref() {
                return Err(CopyErr::Integrity(format!(
                    "content hash mismatch: source {} destination {dh}",
                    src_hash.as_deref().unwrap_or("?")
                )));
            }
        }
    }
    Ok((size, src_hash, notes))
}

fn apply_meta(ctx: &Ctx, e: &PlanEntry) -> Vec<String> {
    let mut notes = match ctx
        .writer
        .apply_metadata(&e.dest, &e.md, ctx.opts.preserve_owner)
    {
        Ok(n) => n,
        Err(err) => vec![format!("metadata not applied: {err}")],
    };
    if ctx.writer.capabilities().extended_attributes.is_available()
        && e.md.file_type != FileType::Symlink
    {
        for x in &e.xattrs {
            if !xattr_applicable(&x.name, &ctx.actx) {
                notes.push(format!(
                    "xattr {} not applied (requires privileges)",
                    x.name
                ));
                continue;
            }
            if let Err(err) = ctx.writer.set_xattr(&e.dest, x) {
                notes.push(format!("xattr {} not applied: {err}", x.name));
            }
        }
        // Times must be re-applied: setting xattrs does not touch mtime, but be safe for atime.
    }
    notes
}

/// Strict mode: re-read destination metadata and compare what is representable.
fn strict_check(ctx: &Ctx, e: &PlanEntry) -> Result<(), String> {
    let d = ctx
        .writer
        .read_metadata(&e.dest)
        .map_err(|x| x.to_string())?;
    if d.file_type != e.md.file_type {
        return Err(format!("type {:?} != {:?}", d.file_type, e.md.file_type));
    }
    if e.md.file_type == FileType::Regular && d.size != e.md.size {
        return Err(format!("size {} != {}", d.size, e.md.size));
    }
    if ctx.dest_posix && e.md.file_type != FileType::Symlink {
        if let (Some(a), Some(b)) = (e.md.mode, d.mode) {
            let expect = if ctx.opts.preserve_owner && ctx.writer.capabilities().ownership {
                a
            } else {
                a & !0o6000
            };
            if expect != b {
                return Err(format!("mode {b:04o} != {expect:04o}"));
            }
        }
    }
    if let (Some(a), Some(b)) = (e.md.mtime, d.mtime) {
        if a.truncate(ctx.dest_granularity) != b.truncate(ctx.dest_granularity) {
            return Err(format!("mtime {} != {}", b.to_rfc3339(), a.to_rfc3339()));
        }
    }
    if ctx.writer.capabilities().extended_attributes.is_available()
        && e.md.file_type != FileType::Symlink
    {
        let got = ctx.writer.read_xattrs(&e.dest).map_err(|x| x.to_string())?;
        for x in e
            .xattrs
            .iter()
            .filter(|x| xattr_applicable(&x.name, &ctx.actx))
        {
            match got.iter().find(|g| g.name == x.name) {
                Some(g) if g.value == x.value => {}
                _ => return Err(format!("xattr {} missing or different", x.name)),
            }
        }
    }
    Ok(())
}

fn fail(mut o: EntryOutcome, err: &FsError) -> EntryOutcome {
    o.status = OutcomeStatus::Failed;
    o.error_code = Some(err.code().into());
    o.error = Some(err.to_string());
    o
}

/// Outcome recorded for an entry whose plan record could not be read back.
fn unreadable_entry(err: &FsError) -> EntryOutcome {
    EntryOutcome {
        source: String::new(),
        destination: String::new(),
        kind: String::new(),
        status: OutcomeStatus::Failed,
        error_code: Some(err.code().into()),
        error: Some(format!("cannot read the transfer plan back: {err}")),
        size: None,
        hash: None,
        issues: vec![],
        notes: vec![],
    }
}

/// Execute a plan. Never call with a plan that has `blocking` reasons unless
/// the caller explicitly decided so (the CLI refuses).
///
/// Memory: besides the plan, one compact outcome record per entry (kept in
/// memory up to `opts.spill_threshold` bytes, then spilled like the plan),
/// 9 bytes of outcome index per entry, and the work lists of this run
/// (16 bytes per regular file, 4 bytes per directory / link / special file).
#[allow(clippy::too_many_arguments)]
pub fn execute(
    reader: &dyn FilesystemReader,
    writer: &dyn FilesystemWriter,
    plan: &Plan,
    opts: &TransferOptions,
    progress: &Progress,
    journal: Option<&Journal>,
    resume: &ResumeState,
    labels: &Labels,
) -> TransferReport {
    let started =
        fsbridge_core::Timestamp::from_system_time(std::time::SystemTime::now()).to_rfc3339();
    let t0 = Instant::now();
    let dcaps = writer.capabilities();
    let ctx = Ctx {
        reader,
        writer,
        opts,
        progress,
        journal,
        resume,
        rate: RateLimiter::new(opts.rate_limit),
        actx: ApplyContext::current(),
        dest_granularity: dcaps.timestamp_granularity_ns,
        dest_posix: dcaps.posix_mode,
        consecutive_dev_errors: AtomicU32::new(0),
        abort_reason: Mutex::new(None),
    };
    let n = plan.len();
    let outcomes = Mutex::new(Outcomes::new(
        n,
        RecordLog::new(opts.spill_threshold, crate::plan::spill_dir(opts)),
    ));
    let lock = || outcomes.lock().unwrap_or_else(|e| e.into_inner());
    let set = |i: usize, o: EntryOutcome| {
        if let Err(err) = lock().set(i, &o) {
            ctx.abort(format!("cannot record the transfer outcome: {err}"));
        }
    };
    let store_abort = |err: &FsError| {
        ctx.abort(format!("cannot read the transfer plan back: {err}"));
    };
    progress
        .bytes_total
        .store(plan.bytes_total, Ordering::Relaxed);
    progress
        .files_total
        .store(plan.files + plan.hard_links, Ordering::Relaxed);

    let mut status_override = None;
    if !plan.blocking.is_empty() {
        status_override = Some(TransferStatus::Refused);
    } else if opts.dry_run {
        status_override = Some(TransferStatus::DryRun);
    }

    if status_override.is_none() {
        // Work lists (plan indices; the plan has fewer than 2^32 entries).
        let mut files: Vec<(u64, u32)> = Vec::new();
        let mut others: Vec<u32> = Vec::new();
        let mut dirs: Vec<u32> = Vec::new();
        // 1. directories (pre-order) and non-file entries.
        for (i, e) in plan.entries().enumerate() {
            if progress.is_cancelled() {
                break;
            }
            let e = match e {
                Ok(e) => e,
                Err(err) => {
                    store_abort(&err);
                    break;
                }
            };
            match &e.action {
                Action::CreateDir => {
                    dirs.push(i as u32);
                    let o = outcome(&e, OutcomeStatus::Ok);
                    match writer.create_dir(&e.dest) {
                        Ok(()) => set(i, o),
                        Err(err) => set(i, fail(o, &err)),
                    }
                }
                Action::Skip { reason } => {
                    let mut o = outcome(&e, OutcomeStatus::Skipped);
                    o.notes.push(reason.clone());
                    set(i, o);
                }
                Action::Error { code, message } => {
                    let mut o = outcome(&e, OutcomeStatus::Failed);
                    o.error_code = Some(code.clone());
                    o.error = Some(message.clone());
                    set(i, o);
                }
                Action::CopyFile => files.push((e.md.size, i as u32)),
                Action::Symlink { .. } | Action::Special | Action::HardLink { .. } => {
                    others.push(i as u32)
                }
            }
        }
        // 2. regular files, largest first (ties in plan order), bounded worker pool.
        files.sort_by_key(|&(size, _)| std::cmp::Reverse(size));
        let next = AtomicUsize::new(0);
        let workers = opts.workers.clamp(1, 64);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    if progress.is_cancelled() {
                        return;
                    }
                    let k = next.fetch_add(1, Ordering::SeqCst);
                    let Some(&(_, i)) = files.get(k) else { return };
                    let i = i as usize;
                    let o = match plan.entry(i) {
                        Ok(e) => run_file(&ctx, &e),
                        Err(err) => {
                            store_abort(&err);
                            unreadable_entry(&err)
                        }
                    };
                    progress.files_done.fetch_add(1, Ordering::Relaxed);
                    if matches!(
                        o.status,
                        OutcomeStatus::Failed | OutcomeStatus::IntegrityFailed
                    ) {
                        progress.errors.fetch_add(1, Ordering::Relaxed);
                    }
                    set(i, o);
                });
            }
        });
        drop(files);
        // 3. symlinks, specials, hard links (plan order).
        for &i in &others {
            if progress.is_cancelled() {
                break;
            }
            let i = i as usize;
            let e = match plan.entry(i) {
                Ok(e) => e,
                Err(err) => {
                    store_abort(&err);
                    set(i, unreadable_entry(&err));
                    break;
                }
            };
            match &e.action {
                Action::Symlink { .. } => {
                    let mut o = outcome(&e, OutcomeStatus::Ok);
                    let t = e.link_target.as_deref().unwrap_or_default();
                    if writer.exists(&e.dest).ok().flatten().is_some()
                        && ctx.resume.done.contains_key(&jkey(&e.dest))
                    {
                        o.status = OutcomeStatus::AlreadyDone;
                        set(i, o);
                        continue;
                    }
                    match writer.symlink(&e.dest, t) {
                        Ok(()) => {
                            if t.first() == Some(&b'/') {
                                o.notes.push("absolute symlink target now refers to the host filesystem namespace".into());
                            }
                            o.notes.extend(apply_meta(&ctx, &e));
                            if let Some(j) = journal {
                                j.record(&JournalRecord::Done {
                                    dest: e.dest.to_string(),
                                    key: jkey(&e.dest),
                                    src_hex: hex(&e.src.to_bytes()),
                                    size: 0,
                                    hash: None,
                                });
                            }
                            set(i, o)
                        }
                        Err(err) => set(i, fail(o, &err)),
                    }
                }
                Action::Special => {
                    let mut o = outcome(&e, OutcomeStatus::Ok);
                    match writer.create_special(&e.dest, &e.md) {
                        Ok(()) => {
                            o.notes.extend(apply_meta(&ctx, &e));
                            set(i, o)
                        }
                        Err(FsError::Unsupported(m)) => {
                            o.status = OutcomeStatus::Skipped;
                            o.notes.push(m);
                            set(i, o)
                        }
                        Err(err) => set(i, fail(o, &err)),
                    }
                }
                Action::HardLink { of } => {
                    let first_ok = matches!(
                        lock().status(*of),
                        Some(OutcomeStatus::Ok | OutcomeStatus::AlreadyDone)
                    );
                    let mut o = outcome(&e, OutcomeStatus::Ok);
                    if ctx.resume.done.contains_key(&jkey(&e.dest))
                        && writer.exists(&e.dest).ok().flatten().is_some()
                    {
                        o.status = OutcomeStatus::AlreadyDone;
                    } else if first_ok {
                        let linked = plan
                            .entry(*of)
                            .and_then(|first| writer.hard_link(&first.dest, &e.dest));
                        match linked {
                            Ok(()) => {
                                if let Some(j) = journal {
                                    j.record(&JournalRecord::Done {
                                        dest: e.dest.to_string(),
                                        key: jkey(&e.dest),
                                        src_hex: hex(&e.src.to_bytes()),
                                        size: e.md.size,
                                        hash: None,
                                    });
                                }
                            }
                            Err(err) => {
                                o.notes
                                    .push(format!("hard link failed ({err}); copied instead"));
                                o = run_file_with(&ctx, &e, o);
                            }
                        }
                    } else {
                        o.notes
                            .push("first link was not transferred; copied independently".into());
                        o = run_file_with(&ctx, &e, o);
                    }
                    progress.files_done.fetch_add(1, Ordering::Relaxed);
                    set(i, o);
                }
                _ => {}
            }
        }
        drop(others);
        // 4. directory metadata bottom-up (children were added after creation).
        if !progress.is_cancelled() {
            for &i in dirs.iter().rev() {
                let i = i as usize;
                let e = match plan.entry(i) {
                    Ok(e) => e,
                    Err(err) => {
                        store_abort(&err);
                        break;
                    }
                };
                let notes = apply_meta(&ctx, &e);
                if notes.is_empty() {
                    continue;
                }
                let mut g = lock();
                let mut o = outcome(&e, OutcomeStatus::Ok);
                match g.fill(i, &mut o) {
                    Ok(true) => {
                        o.notes.extend(notes);
                        if let Err(err) = g.set(i, &o) {
                            drop(g);
                            ctx.abort(format!("cannot record the transfer outcome: {err}"));
                            break;
                        }
                    }
                    Ok(false) => {}
                    Err(err) => {
                        drop(g);
                        ctx.abort(format!("cannot read the transfer outcome back: {err}"));
                        break;
                    }
                }
            }
        }
    }

    // 5. preserve: sidecar manifest.
    let mut sidecar_path = None;
    if status_override.is_none() && opts.policy == Policy::Preserve && !progress.is_cancelled() {
        match write_sidecar(writer, plan, labels, journal.map(|j| j.header.id.as_str())) {
            Ok(p) => sidecar_path = Some(p),
            Err(err) => {
                let reason = format!("sidecar manifest could not be written: {err}");
                ctx.abort_reason
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(reason);
            }
        }
    }

    // Report.
    let outcomes = outcomes.into_inner().unwrap_or_else(|e| e.into_inner());
    let entries = ReportEntries::new(plan.clone(), outcomes);
    let failed = entries.count(OutcomeStatus::Failed);
    let integ = entries.count(OutcomeStatus::IntegrityFailed);
    let skipped = entries.count(OutcomeStatus::Skipped);
    let abort = ctx
        .abort_reason
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let status = if let Some(s) = status_override {
        s
    } else if progress.is_cancelled() {
        TransferStatus::Cancelled
    } else if integ > 0 {
        TransferStatus::IntegrityFailure
    } else if failed > 0 || abort.is_some() {
        TransferStatus::Partial
    } else {
        TransferStatus::Success
    };
    let dur = t0.elapsed().as_secs_f64();
    let copied = progress.bytes_done.load(Ordering::Relaxed);
    if let Some(j) = journal {
        j.record(&JournalRecord::Finished {
            status: format!("{status:?}").to_lowercase(),
        });
        j.flush();
    }
    TransferReport {
        id: journal.map(|j| j.header.id.clone()),
        source: labels.source.clone(),
        destination: labels.destination.clone(),
        status,
        reason: abort.or_else(|| {
            (status == TransferStatus::Refused)
                .then(|| format!("{} blocking issue(s)", plan.blocking.len()))
        }),
        options: opts.clone(),
        started,
        duration_s: dur,
        throughput_mib_s: if dur > 0.0 {
            copied as f64 / dur / 1048576.0
        } else {
            0.0
        },
        totals: Totals {
            files: plan.files,
            dirs: plan.dirs,
            symlinks: plan.symlinks,
            hard_links: plan.hard_links,
            skipped,
            failed,
            integrity_failures: integ,
            bytes_planned: plan.bytes_total,
            bytes_copied: copied,
        },
        negotiation: plan.negotiation.clone(),
        blocking: plan.blocking.clone(),
        sidecar: sidecar_path,
        entries,
    }
}

fn run_file(ctx: &Ctx, e: &PlanEntry) -> EntryOutcome {
    run_file_with(ctx, e, outcome(e, OutcomeStatus::Ok))
}

fn run_file_with(ctx: &Ctx, e: &PlanEntry, mut o: EntryOutcome) -> EntryOutcome {
    let key = jkey(&e.dest);
    // Resume: already completed by a previous run?
    if let Some((size, hash)) = ctx.resume.done.get(&key) {
        if let Ok(Some(d)) = ctx.writer.exists(&e.dest) {
            if d.size == size && size == e.md.size {
                o.status = OutcomeStatus::AlreadyDone;
                o.hash = hash;
                ctx.progress
                    .bytes_done
                    .fetch_add(e.md.size, Ordering::Relaxed);
                return o;
            }
        }
    }
    let mut attempt = copy_file(ctx, e, true);
    if let Err(CopyErr::Failed(FsError::Corrupt(m))) = &attempt {
        if m.starts_with("resume:") {
            o.notes.push(m.clone());
            attempt = copy_file(ctx, e, false);
        }
    }
    match attempt {
        Ok((_, hash, notes)) => {
            o.hash = hash.clone();
            o.notes.extend(notes);
            o.notes.extend(apply_meta(ctx, e));
            if ctx.opts.verify == VerifyLevel::Strict {
                if let Err(m) = strict_check(ctx, e) {
                    o.status = OutcomeStatus::Failed;
                    o.error_code = Some("metadata_mismatch".into());
                    o.error = Some(m);
                }
            }
            if let Some(j) = ctx.journal {
                if o.status == OutcomeStatus::Ok {
                    j.record(&JournalRecord::Done {
                        dest: e.dest.to_string(),
                        key,
                        src_hex: hex(&e.src.to_bytes()),
                        size: e.md.size,
                        hash,
                    });
                }
            }
        }
        Err(CopyErr::Failed(err)) => {
            if let Some(j) = ctx.journal {
                j.record(&JournalRecord::Failed {
                    dest: e.dest.to_string(),
                    key,
                    code: err.code().into(),
                    message: err.to_string(),
                });
            }
            o = fail(o, &err);
        }
        Err(CopyErr::Integrity(m)) => {
            if let Some(j) = ctx.journal {
                j.record(&JournalRecord::Failed {
                    dest: e.dest.to_string(),
                    key,
                    code: "integrity".into(),
                    message: m.clone(),
                });
            }
            o.status = OutcomeStatus::IntegrityFailed;
            o.error_code = Some("integrity".into());
            o.error = Some(m);
        }
        Err(CopyErr::Fatal(err, why)) => {
            ctx.abort(why);
            o = fail(o, &err);
        }
    }
    o
}

/// Streams the sidecar manifest (same JSON layout as [`Sidecar`]) without
/// building the entry list in memory.
struct SidecarSer<'a> {
    sc: &'a Sidecar,
    plan: &'a Plan,
    root: &'a VPath,
}

/// Serializes the `entries` array of the sidecar from the plan store.
struct SidecarEntriesSer<'a>(&'a SidecarSer<'a>);

impl SidecarSer<'_> {
    fn rel(&self, i: usize) -> Result<String, FsError> {
        Ok(self
            .plan
            .entry(i)?
            .dest
            .strip_prefix(self.root)
            .unwrap_or_default()
            .to_string())
    }

    fn entry(&self, i: usize, e: PlanEntry) -> Result<SidecarEntry, FsError> {
        let hard_link_of = match e.action {
            Action::HardLink { of } => Some(self.rel(of)?),
            _ => match e
                .md
                .file_id
                .filter(|_| e.md.nlink.unwrap_or(1) > 1)
                .and_then(|fid| self.plan.first_link(fid))
                .filter(|&p| p != i)
            {
                Some(p) => Some(self.rel(p)?),
                None => None,
            },
        };
        let rel = e
            .dest
            .strip_prefix(self.root)
            .unwrap_or_else(|| e.dest.clone());
        Ok(SidecarEntry {
            dest_path: rel.to_string(),
            source_path_hex: hex(&e.src.to_bytes()),
            source_path: e.src.to_string(),
            file_type: e.md.file_type,
            symlink_target_hex: e.link_target.as_ref().map(|t| hex(t)),
            hard_link_of,
            not_created: matches!(e.action, Action::Skip { .. }),
            metadata: e.md,
            xattrs: e.xattrs,
            issues: e.issues,
        })
    }
}

impl serde::Serialize for SidecarEntriesSer<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error, SerializeSeq};
        let mut seq = s.serialize_seq(None)?;
        for (i, e) in self.0.plan.entries().enumerate() {
            let e = e.map_err(S::Error::custom)?;
            if matches!(e.action, Action::Error { .. }) {
                continue;
            }
            seq.serialize_element(&self.0.entry(i, e).map_err(S::Error::custom)?)?;
        }
        seq.end()
    }
}

impl serde::Serialize for SidecarSer<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let sc = self.sc;
        let mut st = s.serialize_struct("Sidecar", 7)?;
        st.serialize_field("format", &sc.format)?;
        st.serialize_field("version", &sc.version)?;
        st.serialize_field("created", &sc.created)?;
        st.serialize_field("source", &sc.source)?;
        st.serialize_field("source_filesystem", &sc.source_filesystem)?;
        st.serialize_field("destination_filesystem", &sc.destination_filesystem)?;
        st.serialize_field("entries", &SidecarEntriesSer(self))?;
        st.end()
    }
}

fn write_sidecar(
    writer: &dyn FilesystemWriter,
    plan: &Plan,
    labels: &Labels,
    id: Option<&str>,
) -> Result<String, FsError> {
    let first = if plan.is_empty() {
        None
    } else {
        Some(plan.entry(0)?)
    };
    let root = first.as_ref().map(|e| e.dest.clone()).unwrap_or_default();
    let sc = Sidecar::new(
        labels.source.clone(),
        labels.source_fs.clone(),
        labels.destination_fs.clone(),
    );
    let dir = if root.is_root() || first.as_ref().is_some_and(|e| e.md.is_dir()) {
        root.clone()
    } else {
        root.parent().unwrap_or_default()
    };
    let scdir = dir.join(&fsbridge_core::FsName::new(SIDECAR_DIR).unwrap());
    writer.create_dir(&scdir)?;
    let name = match id {
        Some(id) => format!("metadata-v1-{id}.json"),
        None => "metadata-v1.json".to_string(),
    };
    let path = scdir.join(&fsbridge_core::FsName::new(name).unwrap());
    let mut sink = writer.create_file(
        &path,
        &WriteOptions {
            durable: true,
            ..Default::default()
        },
    )?;
    let body = SidecarSer {
        sc: &sc,
        plan,
        root: &root,
    };
    let written = (|| -> std::io::Result<()> {
        let mut w = std::io::BufWriter::with_capacity(1 << 20, &mut sink);
        serde_json::to_writer_pretty(&mut w, &body)?;
        w.flush()
    })();
    if let Err(e) = written {
        sink.abort();
        return Err(FsError::io("sidecar", e));
    }
    sink.commit()?;
    Ok(path.to_string())
}

/// Re-verify a finished transfer from its journal: re-hash source and
/// destination of every completed file.
pub fn verify_transfer(
    reader: &dyn FilesystemReader,
    writer: &dyn FilesystemWriter,
    journal: &Journal,
    records: &[JournalRecord],
    progress: &Progress,
) -> Vec<EntryOutcome> {
    let algo = journal.header.options.hash;
    let mut out = Vec::new();
    let state = ResumeState::from_records(records);
    let mut srcmap = std::collections::HashMap::new();
    for r in records {
        if let JournalRecord::Done { key, src_hex, .. } = r {
            srcmap.insert(key.clone(), src_hex.clone());
        }
    }
    let mut keys: Vec<_> = state.done.keys().collect();
    keys.sort();
    for dest in keys {
        let dest_bytes = fsbridge_metadata::sidecar::unhex(&dest).unwrap_or_default();
        let dest_path = VPath::parse_bytes(&dest_bytes).unwrap_or_default();
        if progress.is_cancelled() {
            break;
        }
        let Some((size, jhash)) = state.done.get(&dest) else {
            continue;
        };
        let src = srcmap
            .get(&dest)
            .and_then(|h| fsbridge_metadata::sidecar::unhex(h))
            .unwrap_or_default();
        let mut o = EntryOutcome {
            source: String::from_utf8_lossy(&src).into_owned(),
            destination: dest_path.to_string(),
            kind: "file".into(),
            status: OutcomeStatus::Ok,
            error_code: None,
            error: None,
            size: Some(size),
            hash: jhash.clone(),
            issues: vec![],
            notes: vec![],
        };
        let r = (|| -> Result<Option<String>, FsError> {
            let vp = VPath::parse_bytes(&src)?;
            let node = reader.resolve(&vp, false)?;
            let md = reader.metadata(node)?;
            if md.file_type != FileType::Regular {
                return Ok(None);
            }
            let mut h = Hasher::new(algo);
            let mut buf = vec![0u8; 1 << 20];
            let mut off = 0;
            while off < md.size {
                let k = reader.read_at(node, off, &mut buf)?;
                if k == 0 {
                    return Err(FsError::corrupt("short read"));
                }
                h.update(&buf[..k]);
                off += k as u64;
            }
            let sh = h.finalize_hex();
            let mut rd = writer.open_read(&dest_path)?;
            let (dh, _) = fsbridge_integrity::hash_reader(algo, &mut rd)
                .map_err(|e| FsError::io(dest_path.to_string(), e))?;
            if sh != dh {
                return Err(FsError::corrupt(format!("source {sh} != destination {dh}")));
            }
            if let Some(j) = &jhash {
                if *j != sh {
                    return Err(FsError::corrupt(format!(
                        "journal hash {j} != current {sh}"
                    )));
                }
            }
            Ok(Some(sh))
        })();
        match r {
            Ok(h) => {
                if h.is_some() {
                    o.hash = h;
                }
            }
            Err(e) => {
                o.status = if e.code() == "corrupt" {
                    OutcomeStatus::IntegrityFailed
                } else {
                    OutcomeStatus::Failed
                };
                o.error_code = Some(e.code().into());
                o.error = Some(e.to_string());
            }
        }
        out.push(o);
    }
    out
}
