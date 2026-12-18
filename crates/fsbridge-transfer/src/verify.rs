//! Re-verification of a transfer from its journal (`fsbridge verify`).
//!
//! Streams in bounded memory: the journal is read once and folded into a
//! compact index (one record per destination in a [`RecordLog`] that spills
//! to a temporary file past `spill_threshold`, plus ~8 bytes of slot and
//! ~16–32 bytes of hash index per destination); entries are then verified
//! one at a time and only the failures are kept, in a second spilling log.
//! Entries are checked in the order they first appear in the journal.

use crate::journal::{dec_hexish, enc_hexish, Journal, JournalRecord, TransferHeader};
use crate::report::{EntryOutcome, OutcomeStatus};
use crate::store::{bad, put_bytes, put_uvar, Dec, RecordLog};
use crate::Progress;
use fsbridge_core::{FileType, FilesystemReader, FilesystemWriter, FsError, ReaderExt, VPath};
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::io;

/// State of a destination in the journal (low 2 bits of a slot).
const ST_STARTED: u64 = 0;
const ST_DONE: u64 = 1;
const ST_FAILED: u64 = 2;

/// Latest journal state of every destination of a transfer.
pub(crate) struct VerifyIndex {
    /// Record per destination: key, source, size, hash (encoded).
    log: RecordLog,
    /// Per destination, in order of first appearance: `offset << 2 | state`.
    slots: Vec<u64>,
    /// Fingerprint of the encoded key -> slot.
    index: HashMap<u64, u32>,
    /// Keys whose fingerprint is taken by another key (rare).
    overflow: HashMap<Box<[u8]>, u32>,
    hasher: std::collections::hash_map::RandomState,
    err: Option<io::Error>,
}

/// A completed destination as journaled.
struct DoneEntry {
    /// Destination path bytes.
    key: Vec<u8>,
    /// Source path bytes.
    src: Vec<u8>,
    size: u64,
    hash: Option<String>,
}

fn enc(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() / 2 + 1);
    enc_hexish(s, &mut v);
    v
}

/// Path bytes of an encoded hex key (journal keys and sources are the hex
/// of the path bytes; anything else decodes to no path, as before).
fn path_bytes(enc: &[u8]) -> Vec<u8> {
    match enc.split_first() {
        Some((1, raw)) => raw.to_vec(),
        _ => Vec::new(),
    }
}

fn decode(rec: &[u8]) -> io::Result<DoneEntry> {
    let mut d = Dec::new(rec);
    let key = path_bytes(d.bytes()?);
    let src = path_bytes(d.bytes()?);
    let size = d.uvar()?;
    let hash = match d.u8()? {
        0 => None,
        1 => Some(dec_hexish(d.bytes()?)),
        _ => return Err(bad("invalid hash tag")),
    };
    d.done()?;
    Ok(DoneEntry {
        key,
        src,
        size,
        hash,
    })
}

impl VerifyIndex {
    pub fn new(log: RecordLog) -> Self {
        Self {
            log,
            slots: Vec::new(),
            index: HashMap::new(),
            overflow: HashMap::new(),
            hasher: Default::default(),
            err: None,
        }
    }

    fn key_at(&self, slot: u32) -> io::Result<Vec<u8>> {
        let rec = self.log.get(self.slots[slot as usize] >> 2)?;
        let mut d = Dec::new(&rec);
        Ok(d.bytes()?.to_vec())
    }

    fn find(&self, k: &[u8]) -> io::Result<Option<u32>> {
        let fp = self.hasher.hash_one(k);
        if let Some(&s) = self.index.get(&fp) {
            if self.key_at(s)? == k {
                return Ok(Some(s));
            }
        }
        Ok(self.overflow.get(k).copied())
    }

    fn append(&mut self, k: &[u8], src: &[u8], size: u64, hash: Option<&str>) -> io::Result<u64> {
        let mut rec = Vec::with_capacity(k.len() + src.len() + 48);
        put_bytes(&mut rec, k);
        put_bytes(&mut rec, src);
        put_uvar(&mut rec, size);
        match hash {
            None => rec.push(0),
            Some(h) => {
                rec.push(1);
                let mut e = Vec::with_capacity(h.len() / 2 + 1);
                enc_hexish(h, &mut e);
                put_bytes(&mut rec, &e);
            }
        }
        self.log.append(&rec)
    }

