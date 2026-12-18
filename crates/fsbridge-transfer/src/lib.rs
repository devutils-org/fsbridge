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
//! * data buffers are bounded by `workers × chunk_size × 3`;
//! * per-entry state is compact: plan and outcome records are encoded into
//!   record logs that stay in memory up to
//!   [`TransferOptions::spill_threshold`] bytes each and then spill to an
//!   anonymous temporary file; what remains in memory is about 18 bytes
//!   per entry plus the execution work lists (16 bytes per regular file,
//!   4 bytes per directory / link), see `plan.rs` for the full bound. Not
//!   bounded by this crate: the source reader's own node table, the
//!   collision keys of the widest directory on the current walk path, the
//!   resume state (completed destinations, compact) and the `blocking`
//!   reasons of a refused plan;
//! * every failure is attributed to a path in the report.

#![forbid(unsafe_code)]

mod exec;
pub mod journal;
pub mod plan;
pub mod progress;
mod rate;
pub mod report;
mod store;
mod verify;

pub use exec::{execute, Labels};
pub use report::FastCopyTotals;
pub use verify::{verify_transfer, VerifyFailures, VerifySummary};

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
pub use plan::{build_plan, Action, Plan, PlanEntries, PlanEntry};
pub use progress::{Progress, ProgressSnapshot};
pub use report::{EntryOutcome, OutcomeStatus, ReportEntries, TransferReport, TransferStatus};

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

/// Kernel-side copy of host files (`--fast-copy`, ADR 0011). Only used when
/// the source reader exposes host files (host → host copies) and the
/// transfer does not resume a partial file; any refusal of the kernel
/// falls back to the ordinary streaming copy. Verification is unchanged:
/// at `verified` / `strict` the source is still read and hashed, and the
/// destination read back and compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FastCopy {
    /// Data goes through FSBridge (read, hash, write). Default.
    #[default]
    Never,
    /// `copy_file_range` (Linux): the kernel copies; on copy-on-write
    /// filesystems (Btrfs, XFS) or network filesystems it may share extents
    /// or copy server-side, at its discretion.
    Auto,
    /// Clone the whole file (Linux `FICLONE`, macOS `fclonefileat`): the
    /// destination shares the source's data extents; no data is written.
    Reflink,
}

impl FastCopy {
    pub fn is_never(&self) -> bool {
        *self == FastCopy::Never
    }
}

impl FromStr for FastCopy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "never" => Ok(Self::Never),
            "auto" => Ok(Self::Auto),
            "reflink" => Ok(Self::Reflink),
            _ => Err(format!("unknown fast-copy mode '{s}' (never|auto|reflink)")),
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
    /// Bytes of plan records (and, separately, of outcome records) kept in
    /// memory before they are moved to a temporary file.
    #[serde(default = "default_spill_threshold")]
    pub spill_threshold: u64,
    /// Directory for spill files (default: `<state dir>/spill`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill_dir: Option<std::path::PathBuf>,
    /// Kernel-side copy for host → host transfers (default: never).
    #[serde(default, skip_serializing_if = "FastCopy::is_never")]
    pub fast_copy: FastCopy,
}

/// Default [`TransferOptions::spill_threshold`]: 64 MiB.
pub const DEFAULT_SPILL_THRESHOLD: u64 = 64 << 20;

fn default_spill_threshold() -> u64 {
    DEFAULT_SPILL_THRESHOLD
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
            spill_threshold: DEFAULT_SPILL_THRESHOLD,
            spill_dir: None,
            fast_copy: FastCopy::Never,
        }
    }
}
