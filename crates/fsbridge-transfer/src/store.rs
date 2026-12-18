//! Append-only record log with a bounded in-memory part.
//!
//! The planner and the executor keep one compact binary record per entry
//! (see `plan.rs` / `exec.rs` for the encodings) instead of rich Rust
//! structures. Records live in memory until the log reaches its
//! `threshold`; the log then *spills*: everything is moved to an anonymous
//! temporary file and later records are appended there through a small
//! write buffer. Only the record offsets stay in memory (8 bytes per entry,
//! kept by the callers).
//!
//! The spill file is private (`0600` on Unix, not shared on Windows). On
//! Unix it is unlinked right after creation and on Windows it is opened
//! delete-on-close, so the system reclaims it even after a crash; on other
//! platforms it is removed on drop. Records are re-validated when decoded: a
//! truncated or corrupted spill file yields an error, never a panic or
//! wrong data.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Size of the write buffer once spilled, and of sequential read blocks.
const IO_BLOCK: usize = 1 << 20;
/// Largest record accepted when decoding (sanity bound against corruption).
const MAX_RECORD: u64 = 1 << 30;

pub(crate) struct RecordLog {
    /// Records while not spilled, in fixed-size chunks (never reallocated:
    /// no doubling slack, no copies, no allocator fragmentation).
    mem: MemChunks,
    spill: Option<Spill>,
    threshold: u64,
    dir: PathBuf,
    /// Logical length of the log.
    len: u64,
}

struct Spill {
    // Field order matters: `file` is closed before `_guard` removes the path.
    file: File,
    /// Bytes of the log already written to `file`.
    flushed: u64,
    /// Pending bytes (logical offsets `flushed..len`).
    wbuf: Vec<u8>,
    /// Test hook: make writes fail.
    #[cfg(test)]
    fail_writes: bool,
    _guard: RemoveOnDrop,
}

impl Spill {
    /// Write the pending buffer at `flushed` (does not clear it).
    fn write_pending(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_writes {
            return Err(io::Error::other("injected write failure"));
        }
        pwrite_all(&self.file, &self.wbuf, self.flushed)?;
        self.flushed += self.wbuf.len() as u64;
        Ok(())
    }
}

/// Removes the spill file on drop where it could not be unlinked while open.
struct RemoveOnDrop(#[cfg_attr(unix, allow(dead_code))] PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        #[cfg(not(unix))]
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Size of the in-memory chunks.
const MEM_CHUNK: usize = 1 << 20;

#[derive(Default)]
struct MemChunks {
    chunks: Vec<Vec<u8>>,
    len: usize,
}

impl MemChunks {
    fn push(&mut self, mut b: &[u8]) {
        while !b.is_empty() {
            if self.chunks.last().is_none_or(|c| c.len() == MEM_CHUNK) {
                self.chunks.push(Vec::with_capacity(MEM_CHUNK));
            }
            let Some(c) = self.chunks.last_mut() else {
                return;
            };
            let n = (MEM_CHUNK - c.len()).min(b.len());
            c.extend_from_slice(&b[..n]);
            self.len += n;
            b = &b[n..];
        }
    }

    /// Copy `buf.len()` bytes at `off` (caller checked the bounds).
    fn read(&self, off: usize, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let pos = off + done;
            let c = self
                .chunks
                .get(pos / MEM_CHUNK)
                .ok_or_else(|| bad("record offset beyond end of log"))?;
            let s = pos % MEM_CHUNK;
            let n = (c.len().saturating_sub(s)).min(buf.len() - done);
            if n == 0 {
                return Err(bad("record offset beyond end of log"));
            }
            buf[done..done + n].copy_from_slice(&c[s..s + n]);
            done += n;
        }
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.chunks.iter().map(|c| c.capacity()).sum::<usize>()
            + self.chunks.capacity() * std::mem::size_of::<Vec<u8>>()
    }
}

static SPILL_SEQ: AtomicU64 = AtomicU64::new(0);

fn create_spill(dir: &Path) -> io::Result<(File, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(
        "fsbridge-spill-{}-{nanos}-{seq}.tmp",
        std::process::id()
    ));
    let mut oo = std::fs::OpenOptions::new();
    oo.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(0o600);
    }
    #[cfg(windows)]
    {
        // Not shared with anyone, and deleted by the system when the handle
        // is closed, including when the process is killed.
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        oo.share_mode(0)
            .custom_flags(FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE);
    }
    let file = oo.open(&path)?;
    #[cfg(unix)]
    {
        // Anonymous from now on: nothing is left behind, even after a crash.
        let _ = std::fs::remove_file(&path);
    }
    Ok((file, path))
}

