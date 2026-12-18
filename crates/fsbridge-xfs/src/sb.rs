//! Superblock and allocation-group headers.

use crate::be::{u16_at, u32_at, u64_at, u8_at};
use crate::crc;
use fsbridge_core::{FsError, Result};

pub const XFS_SB_MAGIC: u32 = 0x5846_5342; // "XFSB"
/// Realtime superblock (first block of the realtime section, rtgroups format).
pub const XFS_RTSB_MAGIC: u32 = 0x4672_6F67; // "Frog"
const AGF_MAGIC: u32 = 0x5841_4746; // "XAGF"
const AGI_MAGIC: u32 = 0x5841_4749; // "XAGI"

/// `sb_versionnum` bits.
#[allow(dead_code)]
pub mod version {
    pub const ATTR: u16 = 0x0010;
    pub const NLINK: u16 = 0x0020;
    pub const QUOTA: u16 = 0x0040;
    pub const ALIGN: u16 = 0x0080;
    pub const DALIGN: u16 = 0x0100;
    pub const LOGV2: u16 = 0x0400;
    pub const SECTOR: u16 = 0x0800;
    pub const EXTFLG: u16 = 0x1000;
    pub const DIRV2: u16 = 0x2000;
    /// ASCII case-insensitive directory names.
    pub const BORG: u16 = 0x4000;
    pub const MOREBITS: u16 = 0x8000;
}

/// `sb_features2` bits.
#[allow(dead_code)]
pub mod features2 {
    pub const LAZYSBCOUNT: u32 = 0x0002;
    pub const ATTR2: u32 = 0x0008;
    pub const PARENT: u32 = 0x0010;
    pub const PROJID32: u32 = 0x0080;
    pub const CRC: u32 = 0x0100;
    pub const FTYPE: u32 = 0x0200;
}

/// v5 incompatible feature bits.
pub mod incompat {
    pub const FTYPE: u32 = 1 << 0;
    pub const SPINODES: u32 = 1 << 1;
    pub const META_UUID: u32 = 1 << 2;
    pub const BIGTIME: u32 = 1 << 3;
    pub const NEEDSREPAIR: u32 = 1 << 4;
    pub const NREXT64: u32 = 1 << 5;
    pub const EXCHRANGE: u32 = 1 << 6;
    pub const PARENT: u32 = 1 << 7;
    pub const METADIR: u32 = 1 << 8;
    pub const ZONED: u32 = 1 << 9;
    /// Realtime groups with LBA gaps (zone capacity below the zone size on
    /// real zoned devices): refused at open (cannot be produced on an image
    /// file, so it could not be validated).
    pub const ZONE_GAPS: u32 = 1 << 10;
    /// Everything this reader understands. None of these change how regular
    /// data, directories or attributes of the data device are laid out in a
    /// way we do not handle (ZONED only concerns the realtime section, whose
    /// mapping is decoded by [`super::Superblock::rtb_to_linear`]).
    pub const SUPPORTED: u32 = FTYPE
        | SPINODES
        | META_UUID
        | BIGTIME
        | NEEDSREPAIR
        | NREXT64
        | EXCHRANGE
        | PARENT
        | METADIR
        | ZONED;
}

/// v5 read-only-compatible feature bits.
pub mod ro_compat {
    pub const FINOBT: u32 = 1 << 0;
    pub const RMAPBT: u32 = 1 << 1;
    pub const REFLINK: u32 = 1 << 2;
    pub const INOBTCNT: u32 = 1 << 3;
}

#[derive(Debug, Clone)]
pub struct Superblock {
    pub block_size: u32,
    pub dblocks: u64,
    pub rblocks: u64,
    pub uuid: [u8; 16],
    pub meta_uuid: [u8; 16],
    pub rootino: u64,
    pub agblocks: u32,
    pub agcount: u32,
    pub versionnum: u16,
    pub sectsize: u16,
    pub inodesize: u16,
    pub inopblock: u16,
    pub label: String,
    pub blocklog: u8,
    pub inopblog: u8,
    pub agblklog: u8,
    pub inprogress: u8,
    pub icount: u64,
    pub ifree: u64,
    pub fdblocks: u64,
    pub dirblklog: u8,
    pub features2: u32,
    pub compat: u32,
    pub ro_compat: u32,
    pub incompat: u32,
    pub log_incompat: u32,
    /// First block of the internal log (`xfs_fsblock_t`), 0 for an external log.
    pub logstart: u64,
    /// Log size in filesystem blocks.
    pub logblocks: u32,
    /// Realtime extent size in filesystem blocks (1 when there is no realtime section).
    pub rextsize: u32,
    /// Number of realtime extents.
    pub rextents: u64,
    /// Realtime groups (metadir volumes only; 0 otherwise).
    pub rgcount: u32,
    /// Size of a realtime group in realtime extents.
    pub rgextents: u32,
    /// Realtime block numbers are `rgno << rgblklog | block in group`.
    pub rgblklog: u8,
    /// First filesystem block of an internal realtime section (zoned), 0
    /// when the realtime section is on its own device.
    pub rtstart: u64,
    /// `Some(ok)` on v5 volumes, `None` on v4 (no checksum).
    pub checksum_ok: Option<bool>,
}

