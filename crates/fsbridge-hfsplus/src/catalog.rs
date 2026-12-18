//! Catalog keys and records (TN1150).

use crate::be::{be16, be32};
use crate::fork::ForkData;
use crate::names::units_be;
use fsbridge_core::{FsError, Result};

pub const REC_FOLDER: u16 = 1;
pub const REC_FILE: u16 = 2;
pub const REC_FOLDER_THREAD: u16 = 3;
pub const REC_FILE_THREAD: u16 = 4;

pub const ROOT_PARENT: u32 = 1;
pub const ROOT_FOLDER: u32 = 2;

/// Finder type/creator codes.
pub const T_HLNK: u32 = u32::from_be_bytes(*b"hlnk");
pub const C_HFSPLUS: u32 = u32::from_be_bytes(*b"hfs+");
pub const T_FDRP: u32 = u32::from_be_bytes(*b"fdrp");
pub const C_MACS: u32 = u32::from_be_bytes(*b"MACS");
pub const T_SLNK: u32 = u32::from_be_bytes(*b"slnk");
pub const C_RHAP: u32 = u32::from_be_bytes(*b"rhap");

/// BSD `st_flags` owner flag for decmpfs-compressed files.
pub const UF_COMPRESSED: u8 = 0x20;

fn corrupt(m: impl Into<String>) -> FsError {
    FsError::Corrupt(format!("hfsplus: catalog: {}", m.into()))
}

/// Parsed catalog key: parent CNID and name (UTF-16 code units).
pub fn parse_key(k: &[u8]) -> Result<(u32, Vec<u16>)> {
    if k.len() < 6 {
        return Err(corrupt("key too short"));
    }
    let n = usize::from(be16(k, 4));
    if n > 255 || 6 + 2 * n > k.len() {
        return Err(corrupt("key name length out of range"));
    }
    Ok((be32(k, 0), units_be(&k[6..6 + 2 * n])))
}

/// Parent CNID of a key and whether its name is empty, without decoding.
pub fn key_parent(k: &[u8]) -> Option<(u32, bool)> {
    (k.len() >= 6).then(|| (be32(k, 0), be16(k, 4) == 0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bsd {
    pub owner: u32,
    pub group: u32,
    pub admin_flags: u8,
    pub owner_flags: u8,
    pub mode: u16,
    /// iNodeNum (hard-link files), link count (indirect nodes) or raw
    /// device number (device files).
    pub special: u32,
}

impl Bsd {
    fn parse(b: &[u8]) -> Self {
        Self {
            owner: be32(b, 0),
            group: be32(b, 4),
            admin_flags: b[8],
            owner_flags: b[9],
            mode: be16(b, 10),
            special: be32(b, 12),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub is_folder: bool,
    pub cnid: u32,
    pub parent: u32,
    pub name: Vec<u16>,
    pub flags: u16,
    pub valence: u32,
    /// create, contentMod, attributeMod, access, backup (HFS+ seconds since
    /// 1904-01-01 UTC; 0 = not set).
    pub dates: [u32; 5],
    pub bsd: Bsd,
    /// userInfo (16 bytes) followed by finderInfo (16 bytes), raw.
    pub finder: [u8; 32],
    pub data: ForkData,
    pub rsrc: ForkData,
}

impl Record {
    pub fn file_type(&self) -> u32 {
        be32(&self.finder, 0)
    }
    pub fn creator(&self) -> u32 {
        be32(&self.finder, 4)
    }
    pub fn is_file_hard_link(&self) -> bool {
        !self.is_folder && self.file_type() == T_HLNK && self.creator() == C_HFSPLUS
    }
    pub fn is_dir_hard_link(&self) -> bool {
        !self.is_folder && self.file_type() == T_FDRP && self.creator() == C_MACS
    }
    pub fn compressed(&self) -> bool {
        !self.is_folder && self.bsd.owner_flags & UF_COMPRESSED != 0
    }
}

/// Parse a folder or file record. Returns `Ok(None)` for thread records.
pub fn parse_record(parent: u32, name: Vec<u16>, d: &[u8]) -> Result<Option<Record>> {
    if d.len() < 2 {
        return Err(corrupt("empty record"));
    }
    let t = be16(d, 0);
    let (is_folder, need) = match t {
        REC_FOLDER => (true, 88),
        REC_FILE => (false, 248),
        REC_FOLDER_THREAD | REC_FILE_THREAD => return Ok(None),
        _ => return Err(corrupt(format!("unknown record type {t}"))),
    };
    if d.len() < need {
        return Err(corrupt("record too short"));
    }
    let mut finder = [0u8; 32];
    finder.copy_from_slice(&d[48..80]);
    let dates = [
        be32(d, 12),
        be32(d, 16),
        be32(d, 20),
        be32(d, 24),
        be32(d, 28),
    ];
    Ok(Some(Record {
        is_folder,
        cnid: be32(d, 8),
        parent,
        name,
        flags: be16(d, 2),
        valence: if is_folder { be32(d, 4) } else { 0 },
        dates,
        bsd: Bsd::parse(&d[32..48]),
        finder,
        data: if is_folder {
            ForkData::default()
        } else {
            ForkData::parse(&d[88..168])
        },
        rsrc: if is_folder {
            ForkData::default()
        } else {
            ForkData::parse(&d[168..248])
        },
    }))
}

/// Parse a thread record: `(parent CNID, name)`.
pub fn parse_thread(d: &[u8]) -> Result<Option<(u32, Vec<u16>)>> {
    if d.len() < 2 {
        return Err(corrupt("empty record"));
    }
    match be16(d, 0) {
        REC_FOLDER_THREAD | REC_FILE_THREAD => {}
        _ => return Ok(None),
    }
    if d.len() < 10 {
        return Err(corrupt("thread record too short"));
    }
    let n = usize::from(be16(d, 8));
    if n > 255 || 10 + 2 * n > d.len() {
        return Err(corrupt("thread name length out of range"));
    }
    Ok(Some((be32(d, 4), units_be(&d[10..10 + 2 * n]))))
}

/// HFS+ catalog date (seconds since 1904-01-01 00:00 UTC) to Unix seconds.
pub fn hfs_time(t: u32) -> Option<fsbridge_core::Timestamp> {
    const DELTA: i64 = 2_082_844_800;
    (t != 0).then(|| fsbridge_core::Timestamp::new(i64::from(t) - DELTA, 0))
}
