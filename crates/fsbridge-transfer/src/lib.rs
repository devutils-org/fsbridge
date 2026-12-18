//! Filesystem transfer engine.
//!
//! Pipeline: **plan** (walk source, translate names, detect collisions and
//! metadata losses, check space) → optional refusal (strict policy,
//! collisions) → **execute** (directories, then files with a bounded worker
//! pool, then links, then directory metadata bottom-up) → **report**.
//!
//! Guarantees:
//! * the source is only ever read;
//! * nothing at the destination is overwritten (collisions are planned
//!   errors, and the final rename is no-replace);
//! * a file appears under its final name only after its content was
//!   written (and, at `verified`/`strict`, re-read and hash-compared);
//! * memory is bounded by `workers × chunk_size × 3`;
//! * every failure is attributed to a path in the report.

#![forbid(unsafe_code)]

mod exec;
pub mod journal;
pub mod plan;
pub mod progress;
mod rate;
pub mod report;

pub use exec::{execute, verify_transfer, Labels};

/// Convenience constructor for [`Labels`].
pub fn exec_labels(
    source: &str,
    destination: &str,
    source_fs: &str,
    destination_fs: &str,
) -> Labels {
    Labels {
        source: source.into(),
        destination: destination.into(),
        source_fs: source_fs.into(),
        destination_fs: destination_fs.into(),
    }
}
pub use journal::{state_dir, Journal, JournalRecord};
pub use plan::{build_plan, Action, Plan, PlanEntry};
pub use progress::{Progress, ProgressSnapshot};
pub use report::{EntryOutcome, OutcomeStatus, TransferReport, TransferStatus};

use fsbridge_integrity::{HashAlgo, VerifyLevel};
use fsbridge_metadata::Policy;
use serde::{Deserialize, Serialize};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OnCollision {
    /// Refuse the whole transfer before writing anything.
    #[default]
    Fail,
    /// Skip colliding entries (reported).
    Skip,
    /// Write under `name (fsbridge-N).ext` (reported).
    Rename,
}

impl FromStr for OnCollision {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "fail" => Ok(Self::Fail),
            "skip" => Ok(Self::Skip),
            "rename" => Ok(Self::Rename),
            _ => Err(format!("unknown collision policy '{s}' (fail|skip|rename)")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferOptions {
    pub policy: Policy,
    pub verify: VerifyLevel,
    pub hash: HashAlgo,
    pub workers: usize,
    pub chunk_size: usize,
    /// Bytes per second, 0 = unlimited.
    pub rate_limit: u64,
    pub dry_run: bool,
    pub on_collision: OnCollision,
    /// Try to apply uid/gid (needs privileges).
    pub preserve_owner: bool,
    /// Reproduce holes of sparse files.
    pub sparse: bool,
    /// Skip the free-space check.
    pub no_space_check: bool,
    /// Checkpoint (fsync + journal) interval for large files, in bytes.
    pub checkpoint_bytes: u64,
    /// Abort after this many consecutive source device errors (disconnection).
    pub max_consecutive_device_errors: u32,
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            policy: Policy::Compatible,
            verify: VerifyLevel::Verified,
            hash: HashAlgo::Blake3,
            workers: 4,
            chunk_size: 1 << 20,
            rate_limit: 0,
            dry_run: false,
            on_collision: OnCollision::Fail,
            preserve_owner: false,
            sparse: true,
            no_space_check: false,
            checkpoint_bytes: 256 << 20,
            max_consecutive_device_errors: 8,
        }
    }
}
