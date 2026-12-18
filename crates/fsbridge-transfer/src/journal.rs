//! Append-only transfer journal enabling `resume` and `verify`.
//!
//! Layout: `<state_dir>/transfers/<id>/{header.json, journal.jsonl, report.json}`.

use crate::TransferOptions;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Mutex;

pub fn state_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("FSBRIDGE_STATE_DIR") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    if let Some(p) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(p).join("fsbridge");
    }
    #[cfg(target_os = "macos")]
    if let Some(h) = std::env::var_os("HOME") {
        return PathBuf::from(h).join("Library/Application Support/fsbridge");
    }
    if let Some(p) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(p).join("fsbridge");
    }
    if let Some(h) = std::env::var_os("HOME") {
        return PathBuf::from(h).join(".local/state/fsbridge");
    }
    PathBuf::from(".fsbridge-state")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferHeader {
    pub id: String,
    pub source: String,
    pub destination: String,
    /// Directory the writer is rooted at.
    pub writer_root: String,
    pub dest_root: String,
    pub options: TransferOptions,
    pub created: String,
    pub fsbridge_version: String,
    /// UTC offset (minutes east of UTC) the source's FAT / offset-less exFAT
    /// timestamps were read with (`--fat-utc-offset`). `resume` and `verify`
    /// reopen the source with it. Journals written before this field existed
    /// were read with 0.
    #[serde(default)]
    pub fat_utc_offset_minutes: i32,
    /// Extra Btrfs member devices (`--btrfs-device`) the source was opened
    /// with; `resume` and `verify` reopen it with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub btrfs_devices: Vec<String>,
    /// Btrfs subvolume (`--btrfs-subvol`) the source was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btrfs_subvolume: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum JournalRecord {
    /// Written (and handed to the OS, or flushed to stable storage at
    /// `strict`) *before* an entry is put in place under its final name.
    /// A `started` record without a later `done` / `failed` marks an entry
    /// that an interrupted run may have placed: `resume` re-verifies it
    /// against the source instead of refusing it as a collision or
    /// trusting it.
    Started {
        dest: String,
        key: String,
    },
    /// `key` is the hex of the destination path bytes (lossless); `dest` is for humans.
    Done {
        dest: String,
        key: String,
        #[serde(default)]
        src_hex: String,
        size: u64,
        hash: Option<String>,
    },
    Checkpoint {
        dest: String,
        key: String,
        offset: u64,
    },
    Failed {
        dest: String,
        key: String,
        code: String,
        message: String,
    },
    Finished {
        status: String,
    },
}

pub struct Journal {
    pub dir: PathBuf,
    pub header: TransferHeader,
    /// Bytes of a torn last record dropped when the journal was reopened
    /// (the process that wrote it was killed in the middle of an append).
    pub torn_tail: u64,
    file: Mutex<std::fs::File>,
}

pub fn new_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let t = fsbridge_core::Timestamp::new(now.as_secs() as i64, 0).to_rfc3339();
    let rnd = blake3::hash(
        format!(
            "{}{}{:?}",
            now.as_nanos(),
            std::process::id(),
            std::thread::current().id()
        )
        .as_bytes(),
    )
    .to_hex();
    format!(
        "{}{}{}-{}{}{}-{}",
        &t[0..4],
        &t[5..7],
        &t[8..10],
        &t[11..13],
        &t[14..16],
        &t[17..19],
        &rnd[..6]
    )
}

fn journal_dir(id: &str) -> std::io::Result<PathBuf> {
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid transfer id",
        ));
    }
    Ok(state_dir().join("transfers").join(id))
}

