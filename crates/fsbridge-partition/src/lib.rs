//! Partition table discovery (MBR with extended partitions, GPT).
//!
//! All structures are untrusted. Parsing never panics: every offset is
//! bounds-checked, entry counts are capped, the EBR chain is loop-protected,
//! and GPT CRCs are verified (with fallback to the backup header).

#![forbid(unsafe_code)]

use fsbridge_block::{BlockDevice, BlockDeviceExt, BlockError, DeviceRef, SliceDevice};
use serde::Serialize;
use std::sync::Arc;

mod gpt;
mod mbr;

pub use gpt::{gpt_type_name, Guid};

#[derive(Debug, thiserror::Error)]
pub enum PartitionError {
    #[error(transparent)]
    Device(#[from] BlockError),
    #[error("corrupt partition table: {0}")]
    Corrupt(String),
}

pub type Result<T> = std::result::Result<T, PartitionError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    Mbr,
    Gpt,
    /// No table: the device is (probably) a bare filesystem ("superfloppy").
    None,
}

#[derive(Debug, Clone, Serialize)]
pub struct Partition {
    /// 1-based index as shown to users (`disk.img@1`).
    pub index: u32,
    pub start: u64,
    pub size: u64,
    /// MBR type byte as hex (`"0x83"`) or GPT type GUID.
    pub type_id: String,
    pub type_name: String,
    pub name: Option<String>,
    pub uuid: Option<String>,
    pub bootable: bool,
    /// MBR logical partition (inside an extended partition).
    pub logical: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionTable {
    pub kind: TableKind,
    pub sector_size: u32,
    pub disk_uuid: Option<String>,
    pub partitions: Vec<Partition>,
    pub warnings: Vec<String>,
}

impl PartitionTable {
    /// Open a partition as its own device.
    pub fn open(&self, dev: &DeviceRef, index: u32) -> Option<DeviceRef> {
        let p = self.partitions.iter().find(|p| p.index == index)?;
        SliceDevice::new(dev.clone(), p.start, p.size, format!("@{index}"))
            .ok()
            .map(|s| Arc::new(s) as DeviceRef)
    }
}

/// Discover the partition table of `dev`.
///
/// GPT is tried first (a protective MBR alone is not trusted), then MBR.
/// Returns `TableKind::None` if neither is found.
pub fn discover(dev: &dyn BlockDevice) -> Result<PartitionTable> {
    let mut warnings = Vec::new();
    // GPT: try the device's logical sector size first, then the other common one.
    let ss0 = dev.sector_size();
    let mut sizes = vec![ss0];
    for s in [512u32, 4096] {
        if !sizes.contains(&s) {
            sizes.push(s);
        }
    }
    let mbr_sector = if dev.size() >= 512 {
        Some(dev.read_vec(0, 512)?)
    } else {
        None
    };
    let mbr = mbr_sector.as_deref().and_then(mbr::parse_mbr_header);
    let protective = mbr.as_ref().map(|m| m.protective).unwrap_or(false);
    for ss in sizes {
        match gpt::parse(dev, ss) {
            Ok(Some(mut t)) => {
                if !protective {
                    t.warnings
                        .push("GPT found without a protective MBR (hybrid or damaged MBR)".into());
                }
                return Ok(t);
            }
            Ok(None) => {}
            Err(PartitionError::Corrupt(e)) => warnings.push(format!("GPT@{ss}: {e}")),
            Err(e) => return Err(e),
        }
    }
    if protective {
        warnings.push("protective MBR present but no valid GPT found".into());
        return Ok(PartitionTable {
            kind: TableKind::None,
            sector_size: ss0,
            disk_uuid: None,
            partitions: vec![],
            warnings,
        });
    }
    if let Some(m) = mbr {
        let mut t = mbr::parse(dev, m, ss0.max(512))?;
        t.warnings.extend(warnings);
        if !t.partitions.is_empty() {
            return Ok(t);
        }
        warnings = t.warnings;
    }
    Ok(PartitionTable {
        kind: TableKind::None,
        sector_size: ss0,
        disk_uuid: None,
        partitions: vec![],
        warnings,
    })
}

pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[cfg(test)]
mod tests;
