use fsbridge_metadata::Issue;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<Issue>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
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
    pub entries: Vec<EntryOutcome>,
}

impl TransferReport {
    pub fn failures(&self) -> impl Iterator<Item = &EntryOutcome> {
        self.entries.iter().filter(|e| {
            matches!(
                e.status,
                OutcomeStatus::Failed | OutcomeStatus::IntegrityFailed
            )
        })
    }
}