    fn apply_inner(&mut self, r: JournalRecord) -> io::Result<()> {
        let (key, state) = match &r {
            JournalRecord::Started { key, .. } => (key, ST_STARTED),
            JournalRecord::Done { key, .. } => (key, ST_DONE),
            JournalRecord::Failed { key, .. } => (key, ST_FAILED),
            JournalRecord::Checkpoint { .. } | JournalRecord::Finished { .. } => return Ok(()),
        };
        let k = enc(key);
        let slot = self.find(&k)?;
        // A `done` record carries the data to verify; other states only need
        // the key, which an existing slot already has.
        let off = match (&r, slot) {
            (
                JournalRecord::Done {
                    src_hex,
                    size,
                    hash,
                    ..
                },
                _,
            ) => self.append(&k, &enc(src_hex), *size, hash.as_deref())?,
            (_, Some(s)) => self.slots[s as usize] >> 2,
            (_, None) => self.append(&k, &[], 0, None)?,
        };
        let v = off << 2 | state;
        match slot {
            Some(s) => self.slots[s as usize] = v,
            None => {
                let s =
                    u32::try_from(self.slots.len()).map_err(|_| bad("too many journal entries"))?;
                self.slots.push(v);
                let fp = self.hasher.hash_one(&k[..]);
                match self.index.entry(fp) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(s);
                    }
                    std::collections::hash_map::Entry::Occupied(_) => {
                        self.overflow.insert(k.into_boxed_slice(), s);
                    }
                }
            }
        }
        Ok(())
    }

    /// Fold one journal record (the first error is kept and reported by
    /// [`VerifyIndex::finish`]).
    pub fn apply(&mut self, r: JournalRecord) {
        if self.err.is_none() {
            if let Err(e) = self.apply_inner(r) {
                self.err = Some(e);
            }
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        self.err.take().map_or(Ok(()), Err)
    }

    /// Approximate heap memory of the index, in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.log.memory_bytes()
            + self.slots.capacity() * 8
            + self.index.capacity() * (std::mem::size_of::<(u64, u32)>() + 1)
            + self.overflow.keys().map(|k| k.len() + 40).sum::<usize>()
    }

    /// Latest state of every destination, in order of first appearance.
    fn each(&self, mut f: impl FnMut(u64, Option<DoneEntry>) -> bool) -> io::Result<()> {
        for &v in &self.slots {
            let state = v & 3;
            let entry = match state {
                ST_FAILED => None,
                _ => Some(decode(&self.log.get(v >> 2)?)?),
            };
            if !f(state, entry) {
                break;
            }
        }
        Ok(())
    }
}

/// Listing of the directory of the last verified source entry. Journal
/// order follows plan order, so consecutive entries mostly share their
/// parent: resolving through one cached listing costs one `read_dir` per
/// directory instead of one per entry (readers without an indexed lookup
/// scan the whole directory for each lookup). Memory: the widest directory.
#[derive(Default)]
struct DirCache {
    /// Cached directory: its path and node.
    parent: Option<(VPath, fsbridge_core::NodeId)>,
    children: HashMap<Vec<u8>, fsbridge_core::NodeId>,
}

impl DirCache {
    /// Same result as `reader.resolve(path, false)`.
    fn resolve(
        &mut self,
        reader: &dyn FilesystemReader,
        path: &VPath,
    ) -> Result<fsbridge_core::NodeId, FsError> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return reader.resolve(path, false);
        };
        let dir = match &self.parent {
            Some((p, d)) if *p == parent => *d,
            _ => {
                self.parent = None;
                self.children.clear();
                // Intermediate components are followed, as `resolve` does.
                let dir = reader.resolve(&parent, true)?;
                for e in reader.read_dir(dir)? {
                    self.children.insert(e.name.as_bytes().to_vec(), e.node);
                }
                self.children.shrink_to(self.children.len().max(1024));
                self.parent = Some((parent, dir));
                dir
            }
        };
        if let Some(&n) = self.children.get(name.as_bytes()) {
            return Ok(n);
        }
        // Not byte-identical: the reader's own lookup decides (case-folding
        // on FAT/exFAT/NTFS/HFS+, ...).
        match reader.lookup_in(dir, name)? {
            Some(e) => Ok(e.node),
            None => Err(FsError::NotFound(path.to_string())),
        }
    }
}

/// Failures found by [`verify_transfer`], kept as JSON records in a log
/// that spills to disk (memory stays bounded even if everything fails).
pub struct VerifyFailures {
    log: RecordLog,
    len: u64,
}

impl VerifyFailures {
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// The failures, in verification order.
    pub fn iter(&self) -> impl Iterator<Item = io::Result<EntryOutcome>> + '_ {
        let mut rd = self.log.reader();
        std::iter::from_fn(move || match rd.next_record() {
            Ok(Some((_, r))) => Some(serde_json::from_slice(r).map_err(io::Error::from)),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        })
    }
}

impl std::fmt::Debug for VerifyFailures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifyFailures")
            .field("len", &self.len)
            .finish()
    }
}