/// Read `journal.jsonl`, handing every record to `each` in order.
///
/// Crash tolerance: a record is one line, appended with a single write. A
/// process killed in the middle of an append can leave a *torn* tail: an
/// unterminated last line, or (after a power loss) unparsable garbage at the
/// end. The tail made only of such lines is not part of the journal; its
/// length is returned so the caller can cut it off before appending again.
/// An unparsable line *followed by a valid record* is real corruption and is
/// an error: skipping it could drop a `failed` record and make a failed file
/// look complete.
fn scan_records(
    path: &std::path::Path,
    mut each: impl FnMut(JournalRecord),
) -> std::io::Result<ScanEnd> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ScanEnd {
                good_len: 0,
                len: 0,
            })
        }
        Err(e) => return Err(e),
    };
    let mut rd = std::io::BufReader::with_capacity(1 << 20, f);
    let mut line = Vec::new();
    let (mut pos, mut good_len) = (0u64, 0u64);
    // First unparsable line not yet followed by a valid record.
    let mut bad_line: Option<u64> = None;
    let mut lineno = 0u64;
    loop {
        line.clear();
        let n = rd.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        lineno += 1;
        pos += n as u64;
        if line.last() != Some(&b'\n') {
            // Unterminated last line: torn append.
            break;
        }
        match serde_json::from_slice::<JournalRecord>(&line[..line.len() - 1]) {
            Ok(r) => {
                if let Some(l) = bad_line {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "{}: line {l} is corrupt and followed by valid records; refusing to guess (the journal was modified or damaged)",
                            path.display()
                        ),
                    ));
                }
                each(r);
                good_len = pos;
            }
            Err(_) => {
                bad_line.get_or_insert(lineno);
            }
        }
    }
    Ok(ScanEnd { good_len, len: pos })
}

struct ScanEnd {
    /// Length of the valid prefix (complete, parsable records).
    good_len: u64,
    /// Length of the file as read.
    len: u64,
}

impl Journal {
    pub fn create(header: TransferHeader) -> std::io::Result<Self> {
        let dir = journal_dir(&header.id)?;
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("header.json"), serde_json::to_vec_pretty(&header)?)?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("journal.jsonl"))?;
        Ok(Self {
            dir,
            header,
            torn_tail: 0,
            file: Mutex::new(f),
        })
    }

    pub fn open(id: &str) -> std::io::Result<(Self, Vec<JournalRecord>)> {
        let mut records = Vec::new();
        let j = Self::open_with_each(id, |r| records.push(r))?;
        Ok((j, records))
    }

    /// Like [`Journal::open`], but folds the records into a [`ResumeState`]
    /// as they are read instead of keeping them all in memory (resume of
    /// very large transfers).
    pub fn open_state(id: &str) -> std::io::Result<(Self, ResumeState)> {
        let mut st = ResumeState::default();
        let j = Self::open_with_each(id, |r| st.apply(r))?;
        Ok((j, st))
    }

    /// Open a journal for appending, handing every record to `each` in
    /// order. A torn tail (see [`scan_records`]) is cut off first, so that
    /// new records never get glued to a partial line.
    pub fn open_with_each(id: &str, each: impl FnMut(JournalRecord)) -> std::io::Result<Self> {
        let dir = journal_dir(id)?;
        let header: TransferHeader =
            serde_json::from_slice(&std::fs::read(dir.join("header.json"))?)?;
        let path = dir.join("journal.jsonl");
        let end = scan_records(&path, each)?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        if end.len > end.good_len {
            f.set_len(end.good_len)?;
            f.sync_data()?;
        }
        Ok(Self {
            dir,
            header,
            torn_tail: end.len - end.good_len,
            file: Mutex::new(f),
        })
    }

    /// Header of a journal, without reading its records.
    pub fn read_header(id: &str) -> std::io::Result<(TransferHeader, PathBuf)> {
        let dir = journal_dir(id)?;
        let header = serde_json::from_slice(&std::fs::read(dir.join("header.json"))?)?;
        Ok((header, dir))
    }

    /// Read a journal without opening it for writing (`verify`, `list`).
    /// Returns the header and the length of a torn tail, which is ignored.
    pub fn read(
        id: &str,
        each: impl FnMut(JournalRecord),
    ) -> std::io::Result<(TransferHeader, u64)> {
        let dir = journal_dir(id)?;
        let header: TransferHeader =
            serde_json::from_slice(&std::fs::read(dir.join("header.json"))?)?;
        let end = scan_records(&dir.join("journal.jsonl"), each)?;
        Ok((header, end.len - end.good_len))
    }

    /// Append one record. Each record is a single `write` of one complete
    /// line, so a killed process leaves at most one torn line, at the end.
    /// Records that commit an outcome are handed to the OS before returning
    /// (they survive the death of the process); `checkpoint` and `finished`
    /// records are also flushed to stable storage.
    pub fn record(&self, r: &JournalRecord) -> std::io::Result<()> {
        let durable = matches!(
            r,
            JournalRecord::Checkpoint { .. } | JournalRecord::Finished { .. }
        );
        self.append(r, durable)
    }

    /// Append one record and flush it to stable storage before returning.
    pub fn record_durable(&self, r: &JournalRecord) -> std::io::Result<()> {
        self.append(r, true)
    }

    fn append(&self, r: &JournalRecord, durable: bool) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(r)?;
        line.push(b'\n');
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        f.write_all(&line)?;
        if durable {
            f.sync_data()?;
        }
        Ok(())
    }

    /// Flush everything to stable storage.
    pub fn flush(&self) -> std::io::Result<()> {
        let f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        f.sync_data()
    }

    pub fn write_report(&self, report: &crate::TransferReport) -> std::io::Result<PathBuf> {
        // Streamed: the per-entry part is decoded on the fly.
        let p = self.dir.join("report.json");
        let r = (|| -> std::io::Result<()> {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&p)?);
            serde_json::to_writer_pretty(&mut w, report)?;
            w.flush()
        })();
        if let Err(e) = r {
            // Never leave a truncated report behind.
            let _ = std::fs::remove_file(&p);
            return Err(e);
        }
        Ok(p)
    }
}

