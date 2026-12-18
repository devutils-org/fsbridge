//! Host-native backend.
//!
//! * [`NativeReader`] exposes a host directory through [`FilesystemReader`]
//!   (native → anything transfers, `compare`, reference manifests).
//! * [`NativeWriter`] is the destination of transfers. It never overwrites:
//!   files are written to a temporary `.fsbridge-*.part` file and renamed
//!   with no-replace semantics on commit. Intermediate path components are
//!   checked so that a symlink planted in the destination tree cannot
//!   redirect writes outside of it.
//! * Destination capabilities are **probed empirically** (case sensitivity,
//!   symlinks, hard links, xattrs) and combined with the detected
//!   filesystem type (timestamp granularity, naming rules).

mod platform;
mod probe;
mod reader;
mod writer;

pub use probe::{detect_fs_type, probe_capabilities, probe_capabilities_readonly};
pub use reader::NativeReader;
pub use writer::NativeWriter;

use fsbridge_core::{FsError, Result, VPath};
use std::path::{Path, PathBuf};

/// Convert a volume path to a host path under `root`.
pub fn host_path(root: &Path, p: &VPath) -> Result<PathBuf> {
    let mut out = root.to_path_buf();
    for c in p.components() {
        out.push(platform::os_name(c.as_bytes())?);
    }
    Ok(out)
}

pub(crate) fn io_err(ctx: &Path, e: std::io::Error) -> FsError {
    match e.kind() {
        std::io::ErrorKind::NotFound => FsError::NotFound(ctx.display().to_string()),
        std::io::ErrorKind::AlreadyExists => FsError::AlreadyExists(ctx.display().to_string()),
        _ => FsError::io(ctx.display().to_string(), e),
    }
}
