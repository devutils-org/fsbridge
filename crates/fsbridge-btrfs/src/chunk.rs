//! Logical -> physical address translation (sys_chunk_array + chunk tree).
//!
//! Profiles: SINGLE (one stripe), DUP / RAID1 / RAID1C3 / RAID1C4 (full
//! mirrors, possibly on several devices), RAID0 (striped) and RAID10
//! (striped mirrors). RAID5/RAID6 chunks are parsed (so the chunk map stays
//! complete) but every read from them is refused with `Unsupported`.
//! Device presence is not known here: `tree::Meta` maps stripes to devices.

use crate::raw::{bytes_at, u16_at, u64_at};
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
    pub const PROFILE_MASK: u64 = RAID0 | RAID1 | DUP | RAID10 | RAID5 | RAID6 | RAID1C3 | RAID1C4;
}

const MAX_STRIPES: usize = 256;
/// Bounds accepted for `stripe_len` (the kernel only writes 64 KiB).
const MIN_STRIPE_LEN: u64 = 4096;
const MAX_STRIPE_LEN: u64 = 1 << 30;

/// Allocation profile of a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Single,
    /// DUP, RAID1, RAID1C3, RAID1C4: every stripe is a full copy.
    Mirror,
    Raid0,
    Raid10,
    /// RAID5 / RAID6: refused on read.
    Parity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stripe {
    pub devid: u64,
    pub offset: u64,
    pub dev_uuid: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub logical: u64,
    pub length: u64,
    pub ty: u64,
    pub stripe_len: u64,
    pub sub_stripes: u16,
    pub profile: Profile,
    pub stripes: Vec<Stripe>,
}

/// One device extent of a mapped range: stripe index, physical offset on
/// that stripe's device, length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub stripe: usize,
    pub physical: u64,
    pub len: u64,
}

pub fn profile_name(ty: u64) -> &'static str {
    match ty & bg::PROFILE_MASK {
        0 => "SINGLE",
        bg::RAID0 => "RAID0",
        bg::RAID1 => "RAID1",
        bg::DUP => "DUP",
        bg::RAID10 => "RAID10",
        bg::RAID5 => "RAID5",
        bg::RAID6 => "RAID6",
        bg::RAID1C3 => "RAID1C3",
        bg::RAID1C4 => "RAID1C4",
        _ => "mixed profile bits",
    }
}

impl Chunk {
    /// Parse a chunk item; returns it and its encoded length. Geometry is
    /// checked as the kernel tree-checker does (`btrfs_check_chunk_valid`).
    pub fn parse(key: &Key, b: &[u8]) -> Result<(Chunk, usize)> {
        if key.ty != CHUNK_ITEM_KEY {
            return Err(FsError::corrupt(format!(
                "btrfs: expected a chunk item, found key type {}",
                key.ty
            )));
        }
        let length = u64_at(b, 0)?;
        let stripe_len = u64_at(b, 16)?;
        let ty = u64_at(b, 24)?;
        let n = usize::from(u16_at(b, 44)?);
        let sub_stripes = u16_at(b, 46)?;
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
        let at = key.offset;
        let bad = |what: String| Err(FsError::corrupt(format!("btrfs: chunk at {at}: {what}")));
        let p = ty & bg::PROFILE_MASK;
        let profile = match p {
            0 => Profile::Single,
            bg::DUP | bg::RAID1 | bg::RAID1C3 | bg::RAID1C4 => Profile::Mirror,
            bg::RAID0 => Profile::Raid0,
            bg::RAID10 => Profile::Raid10,
            bg::RAID5 | bg::RAID6 => Profile::Parity,
            _ => return bad(format!("several profile bits set ({ty:#x})")),
        };
        let want = match p {
            0 => Some(1),
            bg::DUP | bg::RAID1 => Some(2),
            bg::RAID1C3 => Some(3),
            bg::RAID1C4 => Some(4),
            _ => None,
        };
        if want.is_some_and(|w| n != w) {
            return bad(format!("{} with {n} stripes", profile_name(ty)));
        }
        match profile {
            Profile::Raid10 if sub_stripes != 2 || n < 2 || n % 2 != 0 => {
                return bad(format!(
                    "RAID10 with {n} stripes / {sub_stripes} sub-stripes"
                ))
            }
            Profile::Parity if n < if p == bg::RAID6 { 3 } else { 2 } => {
                return bad(format!("{} with {n} stripes", profile_name(ty)))
            }
            _ => {}
        }
        if matches!(profile, Profile::Raid0 | Profile::Raid10 | Profile::Parity)
            && (!stripe_len.is_power_of_two()
                || !(MIN_STRIPE_LEN..=MAX_STRIPE_LEN).contains(&stripe_len))
        {
            return bad(format!("invalid stripe length {stripe_len}"));
        }
        let mut stripes = Vec::with_capacity(n);
        for i in 0..n {
            let s = 48 + 32 * i;
            let mut dev_uuid = [0u8; 16];
            dev_uuid.copy_from_slice(bytes_at(b, s + 16, 16)?);
            stripes.push(Stripe {
                devid: u64_at(b, s)?,
                offset: u64_at(b, s + 8)?,
                dev_uuid,
            });
        }
        if p == bg::DUP && stripes[0].devid != stripes[1].devid {
            return bad("DUP copies on two devices".into());
        }
        Ok((
            Chunk {
                logical: key.offset,
                length,
                ty,
                stripe_len,
                sub_stripes,
                profile,
                stripes,
            },
            size,
        ))
    }

