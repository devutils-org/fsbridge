//! Append-only transfer journal enabling `resume` and `verify`.
//!
//! Layout: `<state_dir>/transfers/<id>/{header.json, journal.jsonl, report.json}`.

use crate::TransferOptions;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum JournalRecord {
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
    file: Mutex<std::io::BufWriter<std::fs::File>>,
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

impl Journal {
    pub fn create(header: TransferHeader) -> std::io::Result<Self> {
        let dir = state_dir().join("transfers").join(&header.id);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("header.json"), serde_json::to_vec_pretty(&header)?)?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("journal.jsonl"))?;
        Ok(Self {
            dir,
            header,
            file: Mutex::new(std::io::BufWriter::new(f)),
        })
    }

    pub fn open(id: &str) -> std::io::Result<(Self, Vec<JournalRecord>)> {
        if id.contains('/') || id.contains('\\') || id.contains("..") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid transfer id",
            ));
        }
        let dir = state_dir().join("transfers").join(id);
        let header: TransferHeader =
            serde_json::from_slice(&std::fs::read(dir.join("header.json"))?)?;
        let mut records = Vec::new();
        if let Ok(f) = std::fs::File::open(dir.join("journal.jsonl")) {
            for line in std::io::BufReader::new(f).lines() {
                let line = line?;
                // A torn last line (crash mid-write) is ignored.
                if let Ok(r) = serde_json::from_str(&line) {
                    records.push(r);
                }
            }
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("journal.jsonl"))?;
        Ok((
            Self {
                dir,
                header,
                file: Mutex::new(std::io::BufWriter::new(f)),
            },
            records,
        ))
    }

    pub fn record(&self, r: &JournalRecord) {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = serde_json::to_writer(&mut *f, r);
        let _ = f.write_all(b"\n");
        if matches!(
            r,
            JournalRecord::Checkpoint { .. } | JournalRecord::Finished { .. }
        ) {
            let _ = f.flush();
            let _ = f.get_ref().sync_data();
        }
    }

    pub fn flush(&self) {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = f.flush();
        let _ = f.get_ref().sync_data();
    }

    pub fn write_report(&self, report: &crate::TransferReport) -> std::io::Result<PathBuf> {
        let p = self.dir.join("report.json");
        std::fs::write(&p, serde_json::to_vec_pretty(report)?)?;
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
    pub done: HashMap<String, (u64, Option<String>)>,
    pub checkpoints: HashMap<String, u64>,
}

impl ResumeState {
    pub fn from_records(recs: &[JournalRecord]) -> Self {
        let mut s = Self::default();
        for r in recs {
            match r {
                JournalRecord::Done {
                    key, size, hash, ..
                } => {
                    s.done.insert(key.clone(), (*size, hash.clone()));
                    s.checkpoints.remove(key);
                }
                JournalRecord::Checkpoint { key, offset, .. } => {
                    s.checkpoints.insert(key.clone(), *offset);
                }
                JournalRecord::Failed { key, .. } => {
                    s.done.remove(key);
                }
                JournalRecord::Finished { .. } => {}
            }
        }
        s
    }
}