/// Lossless journal key of a destination path.
pub fn key(p: &fsbridge_core::VPath) -> String {
    fsbridge_metadata::sidecar::hex(&p.to_bytes())
}

/// Fold journal records into per-destination state (keyed by [`key`]).
#[derive(Debug, Default)]
pub struct ResumeState {
    /// Completed destinations (compact; see [`DoneSet`]).
    pub done: DoneSet,
    /// Partial files: key -> durable offset (large files in progress only).
    pub checkpoints: HashMap<String, u64>,
    /// Entries started but neither completed nor failed (the run that
    /// started them was interrupted): they may exist at the destination and
    /// must be verified before being accepted.
    pub pending: DoneSet,
}

impl ResumeState {
    pub fn from_records(recs: &[JournalRecord]) -> Self {
        let mut s = Self::default();
        for r in recs {
            s.apply(r.clone());
        }
        s
    }

    /// Fold one journal record into the state.
    pub fn apply(&mut self, r: JournalRecord) {
        match r {
            JournalRecord::Started { key, .. } => {
                // A new placement supersedes an earlier completion.
                self.done.remove(&key);
                self.pending.insert(&key, 0, None);
            }
            JournalRecord::Done {
                key, size, hash, ..
            } => {
                self.checkpoints.remove(&key);
                self.pending.remove(&key);
                self.done.insert(&key, size, hash.as_deref());
            }
            JournalRecord::Checkpoint { key, offset, .. } => {
                self.checkpoints.insert(key, offset);
            }
            JournalRecord::Failed { key, .. } => {
                self.pending.remove(&key);
                self.done.remove(&key);
            }
            JournalRecord::Finished { .. } => {}
        }
    }
}

/// Lookup of completed destinations used by the planner on resume.
pub trait DoneLookup {
    fn is_empty(&self) -> bool;
    /// Whether the destination `p` was completed by a previous run.
    fn contains_path(&self, p: &fsbridge_core::VPath) -> bool;
}

impl DoneLookup for std::collections::HashSet<String> {
    fn is_empty(&self) -> bool {
        std::collections::HashSet::is_empty(self)
    }
    fn contains_path(&self, p: &fsbridge_core::VPath) -> bool {
        !self.is_empty() && self.contains(&key(p))
    }
}

/// Completed *or* possibly placed (pending) destinations: both may exist at
/// the destination because of this transfer, so neither is a collision.
impl DoneLookup for ResumeState {
    fn is_empty(&self) -> bool {
        self.done.is_empty() && self.pending.is_empty()
    }
    fn contains_path(&self, p: &fsbridge_core::VPath) -> bool {
        self.done.contains_path(p) || self.pending.contains_path(p)
    }
}

impl DoneLookup for DoneSet {
    fn is_empty(&self) -> bool {
        DoneSet::is_empty(self)
    }
    fn contains_path(&self, p: &fsbridge_core::VPath) -> bool {
        !self.is_empty() && self.find(&raw_key(&p.to_bytes())).is_some()
    }
}

