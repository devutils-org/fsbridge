//! Metadata translation engine.
//!
//! Three policies (see `docs/metadata.md`):
//!
//! * **strict** — refuse the transfer *before writing anything* if any
//!   metadata present on a source entry cannot be represented at the
//!   destination (name, type, mode, ownership, mtime precision, xattrs,
//!   ACLs, symlinks, hard links).
//! * **compatible** — transfer content and representable metadata, report
//!   every loss/transformation explicitly.
//! * **preserve** — like compatible, plus record everything that was lost
//!   or transformed in a versioned sidecar manifest
//!   (`.fsbridge/metadata-v1.json`) so it can be restored later.
//!
//! Secondary timestamps (atime, ctime, btime) are never a reason to refuse:
//! ctime is not settable on any OS and btime is not settable on Linux. Their
//! loss is reported as informational.

pub mod names;
pub mod sidecar;

use fsbridge_core::{Capabilities, FileType, Metadata, Xattr};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    Strict,
    #[default]
    Compatible,
    Preserve,
}

impl FromStr for Policy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "strict" => Ok(Self::Strict),
            "compatible" => Ok(Self::Compatible),
            "preserve" => Ok(Self::Preserve),
            _ => Err(format!(
                "unknown metadata policy '{s}' (strict|compatible|preserve)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Informational (secondary timestamps, sparse layout...).
    Info,
    /// Value was transformed but the information survives (e.g. name encoded,
    /// recorded in the sidecar).
    Transformed,
    /// Information is lost at the destination.
    Loss,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub field: String,
    pub severity: Severity,
    pub detail: String,
}

impl Issue {
    fn new(field: &str, severity: Severity, detail: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            severity,
            detail: detail.into(),
        }
    }
}

/// Context about the process applying metadata.
#[derive(Debug, Clone, Copy)]
pub struct ApplyContext {
    pub euid: Option<u32>,
    pub egid: Option<u32>,
}

impl ApplyContext {
    pub fn current() -> Self {
        #[cfg(unix)]
        {
            // SAFETY: geteuid/getegid have no preconditions.
            let (u, g) = unsafe { (libc::geteuid(), libc::getegid()) };
            Self {
                euid: Some(u),
                egid: Some(g),
            }
        }
        #[cfg(not(unix))]
        Self {
            euid: None,
            egid: None,
        }
    }
}

/// Capability-level negotiation summary (what *can* be lost at all).
pub fn negotiate(src: &Capabilities, dst: &Capabilities) -> Vec<Issue> {
    let mut v = Vec::new();
    let mut lose = |cond: bool, field: &str, sev: Severity, msg: &str| {
        if cond {
            v.push(Issue::new(field, sev, msg));
        }
    };
    lose(
        src.posix_mode && !dst.posix_mode,
        "mode",
        Severity::Loss,
        "destination cannot store POSIX permission bits",
    );
    lose(
        src.ownership && !dst.ownership,
        "ownership",
        Severity::Loss,
        "destination cannot apply uid/gid (not supported or not running as root)",
    );
    lose(
        src.symlinks.is_available() && !dst.symlinks.is_available(),
        "symlink",
        Severity::Loss,
        "destination cannot create symbolic links",
    );
    lose(
        src.hard_links.is_available() && !dst.hard_links.is_available(),
        "hard_link",
        Severity::Loss,
        "destination cannot create hard links (files will be duplicated)",
    );
    lose(
        src.extended_attributes.is_available() && !dst.extended_attributes.is_available(),
        "xattr",
        Severity::Loss,
        "destination cannot store extended attributes",
    );
    lose(
        src.timestamp_granularity_ns < dst.timestamp_granularity_ns,
        "mtime",
        Severity::Loss,
        &format!(
            "timestamp precision reduced from {} ns to {} ns",
            src.timestamp_granularity_ns, dst.timestamp_granularity_ns
        ),
    );
    lose(
        src.btime && !dst.btime,
        "btime",
        Severity::Info,
        "creation time cannot be set on destination",
    );
    lose(
        src.names.case != dst.names.case,
        "name",
        Severity::Info,
        "case sensitivity differs: names differing only by case may collide",
    );
    v
}