    /// Number of independent copies of every byte.
    pub fn copies(&self) -> usize {
        match self.profile {
            Profile::Single | Profile::Raid0 | Profile::Parity => 1,
            Profile::Mirror => self.stripes.len(),
            Profile::Raid10 => usize::from(self.sub_stripes),
        }
    }

    /// Whether every byte of the chunk has at least one copy on a present
    /// device.
    pub fn readable(&self, present: impl Fn(u64) -> bool) -> bool {
        match self.profile {
            Profile::Single | Profile::Mirror => self.stripes.iter().any(|s| present(s.devid)),
            Profile::Raid0 => self.stripes.iter().all(|s| present(s.devid)),
            Profile::Raid10 => self
                .stripes
                .chunks(usize::from(self.sub_stripes))
                .all(|g| g.iter().any(|s| present(s.devid))),
            // Never readable by this reader; refused per read.
            Profile::Parity => true,
        }
    }

    /// Map `[logical, logical+len)` (inside this chunk) for copy `mirror`
    /// to per-device segments (kernel `btrfs_map_block` geometry).
    pub fn map(&self, logical: u64, len: u64, mirror: usize) -> Result<Vec<Segment>> {
        if mirror >= self.copies() {
            return Err(FsError::corrupt("btrfs: no such mirror"));
        }
        let off = logical - self.logical;
        let overflow = || FsError::corrupt("btrfs: physical address overflow");
        match self.profile {
            Profile::Parity => Err(FsError::Unsupported(format!(
                "btrfs: chunk at {} uses {} (parity profiles are not supported; nothing is read from it)",
                self.logical,
                profile_name(self.ty)
            ))),
            Profile::Single | Profile::Mirror => Ok(vec![Segment {
                stripe: mirror,
                physical: self.stripes[mirror]
                    .offset
                    .checked_add(off)
                    .ok_or_else(overflow)?,
                len,
            }]),
            Profile::Raid0 | Profile::Raid10 => {
                let (factor, sub) = if self.profile == Profile::Raid0 {
                    (self.stripes.len() as u64, 1u64)
                } else {
                    let sub = u64::from(self.sub_stripes);
                    (self.stripes.len() as u64 / sub, sub)
                };
                let sl = self.stripe_len;
                let mut out = Vec::new();
                let mut pos = off;
                let end = off + len;
                while pos < end {
                    let nr = pos / sl;
                    let in_stripe = pos % sl;
                    let n = (sl - in_stripe).min(end - pos);
                    let index = ((nr % factor) * sub) as usize + mirror;
                    let row = nr / factor;
                    let physical = row
                        .checked_mul(sl)
                        .and_then(|r| r.checked_add(in_stripe))
                        .and_then(|r| r.checked_add(self.stripes[index].offset))
                        .ok_or_else(overflow)?;
                    match out.last_mut() {
                        Some(Segment {
                            stripe,
                            physical: p,
                            len: l,
                        }) if *stripe == index && *p + *l == physical => *l += n,
                        _ => out.push(Segment {
                            stripe: index,
                            physical,
                            len: n,
                        }),
                    }
                    pos += n;
                }
                Ok(out)
            }
        }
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

    pub fn iter(&self) -> impl Iterator<Item = &Chunk> {
        self.map.values()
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
    pub fn from_sys_array(a: &[u8]) -> Result<Self> {
        let mut m = ChunkMap::default();
        let mut pos = 0usize;
        while pos < a.len() {
            let key = Key::parse(a, pos)?;
            pos += 17;
            let (c, n) = Chunk::parse(&key, &a[pos.min(a.len())..])?;
            pos += n;
            m.insert(c)?;
        }
        if m.map.is_empty() {
            return Err(FsError::corrupt("btrfs: empty sys_chunk_array"));
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(profile: Profile, ty: u64, n: usize, sub: u16) -> Chunk {
        Chunk {
            logical: 1 << 30,
            length: 1 << 30,
            ty,
            stripe_len: 65536,
            sub_stripes: sub,
            profile,
            stripes: (0..n)
                .map(|i| Stripe {
                    devid: i as u64 + 1,
                    offset: (i as u64 + 1) << 20,
                    dev_uuid: [0; 16],
                })
                .collect(),
        }
    }

    #[test]
    fn raid0_mapping() {
        let c = chunk(Profile::Raid0, bg::RAID0, 2, 0);
        let l = c.logical;
        // Stripe 0 on dev 1, stripe 1 on dev 2, stripe 2 back on dev 1.
        assert_eq!(
            c.map(l + 65536 - 4096, 3 * 65536, 0).unwrap(),
            vec![
                Segment {
                    stripe: 0,
                    physical: (1 << 20) + 61440,
                    len: 4096
                },
                Segment {
                    stripe: 1,
                    physical: 2 << 20,
                    len: 65536
                },
                Segment {
                    stripe: 0,
                    physical: (1 << 20) + 65536,
                    len: 65536
                },
                Segment {
                    stripe: 1,
                    physical: (2 << 20) + 65536,
                    len: 61440
                },
            ]
        );
        assert!(c.map(l, 1, 1).is_err());
        assert_eq!(c.copies(), 1);
    }

    #[test]
    fn raid10_mapping() {
        let c = chunk(Profile::Raid10, bg::RAID10, 4, 2);
        let l = c.logical;
        assert_eq!(c.copies(), 2);
        // Logical stripe 3 = group 1, row 1; mirror 1 = stripe index 3.
        assert_eq!(
            c.map(l + 3 * 65536 + 5, 10, 1).unwrap(),
            vec![Segment {
                stripe: 3,
                physical: (4 << 20) + 65536 + 5,
                len: 10
            }]
        );
        assert_eq!(c.map(l + 3 * 65536 + 5, 10, 0).unwrap()[0].stripe, 2);
        assert!(c.readable(|d| d != 1 && d != 4));
        assert!(!c.readable(|d| d != 1 && d != 2));
    }

    #[test]
    fn mirrors_and_parity() {
        let c = chunk(Profile::Mirror, bg::RAID1, 2, 0);
        assert_eq!(c.copies(), 2);
        assert_eq!(
            c.map(c.logical + 7, 3, 1).unwrap()[0].physical,
            (2 << 20) + 7
        );
        assert!(c.readable(|d| d == 2));
        let p = chunk(Profile::Parity, bg::RAID5, 3, 0);
        assert!(matches!(
            p.map(p.logical, 1, 0),
            Err(FsError::Unsupported(_))
        ));
    }
}
