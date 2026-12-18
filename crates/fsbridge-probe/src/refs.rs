//! ReFS volume header, superblock and checkpoint headers (detection only).
//!
//! Layout from Joachim Metz's "Resilient File System (ReFS)" format
//! documentation (libfsrefs, GFDL) and libfsrefs' reader: there is no
//! Microsoft specification and no Linux implementation to compare with.
//!
//! * Volume header (sector 0, copy in the last sector): `"ReFS\0\0\0\0"` at 3,
//!   `"FSRS"` at 16, sector count at 24, bytes per sector at 32, sectors per
//!   cluster at 36, major/minor version at 40/41, serial number at 56,
//!   container size at 64 (format 3.4+).
//! * Metadata blocks are 16 KiB in format 1, one cluster in format 3. The
//!   superblock is metadata block 30. A format-3 block starts with an 80-byte
//!   header whose first 4 bytes are the signature (`SUPB`, `CHKP`, `MSB+`); a
//!   format-1 block with a 48-byte header whose first 8 bytes are its own
//!   block number.
//! * Superblock (after the header): volume GUID (16), 16 unknown bytes,
//!   checkpoint references offset and count (relative to the block start).
//! * Checkpoint (after the header): 4 unknown bytes, major/minor version (u16
//!   each), self reference (8 bytes), then the trailer whose first u64 is the
//!   sequence number; the checkpoint with the highest sequence is current.
//!
//! The 16-bit checksum of the FSRS (file system recognition) structure is
//! verified with the algorithm Microsoft documents ("Computing a File System
//! Recognition Checksum"): rotate right by one, add the byte, over bytes 3 to
//! `Length` minus the checksum itself. Metadata block checksums (CRC32C /
//! CRC64 / SHA-256 in the self references) are NOT verified: their exact
//! coverage is undocumented and simple candidates did not match Windows-written
//! volumes.