/// Completed destinations of a journal: key -> (size, hash), stored
/// compactly for resumes of very large transfers. Keys and hashes are kept
/// as raw bytes (not hex strings) in one arena; per entry about 24 bytes of
/// record, the destination path, the raw hash and ~20 bytes of index.
/// Lookups are exact (a fingerprint hit is confirmed against the key).
#[derive(Default)]
pub struct DoneSet {
    arena: Vec<u8>,
    recs: Vec<DoneRec>,
    /// Fingerprint of the encoded key -> record.
    index: HashMap<u64, u32>,
    /// Keys whose fingerprint is taken by another key (rare).
    overflow: HashMap<Box<[u8]>, u32>,
    live: usize,
    hasher: std::collections::hash_map::RandomState,
}

#[derive(Clone, Copy)]
struct DoneRec {
    /// Encoded key at `off`, encoded hash right after it.
    off: u64,
    size: u64,
    key_len: u32,
    /// Encoded hash length; `u32::MAX` marks a removed record.
    hash_len: u32,
}

const DEAD: u32 = u32::MAX;

fn is_lower_hex(s: &str) -> bool {
    s.len().is_multiple_of(2)
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Encoding of a string that is usually lowercase hex: tag 1 + the decoded
/// bytes, else tag 0 + the string itself (lossless both ways).
pub(crate) fn enc_hexish(s: &str, out: &mut Vec<u8>) {
    match fsbridge_metadata::sidecar::unhex(s).filter(|_| is_lower_hex(s)) {
        Some(raw) => {
            out.push(1);
            out.extend_from_slice(&raw);
        }
        None => {
            out.push(0);
            out.extend_from_slice(s.as_bytes());
        }
    }
}

pub(crate) fn dec_hexish(b: &[u8]) -> String {
    match b.split_first() {
        Some((1, raw)) => fsbridge_metadata::sidecar::hex(raw),
        Some((_, s)) => String::from_utf8_lossy(s).into_owned(),
        None => String::new(),
    }
}

/// Encoded key of a destination path (same as `enc_hexish(&key(p))`).
fn raw_key(path_bytes: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(path_bytes.len() + 1);
    k.push(1);
    k.extend_from_slice(path_bytes);
    k
}

impl std::fmt::Debug for DoneSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DoneSet").field("len", &self.live).finish()
    }
}

impl DoneSet {
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    fn key_of(&self, r: &DoneRec) -> &[u8] {
        let o = r.off as usize;
        &self.arena[o..o + r.key_len as usize]
    }

    fn find(&self, enc: &[u8]) -> Option<u32> {
        let fp = self.hasher.hash_one(enc);
        if let Some(&i) = self.index.get(&fp) {
            if self.key_of(&self.recs[i as usize]) == enc {
                return Some(i);
            }
        }
        self.overflow.get(enc).copied()
    }

    fn enc(key: &str) -> Vec<u8> {
        let mut k = Vec::with_capacity(key.len() / 2 + 1);
        enc_hexish(key, &mut k);
        k
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.find(&Self::enc(key)).is_some()
    }

    /// Size and hash recorded for `key`.
    pub fn get(&self, key: &str) -> Option<(u64, Option<String>)> {
        let r = self.recs[self.find(&Self::enc(key))? as usize];
        let h = r.off as usize + r.key_len as usize;
        let hash = &self.arena[h..h + r.hash_len as usize];
        Some((r.size, (!hash.is_empty()).then(|| dec_hexish(hash))))
    }

