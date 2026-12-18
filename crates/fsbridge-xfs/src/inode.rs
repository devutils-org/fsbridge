//! On-disk inode (`xfs_dinode`) decoding.

use crate::be::{u16_at, u32_at, u64_at, u8_at};
use crate::sb::Superblock;
use fsbridge_core::{FileType, FsError, Metadata, Result, Timestamp};

pub const INODE_MAGIC: u16 = 0x494E; // "IN"

/// `di_format` / `di_aformat` values.
pub mod fmt {
    pub const DEV: u8 = 0;
    pub const LOCAL: u8 = 1;
    pub const EXTENTS: u8 = 2;
    pub const BTREE: u8 = 3;
}

/// `di_flags`.
pub mod flags {
    pub const REALTIME: u16 = 0x0001;
}

/// `di_flags2`.
pub mod flags2 {
    pub const BIGTIME: u64 = 1 << 3;
    pub const NREXT64: u64 = 1 << 4;
    pub const METADATA: u64 = 1 << 5;
}

#[derive(Debug, Clone)]
pub struct Inode {
    pub ino: u64,
    pub raw: Vec<u8>,
    pub mode: u16,
    pub version: u8,
    pub format: u8,
    pub aformat: u8,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub nblocks: u64,
    pub nextents: u64,
    pub anextents: u64,
    pub forkoff: u8,
    pub flags: u16,
    pub flags2: u64,
    /// Size of the core (start of the literal area): 100 (v1/v2) or 176 (v3).
    pub core: usize,
}

/// Which fork of an inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForkKind {
    Data,
    Attr,
}

impl Inode {
    /// Decode and validate an inode. CRC verification is done by the caller
    /// (it needs the superblock policy); this checks structural sanity.
    pub fn parse(ino: u64, raw: Vec<u8>, sb: &Superblock) -> Result<Self> {
        let bad = |m: &str| Err(FsError::corrupt(format!("xfs: inode {ino}: {m}")));
        if u16_at(&raw, 0) != INODE_MAGIC {
            return bad("bad magic");
        }
        let version = u8_at(&raw, 4);
        let core = match (sb.is_v5(), version) {
            (true, 3) => 176,
            (false, 1 | 2) => 100,
            _ => return bad("inode version does not match the superblock"),
        };
        let flags2 = if version == 3 { u64_at(&raw, 120) } else { 0 };
        let nrext64 = flags2 & flags2::NREXT64 != 0;
        let (nextents, anextents) = if nrext64 {
            (u64_at(&raw, 24), u64::from(u32_at(&raw, 76)))
        } else {
            (u64::from(u32_at(&raw, 76)), u64::from(u16_at(&raw, 80)))
        };
        let size = u64_at(&raw, 56);
        if size > i64::MAX as u64 {
            return bad("negative size");
        }
        let nlink = if version == 1 {
            u32::from(u16_at(&raw, 6))
        } else {
            u32_at(&raw, 16)
        };
        let i = Inode {
            ino,
            mode: u16_at(&raw, 2),
            version,
            format: u8_at(&raw, 5),
            aformat: u8_at(&raw, 83),
            uid: u32_at(&raw, 8),
            gid: u32_at(&raw, 12),
            nlink,
            size,
            nblocks: u64_at(&raw, 64),
            nextents,
            anextents,
            forkoff: u8_at(&raw, 82),
            flags: u16_at(&raw, 90),
            flags2,
            core,
            raw,
        };
        let lit = i.raw.len().saturating_sub(core);
        if usize::from(i.forkoff) * 8 >= lit {
            return bad("attribute fork offset beyond the inode");
        }
        Ok(i)
    }

    pub fn file_type(&self) -> FileType {
        match self.mode & 0xF000 {
            0x8000 => FileType::Regular,
            0x4000 => FileType::Directory,
            0xA000 => FileType::Symlink,
            0x6000 => FileType::BlockDevice,
            0x2000 => FileType::CharDevice,
            0x1000 => FileType::Fifo,
            0xC000 => FileType::Socket,
            _ => FileType::Unknown,
        }
    }

    pub fn has_flag2(&self, f: u64) -> bool {
        self.flags2 & f != 0
    }

    /// Bytes of a fork in the inode literal area.
    pub fn fork(&self, kind: ForkKind) -> Option<&[u8]> {
        let lit = &self.raw[self.core.min(self.raw.len())..];
        let split = usize::from(self.forkoff) * 8;
        match kind {
            ForkKind::Data if split == 0 => Some(lit),
            ForkKind::Data => lit.get(..split),
            ForkKind::Attr if split == 0 => None,
            ForkKind::Attr => lit.get(split..),
        }
    }

    pub fn fork_format(&self, kind: ForkKind) -> u8 {
        match kind {
            ForkKind::Data => self.format,
            ForkKind::Attr => self.aformat,
        }
    }

    pub fn fork_extents(&self, kind: ForkKind) -> u64 {
        match kind {
            ForkKind::Data => self.nextents,
            ForkKind::Attr => self.anextents,
        }
    }

    fn ts(&self, off: usize) -> Timestamp {
        if self.has_flag2(flags2::BIGTIME) {
            // Nanoseconds since 1901-12-13T20:45:52Z (the i32 epoch minimum).
            let v = u64_at(&self.raw, off);
            let secs = (v / 1_000_000_000) as i64 - (1i64 << 31);
            Timestamp::new(secs, (v % 1_000_000_000) as u32)
        } else {
            let secs = i64::from(u32_at(&self.raw, off) as i32);
            Timestamp::new(secs, u32_at(&self.raw, off + 4))
        }
    }

    /// Device number (Linux `makedev` encoding) for device inodes.
    pub fn device_number(&self) -> Option<u64> {
        if !matches!(
            self.file_type(),
            FileType::BlockDevice | FileType::CharDevice
        ) || self.format != fmt::DEV
        {
            return None;
        }
        // XFS stores a sysv-style 32-bit dev: 14-bit major, 18-bit minor.
        let d = u32_at(&self.raw, self.core);
        let major = u64::from((d >> 18) & 0x1FF);
        let minor = u64::from(d & 0x3FFFF);
        Some((minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12))
    }

    pub fn metadata(&self, block_size: u32) -> Metadata {
        let mut m = Metadata::new(self.file_type(), self.size);
        m.mode = Some(u32::from(self.mode & 0o7777));
        m.uid = Some(self.uid);
        m.gid = Some(self.gid);
        m.atime = Some(self.ts(32));
        m.mtime = Some(self.ts(40));
        m.ctime = Some(self.ts(48));
        if self.version == 3 {
            m.btime = Some(self.ts(144));
        }
        m.nlink = Some(self.nlink);
        m.file_id = Some(self.ino);
        m.rdev = self.device_number();
        m.allocated = Some(self.nblocks.saturating_mul(u64::from(block_size)));
        m
    }
}