#[cfg(unix)]
fn pwrite_all(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
}

#[cfg(unix)]
fn pread_exact(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, off)
}

#[cfg(windows)]
fn pwrite_all(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn pread_exact(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn pwrite_all(_: &File, _: &[u8], _: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "spilling the plan to disk is not supported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn pread_exact(_: &File, _: &mut [u8], _: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "spilling the plan to disk is not supported on this platform",
    ))
}

impl RecordLog {
    /// `threshold`: bytes kept in memory before spilling to a file in `dir`.
    pub fn new(threshold: u64, dir: PathBuf) -> Self {
        Self {
            mem: MemChunks::default(),
            spill: None,
            threshold,
            dir,
            len: 0,
        }
    }

    /// Whether the log moved to disk.
    pub fn spilled(&self) -> bool {
        self.spill.is_some()
    }

    /// Bytes held in memory by the log itself.
    pub fn memory_bytes(&self) -> usize {
        self.mem.capacity() + self.spill.as_ref().map_or(0, |s| s.wbuf.capacity())
    }

    /// Append one record; returns its offset.
    pub fn append(&mut self, rec: &[u8]) -> io::Result<u64> {
        let off = self.len;
        let mut hdr = Vec::with_capacity(10);
        put_uvar(&mut hdr, rec.len() as u64);
        let total = (hdr.len() + rec.len()) as u64;
        if self.spill.is_none() && self.len.saturating_add(total) > self.threshold {
            let (file, path) = create_spill(&self.dir)?;
            let mut flushed = 0u64;
            for c in &self.mem.chunks {
                pwrite_all(&file, c, flushed)?;
                flushed += c.len() as u64;
            }
            self.mem = MemChunks::default();
            self.spill = Some(Spill {
                file,
                flushed,
                wbuf: Vec::with_capacity(IO_BLOCK),
                #[cfg(test)]
                fail_writes: false,
                _guard: RemoveOnDrop(path),
            });
        }
        match &mut self.spill {
            None => {
                self.mem.push(&hdr);
                self.mem.push(rec);
            }
            Some(s) => {
                let before = s.wbuf.len();
                s.wbuf.extend_from_slice(&hdr);
                s.wbuf.extend_from_slice(rec);
                if s.wbuf.len() >= IO_BLOCK {
                    if let Err(e) = s.write_pending() {
                        // The record is not part of the log: drop its bytes
                        // so that the logical length and the buffer stay in
                        // step (later offsets must not be shifted). The
                        // pending bytes are written again by the next flush.
                        s.wbuf.truncate(before);
                        return Err(e);
                    }
                    s.wbuf.clear();
                    // A huge record must not keep a huge buffer alive.
                    s.wbuf.shrink_to(IO_BLOCK);
                }
            }
        }
        self.len += total;
        Ok(off)
    }

    /// Copy `buf.len()` bytes at logical offset `off`.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        off.checked_add(buf.len() as u64)
            .filter(|&e| e <= self.len)
            .ok_or_else(|| bad("record offset beyond end of log"))?;
        match &self.spill {
            None => self.mem.read(off as usize, buf),
            Some(s) => {
                let mut done = 0usize;
                if off < s.flushed {
                    let n = ((s.flushed - off) as usize).min(buf.len());
                    pread_exact(&s.file, &mut buf[..n], off)?;
                    done = n;
                }
                if done < buf.len() {
                    let start = (off + done as u64 - s.flushed) as usize;
                    let n = buf.len() - done;
                    buf[done..].copy_from_slice(&s.wbuf[start..start + n]);
                }
                Ok(())
            }
        }
    }

    /// Read the record at `off`.
    pub fn get(&self, off: u64) -> io::Result<Vec<u8>> {
        // Length prefix: at most 10 bytes, possibly fewer near the end.
        let mut hdr = [0u8; 10];
        let hn = (self.len.saturating_sub(off)).min(10) as usize;
        if hn == 0 {
            return Err(bad("record offset beyond end of log"));
        }
        self.read_at(off, &mut hdr[..hn])?;
        let mut d = Dec::new(&hdr[..hn]);
        let len = d.uvar()?;
        if len > MAX_RECORD {
            return Err(bad("record too large"));
        }
        let mut out = vec![0u8; len as usize];
        self.read_at(off + d.pos as u64, &mut out)?;
        Ok(out)
    }

    /// Sequential reader starting at offset 0.
    pub fn reader(&self) -> SeqReader<'_> {
        SeqReader {
            log: self,
            pos: 0,
            block: Vec::new(),
            block_off: 0,
        }
    }
}

