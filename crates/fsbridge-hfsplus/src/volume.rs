//! Locating the HFS+ volume header and decoding it.
//!
//! The volume may start at offset 0 of the device (a partition already
//! sliced by `fsbridge-partition`, e.g. a GPT "Apple HFS" partition), be
//! embedded in an HFS standard wrapper (`BD` signature with an `H+` embedded
//! volume), or live inside an Apple Partition Map (APM: hybrid ISO images
//! written by xorriso, old `.dmg` / CD images). `fsbridge-partition` does not
//! parse APM, so a minimal APM reader lives here.

use crate::be::{be16, be32, be64};
use crate::fork::ForkData;
use fsbridge_block::{BlockDevice, BlockDeviceExt};
use fsbridge_core::{FsError, Result};

pub const SIG_HFSPLUS: u16 = 0x482B; // "H+"
pub const SIG_HFSX: u16 = 0x4858; // "HX"
pub const SIG_HFS: u16 = 0x4244; // "BD"

/// Volume attribute bits (TN1150).
pub const ATTR_UNMOUNTED: u32 = 1 << 8;
pub const ATTR_INCONSISTENT: u32 = 1 << 11;
pub const ATTR_JOURNALED: u32 = 1 << 13;
pub const ATTR_SOFTWARE_LOCK: u32 = 1 << 15;

/// Where the HFS+ volume was found on the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// Byte offset of the HFS+ volume (its volume header is at +1024).
    pub offset: u64,
    /// Human-readable description of how it was found.
    pub how: String,
    /// Informational notes (APM entry, wrapper), surfaced as features.
    pub notes: Vec<String>,
    /// Things the user should know (several HFS partitions...).
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VolumeHeader {
    pub signature: u16,
    pub version: u16,
    pub attributes: u32,
    pub last_mounted_version: u32,
    pub journal_info_block: u32,
    pub file_count: u32,
    pub folder_count: u32,
    pub block_size: u32,
    pub total_blocks: u32,
    pub free_blocks: u32,
    pub finder_info: [u8; 32],
    pub extents_file: ForkData,
    pub catalog_file: ForkData,
    pub attributes_file: ForkData,
}

fn corrupt(m: impl Into<String>) -> FsError {
    FsError::Corrupt(format!("hfsplus: {}", m.into()))
}

fn sig_at(dev: &dyn BlockDevice, off: u64) -> Result<Option<u16>> {
    let Some(end) = off.checked_add(1026) else {
        return Ok(None);
    };
    if end > dev.size() {
        return Ok(None);
    }
    let b = dev.read_vec(off + 1024, 2)?;
    Ok(Some(be16(&b, 0)))
}

/// Resolve an HFS standard wrapper with an embedded HFS+ volume.
fn embedded(dev: &dyn BlockDevice, base: u64) -> Result<u64> {
    let mdb = dev.read_vec(base + 1024, 162)?;
    if be16(&mdb, 124) != SIG_HFSPLUS {
        return Err(FsError::Unsupported(
            "HFS standard (Mac OS Standard) volumes are not supported, only HFS+ / HFSX".into(),
        ));
    }
    let al_blk_siz = u64::from(be32(&mdb, 20));
    let al_bl_st = u64::from(be16(&mdb, 28));
    let start = u64::from(be16(&mdb, 126));
    if al_blk_siz == 0 || al_blk_siz % 512 != 0 {
        return Err(corrupt("HFS wrapper: invalid allocation block size"));
    }
    // All factors are < 2^32, products < 2^64; the sum is checked.
    base.checked_add(al_bl_st * 512)
        .and_then(|v| v.checked_add(start * al_blk_siz))
        .ok_or_else(|| corrupt("HFS wrapper: embedded volume offset overflows"))
}

/// Check the signature at `base` and resolve wrappers. `Ok(None)` if there is
/// no HFS-family signature there.
fn at(dev: &dyn BlockDevice, base: u64) -> Result<Option<(u64, bool)>> {
    match sig_at(dev, base)? {
        Some(SIG_HFSPLUS) | Some(SIG_HFSX) => Ok(Some((base, false))),
        Some(SIG_HFS) => {
            let inner = embedded(dev, base)?;
            match sig_at(dev, inner)? {
                Some(SIG_HFSPLUS) | Some(SIG_HFSX) => Ok(Some((inner, true))),
                _ => Err(corrupt(
                    "HFS wrapper announces an embedded HFS+ volume that is not there",
                )),
            }
        }
        _ => Ok(None),
    }
}