impl Superblock {
    /// Parse and validate the primary superblock. `raw` must hold at least
    /// one sector (512 bytes); the checksum is verified over `sb_sectsize`
    /// bytes when `raw` is long enough.
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() < 512 || u32_at(raw, 0) != XFS_SB_MAGIC {
            return Err(FsError::corrupt("xfs: bad superblock magic"));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&raw[0x20..0x30]);
        let versionnum = u16_at(raw, 0x64);
        let label_raw = &raw[0x6C..0x78];
        let end = label_raw.iter().position(|&c| c == 0).unwrap_or(12);
        let mut sb = Superblock {
            block_size: u32_at(raw, 0x04),
            dblocks: u64_at(raw, 0x08),
            rblocks: u64_at(raw, 0x10),
            uuid,
            meta_uuid: uuid,
            rootino: u64_at(raw, 0x38),
            agblocks: u32_at(raw, 0x54),
            agcount: u32_at(raw, 0x58),
            versionnum,
            sectsize: u16_at(raw, 0x66),
            inodesize: u16_at(raw, 0x68),
            inopblock: u16_at(raw, 0x6A),
            label: String::from_utf8_lossy(&label_raw[..end]).into_owned(),
            blocklog: u8_at(raw, 0x78),
            inopblog: u8_at(raw, 0x7B),
            agblklog: u8_at(raw, 0x7C),
            inprogress: u8_at(raw, 0x7E),
            icount: u64_at(raw, 0x80),
            ifree: u64_at(raw, 0x88),
            fdblocks: u64_at(raw, 0x90),
            dirblklog: u8_at(raw, 0xC0),
            features2: 0,
            compat: 0,
            ro_compat: 0,
            incompat: 0,
            log_incompat: 0,
            logstart: u64_at(raw, 0x30),
            logblocks: u32_at(raw, 0x60),
            rextsize: u32_at(raw, 0x50),
            rextents: u64_at(raw, 0x18),
            rgcount: 0,
            rgextents: 0,
            rgblklog: 0,
            rtstart: 0,
            checksum_ok: None,
        };
        let v = versionnum & 0xF;
        if v != 4 && v != 5 {
            return Err(FsError::Unsupported(format!(
                "xfs: superblock version {v} (only v4 and v5 are supported)"
            )));
        }
        if versionnum & version::MOREBITS != 0 {
            sb.features2 = u32_at(raw, 0xC8);
        }
        if v == 5 {
            sb.compat = u32_at(raw, 0xD0);
            sb.ro_compat = u32_at(raw, 0xD4);
            sb.incompat = u32_at(raw, 0xD8);
            sb.log_incompat = u32_at(raw, 0xDC);
            if sb.incompat & incompat::META_UUID != 0 {
                sb.meta_uuid.copy_from_slice(&raw[0xF8..0x108]);
            }
            if sb.incompat & incompat::METADIR != 0 {
                sb.rgcount = u32_at(raw, 0x110);
                sb.rgextents = u32_at(raw, 0x114);
                sb.rgblklog = u8_at(raw, 0x118);
                sb.rtstart = u64_at(raw, 0x120);
            }
        }
        sb.validate()?;
        if v == 5 {
            let n = usize::from(sb.sectsize);
            sb.checksum_ok = Some(raw.len() >= n && crc::verify(&raw[..n], 0xE0));
        }
        Ok(sb)
    }

    fn validate(&self) -> Result<()> {
        let bad = |m: &str| Err(FsError::corrupt(format!("xfs: superblock: {m}")));
        let bs = self.block_size;
        if !bs.is_power_of_two() || !(512..=65536).contains(&bs) {
            return bad("invalid block size");
        }
        if u32::from(self.blocklog) >= 32 || 1u32 << self.blocklog != bs {
            return bad("block size and block log disagree");
        }
        let ss = u32::from(self.sectsize);
        if !ss.is_power_of_two() || !(512..=32768).contains(&ss) || ss > bs {
            return bad("invalid sector size");
        }
        let is = u32::from(self.inodesize);
        if !is.is_power_of_two() || !(256..=2048).contains(&is) || is > bs {
            return bad("invalid inode size");
        }
        if u32::from(self.inopblock) != bs / is
            || u32::from(self.inopblog) >= 16
            || 1u32 << self.inopblog != u32::from(self.inopblock)
        {
            return bad("inodes per block inconsistent");
        }
        if self.agblocks < 2 || self.agcount == 0 || self.agblklog == 0 || self.agblklog > 31 {
            return bad("invalid allocation group geometry");
        }
        // agblklog = ceil(log2(agblocks)).
        if (1u64 << self.agblklog) < u64::from(self.agblocks)
            || (1u64 << (self.agblklog - 1)) >= u64::from(self.agblocks)
        {
            return bad("agblklog does not match agblocks");
        }
        if u32::from(self.agblklog) + u32::from(self.inopblog) > 56 {
            return bad("inode number layout too wide");
        }
        let max = u64::from(self.agcount) * u64::from(self.agblocks);
        let min = u64::from(self.agcount - 1) * u64::from(self.agblocks);
        if self.dblocks > max || self.dblocks <= min {
            return bad("block count does not match AG geometry");
        }
        // Every byte offset on the data device must fit in a signed 64-bit
        // offset (the kernel bounds dblocks the same way); all the linear
        // block -> byte conversions below rely on it.
        if !matches!(self.dblocks.checked_mul(u64::from(bs)), Some(b) if b <= i64::MAX as u64) {
            return bad("filesystem size overflows a 64-bit byte offset");
        }
        if u32::from(self.dirblklog) > 16 || (bs as u64) << self.dirblklog > 65536 {
            return bad("invalid directory block size");
        }
        if self.has_incompat(incompat::ZONE_GAPS) {
            return Err(FsError::Unsupported(
                "xfs: realtime groups with LBA gaps (zone_gaps, zoned devices whose zone capacity \
                 is below the zone size) are not supported"
                    .into(),
            ));
        }
        self.validate_rt()?;
        if self.is_v5() {
            if self.versionnum & version::DIRV2 == 0 {
                return bad("v5 without directory v2");
            }
            if self.inodesize < 512 {
                return bad("v5 requires inodes of at least 512 bytes");
            }
            let unknown = self.incompat & !incompat::SUPPORTED;
            if unknown != 0 {
                return Err(FsError::Unsupported(format!(
                    "xfs: unknown incompatible features {unknown:#x}"
                )));
            }
        } else if self.versionnum & version::DIRV2 == 0 {
            return Err(FsError::Unsupported(
                "xfs: version 1 directories (pre-2003 v4 volumes) are not supported".into(),
            ));
        }
        Ok(())
    }

    /// Realtime geometry checks (the kernel's `xfs_validate_sb_rtdev` and
    /// rtgroup checks), so that [`Self::rtb_to_linear`] never overflows.
    fn validate_rt(&self) -> Result<()> {
        let bad = |m: &str| Err(FsError::corrupt(format!("xfs: superblock: realtime: {m}")));
        if self.rblocks == 0 {
            if self.rtstart != 0 {
                return bad("internal realtime section without realtime blocks");
            }
            return Ok(());
        }
        let bs = u64::from(self.block_size);
        let rx = u64::from(self.rextsize);
        // XFS_MAX_RTEXTSIZE: 1 GiB.
        if rx == 0 || rx * bs > 1 << 30 {
            return bad("invalid realtime extent size");
        }
        if self.rextents == 0 || self.rextents != self.rblocks / rx {
            return bad("realtime extent count does not match the block count");
        }
        let end = self.rtstart.checked_add(self.rblocks);
        if !matches!(end.and_then(|e| e.checked_mul(bs)), Some(b) if b <= i64::MAX as u64) {
            return bad("realtime section size overflows a 64-bit byte offset");
        }
        if self.rtstart != 0 && (!self.has_incompat(incompat::ZONED) || self.rtstart < self.dblocks)
        {
            return bad("internal realtime section overlaps the data section");
        }
        if self.has_rtgroups() {
            let rgblocks = u64::from(self.rgextents) * rx;
            // XFS_MIN_RGEXTENTS = 2, XFS_MAX_RGBLOCKS = 2^31 - 1.
            if self.rgextents < 2 || rgblocks > (1 << 31) - 1 {
                return bad("invalid realtime group size");
            }
            // rgblklog = ceil(log2(rgblocks)).
            let want = 64 - (rgblocks - 1).leading_zeros();
            if u32::from(self.rgblklog) != want {
                return bad("rgblklog does not match the realtime group size");
            }
            if u64::from(self.rgcount) != self.rextents.div_ceil(u64::from(self.rgextents)) {
                return bad("realtime group count does not match the extent count");
            }
        } else if self.rtstart != 0 {
            return bad("internal realtime section without realtime groups");
        }
        Ok(())
    }

    /// Realtime groups (`xfs_has_rtgroups`: every metadir volume).
    pub fn has_rtgroups(&self) -> bool {
        self.has_incompat(incompat::METADIR)
    }

    /// The realtime section starts with a realtime superblock
    /// (`xfs_has_rtsb`: realtime groups, not zoned).
    pub fn has_rtsb(&self) -> bool {
        self.rblocks > 0 && self.has_rtgroups() && !self.has_incompat(incompat::ZONED)
    }

    /// Convert a realtime block number (`xfs_rtblock_t`, as stored in the
    /// data fork of a realtime inode) to a linear block of the realtime
    /// section, checking `len` blocks fit (in one group with rtgroups).
    pub fn rtb_to_linear(&self, rtbno: u64, len: u64) -> Option<u64> {
        if self.rblocks == 0 {
            return None;
        }
        if !self.has_rtgroups() {
            return (rtbno.checked_add(len)? <= self.rblocks).then_some(rtbno);
        }
        let rgno = rtbno >> self.rgblklog;
        let rgbno = rtbno & ((1u64 << self.rgblklog) - 1);
        if rgno >= u64::from(self.rgcount) {
            return None;
        }
        let rgblocks = u64::from(self.rgextents) * u64::from(self.rextsize);
        let start = rgno * rgblocks;
        let glen = self.rblocks.saturating_sub(start).min(rgblocks);
        (rgbno.checked_add(len)? <= glen).then_some(start + rgbno)
    }

    pub fn is_v5(&self) -> bool {
        self.versionnum & 0xF == 5
    }
    pub fn has_incompat(&self, f: u32) -> bool {
        self.incompat & f != 0
    }
    pub fn has_ftype(&self) -> bool {
        if self.is_v5() {
            self.has_incompat(incompat::FTYPE)
        } else {
            self.features2 & features2::FTYPE != 0
        }
    }
    pub fn ascii_ci(&self) -> bool {
        self.versionnum & version::BORG != 0
    }
    pub fn dir_block_size(&self) -> u64 {
        u64::from(self.block_size) << self.dirblklog
    }

    /// Byte offset of the start of allocation group `agno`.
    pub fn ag_offset(&self, agno: u32) -> u64 {
        // Cannot overflow for agno < agcount once `validate` has bounded
        // dblocks * block_size; saturate for any other caller.
        u64::from(agno)
            .saturating_mul(u64::from(self.agblocks))
            .saturating_mul(u64::from(self.block_size))
    }

    /// Number of blocks in AG `agno` (the last one may be short).
    pub fn ag_len(&self, agno: u32) -> u64 {
        let start = u64::from(agno) * u64::from(self.agblocks);
        (self.dblocks - start.min(self.dblocks)).min(u64::from(self.agblocks))
    }

    /// Convert an `xfs_fsblock_t` (AG number in the high bits) to a linear
    /// block number on the data device, checking `len` blocks fit in the AG.
    pub fn fsb_to_linear(&self, fsb: u64, len: u64) -> Option<u64> {
        let agno = fsb >> self.agblklog;
        let agbno = fsb & ((1u64 << self.agblklog) - 1);
        if agno >= u64::from(self.agcount) {
            return None;
        }
        let end = agbno.checked_add(len)?;
        if end > self.ag_len(agno as u32) {
            return None;
        }
        Some(agno * u64::from(self.agblocks) + agbno)
    }

    /// Byte position of inode `ino` on the data device.
    pub fn inode_offset(&self, ino: u64) -> Option<u64> {
        let shift = u32::from(self.agblklog) + u32::from(self.inopblog);
        let agno = ino >> shift;
        let agbno = (ino >> self.inopblog) & ((1u64 << self.agblklog) - 1);
        let idx = ino & ((1u64 << self.inopblog) - 1);
        if ino == 0 || agno >= u64::from(self.agcount) || agbno >= self.ag_len(agno as u32) {
            return None;
        }
        let blk = agno
            .checked_mul(u64::from(self.agblocks))?
            .checked_add(agbno)?;
        blk.checked_mul(u64::from(self.block_size))?
            .checked_add(idx.checked_mul(u64::from(self.inodesize))?)
    }

    pub fn uuid_string(&self) -> String {
        let u = &self.uuid;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]
        )
    }

    pub fn features(&self) -> Vec<String> {
        let mut f = vec![if self.is_v5() { "v5" } else { "v4" }.to_string()];
        let mut add = |c: bool, n: &str| {
            if c {
                f.push(n.to_string());
            }
        };
        add(self.is_v5(), "crc");
        add(self.has_ftype(), "ftype");
        add(self.ascii_ci(), "ascii-ci");
        add(self.versionnum & version::ATTR != 0, "attr");
        add(self.features2 & features2::ATTR2 != 0, "attr2");
        add(self.features2 & features2::LAZYSBCOUNT != 0, "lazy-count");
        add(self.features2 & features2::PROJID32 != 0, "projid32bit");
        add(self.versionnum & version::QUOTA != 0, "quota");
        add(self.has_incompat(incompat::SPINODES), "sparse-inodes");
        add(self.has_incompat(incompat::META_UUID), "meta-uuid");
        add(self.has_incompat(incompat::BIGTIME), "bigtime");
        add(self.has_incompat(incompat::NEEDSREPAIR), "needsrepair");
        add(self.has_incompat(incompat::NREXT64), "nrext64");
        add(self.has_incompat(incompat::EXCHRANGE), "exchange");
        add(self.has_incompat(incompat::PARENT), "parent");
        add(self.has_incompat(incompat::METADIR), "metadir");
        add(self.has_incompat(incompat::ZONED), "zoned");
        add(self.ro_compat & ro_compat::FINOBT != 0, "finobt");
        add(self.ro_compat & ro_compat::RMAPBT != 0, "rmapbt");
        add(self.ro_compat & ro_compat::REFLINK != 0, "reflink");
        add(self.ro_compat & ro_compat::INOBTCNT != 0, "inobtcount");
        add(self.rblocks > 0, "realtime");
        add(self.has_incompat(incompat::ZONE_GAPS), "zone-gaps");
        if self.rblocks > 0 {
            f.push(format!("rtextsize={}", self.rextsize));
            if self.has_rtgroups() {
                f.push(format!("rtgroups={}", self.rgcount));
            }
            if self.rtstart != 0 {
                f.push(format!("rtstart={}", self.rtstart));
            }
        }
        f.push(format!("dirblksize={}", self.dir_block_size()));
        f.push(format!("isize={}", self.inodesize));
        f.push(format!("agcount={}", self.agcount));
        f
    }
}

