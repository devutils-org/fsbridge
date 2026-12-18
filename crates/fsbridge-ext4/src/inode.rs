//! Inode decoding.

use crate::raw::{u16_at, u32_at};
use fsbridge_core::{FileType, Metadata, Timestamp};

#[allow(dead_code)]
pub mod flags {
    pub const COMPR: u32 = 0x4;
    pub const ENCRYPT: u32 = 0x800;
    pub const INDEX: u32 = 0x1000;
    pub const HUGE_FILE: u32 = 0x4_0000;
    pub const EXTENTS: u32 = 0x8_0000;
    pub const VERITY: u32 = 0x10_0000;
    pub const EA_INODE: u32 = 0x20_0000;
    pub const INLINE_DATA: u32 = 0x1000_0000;
    pub const CASEFOLD: u32 = 0x4000_0000;
}

#[derive(Debug, Clone)]
pub struct Inode {
    pub ino: u64,
    pub raw: Vec<u8>,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub links: u16,
    pub flags: u32,
    pub blocks_512: u64,
    pub file_acl: u64,
    pub extra_isize: u16,
    pub generation: u32,
}

impl Inode {
    pub fn parse(ino: u64, raw: Vec<u8>, huge_file: bool, block_size: u32) -> Self {
        let b = &raw;
        let mode = u16_at(b, 0);
        let uid = u32::from(u16_at(b, 2)) | (u32::from(u16_at(b, 0x78)) << 16);
        let gid = u32::from(u16_at(b, 0x18)) | (u32::from(u16_at(b, 0x7A)) << 16);
        let size = u64::from(u32_at(b, 4)) | (u64::from(u32_at(b, 0x6C)) << 32);
        let flags = u32_at(b, 0x20);
        let blocks_lo = u64::from(u32_at(b, 0x1C));
        let blocks_hi = u64::from(u16_at(b, 0x74));
        let mut blocks = if huge_file {
            blocks_lo | (blocks_hi << 32)
        } else {
            blocks_lo
        };
        if huge_file && flags & flags::HUGE_FILE != 0 {
            blocks = blocks.saturating_mul(u64::from(block_size / 512));
        }
        let extra_isize = if raw.len() > 128 { u16_at(b, 0x80) } else { 0 };
        // Clamp extra_isize to what actually fits in the on-disk inode.
        let extra_isize = if 128 + extra_isize as usize > raw.len() || extra_isize % 4 != 0 {
            0
        } else {
            extra_isize
        };
        Self {
            ino,
            mode,
            uid,
            gid,
            size,
            links: u16_at(b, 0x1A),
            flags,
            blocks_512: blocks,
            file_acl: u64::from(u32_at(b, 0x68)) | (u64::from(u16_at(b, 0x76)) << 32),
            extra_isize,
            generation: u32_at(b, 0x64),
            raw,
        }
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

    pub fn has(&self, f: u32) -> bool {
        self.flags & f != 0
    }

    /// The 60-byte i_block area.
    pub fn i_block(&self) -> &[u8] {
        &self.raw[0x28..0x28 + 60]
    }

    fn extra_field_present(&self, end_offset: usize) -> bool {
        // end_offset is relative to the start of the inode (e.g. 0x88 for ctime_extra).
        128 + self.extra_isize as usize >= end_offset
    }

    fn ts(&self, base: usize, extra: Option<usize>) -> Timestamp {
        let secs = i64::from(u32_at(&self.raw, base) as i32);
        match extra {
            Some(e) if self.extra_field_present(e + 4) => {
                let x = u32_at(&self.raw, e);
                let epoch = i64::from(x & 3);
                Timestamp::new(secs + (epoch << 32), x >> 2)
            }
            _ => Timestamp::new(secs, 0),
        }
    }

    pub fn device_number(&self) -> Option<u64> {
        if !matches!(
            self.file_type(),
            FileType::BlockDevice | FileType::CharDevice
        ) {
            return None;
        }
        let b = self.i_block();
        let old = u32_at(b, 0);
        if old != 0 {
            let major = (old >> 8) & 0xFF;
            let minor = old & 0xFF;
            Some((u64::from(major) << 32) | u64::from(minor))
        } else {
            let new = u32_at(b, 4);
            let major = (new & 0xFFF00) >> 8;
            let minor = (new & 0xFF) | ((new >> 12) & 0xFFF00);
            Some((u64::from(major) << 32) | u64::from(minor))
        }
    }

    pub fn metadata(&self) -> Metadata {
        let mut m = Metadata::new(self.file_type(), self.size);
        m.mode = Some(u32::from(self.mode & 0o7777));
        m.uid = Some(self.uid);
        m.gid = Some(self.gid);
        m.atime = Some(self.ts(0x8, Some(0x8C)));
        m.ctime = Some(self.ts(0xC, Some(0x84)));
        m.mtime = Some(self.ts(0x10, Some(0x88)));
        if self.extra_field_present(0x94) {
            m.btime = Some(self.ts(0x90, Some(0x94)));
        }
        m.nlink = Some(u32::from(self.links));
        m.file_id = Some(self.ino);
        m.rdev = self.device_number();
        m.allocated = Some(self.blocks_512.saturating_mul(512));
        m
    }
}
