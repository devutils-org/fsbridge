//! Versioned sidecar manifest for the `preserve` policy.

use crate::Issue;
use fsbridge_core::{FileType, Metadata, Xattr};
use serde::{Deserialize, Serialize};

pub const SIDECAR_DIR: &str = ".fsbridge";
pub const SIDECAR_FILE: &str = "metadata-v1.json";
pub const FORMAT: &str = "fsbridge-metadata";
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarEntry {
    /// Path as written at the destination (relative to the transfer root, `/`-separated, UTF-8 lossy).
    pub dest_path: String,
    /// Original path bytes (hex) at the source.
    pub source_path_hex: String,
    /// Original path, for humans.
    pub source_path: String,
    pub file_type: FileType,
    pub metadata: Metadata,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xattrs: Vec<Xattr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target_hex: Option<String>,
    /// Destination path of the first link of the same inode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_link_of: Option<String>,
    /// The entry does not exist at the destination (e.g. symlink on FAT).
    #[serde(default)]
    pub not_created: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sidecar {
    pub format: String,
    pub version: u32,
    pub created: String,
    pub source: String,
    pub source_filesystem: String,
    pub destination_filesystem: String,
    pub entries: Vec<SidecarEntry>,
}

impl Sidecar {
    pub fn new(source: String, src_fs: String, dst_fs: String) -> Self {
        Self {
            format: FORMAT.into(),
            version: VERSION,
            created: fsbridge_core::Timestamp::from_system_time(std::time::SystemTime::now())
                .to_rfc3339(),
            source,
            source_filesystem: src_fs,
            destination_filesystem: dst_fs,
            entries: Vec::new(),
        }
    }

    pub fn parse(data: &[u8]) -> Result<Self, String> {
        let s: Sidecar =
            serde_json::from_slice(data).map_err(|e| format!("invalid sidecar: {e}"))?;
        if s.format != FORMAT {
            return Err(format!("not an FSBridge sidecar (format '{}')", s.format));
        }
        if s.version > VERSION {
            return Err(format!(
                "sidecar version {} is newer than supported ({VERSION})",
                s.version
            ));
        }
        Ok(s)
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}
