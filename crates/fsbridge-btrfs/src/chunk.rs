//! Logical -> physical address translation (sys_chunk_array + chunk tree).
//!
//! Only single-device volumes are supported. SINGLE chunks have one stripe;
//! DUP (and RAID1/RAID1C3/RAID1C4 when every copy lives on this device)
//! are full mirrors. Striped or parity profiles (RAID0/RAID10/RAID5/RAID6)
//! are refused with `Unsupported`.

use crate::raw::{u16_at, u64_at};
use crate::tree::Key;
use fsbridge_core::{FsError, Result};
use std::collections::BTreeMap;

pub const CHUNK_ITEM_KEY: u8 = 228;

pub mod bg {
    pub const RAID0: u64 = 1 << 3;
    pub const RAID1: u64 = 1 << 4;
    pub const DUP: u64 = 1 << 5;
    pub const RAID10: u64 = 1 << 6;
    pub const RAID5: u64 = 1 << 7;
    pub const RAID6: u64 = 1 << 8;
    pub const RAID1C3: u64 = 1 << 9;
    pub const RAID1C4: u64 = 1 << 10;
    pub const MIRRORED: u64 = RAID1 | DUP | RAID1C3 | RAID1C4;
    pub const STRIPED: u64 = RAID0 | RAID10 | RAID5 | RAID6;
}

const MAX_STRIPES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub logical: u64,
    pub length: u64,
    pub ty: u64,
    /// Physical offsets of the (mirrored) copies on this device.
    pub stripes: Vec<u64>,
}

impl Chunk {
    /// Parse a chunk item; returns it and its encoded length.
    pub fn parse(key: &Key, b: &[u8], devid: u64) -> Result<(Chunk, usize)> {
        if key.ty != CHUNK_ITEM_KEY {
            return Err(FsError::corrupt(format!(
                "btrfs: expected a chunk item, found key type {}",
                key.ty
            )));
        }
        let length = u64_at(b, 0)?;
        let ty = u64_at(b, 24)?;
        let n = usize::from(u16_at(b, 44)?);
        if n == 0 || n > MAX_STRIPES {
            return Err(FsError::corrupt(format!("btrfs: chunk with {n} stripes")));
        }
        let size = 48 + 32 * n;
        if b.len() < size {
            return Err(FsError::corrupt("btrfs: truncated chunk item"));
        }
        if length == 0 || key.offset.checked_add(length).is_none() {
            return Err(FsError::corrupt("btrfs: invalid chunk length"));
        }
        if ty & bg::STRIPED != 0 {
            return Err(FsError::Unsupported(format!(
                "btrfs: chunk at {} uses a striped/parity profile (RAID0/RAID10/RAID5/RAID6, flags {ty:#x}); only SINGLE and DUP are supported",
                key.offset
            )));
        }
        if ty & bg::MIRRORED == 0 && n != 1 {
            return Err(FsError::corrupt(format!(
                "btrfs: SINGLE chunk at {} has {n} stripes",
                key.offset
            )));
        }
        let mut stripes = Vec::with_capacity(n);
        for i in 0..n {
            let s = 48 + 32 * i;
            let sdev = u64_at(b, s)?;
            if sdev != devid {
                return Err(FsError::Unsupported(format!(
                    "btrfs: chunk at {} has a copy on device {sdev}: multi-device volumes are not supported",
                    key.offset
                )));
            }
            stripes.push(u64_at(b, s + 8)?);
        }
        Ok((
            Chunk {
                logical: key.offset,
                length,
                ty,
                stripes,
            },
            size,
        ))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChunkMap {
    map: BTreeMap<u64, Chunk>,
}

impl ChunkMap {
    pub fn insert(&mut self, c: Chunk) -> Result<()> {
        if let Some(old) = self.map.get(&c.logical) {
            if *old == c {
                return Ok(());
            }
            return Err(FsError::corrupt(format!(
                "btrfs: conflicting chunks at logical {}",
                c.logical
            )));
        }
        let end = c.logical + c.length;
        if let Some((_, prev)) = self.map.range(..c.logical).next_back() {
            if prev.logical + prev.length > c.logical {
                return Err(FsError::corrupt("btrfs: overlapping chunks"));
            }
        }
        if let Some((&next, _)) = self.map.range(c.logical..).next() {
            if next < end {
                return Err(FsError::corrupt("btrfs: overlapping chunks"));
            }
        }
        if self.map.len() >= 1 << 20 {
            return Err(FsError::corrupt("btrfs: too many chunks"));
        }
        self.map.insert(c.logical, c);
        Ok(())
    }

    /// Chunk containing `[logical, logical+len)` entirely.
    pub fn lookup(&self, logical: u64, len: u64) -> Result<&Chunk> {
        let c = self
            .map
            .range(..=logical)
            .next_back()
            .map(|(_, c)| c)
            .filter(|c| logical - c.logical < c.length)
            .ok_or_else(|| {
                FsError::corrupt(format!(
                    "btrfs: logical address {logical} is not mapped by any chunk"
                ))
            })?;
        let end = logical
            .checked_add(len)
            .ok_or_else(|| FsError::corrupt("btrfs: address overflow"))?;
        if end > c.logical + c.length {
            return Err(FsError::corrupt(format!(
                "btrfs: range {logical}+{len} crosses a chunk boundary"
            )));
        }
        Ok(c)
    }

    /// Parse the superblock's sys_chunk_array.
    pub fn from_sys_array(a: &[u8], devid: u64) -> Result<Self> {
        let mut m = ChunkMap::default();
        let mut pos = 0usize;
        while pos < a.len() {
            let key = Key::parse(a, pos)?;
            pos += 17;
            let (c, n) = Chunk::parse(&key, &a[pos.min(a.len())..], devid)?;
            pos += n;
            m.insert(c)?;
        }
        if m.map.is_empty() {
            return Err(FsError::corrupt("btrfs: empty sys_chunk_array"));
        }
        Ok(m)
    }
}
