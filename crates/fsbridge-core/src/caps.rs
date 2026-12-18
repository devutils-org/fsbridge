//! Capability descriptions.
//!
//! Capabilities are *factual statements about this implementation*, not about
//! the on-disk format in general. E.g. ext4 supports ACLs as a format, but if
//! the FSBridge ext4 backend only exposes them as raw `system.posix_acl_*`
//! xattrs, `acl` is `Partial` with an explanation.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "note", rename_all = "snake_case")]
pub enum Support {
    /// Implemented and validated by tests.
    Full,
    /// Implemented with restrictions (explained).
    Partial(String),
    /// Not implemented (or not representable in the format).
    No,
    /// Concept does not exist in this format.
    NotApplicable,
}

impl Support {
    pub fn partial(s: impl Into<String>) -> Self {
        Support::Partial(s.into())
    }
    pub fn is_available(&self) -> bool {
        matches!(self, Support::Full | Support::Partial(_))
    }
    pub fn symbol(&self) -> &'static str {
        match self {
            Support::Full => "yes",
            Support::Partial(_) => "partial",
            Support::No => "no",
            Support::NotApplicable => "n/a",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseSensitivity {
    Sensitive,
    /// Case-insensitive but case-preserving (NTFS default, APFS default, FAT LFN, exFAT).
    InsensitivePreserving,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameEncoding {
    /// Arbitrary bytes (ext4, XFS, Btrfs).
    Bytes,
    /// UTF-8 required (APFS).
    Utf8,
    /// UTF-16 code units (NTFS, exFAT, FAT LFN); names must be valid Unicode for us to write them.
    Utf16,
}

/// Naming rules of a destination, used for collision and validity checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameRules {
    pub case: CaseSensitivity,
    pub encoding: NameEncoding,
    /// Normalization applied by the filesystem when comparing names
    /// (`"nfd"` for HFS+, `"insensitive"` for APFS normalization-insensitive, `"none"`).
    pub normalization: String,
    /// Characters forbidden in a component (besides `/` and NUL).
    pub forbidden_chars: Vec<char>,
    /// Forbid ASCII control characters 0x01-0x1F.
    pub forbid_control: bool,
    /// Reserved device names (Windows: CON, PRN, AUX, NUL, COM1.., LPT1..).
    pub reserved_names: bool,
    /// Names may not end with a space or dot (Windows).
    pub no_trailing_dot_space: bool,
    /// Maximum component length (in bytes for `Bytes`/`Utf8`, UTF-16 units for `Utf16`).
    pub max_name_len: usize,
    /// Maximum full path length (same unit), if limited.
    pub max_path_len: Option<usize>,
}

impl NameRules {
    pub fn posix() -> Self {
        Self {
            case: CaseSensitivity::Sensitive,
            encoding: NameEncoding::Bytes,
            normalization: "none".into(),
            forbidden_chars: vec![],
            forbid_control: false,
            reserved_names: false,
            no_trailing_dot_space: false,
            max_name_len: 255,
            max_path_len: Some(4096),
        }
    }
    pub fn windows() -> Self {
        Self {
            case: CaseSensitivity::InsensitivePreserving,
            encoding: NameEncoding::Utf16,
            normalization: "none".into(),
            forbidden_chars: vec!['<', '>', ':', '"', '\\', '|', '?', '*'],
            forbid_control: true,
            reserved_names: true,
            no_trailing_dot_space: true,
            max_name_len: 255,
            // Without the \\?\ prefix / LongPathsEnabled, MAX_PATH applies.
            max_path_len: Some(32_767),
        }
    }
    pub fn macos_apfs() -> Self {
        Self {
            case: CaseSensitivity::InsensitivePreserving,
            encoding: NameEncoding::Utf8,
            normalization: "insensitive".into(),
            forbidden_chars: vec![],
            forbid_control: false,
            reserved_names: false,
            no_trailing_dot_space: false,
            max_name_len: 255,
            max_path_len: Some(1024),
        }
    }
}

/// Full capability description of a backend (one row of the capability matrix).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capabilities {
    pub filesystem: String,
    pub backend: String,
    pub detection: Support,
    pub metadata: Support,
    pub directory_listing: Support,
    pub file_reading: Support,
    pub random_access: Support,
    pub symlinks: Support,
    pub hard_links: Support,
    pub extended_attributes: Support,
    pub acl: Support,
    pub sparse_files: Support,
    pub compression: Support,
    pub encryption: Support,
    pub write: Support,
    // Metadata representability (used for negotiation).
    pub posix_mode: bool,
    pub ownership: bool,
    pub mtime: bool,
    pub atime: bool,
    pub btime: bool,
    /// Finest timestamp granularity in nanoseconds (1 = ns, 2e9 = FAT mtime).
    pub timestamp_granularity_ns: u64,
    pub dos_attributes: bool,
    pub max_file_size: Option<u64>,
    pub names: NameRules,
    pub notes: Vec<String>,
}

impl Capabilities {
    /// Rows used by the capability matrix, in display order.
    pub fn rows(&self) -> Vec<(&'static str, &Support)> {
        vec![
            ("detection", &self.detection),
            ("metadata", &self.metadata),
            ("directory_listing", &self.directory_listing),
            ("file_reading", &self.file_reading),
            ("random_access", &self.random_access),
            ("symlinks", &self.symlinks),
            ("hard_links", &self.hard_links),
            ("extended_attributes", &self.extended_attributes),
            ("acl", &self.acl),
            ("sparse_files", &self.sparse_files),
            ("compression", &self.compression),
            ("encryption", &self.encryption),
            ("write", &self.write),
        ]
    }
}
