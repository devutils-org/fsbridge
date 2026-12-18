//! Plan execution.

use crate::journal::{key as jkey, JournalRecord, ResumeState};
use crate::plan::{Action, Plan, PlanEntry};
use crate::rate::RateLimiter;
use crate::report::{
    outcome, EntryOutcome, OutcomeStatus, Outcomes, ReportEntries, Totals, TransferReport,
    TransferStatus,
};
use crate::store::RecordLog;
use crate::{FastCopy, Journal, Progress, TransferOptions};
use fsbridge_core::{
    FileSink, FileType, FilesystemReader, FilesystemWriter, FsError, VPath, WriteOptions,
};
use fsbridge_integrity::{Hasher, VerifyLevel};
use fsbridge_metadata::sidecar::{hex, Sidecar, SidecarEntry, SIDECAR_DIR};
use fsbridge_metadata::{xattr_applicable, ApplyContext, Policy};
use std::io::Write;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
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
    /// Files committed per copy path (only reported with `--fast-copy`).
    by_path: [AtomicU64; 3],
}

/// How a file's data reached the destination.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CopyPath {
    Stream = 0,
    Kernel = 1,
    Clone = 2,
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
    /// Append a record; a journal that cannot be written stops the transfer
    /// (resume would not be reliable any more).
    fn journal(&self, r: &JournalRecord) {
        if let Some(j) = self.journal {
            if let Err(err) = j.record(r) {
                self.abort(format!("cannot write the transfer journal: {err}"));
            }
        }
    }

    /// Record that `dest` is about to be put in place. Must succeed before
    /// the entry appears under its final name: a killed run then leaves a
    /// `started` record that lets `resume` recognise (and re-verify) it.
    /// Flushed to stable storage at `strict` (power-loss ordering).
    fn journal_started(&self, dest: &VPath) -> Result<(), CopyErr> {
        let Some(j) = self.journal else {
            return Ok(());
        };
        let r = JournalRecord::Started {
            dest: dest.to_string(),
            key: jkey(dest),
        };
        let res = if self.opts.verify == VerifyLevel::Strict {
            j.record_durable(&r)
        } else {
            j.record(&r)
        };
        res.map_err(|err| {
            let why = format!("cannot write the transfer journal: {err}");
            CopyErr::Fatal(FsError::io("transfer journal", err), why)
        })
    }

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
    let mut path = CopyPath::Stream;
    let res = copy_into(ctx, e, sink.as_mut(), checkpoint, &mut path)
        .and_then(|ok| ctx.journal_started(&e.dest).map(|()| ok));
    match res {
        Ok((n, hash, notes)) => {
            sink.commit().map_err(|err| match err.code() {
                "no_space" => CopyErr::Fatal(err, "destination is full".into()),
                _ => CopyErr::Failed(err),
            })?;
            ctx.by_path[path as usize].fetch_add(1, Ordering::Relaxed);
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
    path: &mut CopyPath,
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
    // Opt-in kernel-side copy (host source, fresh file only: a resumed
    // file keeps the streaming path that re-validates its prefix).
    // Files without data (empty, all holes) have nothing to offload.
    let has_data = segs.iter().any(|s| s.2 && s.1 > 0);
    if resume_from == 0 && has_data && !ctx.opts.fast_copy.is_never() {
        if let Some(src) = ctx.reader.host_file(e.node) {
            match kernel_copy(ctx, e, sink, &src, &segs)? {
                Fast::Done(how, note) => {
                    *path = how;
                    notes.extend(note);
                    let src_hash = verify_dest(ctx, e, sink, want_hash)?;
                    return Ok((size, src_hash, notes));
                }
                Fast::Fallback(why) => {
                    notes.push(why);
                    sink.truncate_to(0)
                        .map_err(|x| ctx.classify_write(x, "truncate"))?;
                }
            }
        }
    }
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
                            // A checkpoint that cannot be recorded only costs
                            // resume progress; the `started` record before
                            // the commit stops the transfer if the journal
                            // stays unwritable.
                            let r = j.record(&JournalRecord::Checkpoint {
                                dest: e.dest.to_string(),
                                key: jkey(&e.dest),
                                offset: written_to,
                            });
                            if r.is_ok() {
                                last_checkpoint = written_to;
                            }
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
    let src_hash = hasher.map(|h| h.finalize_hex());
    check_dest(ctx, sink, size, src_hash.as_deref())?;
    Ok((size, src_hash, notes))
}

/// Post-copy check. Fast: size through the read-back length;
/// Verified/Strict: size and hash of the read-back against `src_hash`.
fn check_dest(
    ctx: &Ctx,
    sink: &mut dyn FileSink,
    size: u64,
    src_hash: Option<&str>,
) -> Result<(), CopyErr> {
    let (n, dh) = dest_digest(ctx, sink)?;
    if n != size {
        return Err(CopyErr::Integrity(format!(
            "destination size {n} != source size {size}"
        )));
    }
    if let Some(dh) = dh {
        if Some(dh.as_str()) != src_hash {
            return Err(CopyErr::Integrity(format!(
                "content hash mismatch: source {} destination {dh}",
                src_hash.unwrap_or("?")
            )));
        }
    }
    Ok(())
}

/// Read the destination back: (length, hash unless `fast`). `strict`
/// asks the sink for a cold read (fsync + cache eviction).
fn dest_digest(ctx: &Ctx, sink: &mut dyn FileSink) -> Result<(u64, Option<String>), CopyErr> {
    let level = ctx.opts.verify;
    let mut rb = sink
        .read_back(level == VerifyLevel::Strict)
        .map_err(|x| ctx.classify_write(x, "read back"))?;
    if level == VerifyLevel::Fast {
        let n = std::io::copy(&mut rb, &mut std::io::sink())
            .map_err(|x| ctx.classify_write(x, "read back"))?;
        return Ok((n, None));
    }
    let (dh, n) = fsbridge_integrity::hash_reader(ctx.opts.hash, &mut rb)
        .map_err(|x| ctx.classify_write(x, "read back"))?;
    Ok((n, Some(dh)))
}

/// Result of a kernel-side copy attempt.
enum Fast {
    /// Data is in the sink; verification still to do.
    Done(CopyPath, Option<String>),
    /// The kernel refused (reason); the sink must be reset and streamed.
    Fallback(String),
}

/// Kernel-side copy of `src` into `sink` (ADR 0011). Refusals of the kind
/// "not possible here" (EXDEV, EOPNOTSUPP, EINVAL, ...) become
/// [`Fast::Fallback`]; real I/O errors fail the file as write errors.
fn kernel_copy(
    ctx: &Ctx,
    e: &PlanEntry,
    sink: &mut dyn FileSink,
    src: &std::fs::File,
    segs: &[(u64, u64, bool)],
) -> Result<Fast, CopyErr> {
    let size = e.md.size;
    let unsupported = |x: &std::io::Error| x.kind() == std::io::ErrorKind::Unsupported;
    match ctx.opts.fast_copy {
        FastCopy::Never => Ok(Fast::Fallback("fast copy disabled".into())),
        FastCopy::Reflink => match sink.clone_file_from(src, size) {
            Ok(how) => {
                ctx.progress.bytes_done.fetch_add(size, Ordering::Relaxed);
                Ok(Fast::Done(
                    CopyPath::Clone,
                    Some(format!(
                        "data cloned ({how}): shares its extents with the source"
                    )),
                ))
            }
            Err(x) if unsupported(&x) => Ok(Fast::Fallback(format!(
                "reflink unavailable ({x}): copied by FSBridge"
            ))),
            Err(x) => Err(ctx.classify_write(x, &format!("clone {}", e.dest))),
        },
        FastCopy::Auto => {
            // Bounded steps: cancellation, progress, rate limit, checkpoints.
            let step: u64 = if ctx.rate.is_some() {
                ctx.opts.chunk_size as u64
            } else {
                64 << 20
            };
            let mut counted = 0u64;
            let mut last_checkpoint = 0u64;
            let undo = |counted: u64| {
                ctx.progress
                    .bytes_done
                    .fetch_sub(counted, Ordering::Relaxed);
            };
            for &(off, len, data) in segs {
                if !data {
                    continue;
                }
                let mut pos = off;
                while pos < off + len {
                    if ctx.progress.is_cancelled() {
                        return Err(CopyErr::Failed(FsError::Cancelled));
                    }
                    let want = step.min(off + len - pos);
                    if let Some(rl) = &ctx.rate {
                        rl.acquire(want as usize);
                    }
                    match sink.copy_range_from(src, pos, want) {
                        Ok(0) => {
                            undo(counted);
                            return Ok(Fast::Fallback(format!(
                                "copy_file_range stopped at byte {pos} of {size}: copied by FSBridge"
                            )));
                        }
                        Ok(n) => {
                            pos += n;
                            counted += n;
                            ctx.progress.bytes_done.fetch_add(n, Ordering::Relaxed);
                        }
                        Err(x) if unsupported(&x) => {
                            undo(counted);
                            return Ok(Fast::Fallback(format!(
                                "kernel copy unavailable ({x}): copied by FSBridge"
                            )));
                        }
                        Err(x) => return Err(ctx.classify_write(x, &format!("copy {}", e.dest))),
                    }
                    if let Some(j) = ctx.journal {
                        if pos - last_checkpoint >= ctx.opts.checkpoint_bytes
                            && sink.checkpoint().is_ok()
                        {
                            // Same policy as the streaming path: a lost
                            // checkpoint only costs resume progress.
                            let r = j.record(&JournalRecord::Checkpoint {
                                dest: e.dest.to_string(),
                                key: jkey(&e.dest),
                                offset: pos,
                            });
                            if r.is_ok() {
                                last_checkpoint = pos;
                            }
                        }
                    }
                }
            }
            // Holes (and the final length, trailing hole included).
            sink.truncate_to(size)
                .map_err(|x| ctx.classify_write(x, "set length"))?;
            ctx.progress
                .bytes_done
                .fetch_add(size - counted, Ordering::Relaxed);
            Ok(Fast::Done(CopyPath::Kernel, None))
        }
    }
}

/// Verification after a kernel-side copy. The data never went through
/// FSBridge, so at `verified`/`strict` the source is read and hashed here
/// (in parallel with the destination read-back) and both are compared:
/// the same guarantee as the streaming path. At `fast`, only the size is
/// checked and no hash is recorded, as for the streaming path.
fn verify_dest(
    ctx: &Ctx,
    e: &PlanEntry,
    sink: &mut dyn FileSink,
    want_hash: bool,
) -> Result<Option<String>, CopyErr> {
    let size = e.md.size;
    if !want_hash {
        check_dest(ctx, sink, size, None)?;
        return Ok(None);
    }
    let (src, dest) = std::thread::scope(|s| {
        let h = s.spawn(|| hash_source(ctx, e));
        let d = dest_digest(ctx, sink);
        (h.join(), d)
    });
    let src_hash = match src {
        Ok(r) => r?,
        Err(_) => {
            return Err(CopyErr::Failed(FsError::corrupt(
                "source hashing thread panicked",
            )))
        }
    };
    let (n, dh) = dest?;
    if n != size {
        return Err(CopyErr::Integrity(format!(
            "destination size {n} != source size {size}"
        )));
    }
    if dh.as_deref() != Some(src_hash.as_str()) {
        return Err(CopyErr::Integrity(format!(
            "content hash mismatch: source {src_hash} destination {}",
            dh.as_deref().unwrap_or("?")
        )));
    }
    Ok(Some(src_hash))
}

/// Hash `[0, size)` of the source through the reader.
fn hash_source(ctx: &Ctx, e: &PlanEntry) -> Result<String, CopyErr> {
    let mut h = Hasher::new(ctx.opts.hash);
    let mut buf = vec![0u8; ctx.opts.chunk_size.clamp(4096, 1 << 20)];
    let mut pos = 0u64;
    while pos < e.md.size {
        if ctx.progress.is_cancelled() {
            return Err(CopyErr::Failed(FsError::Cancelled));
        }
        let n = buf.len().min((e.md.size - pos) as usize);
        match ctx.reader.read_at(e.node, pos, &mut buf[..n]) {
            Ok(0) => {
                return Err(CopyErr::Failed(FsError::corrupt(format!(
                    "unexpected end of file at {pos} (declared size {})",
                    e.md.size
                ))))
            }
            Ok(k) => {
                h.update(&buf[..k]);
                pos += k as u64;
            }
            Err(err) => return Err(ctx.classify_read(err)),
        }
    }
    Ok(h.finalize_hex())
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
        by_path: Default::default(),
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
                    let o = run_symlink(&ctx, &e);
                    set(i, o);
                }
                Action::Special => {
                    let o = run_special(&ctx, &e);
                    set(i, o);
                }
                Action::HardLink { of } => {
                    let first_ok = matches!(
                        lock().status(*of),
                        Some(OutcomeStatus::Ok | OutcomeStatus::AlreadyDone)
                    );
                    let o = run_hard_link(&ctx, plan, &e, *of, first_ok);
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
    let mut abort = ctx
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
        let r = j
            .record(&JournalRecord::Finished {
                status: format!("{status:?}").to_lowercase(),
            })
            .and_then(|()| j.flush());
        if let Err(err) = r {
            // The outcome stands; only `list` will show it as interrupted.
            let note = format!("the end of the transfer could not be journaled: {err}");
            abort = Some(match abort {
                Some(a) => format!("{a}; {note}"),
                None => note,
            });
        }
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
            fast_copy: (!opts.fast_copy.is_never()).then(|| crate::report::FastCopyTotals {
                streamed: ctx.by_path[CopyPath::Stream as usize].load(Ordering::Relaxed),
                kernel_copied: ctx.by_path[CopyPath::Kernel as usize].load(Ordering::Relaxed),
                cloned: ctx.by_path[CopyPath::Clone as usize].load(Ordering::Relaxed),
            }),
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

fn done_record(e: &PlanEntry, size: u64, hash: Option<String>) -> JournalRecord {
    JournalRecord::Done {
        dest: e.dest.to_string(),
        key: jkey(&e.dest),
        src_hex: hex(&e.src.to_bytes()),
        size,
        hash,
    }
}

/// Hash `size` bytes of a source node.
fn hash_source_node(
    reader: &dyn FilesystemReader,
    node: fsbridge_core::NodeId,
    size: u64,
    algo: fsbridge_integrity::HashAlgo,
) -> Result<String, FsError> {
    let mut h = Hasher::new(algo);
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0;
    while off < size {
        let k = reader.read_at(node, off, &mut buf)?;
        if k == 0 {
            return Err(FsError::corrupt("short read"));
        }
        h.update(&buf[..k]);
        off += k as u64;
    }
    Ok(h.finalize_hex())
}

/// Message for an entry that an interrupted run placed but that does not
/// match the source: it is never overwritten.
fn left_by_interrupted_run(dest: &VPath, why: &str) -> String {
    format!(
        "{dest} was left at the destination by an interrupted run but does not match the source ({why}); it was not overwritten: check it, remove it and resume again"
    )
}

/// Finish an entry whose content was already checked: metadata, `strict`
/// re-check, journal.
fn finish_adopted(
    ctx: &Ctx,
    e: &PlanEntry,
    mut o: EntryOutcome,
    hash: Option<String>,
) -> EntryOutcome {
    o.notes
        .push("put in place by an interrupted run; re-verified against the source".into());
    o.notes.extend(apply_meta(ctx, e));
    if ctx.opts.verify == VerifyLevel::Strict && e.md.file_type == FileType::Regular {
        if let Err(m) = strict_check(ctx, e) {
            o.status = OutcomeStatus::Failed;
            o.error_code = Some("metadata_mismatch".into());
            o.error = Some(m);
            return o;
        }
    }
    let size = if e.md.file_type == FileType::Regular {
        e.md.size
    } else {
        0
    };
    o.hash.clone_from(&hash);
    ctx.journal(&done_record(e, size, hash));
    o
}

/// Resume of a regular file that an interrupted run may have put in place
/// (`started` without `done`): accepted only if its content matches the
/// source, never overwritten otherwise. Nothing is journaled on failure, so
/// the next resume checks it again.
fn adopt_file(
    ctx: &Ctx,
    e: &PlanEntry,
    mut o: EntryOutcome,
    d: &fsbridge_core::Metadata,
) -> EntryOutcome {
    let algo = ctx.opts.hash;
    let checked = (|| -> Result<String, FsError> {
        if d.file_type != FileType::Regular {
            return Err(FsError::corrupt(format!(
                "it is a {:?}, not a regular file",
                d.file_type
            )));
        }
        if d.size != e.md.size {
            return Err(FsError::corrupt(format!(
                "{} bytes instead of {}",
                d.size, e.md.size
            )));
        }
        let sh = hash_source_node(ctx.reader, e.node, e.md.size, algo)?;
        let mut rd = ctx.writer.open_read(&e.dest)?;
        let (dh, _) = fsbridge_integrity::hash_reader(algo, &mut rd)
            .map_err(|x| FsError::io(e.dest.to_string(), x))?;
        if sh != dh {
            return Err(FsError::corrupt(format!("source {sh} != destination {dh}")));
        }
        Ok(sh)
    })();
    match checked {
        Ok(h) => {
            ctx.progress
                .bytes_done
                .fetch_add(e.md.size, Ordering::Relaxed);
            finish_adopted(ctx, e, o, Some(h))
        }
        Err(FsError::Corrupt(m)) => {
            o.status = OutcomeStatus::IntegrityFailed;
            o.error_code = Some("integrity".into());
            o.error = Some(left_by_interrupted_run(&e.dest, &m));
            o
        }
        Err(err) => fail(o, &err),
    }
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
    // Resume: possibly put in place by an interrupted run?
    if ctx.resume.pending.contains_key(&key) {
        match ctx.writer.exists(&e.dest) {
            Ok(Some(d)) => return adopt_file(ctx, e, o, &d),
            Ok(None) => {}
            Err(err) => return fail(o, &err),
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
            if o.status == OutcomeStatus::Ok {
                ctx.journal(&JournalRecord::Done {
                    dest: e.dest.to_string(),
                    key,
                    src_hex: hex(&e.src.to_bytes()),
                    size: e.md.size,
                    hash,
                });
            }
        }
        Err(CopyErr::Failed(err)) => {
            ctx.journal(&JournalRecord::Failed {
                dest: e.dest.to_string(),
                key,
                code: err.code().into(),
                message: err.to_string(),
            });
            o = fail(o, &err);
        }
        Err(CopyErr::Integrity(m)) => {
            ctx.journal(&JournalRecord::Failed {
                dest: e.dest.to_string(),
                key,
                code: "integrity".into(),
                message: m.clone(),
            });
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

/// Journal `started` before creating a non-file entry; the error to report
/// if that is impossible (the transfer is then stopped).
fn started_or_abort(ctx: &Ctx, e: &PlanEntry) -> Result<(), FsError> {
    match ctx.journal_started(&e.dest) {
        Ok(()) => Ok(()),
        Err(CopyErr::Fatal(err, why)) => {
            ctx.abort(why);
            Err(err)
        }
        Err(CopyErr::Failed(err)) => Err(err),
        Err(CopyErr::Integrity(m)) => Err(FsError::corrupt(m)),
    }
}

fn run_symlink(ctx: &Ctx, e: &PlanEntry) -> EntryOutcome {
    let mut o = outcome(e, OutcomeStatus::Ok);
    let t = e.link_target.as_deref().unwrap_or_default();
    let key = jkey(&e.dest);
    let existing = match ctx.writer.exists(&e.dest) {
        Ok(x) => x,
        Err(err) => return fail(o, &err),
    };
    if existing.is_some() {
        if ctx.resume.done.contains_key(&key) {
            o.status = OutcomeStatus::AlreadyDone;
            return o;
        }
        if ctx.resume.pending.contains_key(&key) {
            return match ctx.writer.read_link(&e.dest) {
                Ok(have) if have == t => finish_adopted(ctx, e, o, None),
                Ok(_) => {
                    o.status = OutcomeStatus::IntegrityFailed;
                    o.error_code = Some("integrity".into());
                    o.error = Some(left_by_interrupted_run(&e.dest, "different symlink target"));
                    o
                }
                Err(err) => {
                    o.status = OutcomeStatus::IntegrityFailed;
                    o.error_code = Some("integrity".into());
                    o.error = Some(left_by_interrupted_run(&e.dest, &err.to_string()));
                    o
                }
            };
        }
    }
    if let Err(err) = started_or_abort(ctx, e) {
        return fail(o, &err);
    }
    match ctx.writer.symlink(&e.dest, t) {
        Ok(()) => {
            if t.first() == Some(&b'/') {
                o.notes.push(
                    "absolute symlink target now refers to the host filesystem namespace".into(),
                );
            }
            o.notes.extend(apply_meta(ctx, e));
            ctx.journal(&done_record(e, 0, None));
            o
        }
        Err(err) => fail(o, &err),
    }
}

fn run_special(ctx: &Ctx, e: &PlanEntry) -> EntryOutcome {
    let mut o = outcome(e, OutcomeStatus::Ok);
    let key = jkey(&e.dest);
    let existing = match ctx.writer.exists(&e.dest) {
        Ok(x) => x,
        Err(err) => return fail(o, &err),
    };
    if let Some(d) = existing {
        if ctx.resume.done.contains_key(&key) {
            o.status = OutcomeStatus::AlreadyDone;
            return o;
        }
        if ctx.resume.pending.contains_key(&key) {
            if d.file_type == e.md.file_type {
                return finish_adopted(ctx, e, o, None);
            }
            o.status = OutcomeStatus::IntegrityFailed;
            o.error_code = Some("integrity".into());
            o.error = Some(left_by_interrupted_run(
                &e.dest,
                &format!("it is a {:?}", d.file_type),
            ));
            return o;
        }
    }
    if let Err(err) = started_or_abort(ctx, e) {
        return fail(o, &err);
    }
    match ctx.writer.create_special(&e.dest, &e.md) {
        Ok(()) => {
            o.notes.extend(apply_meta(ctx, e));
            ctx.journal(&done_record(e, 0, None));
            o
        }
        Err(FsError::Unsupported(m)) => {
            o.status = OutcomeStatus::Skipped;
            o.notes.push(m);
            o
        }
        Err(err) => fail(o, &err),
    }
}

fn run_hard_link(ctx: &Ctx, plan: &Plan, e: &PlanEntry, of: usize, first_ok: bool) -> EntryOutcome {
    let mut o = outcome(e, OutcomeStatus::Ok);
    let key = jkey(&e.dest);
    let existing = match ctx.writer.exists(&e.dest) {
        Ok(x) => x,
        Err(err) => return fail(o, &err),
    };
    if let Some(d) = existing {
        if ctx.resume.done.contains_key(&key) {
            o.status = OutcomeStatus::AlreadyDone;
            return o;
        }
        if ctx.resume.pending.contains_key(&key) {
            // The link we made shares the first entry's file; anything else
            // (e.g. the copy fallback) is checked by content.
            let same = plan
                .entry(of)
                .ok()
                .and_then(|first| ctx.writer.exists(&first.dest).ok().flatten())
                .is_some_and(|f| {
                    f.file_id.is_some() && f.file_id == d.file_id && f.size == e.md.size
                });
            if same {
                ctx.progress
                    .bytes_done
                    .fetch_add(e.md.size, Ordering::Relaxed);
                o.notes.push(
                    "hard link made by an interrupted run; same file as the first link".into(),
                );
                ctx.journal(&done_record(e, e.md.size, None));
                return o;
            }
            return adopt_file(ctx, e, o, &d);
        }
    }
    if !first_ok {
        o.notes
            .push("first link was not transferred; copied independently".into());
        return run_file_with(ctx, e, o);
    }
    if let Err(err) = started_or_abort(ctx, e) {
        return fail(o, &err);
    }
    let linked = plan
        .entry(of)
        .and_then(|first| ctx.writer.hard_link(&first.dest, &e.dest));
    match linked {
        Ok(()) => {
            ctx.journal(&done_record(e, e.md.size, None));
            o
        }
        Err(err) => {
            o.notes
                .push(format!("hard link failed ({err}); copied instead"));
            run_file_with(ctx, e, o)
        }
    }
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
    if id.is_some() {
        // The name carries this transfer's unique id: an existing one was
        // written by an earlier run of this same transfer (interrupted or
        // partial) and is replaced by the manifest of the full plan.
        if let Some(m) = writer.exists(&path)? {
            if m.file_type != FileType::Regular {
                return Err(FsError::AlreadyExists(path.to_string()));
            }
            writer.remove_file(&path)?;
        }
    }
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