/// Sequential record reader (large block reads once spilled).
pub(crate) struct SeqReader<'a> {
    log: &'a RecordLog,
    pos: u64,
    block: Vec<u8>,
    block_off: u64,
}

impl SeqReader<'_> {
    /// Make sure `[pos, pos+n)` is in `block`.
    fn fill(&mut self, n: u64) -> io::Result<()> {
        let have_end = self.block_off + self.block.len() as u64;
        if self.pos >= self.block_off && self.pos + n <= have_end {
            return Ok(());
        }
        let want = n.max(IO_BLOCK as u64).min(self.log.len - self.pos);
        if want < n {
            return Err(bad("truncated record log"));
        }
        self.block.resize(want as usize, 0);
        self.log.read_at(self.pos, &mut self.block)?;
        self.block_off = self.pos;
        Ok(())
    }

    /// Offset and bytes of the next record, or `None` at the end.
    pub fn next_record(&mut self) -> io::Result<Option<(u64, &[u8])>> {
        if self.pos >= self.log.len {
            return Ok(None);
        }
        let off = self.pos;
        self.fill((self.log.len - self.pos).min(10))?;
        let s = (self.pos - self.block_off) as usize;
        let hn = (self.block.len() - s).min(10);
        let mut d = Dec::new(&self.block[s..s + hn]);
        let len = d.uvar()?;
        if len > MAX_RECORD {
            return Err(bad("record too large"));
        }
        let hdr = d.pos as u64;
        let total = hdr
            .checked_add(len)
            .ok_or_else(|| bad("record too large"))?;
        self.fill(total)?;
        let s = (self.pos - self.block_off) as usize;
        self.pos += total;
        Ok(Some((
            off,
            &self.block[s + hdr as usize..s + total as usize],
        )))
    }
}

pub(crate) fn bad(msg: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("transfer record log: {msg}"),
    )
}

// ---- compact binary encoding helpers -------------------------------------

pub(crate) fn put_uvar(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub(crate) fn put_ivar(out: &mut Vec<u8>, v: i64) {
    put_uvar(out, ((v << 1) ^ (v >> 63)) as u64);
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_uvar(out, b.len() as u64);
    out.extend_from_slice(b);
}

pub(crate) fn put_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        None => out.push(0),
        Some(s) => {
            out.push(1);
            put_bytes(out, s.as_bytes());
        }
    }
}

/// Bounds-checked decoder.
pub(crate) struct Dec<'a> {
    b: &'a [u8],
    pub pos: usize,
}

