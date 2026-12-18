//! Filesystem signature detection.
//!
//! Probing reads only a handful of fixed offsets and never trusts any field
//! beyond what is needed to identify the format, extract its UUID/label and
//! sanity-check a few geometry values (to avoid misidentifying e.g. a random
//! sector ending in 0x55AA as FAT).

#![forbid(unsafe_code)]

pub mod refs;
pub mod zfs;

use fsbridge_block::{BlockDevice, BlockDeviceExt};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FsKind {
    Ext2,
    Ext3,
    Ext4,
    Fat12,
    Fat16,
    Fat32,
    Exfat,
    Ntfs,
    Apfs,
    Hfsplus,
    Btrfs,
    Xfs,
    Zfs,
    Refs,
    Iso9660,
    Squashfs,
    Luks,
    Bitlocker,
    Lvm2,
    Swap,
}

impl FsKind {
    pub fn name(self) -> &'static str {
        match self {
            FsKind::Ext2 => "ext2",
            FsKind::Ext3 => "ext3",
            FsKind::Ext4 => "ext4",
            FsKind::Fat12 => "fat12",
            FsKind::Fat16 => "fat16",
            FsKind::Fat32 => "fat32",
            FsKind::Exfat => "exfat",
            FsKind::Ntfs => "ntfs",
            FsKind::Apfs => "apfs",
            FsKind::Hfsplus => "hfsplus",
            FsKind::Btrfs => "btrfs",
            FsKind::Xfs => "xfs",
            FsKind::Zfs => "zfs",
            FsKind::Refs => "refs",
            FsKind::Iso9660 => "iso9660",
            FsKind::Squashfs => "squashfs",
            FsKind::Luks => "luks",
            FsKind::Bitlocker => "bitlocker",
            FsKind::Lvm2 => "lvm2",
            FsKind::Swap => "swap",
        }
    }
    pub fn is_ext(self) -> bool {
        matches!(self, FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4)
    }
    pub fn is_fat(self) -> bool {
        matches!(self, FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResult {
    pub kind: FsKind,
    pub uuid: Option<String>,
    pub label: Option<String>,
    /// Extra facts (e.g. APFS: "container"; ext4: "needs_recovery").
    pub notes: Vec<String>,
    /// Structured on-disk facts for formats FSBridge only detects (ZFS,
    /// ReFS). Absent from the JSON when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Details>,
}

/// Format-specific structured detection results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Details {
    Zfs(Box<zfs::ZfsInfo>),
    Refs(Box<refs::RefsInfo>),
}

fn rd(dev: &dyn BlockDevice, off: u64, len: usize) -> Option<Vec<u8>> {
    if off.checked_add(len as u64)? > dev.size() {
        return None;
    }
    dev.read_vec(off, len).ok()
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub fn uuid_string(b: &[u8]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Windows (mixed-endian) GUID text form of 16 bytes.
pub fn guid_string(b: &[u8]) -> String {
    let mut g = [0u8; 16];
    g.copy_from_slice(&b[..16]);
    g[0..4].reverse();
    g[4..6].reverse();
    g[6..8].reverse();
    uuid_string(&g)
}

fn cstr(b: &[u8]) -> Option<String> {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    let s = String::from_utf8_lossy(&b[..end]).trim_end().to_string();
    (!s.is_empty()).then_some(s)
}

/// Identify the filesystem (or container) stored on `dev`.
pub fn probe(dev: &dyn BlockDevice) -> Option<ProbeResult> {
    probe_all(dev).into_iter().next()
}

/// All matching signatures (a device can legitimately carry several, e.g. a
/// stale signature after reformatting). The first one is the most specific.
pub fn probe_all(dev: &dyn BlockDevice) -> Vec<ProbeResult> {
    let mut out = Vec::new();
    let s0 = rd(dev, 0, 512);
    if let Some(b) = &s0 {
        for f in [probe_ntfs, probe_exfat, probe_bitlocker, probe_fat] {
            if let Some(r) = f(b) {
                out.push(r);
            }
        }
        if let Some(i) = refs::inspect(dev, b) {
            out.push(ProbeResult {
                kind: FsKind::Refs,
                uuid: Some(i.serial.clone()),
                label: None,
                notes: i.notes(),
                details: Some(Details::Refs(Box::new(i))),
            });
        } else if &b[3..7] == b"ReFS" {
            out.push(ProbeResult {
                kind: FsKind::Refs,
                uuid: None,
                label: None,
                notes: vec![
                    "ReFS signature without a valid FSRS volume header".into(),
                    "detection only: FSBridge cannot read files from ReFS".into(),
                ],
                details: None,
            });
        }
        if &b[0..6] == b"LUKS\xba\xbe" {
            out.push(simple(FsKind::Luks, cstr(&b[168..208]), None));
        }
        if &b[0..4] == b"XFSB" {
            out.push(simple(
                FsKind::Xfs,
                Some(uuid_string(&b[32..48])),
                cstr(&b[108..120]),
            ));
        }
        if &b[0..4] == b"hsqs" {
            out.push(simple(FsKind::Squashfs, None, None));
        }
        if &b[32..36] == b"NXSB" {
            out.push(ProbeResult {
                kind: FsKind::Apfs,
                uuid: Some(uuid_string(&b[72..88])),
                label: None,
                notes: vec!["container (may hold several volumes)".into()],
                details: None,
            });
        }
    }
    if let Some(b) = rd(dev, 1024, 1024) {
        if le16(&b, 56) == 0xEF53 {
            out.push(probe_ext(&b));
        }
        if &b[0..2] == b"H+" || &b[0..2] == b"HX" {
            out.push(simple(FsKind::Hfsplus, None, None));
        }
    }
    if let Some(b) = rd(dev, 512, 512) {
        if &b[0..8] == b"LABELONE" {
            out.push(simple(FsKind::Lvm2, None, None));
        }
    }
    if let Some(b) = rd(dev, 0x10000, 0x1000) {
        if &b[0x40..0x48] == b"_BHRfS_M" {
            out.push(simple(
                FsKind::Btrfs,
                Some(uuid_string(&b[0x20..0x30])),
                cstr(&b[0x12b..0x12b + 256]),
            ));
        }
    }
    if let Some(b) = rd(dev, 32768, 8) {
        if &b[1..6] == b"CD001" {
            out.push(simple(FsKind::Iso9660, None, None));
        }
    }
    // ZFS: the four vdev labels (configuration nvlist + uberblock ring,
    // both checksummed). A bare uberblock magic in the first slot of label 0
    // without any valid label is still reported, as before, but flagged.
    if let Some(i) = zfs::inspect(dev) {
        out.push(ProbeResult {
            kind: FsKind::Zfs,
            uuid: i.pool_guid.map(|g| g.to_string()),
            label: i.pool_name.clone(),
            notes: i.notes(),
            details: Some(Details::Zfs(Box::new(i))),
        });
    } else if let Some(b) = rd(dev, 128 * 1024, 1024) {
        let m = le64(&b, 0);
        if m == 0x00ba_b10c || m == 0x0cb1_ba00_0000_0000 {
            out.push(ProbeResult {
                kind: FsKind::Zfs,
                uuid: None,
                label: None,
                notes: vec![
                    "uberblock magic only: no label or uberblock passed its checksum".into(),
                    "detection only: FSBridge cannot read files from ZFS".into(),
                ],
                details: None,
            });
        }
    }
    for ps in [4096u64, 8192, 16384, 65536] {
        if let Some(b) = rd(dev, ps - 10, 10) {
            if &b == b"SWAPSPACE2" || &b == b"SWAP-SPACE" {
                out.push(simple(FsKind::Swap, None, None));
                break;
            }
        }
    }
    out
}

fn simple(kind: FsKind, uuid: Option<String>, label: Option<String>) -> ProbeResult {
    ProbeResult {
        kind,
        uuid,
        label,
        notes: vec![],
        details: None,
    }
}

fn probe_ext(sb: &[u8]) -> ProbeResult {
    let compat = le32(sb, 0x5C);
    let incompat = le32(sb, 0x60);
    let ro_compat = le32(sb, 0x64);
    const HAS_JOURNAL: u32 = 0x4;
    const INCOMPAT_EXT4: u32 = 0x40 /*extents*/ | 0x80 /*64bit*/ | 0x200 /*flex_bg*/ | 0x2000 /*ea_inode*/ | 0x8000 /*inline*/;
    const RECOVER: u32 = 0x4;
    let kind = if incompat & INCOMPAT_EXT4 != 0 || ro_compat & (0x8 | 0x40 | 0x400) != 0 {
        FsKind::Ext4
    } else if compat & HAS_JOURNAL != 0 {
        FsKind::Ext3
    } else {
        FsKind::Ext2
    };
    let mut notes = vec![];
    if incompat & RECOVER != 0 {
        notes.push("needs_recovery (journal not replayed; read-only view may be stale)".into());
    }
    ProbeResult {
        kind,
        uuid: Some(uuid_string(&sb[0x68..0x78])),
        label: cstr(&sb[0x78..0x88]),
        notes,
        details: None,
    }
}

fn probe_ntfs(b: &[u8]) -> Option<ProbeResult> {
    if &b[3..11] != b"NTFS    " {
        return None;
    }
    Some(simple(
        FsKind::Ntfs,
        Some(format!("{:016X}", le64(b, 0x48))),
        None,
    ))
}

fn probe_exfat(b: &[u8]) -> Option<ProbeResult> {
    if &b[3..11] != b"EXFAT   " {
        return None;
    }
    let serial = le32(b, 100);
    Some(simple(
        FsKind::Exfat,
        Some(format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF)),
        None,
    ))
}

fn probe_bitlocker(b: &[u8]) -> Option<ProbeResult> {
    (&b[3..11] == b"-FVE-FS-").then(|| simple(FsKind::Bitlocker, None, None))
}

/// FAT detection following the Microsoft spec: the FAT type is determined
/// solely by the count of data clusters.
fn probe_fat(b: &[u8]) -> Option<ProbeResult> {
    if b[510] != 0x55 || b[511] != 0xAA || !(b[0] == 0xEB || b[0] == 0xE9) {
        return None;
    }
    let bps = u32::from(le16(b, 11));
    let spc = u32::from(b[13]);
    let reserved = u32::from(le16(b, 14));
    let nfats = u32::from(b[16]);
    let root_entries = u32::from(le16(b, 17));
    let total16 = u32::from(le16(b, 19));
    let media = b[21];
    let fat16 = u32::from(le16(b, 22));
    let total32 = le32(b, 32);
    let fat32 = le32(b, 36);
    if !matches!(bps, 512 | 1024 | 2048 | 4096)
        || spc == 0
        || !spc.is_power_of_two()
        || reserved == 0
        || !(1..=2).contains(&nfats)
        || !(media == 0xF0 || media >= 0xF8)
    {
        return None;
    }
    let fat_sz = if fat16 != 0 { fat16 } else { fat32 };
    let total = if total16 != 0 { total16 } else { total32 };
    let root_secs = (root_entries * 32).div_ceil(bps);
    let meta = reserved + nfats * fat_sz + root_secs;
    if fat_sz == 0 || total <= meta {
        return None;
    }
    let clusters = (total - meta) / spc;
    let (kind, serial_off, label_off) = if clusters < 4085 {
        (FsKind::Fat12, 39, 43)
    } else if clusters < 65525 {
        (FsKind::Fat16, 39, 43)
    } else {
        (FsKind::Fat32, 67, 71)
    };
    let serial = le32(b, serial_off);
    let label = cstr(&b[label_off..label_off + 11]).filter(|l| l != "NO NAME");
    Some(simple(
        kind,
        Some(format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF)),
        label,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsbridge_block::MemDevice;
    use proptest::prelude::*;

    #[test]
    fn detects_ext4_superblock() {
        let mut d = vec![0u8; 4096];
        d[1024 + 56] = 0x53;
        d[1024 + 57] = 0xEF;
        d[1024 + 0x60] = 0x40; // extents
        d[1024 + 0x78..1024 + 0x7d].copy_from_slice(b"hello");
        let r = probe(&MemDevice::new(d)).unwrap();
        assert_eq!(r.kind, FsKind::Ext4);
        assert_eq!(r.label.as_deref(), Some("hello"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]
        #[test]
        fn never_panics(data in proptest::collection::vec(any::<u8>(), 0..70_000)) {
            let _ = probe_all(&MemDevice::new(data));
        }
    }
}