/// Free-space and inode counters of one AG (from its AGF and AGI).
#[derive(Debug, Clone, Copy, Default)]
pub struct AgCounters {
    pub free_blocks: u64,
    pub inodes: u64,
    pub free_inodes: u64,
}

/// Validate the AGF and AGI of `agno` (magic, sequence number, length and,
/// on v5, CRC + UUID) and return their counters. `agf`/`agi` hold one sector each.
pub fn parse_ag_headers(
    sb: &Superblock,
    agno: u32,
    agf: &[u8],
    agi: &[u8],
    verify_crc: bool,
) -> Result<AgCounters> {
    let bad = |m: &str| Err(FsError::corrupt(format!("xfs: AG {agno}: {m}")));
    if u32_at(agf, 0) != AGF_MAGIC || u32_at(agf, 4) != 1 {
        return bad("bad AGF magic/version");
    }
    if u32_at(agi, 0) != AGI_MAGIC || u32_at(agi, 4) != 1 {
        return bad("bad AGI magic/version");
    }
    if u32_at(agf, 8) != agno || u32_at(agi, 8) != agno {
        return bad("AG header sequence number mismatch");
    }
    let len = sb.ag_len(agno);
    if u64::from(u32_at(agf, 12)) != len || u64::from(u32_at(agi, 12)) != len {
        return bad("AG header length mismatch");
    }
    if sb.is_v5() {
        if agf.get(64..80) != Some(&sb.meta_uuid[..])
            || agi.get(296..312) != Some(&sb.meta_uuid[..])
        {
            return bad("AG header UUID mismatch");
        }
        if verify_crc && (!crc::verify(agf, 216) || !crc::verify(agi, 312)) {
            return bad("AG header checksum mismatch");
        }
    }
    let freeblks = u64::from(u32_at(agf, 52));
    let flcount = u64::from(u32_at(agf, 48));
    let count = u64::from(u32_at(agi, 16));
    let freecount = u64::from(u32_at(agi, 28));
    if freeblks > len || freecount > count {
        return bad("AG counters out of range");
    }
    Ok(AgCounters {
        free_blocks: freeblks + flcount,
        inodes: count,
        free_inodes: freecount,
    })
}
