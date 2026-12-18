use crate::plan::{kind, Plan, PlanEntry};
use crate::store::{put_bytes, put_opt_str, put_uvar, Dec, RecordLog};
use fsbridge_core::{FileType, FsError};
use fsbridge_metadata::Issue;
use serde::ser::SerializeSeq;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeStatus {
    Ok,
    /// Already transferred by a previous run (resume).
    AlreadyDone,
    Skipped,
    Failed,
    /// Content mismatch after copy.
    IntegrityFailed,
    NotAttempted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryOutcome {
    pub source: String,
    pub destination: String,
    pub kind: String,
    pub status: OutcomeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<Issue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Success,
    /// Some entries failed or were skipped because of errors.
    Partial,
    /// Plan refused before writing (strict losses, collisions, space).
    Refused,
    IntegrityFailure,
    Cancelled,
    DryRun,
}

impl TransferStatus {
    /// Process exit code for this status (documented in docs/cli.md).
    pub fn exit_code(self) -> i32 {
        match self {
            TransferStatus::Success | TransferStatus::DryRun => 0,
            TransferStatus::Partial => 1,
            TransferStatus::Refused => 2,
            TransferStatus::IntegrityFailure => 3,
            TransferStatus::Cancelled => 4,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Totals {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub hard_links: u64,
    pub skipped: u64,
    pub failed: u64,
    pub integrity_failures: u64,
    pub bytes_planned: u64,
    pub bytes_copied: u64,
    /// What `--fast-copy` did (absent when it was not requested).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_copy: Option<FastCopyTotals>,
}

/// Files copied by each path when a fast copy was requested (ADR 0011).
#[derive(Debug, Clone, Default, Serialize)]
pub struct FastCopyTotals {
    /// Cloned whole (`FICLONE` / `fclonefileat`): data shared with the source.
    pub cloned: u64,
    /// Copied by the kernel (`copy_file_range`).
    pub kernel_copied: u64,
    /// Copied through FSBridge although a fast copy was requested: kernel
    /// refusal (see the entry's notes), non-host source, or resumed file.
    pub streamed: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferReport {
    pub id: Option<String>,
    pub source: String,
    pub destination: String,
    pub status: TransferStatus,
    pub reason: Option<String>,
    pub options: crate::TransferOptions,
    pub started: String,
    pub duration_s: f64,
    pub throughput_mib_s: f64,
    pub totals: Totals,
    pub negotiation: Vec<Issue>,
    pub blocking: Vec<String>,
    pub sidecar: Option<String>,
    /// One outcome per plan entry, in plan order (decoded on demand).
    pub entries: ReportEntries,
}

impl TransferReport {
    /// Entries that failed or failed verification.
    pub fn failures(&self) -> impl Iterator<Item = EntryOutcome> + '_ {
        self.entries.failures()
    }
}

impl OutcomeStatus {
    fn code(self) -> u8 {
        match self {
            OutcomeStatus::Ok => 1,
            OutcomeStatus::AlreadyDone => 2,
            OutcomeStatus::Skipped => 3,
            OutcomeStatus::Failed => 4,
            OutcomeStatus::IntegrityFailed => 5,
            OutcomeStatus::NotAttempted => 6,
        }
    }
    fn from_code(c: u8) -> Option<Self> {
        Some(match c {
            1 => OutcomeStatus::Ok,
            2 => OutcomeStatus::AlreadyDone,
            3 => OutcomeStatus::Skipped,
            4 => OutcomeStatus::Failed,
            5 => OutcomeStatus::IntegrityFailed,
            6 => OutcomeStatus::NotAttempted,
            _ => return None,
        })
    }
}

/// Base outcome of a plan entry (fields derived from the plan).
pub(crate) fn outcome(e: &PlanEntry, status: OutcomeStatus) -> EntryOutcome {
    EntryOutcome {
        source: e.src.to_string(),
        destination: e.dest.to_string(),
        kind: format!("{:?}", e.md.file_type).to_lowercase(),
        status,
        error_code: None,
        error: None,
        size: (e.md.file_type == FileType::Regular).then_some(e.md.size),
        hash: None,
        issues: e.issues.clone(),
        notes: vec![],
    }
}

/// Execution results, stored compactly: one record (status, error, hash,
/// notes) per entry that has an outcome, in a [`RecordLog`]. Everything
/// else in an [`EntryOutcome`] is derived from the plan entry. In memory:
/// 9 bytes per entry (record offset + status).
pub(crate) struct Outcomes {
    log: RecordLog,
    slots: Vec<u64>,
    status: Vec<u8>,
    buf: Vec<u8>,
}

const NO_SLOT: u64 = u64::MAX;

fn is_lower_hex(s: &str) -> bool {
    !s.is_empty()
        && s.len().is_multiple_of(2)
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl Outcomes {
    pub fn new(n: usize, log: RecordLog) -> Self {
        Self {
            log,
            slots: vec![NO_SLOT; n],
            status: vec![0; n],
            buf: Vec::new(),
        }
    }

    pub fn status(&self, i: usize) -> Option<OutcomeStatus> {
        self.status
            .get(i)
            .and_then(|&c| OutcomeStatus::from_code(c))
    }

    pub fn memory_bytes(&self) -> usize {
        self.log.memory_bytes() + self.slots.capacity() * 8 + self.status.capacity()
    }

    pub fn spilled(&self) -> bool {
        self.log.spilled()
    }

    /// Record the outcome of entry `i` (replaces a previous one).
    pub fn set(&mut self, i: usize, o: &EntryOutcome) -> std::io::Result<()> {
        if i >= self.slots.len() {
            return Err(crate::store::bad("outcome index out of range"));
        }
        let b = &mut self.buf;
        b.clear();
        b.push(o.status.code());
        put_opt_str(b, o.error_code.as_deref());
        put_opt_str(b, o.error.as_deref());
        match o.hash.as_deref() {
            None => b.push(0),
            Some(h) if is_lower_hex(h) => {
                b.push(1);
                let raw: Vec<u8> = (0..h.len())
                    .step_by(2)
                    .filter_map(|k| u8::from_str_radix(&h[k..k + 2], 16).ok())
                    .collect();
                put_bytes(b, &raw);
            }
            Some(h) => {
                b.push(2);
                put_bytes(b, h.as_bytes());
            }
        }
        put_uvar(b, o.notes.len() as u64);
        for n in &o.notes {
            put_bytes(b, n.as_bytes());
        }
        let off = self.log.append(b)?;
        self.slots[i] = off;
        self.status[i] = o.status.code();
        Ok(())
    }

    /// Overlay the recorded result of entry `i` on its base outcome.
    /// Returns `false` if the entry has no recorded outcome.
    pub fn fill(&self, i: usize, o: &mut EntryOutcome) -> std::io::Result<bool> {
        let off = match self.slots.get(i) {
            Some(&o) if o != NO_SLOT => o,
            _ => return Ok(false),
        };
        let rec = self.log.get(off)?;
        let mut d = Dec::new(&rec);
        o.status = OutcomeStatus::from_code(d.u8()?)
            .ok_or_else(|| crate::store::bad("invalid outcome status"))?;
        o.error_code = d.opt_string()?;
        o.error = d.opt_string()?;
        o.hash = match d.u8()? {
            0 => None,
            1 => Some(fsbridge_metadata::sidecar::hex(d.bytes()?)),
            2 => Some(d.string()?),
            _ => return Err(crate::store::bad("invalid hash tag")),
        };
        let n = d.uvar()?;
        o.notes.clear();
        for _ in 0..n {
            o.notes.push(d.string()?);
        }
        d.done()?;
        Ok(true)
    }
}

/// The per-entry part of a [`TransferReport`]: decoded on demand from the
/// plan and the compact outcome store, serialized as a JSON array without
/// being materialized.
#[derive(Clone)]
pub struct ReportEntries {
    plan: Plan,
    outcomes: Arc<Outcomes>,
}

impl ReportEntries {
    pub(crate) fn new(plan: Plan, outcomes: Outcomes) -> Self {
        Self {
            plan,
            outcomes: Arc::new(outcomes),
        }
    }

    pub fn len(&self) -> usize {
        self.plan.len()
    }

    pub fn is_empty(&self) -> bool {
        self.plan.is_empty()
    }

    /// Final status of entry `i` without decoding it.
    pub fn status(&self, i: usize) -> OutcomeStatus {
        self.outcomes.status(i).unwrap_or_else(|| {
            if self.plan.kind(i) == kind::SKIP {
                OutcomeStatus::Skipped
            } else {
                OutcomeStatus::NotAttempted
            }
        })
    }

    /// Number of entries with final status `s`.
    pub fn count(&self, s: OutcomeStatus) -> u64 {
        (0..self.len()).filter(|&i| self.status(i) == s).count() as u64
    }

    fn assemble(&self, i: usize, e: &PlanEntry) -> Result<EntryOutcome, FsError> {
        let mut o = outcome(e, self.status(i));
        self.outcomes
            .fill(i, &mut o)
            .map_err(|x| FsError::io("transfer outcome store", x))?;
        Ok(o)
    }

    /// Outcome of entry `i`.
    pub fn get(&self, i: usize) -> Result<EntryOutcome, FsError> {
        let e = self.plan.entry(i)?;
        self.assemble(i, &e)
    }

    /// All outcomes in plan order; a storage error ends the iteration with
    /// an `Err` item.
    pub fn try_iter(&self) -> impl Iterator<Item = Result<EntryOutcome, FsError>> + '_ {
        self.plan
            .entries()
            .enumerate()
            .map(move |(i, e)| e.and_then(|e| self.assemble(i, &e)))
    }

    /// All outcomes in plan order. An entry that cannot be read back from
    /// the (spilled) storage is reported as a failed outcome carrying the
    /// storage error, never silently dropped.
    pub fn iter(&self) -> impl Iterator<Item = EntryOutcome> + '_ {
        self.try_iter().enumerate().map(|(i, r)| match r {
            Ok(o) => o,
            Err(e) => unreadable(i, &e),
        })
    }

    /// Failed / integrity-failed outcomes (decodes only those entries).
    pub fn failures(&self) -> impl Iterator<Item = EntryOutcome> + '_ {
        (0..self.len())
            .filter(|&i| {
                matches!(
                    self.status(i),
                    OutcomeStatus::Failed | OutcomeStatus::IntegrityFailed
                )
            })
            .map(|i| self.get(i).unwrap_or_else(|e| unreadable(i, &e)))
    }

    /// Approximate heap memory of the outcome store (excluding the plan).
    pub fn memory_bytes(&self) -> usize {
        self.outcomes.memory_bytes()
    }

    /// Whether the outcome records were moved to a temporary file.
    pub fn spilled(&self) -> bool {
        self.outcomes.spilled()
    }
}

fn unreadable(i: usize, e: &FsError) -> EntryOutcome {
    EntryOutcome {
        source: format!("<plan entry #{i}>"),
        destination: format!("<plan entry #{i}>"),
        kind: "unknown".into(),
        status: OutcomeStatus::Failed,
        error_code: Some(e.code().into()),
        error: Some(format!("cannot read back the transfer record: {e}")),
        size: None,
        hash: None,
        issues: vec![],
        notes: vec![],
    }
}

impl std::fmt::Debug for ReportEntries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl Serialize for ReportEntries {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.len()))?;
        for o in self.try_iter() {
            seq.serialize_element(&o.map_err(serde::ser::Error::custom)?)?;
        }
        seq.end()
    }
}