    /// Record (or replace) a completed destination.
    pub fn insert(&mut self, key: &str, size: u64, hash: Option<&str>) {
        let enc = Self::enc(key);
        let old = self.find(&enc);
        let off = self.arena.len();
        self.arena.extend_from_slice(&enc);
        if let Some(h) = hash {
            enc_hexish(h, &mut self.arena);
        }
        let hash_len = (self.arena.len() - off - enc.len()) as u32;
        let i = self.recs.len() as u32;
        self.recs.push(DoneRec {
            off: off as u64,
            size,
            key_len: enc.len() as u32,
            hash_len,
        });
        match old {
            Some(o) => {
                self.recs[o as usize].hash_len = DEAD;
                self.relink(&enc, o, Some(i));
            }
            None => {
                self.live += 1;
                let fp = self.hasher.hash_one(&enc[..]);
                match self.index.entry(fp) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(i);
                    }
                    std::collections::hash_map::Entry::Occupied(_) => {
                        self.overflow.insert(enc.into_boxed_slice(), i);
                    }
                }
            }
        }
    }

    /// Point the index entry of `enc` (currently `from`) to `to`, or drop it.
    fn relink(&mut self, enc: &[u8], from: u32, to: Option<u32>) {
        let fp = self.hasher.hash_one(enc);
        if self.index.get(&fp) == Some(&from) {
            match to {
                Some(t) => {
                    self.index.insert(fp, t);
                }
                None => {
                    self.index.remove(&fp);
                }
            }
        } else {
            match to {
                Some(t) => {
                    self.overflow.insert(enc.into(), t);
                }
                None => {
                    self.overflow.remove(enc);
                }
            }
        }
    }

    pub fn remove(&mut self, key: &str) -> bool {
        let enc = Self::enc(key);
        let Some(i) = self.find(&enc) else {
            return false;
        };
        self.recs[i as usize].hash_len = DEAD;
        self.relink(&enc, i, None);
        self.live -= 1;
        true
    }

    /// Keys of the completed destinations (journal key form), in no
    /// particular order.
    pub fn keys(&self) -> impl Iterator<Item = String> + '_ {
        self.recs
            .iter()
            .filter(|r| r.hash_len != DEAD)
            .map(|r| dec_hexish(self.key_of(r)))
    }

    /// Approximate heap memory, in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.arena.capacity()
            + self.recs.capacity() * std::mem::size_of::<DoneRec>()
            + self.index.capacity() * (std::mem::size_of::<(u64, u32)>() + 1)
            + self
                .overflow
                .keys()
                .map(|k| k.len() + 24 + 8)
                .sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(key: &str, size: u64, hash: Option<&str>) -> JournalRecord {
        JournalRecord::Done {
            dest: String::new(),
            key: key.into(),
            src_hex: String::new(),
            size,
            hash: hash.map(Into::into),
        }
    }

    #[test]
    fn done_set_matches_a_map() {
        let p = |i: u32| {
            fsbridge_core::VPath::parse(&format!("/dst/dir-{}/file-{i}.txt", i % 7)).unwrap()
        };
        let mut st = ResumeState::default();
        let mut model: HashMap<String, (u64, Option<String>)> = HashMap::new();
        for i in 0..5000u32 {
            let k = key(&p(i));
            // Hashes: hex (compact form), odd strings and none.
            let h = match i % 3 {
                0 => Some(blake3::hash(&i.to_le_bytes()).to_hex().to_string()),
                1 => Some(format!("NotHex-{i}")),
                _ => None,
            };
            st.apply(done(&k, i as u64, h.as_deref()));
            model.insert(k, (i as u64, h));
        }
        // Non-hex keys (hand-edited or foreign journals) stay exact too.
        for k in ["", "abc", "ABCD", "zz", "0a0"] {
            st.apply(done(k, 1, Some("ff")));
            model.insert(k.into(), (1, Some("ff".into())));
        }
        // Replace, fail, re-complete.
        for i in (0..5000u32).step_by(11) {
            let k = key(&p(i));
            st.apply(JournalRecord::Failed {
                dest: String::new(),
                key: k.clone(),
                code: "io".into(),
                message: String::new(),
            });
            model.remove(&k);
            if i % 2 == 0 {
                st.apply(done(&k, 7, Some("00ff")));
                model.insert(k, (7, Some("00ff".into())));
            }
        }
        assert_eq!(st.done.len(), model.len());
        for (k, v) in &model {
            assert_eq!(st.done.get(k).as_ref(), Some(v), "{k}");
            assert!(st.done.contains_key(k));
        }
        let mut keys: Vec<String> = st.done.keys().collect();
        keys.sort();
        let mut want: Vec<String> = model.keys().cloned().collect();
        want.sort();
        assert_eq!(keys, want);
        for i in 0..5000u32 {
            let k = key(&p(i));
            assert_eq!(st.done.contains_path(&p(i)), model.contains_key(&k));
        }
        assert!(!st.done.contains_key(&key(&p(99_999))));
        assert!(!st.done.remove("nope"));
        // Hex keys and hashes are stored as raw bytes.
        let per = st.done.memory_bytes() / st.done.len();
        assert!(per < 160, "{per} bytes per entry");
    }

    /// Header and journal lines written by the version before the compact
    /// stores (no spill options): still read, with default spill options,
    /// and folded into the same resume state.
    #[test]
    fn journal_of_previous_version_resumes() {
        let header = r#"{
  "id": "20261218-135705-f0c538",
  "source": "/src",
  "destination": "/dst",
  "writer_root": "/dst",
  "dest_root": "/",
  "options": {
    "policy": "compatible", "verify": "verified", "hash": "blake3",
    "workers": 4, "chunk_size": 1048576, "rate_limit": 0, "dry_run": false,
    "on_collision": "fail", "preserve_owner": false, "sparse": true,
    "no_space_check": false, "checkpoint_bytes": 268435456,
    "max_consecutive_device_errors": 8
  },
  "created": "2026-12-18T13:57:05.898975820Z",
  "fsbridge_version": "0.1.0"
}"#;
        let h: TransferHeader = serde_json::from_str(header).unwrap();
        assert_eq!(h.options.spill_threshold, crate::DEFAULT_SPILL_THRESHOLD);
        assert_eq!(h.options.spill_dir, None);
        let lines = [
            r#"{"event":"done","dest":"/a/x.txt","key":"2f612f782e747874","src_hex":"2f612f782e747874","size":3,"hash":"0b8b60248fad7ac6dfac221b7e01a8b91c772421a15b387dd1fb2d6a94aee438"}"#,
            r#"{"event":"checkpoint","dest":"/big","key":"2f626967","offset":268435456}"#,
            r#"{"event":"done","dest":"/y","key":"2f79","src_hex":"2f79","size":3,"hash":"bbcc9e40bfcf76ee701f925c3ecf38a4caffeca65f22424b0bafef81dd2fef29"}"#,
            r#"{"event":"finished","status":"success"}"#,
        ];
        let mut st = ResumeState::default();
        for l in lines {
            st.apply(serde_json::from_str(l).unwrap());
        }
        assert_eq!(st.done.len(), 2);
        let x = fsbridge_core::VPath::parse("/a/x.txt").unwrap();
        assert_eq!(key(&x), "2f612f782e747874");
        assert!(st.done.contains_path(&x));
        assert_eq!(
            st.done.get("2f79"),
            Some((
                3,
                Some("bbcc9e40bfcf76ee701f925c3ecf38a4caffeca65f22424b0bafef81dd2fef29".into())
            ))
        );
        assert_eq!(st.checkpoints.get("2f626967"), Some(&268435456));
        // And the new header still reads back (round trip).
        let again: TransferHeader =
            serde_json::from_slice(&serde_json::to_vec(&h).unwrap()).unwrap();
        assert_eq!(again.options.spill_threshold, h.options.spill_threshold);
    }

    /// Fingerprint collisions go to the overflow map and stay exact.
    #[test]
    fn done_set_survives_fingerprint_collisions() {
        let mut d = DoneSet::default();
        d.insert("aa", 1, None);
        // Force a collision: register "bb" under the fingerprint of "aa".
        let enc_b = DoneSet::enc("bb");
        let fp_a = d.hasher.hash_one(&DoneSet::enc("aa")[..]);
        d.arena.extend_from_slice(&enc_b);
        d.recs.push(DoneRec {
            off: (d.arena.len() - enc_b.len()) as u64,
            size: 2,
            key_len: enc_b.len() as u32,
            hash_len: 0,
        });
        d.live += 1;
        d.overflow.insert(enc_b.clone().into_boxed_slice(), 1);
        assert_eq!(d.index.get(&fp_a), Some(&0));
        assert_eq!(d.get("aa"), Some((1, None)));
        assert_eq!(d.get("bb"), Some((2, None)));
        d.insert("bb", 3, Some("01"));
        assert_eq!(d.get("bb"), Some((3, Some("01".into()))));
        assert!(d.remove("bb"));
        assert_eq!(d.get("bb"), None);
        assert_eq!(d.get("aa"), Some((1, None)));
        assert_eq!(d.len(), 1);
    }
}