use crate::rd;
use fsbridge_block::BlockDevice;
use serde::Serialize;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RefsInfo {
    pub version_major: u8,
    pub version_minor: u8,
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    /// `bytes_per_sector * sectors_per_cluster`; `None` if it overflows.
    pub cluster_size: Option<u64>,
    pub sectors: u64,
    /// Volume serial number, as `fsutil fsinfo refsinfo` prints it (hex).
    pub serial: String,
    /// Container (band) size in bytes, 0 before format 3.4.
    pub container_size: u64,
    /// The FSRS checksum (volume header) matches.
    pub header_checksum_ok: bool,
    /// Copy of the volume header in the last sector of the volume (sector
    /// `sectors - 1`): `Some(true)` if it is identical to sector 0, `Some(false)` if it differs, `None` if the
    /// device is shorter than the volume.
    pub backup_header_matches: Option<bool>,
    /// Format version recorded in the backup header when it differs (seen
    /// on a volume upgraded 3.4 -> 3.14 by Windows 11: the backup kept 3.4).
    pub backup_version: Option<String>,
    pub superblock: Option<RefsSuperblock>,
    /// The checkpoint with the highest sequence number.
    pub checkpoint: Option<RefsCheckpoint>,
    /// Anomalies met while reading the metadata (never fatal to detection).
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefsSuperblock {
    pub offset: u64,
    pub volume_guid: String,
    pub checkpoint_blocks: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefsCheckpoint {
    pub block: u64,
    pub sequence: u64,
    pub version_major: u16,
    pub version_minor: u16,
}

fn le16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(o..o.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(o..o.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn le64(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(o..o.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// Microsoft's file system recognition checksum over `vh[3..length]`,
/// skipping the checksum field (bytes 22-23).
fn fsrs_checksum(vh: &[u8]) -> Option<u16> {
    let len = usize::from(le16(vh, 20)?);
    if !(24..=vh.len()).contains(&len) {
        return None;
    }
    let mut c: u16 = 0;
    for (i, &b) in vh.iter().enumerate().take(len).skip(3) {
        if i == 22 || i == 23 {
            continue;
        }
        c = c.rotate_right(1).wrapping_add(u16::from(b));
    }
    Some(c)
}

/// Parse a ReFS volume whose header is `vh` (sector 0, at least 512 bytes).
/// Returns `None` if `vh` is not a ReFS volume header.
pub fn inspect(dev: &dyn BlockDevice, vh: &[u8]) -> Option<RefsInfo> {
    if vh.get(3..11)? != b"ReFS\0\0\0\0" || vh.get(16..20)? != b"FSRS" {
        return None;
    }
    let mut i = RefsInfo {
        sectors: le64(vh, 24)?,
        bytes_per_sector: le32(vh, 32)?,
        sectors_per_cluster: le32(vh, 36)?,
        version_major: vh[40],
        version_minor: vh[41],
        serial: format!("{:016X}", le64(vh, 56)?),
        container_size: le64(vh, 64)?,
        header_checksum_ok: fsrs_checksum(vh) == le16(vh, 22),
        ..Default::default()
    };
    if !i.header_checksum_ok {
        i.problems
            .push("volume header (FSRS) checksum mismatch".into());
    }
    let bps = i.bytes_per_sector;
    if !matches!(bps, 256 | 512 | 1024 | 2048 | 4096) {
        i.problems.push(format!(
            "unexpected bytes per sector {bps}: metadata not read"
        ));
        return Some(i);
    }
    i.cluster_size = u64::from(bps).checked_mul(u64::from(i.sectors_per_cluster));
    // Backup volume header: the last sector of the volume.
    if let Some(off) = i
        .sectors
        .checked_sub(1)
        .and_then(|s| s.checked_mul(u64::from(bps)))
    {
        if let Some(b) = rd(dev, off, 512) {
            let same = b == vh[..512];
            i.backup_header_matches = Some(same);
            if !same && b.get(3..11) == Some(b"ReFS\0\0\0\0") {
                i.backup_version = Some(format!("{}.{}", b[40], b[41]));
            }
        }
    }
    let (mbs, hdr) = match (i.version_major, i.cluster_size) {
        (1, _) => (16 * 1024u64, 48usize),
        (3.., Some(c @ (4096 | 65536))) => (c, 80usize),
        (v, c) => {
            i.problems.push(format!(
                "format {v}.{} with cluster size {c:?}: metadata not read",
                i.version_minor
            ));
            return Some(i);
        }
    };
    let v1 = i.version_major == 1;
    let read_block = |blk: u64| -> Option<Vec<u8>> {
        rd(dev, blk.checked_mul(mbs)?, mbs.min(64 * 1024) as usize)
    };
    let header_ok = |b: &[u8], blk: u64, sig: &[u8]| {
        if v1 {
            le64(b, 0) == Some(blk)
        } else {
            b.get(0..4) == Some(sig)
        }
    };
    let Some(sb) = read_block(30) else {
        i.problems
            .push("superblock (block 30) beyond the device".into());
        return Some(i);
    };
    if !header_ok(&sb, 30, b"SUPB") {
        i.problems
            .push("superblock (block 30) has no valid header".into());
        return Some(i);
    }
    let guid = &sb[hdr..hdr + 16];
    let cp_off = le32(&sb, hdr + 32).unwrap_or(0) as usize;
    let cp_n = le32(&sb, hdr + 36).unwrap_or(0) as usize;
    let mut blocks = vec![];
    if cp_n > 8 || cp_off < hdr + 48 {
        i.problems.push(format!(
            "superblock: implausible checkpoint references (offset {cp_off}, count {cp_n})"
        ));
    } else {
        for k in 0..cp_n {
            match le64(&sb, cp_off + 8 * k) {
                Some(b) => blocks.push(b),
                None => i
                    .problems
                    .push("superblock: checkpoint reference outside the block".into()),
            }
        }
    }
    i.superblock = Some(RefsSuperblock {
        offset: 30 * mbs,
        volume_guid: crate::guid_string(guid),
        checkpoint_blocks: blocks.clone(),
    });
    for blk in blocks {
        let cp = read_block(blk).filter(|b| header_ok(b, blk, b"CHKP"));
        let parsed = cp.as_ref().and_then(|c| {
            Some(RefsCheckpoint {
                block: blk,
                version_major: le16(c, hdr + 4)?,
                version_minor: le16(c, hdr + 6)?,
                sequence: le64(c, hdr + 16)?,
            })
        });
        match parsed {
            Some(c) => {
                if i.checkpoint
                    .as_ref()
                    .is_none_or(|b| c.sequence > b.sequence)
                {
                    i.checkpoint = Some(c);
                }
            }
            None => i
                .problems
                .push(format!("checkpoint at block {blk}: no valid header")),
        }
    }
    Some(i)
}

impl RefsInfo {
    pub fn notes(&self) -> Vec<String> {
        let mut n = vec![format!(
            "ReFS {}.{}, cluster {} bytes, {} sectors of {} bytes",
            self.version_major,
            self.version_minor,
            self.cluster_size
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".into()),
            self.sectors,
            self.bytes_per_sector
        )];
        if let Some(s) = &self.superblock {
            n.push(format!(
                "superblock at {} (volume id {}), checkpoints at blocks {:?}",
                s.offset, s.volume_guid, s.checkpoint_blocks
            ));
        }
        if let Some(c) = &self.checkpoint {
            n.push(format!(
                "current checkpoint: block {}, sequence {}, version {}.{}",
                c.block, c.sequence, c.version_major, c.version_minor
            ));
        }
        match self.backup_header_matches {
            Some(false) => n.push(match &self.backup_version {
                Some(v) => {
                    format!("backup volume header differs from sector 0 (backup says ReFS {v})")
                }
                None => "backup volume header differs from sector 0 (not a ReFS header)".into(),
            }),
            None => n.push("backup volume header beyond the device (truncated image?)".into()),
            Some(true) => {}
        }
        n.extend(self.problems.iter().cloned());
        n.push("metadata checksums not verified".into());
        n.push("detection only: FSBridge cannot read files from ReFS".into());
        n
    }
}

#[cfg(test)]
pub(crate) mod build {
    /// A synthetic format-3 volume following the documented layout.
    pub fn image(major: u8, minor: u8, cluster: u32) -> Vec<u8> {
        let bps = 512u32;
        let size = 64 * cluster as usize;
        let sectors = (size / bps as usize) as u64;
        let mut img = vec![0u8; size];
        let mut vh = [0u8; 512];
        vh[3..11].copy_from_slice(b"ReFS\0\0\0\0");
        vh[16..20].copy_from_slice(b"FSRS");
        vh[20..22].copy_from_slice(&0x200u16.to_le_bytes());
        vh[24..32].copy_from_slice(&sectors.to_le_bytes());
        vh[32..36].copy_from_slice(&bps.to_le_bytes());
        vh[36..40].copy_from_slice(&(cluster / bps).to_le_bytes());
        vh[40] = major;
        vh[41] = minor;
        vh[56..64].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        let ck = super::fsrs_checksum(&vh).unwrap();
        vh[22..24].copy_from_slice(&ck.to_le_bytes());
        img[..512].copy_from_slice(&vh);
        let last = (sectors as usize - 1) * bps as usize;
        img[last..last + 512].copy_from_slice(&vh);
        let c = cluster as usize;
        let sb = &mut img[30 * c..31 * c];
        sb[0..4].copy_from_slice(b"SUPB");
        sb[80..96].copy_from_slice(&[
            0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe, 1, 2, 3, 4, 5, 6, 7, 8,
        ]);
        sb[112..116].copy_from_slice(&0xD0u32.to_le_bytes());
        sb[116..120].copy_from_slice(&2u32.to_le_bytes());
        sb[0xD0..0xD8].copy_from_slice(&40u64.to_le_bytes());
        sb[0xD8..0xE0].copy_from_slice(&50u64.to_le_bytes());
        for (blk, seq) in [(40usize, 7u64), (50, 9)] {
            let cp = &mut img[blk * c..(blk + 1) * c];
            cp[0..4].copy_from_slice(b"CHKP");
            cp[84..86].copy_from_slice(&u16::from(major).to_le_bytes());
            cp[86..88].copy_from_slice(&u16::from(minor).to_le_bytes());
            cp[96..104].copy_from_slice(&seq.to_le_bytes());
        }
        img
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsbridge_block::MemDevice;

    #[test]
    fn parses_documented_layout() {
        for cluster in [4096, 65536] {
            let img = build::image(3, 14, cluster);
            let vh = img[..512].to_vec();
            let i = inspect(&MemDevice::new(img), &vh).unwrap();
            assert_eq!((i.version_major, i.version_minor), (3, 14));
            assert_eq!(i.cluster_size, Some(u64::from(cluster)));
            assert_eq!(i.serial, "1122334455667788");
            assert_eq!(i.backup_header_matches, Some(true));
            assert!(i.header_checksum_ok);
            let sb = i.superblock.unwrap();
            assert_eq!(sb.checkpoint_blocks, vec![40, 50]);
            assert_eq!(sb.volume_guid, "76543210-ba98-fedc-0102-030405060708");
            let cp = i.checkpoint.unwrap();
            assert_eq!((cp.block, cp.sequence), (50, 9));
            assert!(i.problems.is_empty(), "{:?}", i.problems);
        }
    }

    #[test]
    fn truncated_and_damaged_volumes_are_reported() {
        let img = build::image(3, 4, 4096);
        let vh = img[..512].to_vec();
        let i = inspect(&MemDevice::new(img[..31 * 4096].to_vec()), &vh).unwrap();
        assert_eq!(i.backup_header_matches, None);
        assert!(i.checkpoint.is_none());
        assert_eq!(i.problems.len(), 2, "{:?}", i.problems);
        let mut img = build::image(3, 4, 4096);
        img[30 * 4096] = b'X';
        let i = inspect(&MemDevice::new(img), &vh).unwrap();
        assert!(i.superblock.is_none());
        assert_eq!(
            i.problems,
            vec!["superblock (block 30) has no valid header"]
        );
        let mut vh2 = vh.clone();
        vh2[56] ^= 1;
        let i = inspect(&MemDevice::new(build::image(3, 4, 4096)), &vh2).unwrap();
        assert!(!i.header_checksum_ok);
        assert_eq!(i.backup_header_matches, Some(false));
    }

    /// Volume header of `win10refsmini.raw` (ReFS 3.4, formatted by Windows
    /// 10; forefst test images, CC BY 4.0, DOI 10.5281/zenodo.24747110): the
    /// documented checksum must match what Windows wrote.
    #[test]
    fn fsrs_checksum_matches_windows() {
        let mut vh = [0u8; 512];
        let head = "00000052654653000000000000000000465352530002619f00003e00000000000002000008000000030400000600000000000000000000008a3a48124948128c00000004000000000000000000000000";
        for (i, b) in vh.iter_mut().enumerate().take(head.len() / 2) {
            *b = u8::from_str_radix(&head[2 * i..2 * i + 2], 16).unwrap();
        }
        assert_eq!(fsrs_checksum(&vh), Some(0x9f61));
    }
}