impl<'a> Dec<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0 }
    }
    pub fn u8(&mut self) -> io::Result<u8> {
        let v = *self
            .b
            .get(self.pos)
            .ok_or_else(|| bad("truncated record"))?;
        self.pos += 1;
        Ok(v)
    }
    pub fn uvar(&mut self) -> io::Result<u64> {
        let mut v = 0u64;
        for i in 0..10 {
            let c = self.u8()?;
            let part = u64::from(c & 0x7f);
            if i == 9 && part > 1 {
                return Err(bad("varint overflow"));
            }
            v |= part << (7 * i);
            if c & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(bad("varint too long"))
    }
    pub fn u32var(&mut self) -> io::Result<u32> {
        u32::try_from(self.uvar()?).map_err(|_| bad("value out of range"))
    }
    pub fn ivar(&mut self) -> io::Result<i64> {
        let u = self.uvar()?;
        Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
    }
    pub fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.uvar()?;
        let n = usize::try_from(n).map_err(|_| bad("length out of range"))?;
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.b.len())
            .ok_or_else(|| bad("truncated record"))?;
        let s = &self.b[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    pub fn string(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| bad("invalid UTF-8"))
    }
    pub fn opt_string(&mut self) -> io::Result<Option<String>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.string()?)),
            _ => Err(bad("invalid option tag")),
        }
    }
    pub fn done(&self) -> io::Result<()> {
        if self.pos == self.b.len() {
            Ok(())
        } else {
            Err(bad("trailing bytes in record"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recs(n: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| {
                let len = (i * 37) % 300 + if i % 1000 == 7 { 3 << 20 } else { 0 };
                (0..len).map(|k| (k + i) as u8).collect()
            })
            .collect()
    }

    fn check(threshold: u64) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let mut log = RecordLog::new(threshold, dir.path().to_path_buf());
        let rs = recs(5000);
        let offs: Vec<u64> = rs.iter().map(|r| log.append(r).unwrap()).collect();
        // Random access, in reverse.
        for (r, &o) in rs.iter().zip(&offs).rev() {
            assert_eq!(&log.get(o).unwrap(), r);
        }
        // Sequential.
        let mut rd = log.reader();
        let mut i = 0;
        while let Some((o, r)) = rd.next_record().unwrap() {
            assert_eq!(o, offs[i]);
            assert_eq!(r, &rs[i][..]);
            i += 1;
        }
        assert_eq!(i, rs.len());
        assert!(log.get(log.len).is_err());
        let spilled = log.spilled();
        if spilled {
            assert!(log.memory_bytes() <= 2 * IO_BLOCK, "{}", log.memory_bytes());
        }
        drop(log);
        // Unix: the spill file is anonymous; elsewhere removed on drop.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        spilled
    }

    #[test]
    fn in_memory_and_spilled_logs_round_trip() {
        assert!(!check(u64::MAX));
        assert!(check(0));
        assert!(check(64 << 10));
    }

    /// A failed spill write must leave the log consistent: the failed
    /// record is not part of it and every later record is read back intact.
    #[test]
    fn failed_spill_write_keeps_offsets_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = RecordLog::new(0, dir.path().to_path_buf());
        let small = vec![7u8; 100];
        let first = log.append(&small).unwrap();
        log.spill.as_mut().unwrap().fail_writes = true;
        // Fill the write buffer until a flush is attempted (and fails).
        let mut kept = vec![(first, small.clone())];
        let err = loop {
            let rec: Vec<u8> = (0..1000u32)
                .map(|k| (k + kept.len() as u32) as u8)
                .collect();
            match log.append(&rec) {
                Ok(o) => kept.push((o, rec)),
                Err(e) => break e,
            }
        };
        assert!(err.to_string().contains("injected"), "{err}");
        log.spill.as_mut().unwrap().fail_writes = false;
        let after: Vec<u8> = vec![42; 333];
        let o = log.append(&after).unwrap();
        kept.push((o, after));
        for (o, r) in &kept {
            assert_eq!(&log.get(*o).unwrap(), r);
        }
        let mut rd = log.reader();
        let mut n = 0;
        while let Some((o, r)) = rd.next_record().unwrap() {
            assert_eq!((o, r), (kept[n].0, &kept[n].1[..]));
            n += 1;
        }
        assert_eq!(n, kept.len());
    }

    #[test]
    fn varints_and_hostile_input() {
        let mut b = Vec::new();
        for v in [0u64, 1, 127, 128, 300, u32::MAX as u64, u64::MAX] {
            put_uvar(&mut b, v);
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX] {
            put_ivar(&mut b, v);
        }
        let mut d = Dec::new(&b);
        for v in [0u64, 1, 127, 128, 300, u32::MAX as u64, u64::MAX] {
            assert_eq!(d.uvar().unwrap(), v);
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX] {
            assert_eq!(d.ivar().unwrap(), v);
        }
        d.done().unwrap();
        assert!(Dec::new(&[0xff; 11]).uvar().is_err());
        assert!(
            Dec::new(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f])
                .uvar()
                .is_err()
        );
        assert!(Dec::new(&[5, 1, 2]).bytes().is_err());
        assert!(
            Dec::new(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01])
                .bytes()
                .is_err()
        );
        // A log whose length prefix claims more than is there.
        let mut log = RecordLog::new(u64::MAX, std::env::temp_dir());
        log.append(&[1, 2, 3]).unwrap();
        log.mem.chunks[0][0] = 50;
        assert!(log.get(0).is_err());
        assert!(log.reader().next_record().is_err());
    }
}