/// Analyse one entry: which of its *present* metadata cannot be represented.
pub fn analyse_entry(
    md: &Metadata,
    xattrs: &[Xattr],
    is_extra_hard_link: bool,
    dst: &Capabilities,
    ctx: &ApplyContext,
    apply_owner_requested: bool,
) -> Vec<Issue> {
    let mut v = Vec::new();
    match md.file_type {
        FileType::Symlink if !dst.symlinks.is_available() => v.push(Issue::new(
            "symlink",
            Severity::Loss,
            "symbolic link cannot be created on destination",
        )),
        FileType::BlockDevice | FileType::CharDevice | FileType::Socket => v.push(Issue::new(
            "type",
            Severity::Loss,
            format!("{:?} is not transferred (special file)", md.file_type),
        )),
        FileType::Fifo if !dst.posix_mode => v.push(Issue::new(
            "type",
            Severity::Loss,
            "FIFO cannot be created on destination",
        )),
        FileType::Unknown => v.push(Issue::new(
            "type",
            Severity::Loss,
            "unknown file type is not transferred",
        )),
        _ => {}
    }
    if is_extra_hard_link && !dst.hard_links.is_available() {
        v.push(Issue::new(
            "hard_link",
            Severity::Loss,
            "hard link will be copied as an independent file",
        ));
    }
    if let Some(max) = dst.max_file_size {
        if md.file_type == FileType::Regular && md.size > max {
            v.push(Issue::new(
                "size",
                Severity::Loss,
                format!("file of {} bytes exceeds destination limit {max}", md.size),
            ));
        }
    }
    if md.file_type != FileType::Symlink {
        if let Some(mode) = md.mode {
            if !dst.posix_mode {
                // Windows-like destinations: only "read-only" survives. A mode
                // equal to the destination default is not a meaningful loss.
                if !matches!(mode, 0o644 | 0o755 | 0o664 | 0o775) {
                    v.push(Issue::new(
                        "mode",
                        Severity::Loss,
                        format!("permissions {mode:04o} cannot be represented"),
                    ));
                }
            } else if mode & 0o6000 != 0 && !(apply_owner_requested && dst.ownership) {
                v.push(Issue::new("mode", Severity::Loss, format!("setuid/setgid bits of {mode:04o} are dropped without ownership preservation")));
            }
        }
        let owner_differs = match (md.uid, ctx.euid, md.gid, ctx.egid) {
            (Some(u), Some(eu), Some(g), Some(eg)) => u != eu || g != eg,
            (Some(_), None, _, _) => true,
            _ => false,
        };
        if owner_differs && !(apply_owner_requested && dst.ownership) {
            v.push(Issue::new(
                "ownership",
                Severity::Loss,
                format!(
                    "owner {}:{} will become the current user",
                    md.uid.unwrap_or(0),
                    md.gid.unwrap_or(0)
                ),
            ));
        }
    }
    if let Some(t) = md.mtime {
        if t.truncate(dst.timestamp_granularity_ns) != t {
            v.push(Issue::new(
                "mtime",
                Severity::Loss,
                format!(
                    "mtime truncated to {} ns granularity",
                    dst.timestamp_granularity_ns
                ),
            ));
        }
    }
    if md.btime.is_some() && !dst.btime {
        v.push(Issue::new(
            "btime",
            Severity::Info,
            "creation time not settable",
        ));
    }
    if !xattrs.is_empty() {
        if !dst.extended_attributes.is_available() {
            v.push(Issue::new(
                "xattr",
                Severity::Loss,
                format!("{} extended attribute(s) cannot be stored", xattrs.len()),
            ));
        } else {
            for x in xattrs {
                if !xattr_applicable(&x.name, ctx) {
                    v.push(Issue::new(
                        "xattr",
                        Severity::Loss,
                        format!("{} requires privileges to set", x.name),
                    ));
                }
            }
        }
    }
    v
}

/// Can this xattr namespace be written by the current process?
pub fn xattr_applicable(name: &str, ctx: &ApplyContext) -> bool {
    let root = ctx.euid == Some(0);
    if name.starts_with("user.") || name.starts_with("system.posix_acl_") {
        true
    } else {
        // trusted.* and security.* need CAP_SYS_ADMIN; other system.* are FS-internal.
        root && (name.starts_with("trusted.") || name.starts_with("security."))
    }
}

/// Is this issue fatal under `policy`?
pub fn is_blocking(policy: Policy, issue: &Issue) -> bool {
    policy == Policy::Strict && issue.severity >= Severity::Transformed
}