impl serde::Serialize for VerifyFailures {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error, SerializeSeq};
        let mut seq = s.serialize_seq(Some(self.len as usize))?;
        for o in self.iter() {
            seq.serialize_element(&o.map_err(S::Error::custom)?)?;
        }
        seq.end()
    }
}

/// Result of [`verify_transfer`].
#[derive(Debug)]
pub struct VerifySummary {
    /// Entries checked (completed according to the journal).
    pub checked: u64,
    pub ok: u64,
    /// Entries started but never completed (the transfer was interrupted
    /// while putting them in place): not verified, listed in `failures`
    /// with status `not_attempted`.
    pub not_verified: u64,
    /// Bytes of a torn last journal record that were ignored.
    pub torn_tail: u64,
    /// Stopped by cancellation before every entry was checked.
    pub cancelled: bool,
    pub failures: VerifyFailures,
    /// Peak heap memory of the journal index (diagnostics).
    pub index_memory: usize,
}

/// Re-verify a transfer from its journal: re-hash source and destination of
/// every completed file and compare with the journaled hash. Entries that
/// were started but never completed are reported, not silently skipped.
pub fn verify_transfer(
    reader: &dyn FilesystemReader,
    writer: &dyn FilesystemWriter,
    header: &TransferHeader,
    progress: &Progress,
) -> io::Result<VerifySummary> {
    let opts = &header.options;
    let dir = crate::plan::spill_dir(opts);
    let mut idx = VerifyIndex::new(RecordLog::new(opts.spill_threshold, dir.clone()));
    let (_, torn_tail) = Journal::read(&header.id, |r| idx.apply(r))?;
    idx.finish()?;
    let index_memory = idx.memory_bytes();
    let algo = opts.hash;
    let mut failures = VerifyFailures {
        log: RecordLog::new(opts.spill_threshold, dir),
        len: 0,
    };
    let (mut checked, mut ok, mut not_verified) = (0u64, 0u64, 0u64);
    let mut cancelled = false;
    let mut err: Option<io::Error> = None;
    let mut buf = vec![0u8; 1 << 20];
    let mut dirs = DirCache::default();
    let mut keep = |o: &EntryOutcome, failures: &mut VerifyFailures| -> bool {
        match serde_json::to_vec(o)
            .map_err(io::Error::from)
            .and_then(|j| failures.log.append(&j))
        {
            Ok(_) => {
                failures.len += 1;
                true
            }
            Err(e) => {
                err = Some(e);
                false
            }
        }
    };
    idx.each(|state, e| {
        if progress.is_cancelled() {
            cancelled = true;
            return false;
        }
        let Some(e) = e else {
            return true; // failed during the transfer: in its report
        };
        let dest_path = VPath::parse_bytes(&e.key).unwrap_or_default();
        let mut o = EntryOutcome {
            source: String::from_utf8_lossy(&e.src).into_owned(),
            destination: dest_path.to_string(),
            kind: "file".into(),
            status: OutcomeStatus::Ok,
            error_code: None,
            error: None,
            size: Some(e.size),
            hash: e.hash.clone(),
            issues: vec![],
            notes: vec![],
        };
        if state == ST_STARTED {
            not_verified += 1;
            o.status = OutcomeStatus::NotAttempted;
            o.size = None;
            o.error_code = Some("interrupted".into());
            o.error = Some(
                "the transfer was interrupted while putting this entry in place: not verified (run `fsbridge resume`)"
                    .into(),
            );
            return keep(&o, &mut failures);
        }
        checked += 1;
        let r = (|| -> Result<Option<String>, FsError> {
            let vp = VPath::parse_bytes(&e.src)?;
            let node = dirs.resolve(reader, &vp)?;
            let md = reader.metadata(node)?;
            if md.file_type != FileType::Regular {
                return Ok(None);
            }
            let mut h = fsbridge_integrity::Hasher::new(algo);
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
                .map_err(|x| FsError::io(dest_path.to_string(), x))?;
            if sh != dh {
                return Err(FsError::corrupt(format!("source {sh} != destination {dh}")));
            }
            if let Some(j) = &e.hash {
                if *j != sh {
                    return Err(FsError::corrupt(format!("journal hash {j} != current {sh}")));
                }
            }
            Ok(Some(sh))
        })();
        match r {
            Ok(h) => {
                ok += 1;
                if h.is_some() {
                    o.hash = h;
                }
                true
            }
            Err(x) => {
                o.status = if x.code() == "corrupt" {
                    OutcomeStatus::IntegrityFailed
                } else {
                    OutcomeStatus::Failed
                };
                o.error_code = Some(x.code().into());
                o.error = Some(x.to_string());
                keep(&o, &mut failures)
            }
        }
    })?;
    if let Some(e) = err {
        return Err(e);
    }
    Ok(VerifySummary {
        checked,
        ok,
        not_verified,
        torn_tail,
        cancelled,
        failures,
        index_memory,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::key;

    /// The index keeps the latest state of each destination, exactly like
    /// folding the records into a map, spilled or not.
    #[test]
    fn index_matches_a_map_and_stays_small() {
        for threshold in [u64::MAX, 4096] {
            let dir = tempfile::tempdir().unwrap();
            let mut idx = VerifyIndex::new(RecordLog::new(threshold, dir.path().into()));
            // key -> (state, src, size, hash)
            type Model = HashMap<String, (u64, String, u64, Option<String>)>;
            let mut model: Model = HashMap::new();
            let mut order: Vec<String> = Vec::new();
            let n = 20_000u32;
            for i in 0..n * 2 {
                let j = i % n;
                let p = VPath::parse(&format!("/d{}/f-{j}.bin", j % 13)).unwrap();
                let k = key(&p);
                let src = format!("2f{:08x}", j);
                let r = match (i / n, j % 7) {
                    (0, 0) => JournalRecord::Started {
                        dest: String::new(),
                        key: k.clone(),
                    },
                    (1, 1) => JournalRecord::Failed {
                        dest: String::new(),
                        key: k.clone(),
                        code: "io".into(),
                        message: String::new(),
                    },
                    (1, 2 | 3) | (0, _) => JournalRecord::Done {
                        dest: String::new(),
                        key: k.clone(),
                        src_hex: src.clone(),
                        size: u64::from(i),
                        hash: (!j.is_multiple_of(3))
                            .then(|| blake3::hash(&i.to_le_bytes()).to_hex().to_string()),
                    },
                    _ => continue,
                };
                if !model.contains_key(&k) {
                    order.push(k.clone());
                }
                let m = model.entry(k).or_insert((0, String::new(), 0, None));
                match r {
                    JournalRecord::Started { .. } => m.0 = ST_STARTED,
                    JournalRecord::Failed { .. } => m.0 = ST_FAILED,
                    JournalRecord::Done {
                        ref src_hex,
                        size,
                        ref hash,
                        ..
                    } => *m = (ST_DONE, src_hex.clone(), size, hash.clone()),
                    _ => {}
                }
                idx.apply(r);
            }
            idx.finish().unwrap();
            let mut seen = Vec::new();
            idx.each(|st, e| {
                let e = e.map(|e| {
                    (
                        crate::journal::key(&VPath::parse_bytes(&e.key).unwrap()),
                        fsbridge_metadata::sidecar::hex(&e.src),
                        e.size,
                        e.hash,
                    )
                });
                seen.push((st, e));
                true
            })
            .unwrap();
            assert_eq!(seen.len(), order.len());
            for ((st, e), k) in seen.iter().zip(&order) {
                let m = &model[k];
                assert_eq!(*st, m.0, "{k}");
                match *st {
                    ST_DONE => {
                        let e = e.as_ref().unwrap();
                        assert_eq!(&e.0, k);
                        assert_eq!((&e.1, e.2, &e.3), (&m.1, m.2, &m.3), "{k}");
                    }
                    ST_STARTED => assert_eq!(&e.as_ref().unwrap().0, k),
                    _ => assert!(e.is_none()),
                }
            }
            if threshold != u64::MAX {
                // Spilled: the log keeps only its write buffer; the slots and
                // the hash index stay in memory.
                assert!(idx.log.spilled());
                assert!(idx.log.memory_bytes() <= 2 << 20);
                let per = (idx.memory_bytes() - idx.log.memory_bytes()) / order.len();
                assert!(per < 48, "{per} bytes per entry");
            }
        }
    }

    #[test]
    fn failures_round_trip_through_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = VerifyFailures {
            log: RecordLog::new(0, dir.path().into()),
            len: 0,
        };
        for i in 0..100 {
            let o = EntryOutcome {
                source: format!("/s{i}"),
                destination: format!("/d{i}"),
                kind: "file".into(),
                status: OutcomeStatus::IntegrityFailed,
                error_code: Some("corrupt".into()),
                error: Some("x".into()),
                size: Some(i),
                hash: None,
                issues: vec![],
                notes: vec![],
            };
            f.log.append(&serde_json::to_vec(&o).unwrap()).unwrap();
            f.len += 1;
        }
        let v: Vec<EntryOutcome> = f.iter().map(Result::unwrap).collect();
        assert_eq!(v.len(), 100);
        assert_eq!(v[42].destination, "/d42");
        let j = serde_json::to_value(&f).unwrap();
        assert_eq!(j.as_array().unwrap().len(), 100);
    }
}