/// An HFS-type partition found in an Apple Partition Map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApmPartition {
    /// 1-based index in the map.
    pub index: u32,
    pub offset: u64,
    pub len: u64,
    pub name: String,
    pub kind: String,
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Parse an Apple Partition Map, if the device starts with one
/// (Driver Descriptor Map `ER` at block 0, entries `PM` from block 1).
/// Returns every partition whose type is `Apple_HFS` / `Apple_HFSX`.
pub fn apm_partitions(dev: &dyn BlockDevice) -> Result<Option<Vec<ApmPartition>>> {
    if dev.size() < 1024 {
        return Ok(None);
    }
    let ddm = dev.read_vec(0, 512)?;
    if &ddm[0..2] != b"ER" {
        return Ok(None);
    }
    let mut parts = Vec::new();
    let mut found_map = false;
    // The DDM block size is usually 512; some images use 2048. Partition
    // map entries are laid out with that block size; try it first, then
    // 512 (some writers record 2048 in the DDM but lay entries at 512).
    let ddm_bs = u64::from(be16(&ddm, 2));
    let mut sizes = vec![];
    if [512, 1024, 2048, 4096].contains(&ddm_bs) {
        sizes.push(ddm_bs);
    }
    if !sizes.contains(&512) {
        sizes.push(512);
    }
    for bs in sizes {
        let Some(first) = read_entry(dev, bs, 1)? else {
            continue;
        };
        found_map = true;
        let count = be32(&first, 4).clamp(1, 256);
        for i in 1..=count {
            let Some(e) = read_entry(dev, bs, u64::from(i))? else {
                break;
            };
            let start = u64::from(be32(&e, 8));
            let blocks = u64::from(be32(&e, 12));
            let kind = cstr(&e[48..80]);
            if !kind.eq_ignore_ascii_case("Apple_HFS") && !kind.eq_ignore_ascii_case("Apple_HFSX") {
                continue;
            }
            let (Some(offset), Some(len)) = (start.checked_mul(bs), blocks.checked_mul(bs)) else {
                continue;
            };
            parts.push(ApmPartition {
                index: i,
                offset,
                len,
                name: cstr(&e[16..48]),
                kind,
            });
        }
        break;
    }
    Ok(found_map.then_some(parts))
}

fn read_entry(dev: &dyn BlockDevice, bs: u64, i: u64) -> Result<Option<Vec<u8>>> {
    let off = bs * i; // bs <= 4096, i <= 256
    if off + 512 > dev.size() {
        return Ok(None);
    }
    let e = dev.read_vec(off, 512)?;
    Ok((&e[0..2] == b"PM").then_some(e))
}

/// Find the HFS+ volume on `dev`.
pub fn locate(dev: &dyn BlockDevice) -> Result<Location> {
    if let Some((off, wrapped)) = at(dev, 0)? {
        let mut notes = vec![];
        if wrapped {
            notes.push(format!("hfs-wrapper@{off}"));
        }
        return Ok(Location {
            offset: off,
            how: if wrapped { "hfs-wrapper" } else { "direct" }.into(),
            notes,
            warnings: vec![],
        });
    }
    if let Some(parts) = apm_partitions(dev)? {
        let mut found = Vec::new();
        for p in &parts {
            if let Some((off, wrapped)) = at(dev, p.offset)? {
                found.push((p.clone(), off, wrapped));
            }
        }
        if let Some((p, off, wrapped)) = found.first().cloned() {
            let mut notes = vec![format!("apm-entry-{}:{}@{}", p.index, p.kind, p.offset)];
            if wrapped {
                notes.push(format!("hfs-wrapper@{off}"));
            }
            let mut warnings = vec![];
            if found.len() > 1 {
                warnings.push(format!(
                    "{} HFS partitions in the Apple Partition Map; only the first is opened",
                    found.len()
                ));
            }
            return Ok(Location {
                offset: off,
                how: "apm".into(),
                notes,
                warnings,
            });
        }
        return Err(corrupt(
            "Apple Partition Map present but no HFS+ volume found in it",
        ));
    }
    Err(corrupt(
        "no HFS+ / HFSX volume header (H+ / HX at offset 1024)",
    ))
}

/// Cheap detection (for probing): true if an HFS+ / HFSX volume (direct,
/// wrapped or in an APM) is present.
pub fn detect(dev: &dyn BlockDevice) -> bool {
    locate(dev).is_ok()
}

impl VolumeHeader {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 512 {
            return Err(corrupt("short volume header"));
        }
        let signature = be16(b, 0);
        let version = be16(b, 2);
        match (signature, version) {
            (SIG_HFSPLUS, 4) | (SIG_HFSX, 5) => {}
            (SIG_HFSPLUS, _) | (SIG_HFSX, _) => {
                return Err(corrupt(format!(
                    "unexpected volume header version {version} for signature {signature:#06x}"
                )))
            }
            _ => return Err(corrupt("bad volume header signature")),
        }
        let block_size = be32(b, 40);
        if !block_size.is_power_of_two() || !(512..=(1 << 20)).contains(&block_size) {
            return Err(corrupt(format!(
                "invalid allocation block size {block_size}"
            )));
        }
        let total_blocks = be32(b, 44);
        if total_blocks == 0 {
            return Err(corrupt("zero total blocks"));
        }
        let mut finder_info = [0u8; 32];
        finder_info.copy_from_slice(&b[80..112]);
        Ok(Self {
            signature,
            version,
            attributes: be32(b, 4),
            last_mounted_version: be32(b, 8),
            journal_info_block: be32(b, 12),
            file_count: be32(b, 32),
            folder_count: be32(b, 36),
            block_size,
            total_blocks,
            free_blocks: be32(b, 48),
            finder_info,
            extents_file: ForkData::parse(&b[192..272]),
            catalog_file: ForkData::parse(&b[272..352]),
            attributes_file: ForkData::parse(&b[352..432]),
        })
    }

    pub fn is_hfsx(&self) -> bool {
        self.signature == SIG_HFSX
    }

    /// 64-bit volume identifier stored in Finder info words 6 and 7.
    pub fn volume_id(&self) -> Option<u64> {
        let v = be64(&self.finder_info, 24);
        (v != 0).then_some(v)
    }

    pub fn last_mounted(&self) -> String {
        let b = self.last_mounted_version.to_be_bytes();
        b.iter()
            .map(|&c| {
                if c.is_ascii_graphic() || c == b' ' {
                    c as char
                } else {
                    '.'
                }
            })
            .collect()
    }
}
