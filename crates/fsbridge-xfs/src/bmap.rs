//! Block mapping: packed extent records and the BMBT (block-map B+tree).

use crate::be::{u16_at, u32_at, u64_at};
use crate::crc;
use crate::sb::Superblock;
use fsbridge_core::{FsError, Result};
use std::collections::HashSet;

const BMAP_MAGIC: u32 = 0x424D_4150; // "BMAP" (v4)
const BMA3_MAGIC: u32 = 0x424D_4133; // "BMA3" (v5)
/// Deepest BMBT the kernel can build is well below this.
const MAX_LEVELS: u16 = 12;
/// Hard cap on the extents of one fork (memory bound on hostile input).
pub const MAX_EXTENTS: u64 = 1 << 22;
/// Hard cap on BMBT blocks visited for one fork.
const MAX_BTREE_BLOCKS: usize = 1 << 20;

/// Address space of the blocks a fork maps: the data device, or the
/// realtime section (data fork of a realtime file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    Data,
    Rt,
}

/// One mapping: `len` blocks at logical block `off` stored at linear block
/// `block` of the fork's [`Space`]. `unwritten` extents read as zeros.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub off: u64,
    pub block: u64,
    pub len: u64,
    pub unwritten: bool,
}

/// Decode a 16-byte packed `xfs_bmbt_rec`.
fn decode(sb: &Superblock, rec: &[u8], ino: u64, space: Space) -> Result<Extent> {
    let l0 = u64_at(rec, 0);
    let l1 = u64_at(rec, 8);
    let unwritten = l0 >> 63 != 0;
    let off = (l0 & ((1u64 << 63) - 1)) >> 9;
    let fsb = ((l0 & 0x1FF) << 43) | (l1 >> 21);
    let len = l1 & ((1u64 << 21) - 1);
    if len == 0 {
        return Err(FsError::corrupt(format!(
            "xfs: inode {ino}: zero-length extent"
        )));
    }
    let block = match space {
        Space::Data => sb.fsb_to_linear(fsb, len),
        Space::Rt => sb.rtb_to_linear(fsb, len),
    }
    .ok_or_else(|| {
        let dev = match space {
            Space::Data => "data device",
            Space::Rt => "realtime section",
        };
        FsError::corrupt(format!(
            "xfs: inode {ino}: extent at block {fsb:#x} (+{len}) outside the {dev}"
        ))
    })?;
    Ok(Extent {
        off,
        block,
        len,
        unwritten,
    })
}

fn push_records(
    sb: &Superblock,
    recs: &[u8],
    n: usize,
    ino: u64,
    space: Space,
    out: &mut Vec<Extent>,
) -> Result<()> {
    let need = n
        .checked_mul(16)
        .filter(|&b| b <= recs.len())
        .ok_or_else(|| FsError::corrupt(format!("xfs: inode {ino}: extent list overflows")))?;
    if (out.len() + n) as u64 > MAX_EXTENTS {
        return Err(FsError::Unsupported(format!(
            "xfs: inode {ino}: more than {MAX_EXTENTS} extents"
        )));
    }
    for r in recs[..need].chunks_exact(16) {
        out.push(decode(sb, r, ino, space)?);
    }
    Ok(())
}

/// Extents stored directly in the inode fork (`XFS_DINODE_FMT_EXTENTS`).
pub fn from_fork(
    sb: &Superblock,
    fork: &[u8],
    nextents: u64,
    ino: u64,
    space: Space,
) -> Result<Vec<Extent>> {
    let n = usize::try_from(nextents)
        .ok()
        .filter(|&n| n.saturating_mul(16) <= fork.len())
        .ok_or_else(|| {
            FsError::corrupt(format!(
                "xfs: inode {ino}: {nextents} extents do not fit in the inode fork"
            ))
        })?;
    let mut out = Vec::with_capacity(n);
    push_records(sb, fork, n, ino, space, &mut out)?;
    check_sorted(out, ino)
}

/// Walk a BMBT whose root (`xfs_bmdr_block`) lives in the inode fork.
/// `read` returns one filesystem block given its linear block number. The
/// BMBT blocks always live on the data device; `space` is that of the
/// mapped blocks (leaf records).
#[allow(clippy::too_many_arguments)]
pub fn from_btree(
    sb: &Superblock,
    root: &[u8],
    nextents: u64,
    ino: u64,
    space: Space,
    verify_crc: bool,
    read: &mut dyn FnMut(u64) -> Result<Vec<u8>>,
) -> Result<Vec<Extent>> {
    let bad = |m: String| FsError::corrupt(format!("xfs: inode {ino}: bmbt: {m}"));
    let level = u16_at(root, 0);
    let numrecs = usize::from(u16_at(root, 2));
    if root.len() < 4 + 16 {
        return Err(bad("root too small".into()));
    }
    let maxrecs = (root.len() - 4) / 16;
    if level == 0 || level > MAX_LEVELS || numrecs == 0 || numrecs > maxrecs {
        return Err(bad(format!(
            "invalid root (level {level}, {numrecs} records)"
        )));
    }
    if nextents > MAX_EXTENTS {
        return Err(FsError::Unsupported(format!(
            "xfs: inode {ino}: more than {MAX_EXTENTS} extents"
        )));
    }
    let ptr_base = 4 + maxrecs * 8;
    let mut out = Vec::with_capacity(nextents.min(1 << 16) as usize);
    let mut visited = HashSet::new();
    for i in 0..numrecs {
        let ptr = u64_at(root, ptr_base + i * 8);
        walk(
            sb,
            ptr,
            level - 1,
            ino,
            space,
            verify_crc,
            read,
            &mut out,
            &mut visited,
        )?;
    }
    if out.len() as u64 != nextents {
        return Err(bad(format!(
            "{} extents found, inode says {nextents}",
            out.len()
        )));
    }
    check_sorted(out, ino)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    sb: &Superblock,
    fsb: u64,
    level: u16,
    ino: u64,
    space: Space,
    verify_crc: bool,
    read: &mut dyn FnMut(u64) -> Result<Vec<u8>>,
    out: &mut Vec<Extent>,
    visited: &mut HashSet<u64>,
) -> Result<()> {
    let bad = |m: String| FsError::corrupt(format!("xfs: inode {ino}: bmbt block {fsb:#x}: {m}"));
    if visited.len() >= MAX_BTREE_BLOCKS {
        return Err(bad("too many btree blocks".into()));
    }
    let lin = sb
        .fsb_to_linear(fsb, 1)
        .ok_or_else(|| bad("pointer outside the data device".into()))?;
    // A tree reaches each block once: a repeated block is a loop or a
    // shared subtree (memory amplification), never a valid BMBT.
    if !visited.insert(lin) {
        return Err(bad("block referenced twice".into()));
    }
    let b = read(lin)?;
    let hdr = if sb.is_v5() {
        if u32_at(&b, 0) != BMA3_MAGIC {
            return Err(bad("bad magic".into()));
        }
        let daddr = lin * u64::from(sb.block_size / 512);
        if u64_at(&b, 24) != daddr
            || b.get(40..56) != Some(&sb.meta_uuid[..])
            || u64_at(&b, 56) != ino
        {
            return Err(bad("block number, UUID or owner mismatch".into()));
        }
        if verify_crc && !crc::verify(&b, 64) {
            return Err(bad("checksum mismatch".into()));
        }
        72
    } else {
        if u32_at(&b, 0) != BMAP_MAGIC {
            return Err(bad("bad magic".into()));
        }
        24
    };
    if u16_at(&b, 4) != level {
        return Err(bad(format!(
            "level {} where {level} expected",
            u16_at(&b, 4)
        )));
    }
    let numrecs = usize::from(u16_at(&b, 6));
    let maxrecs = (b.len() - hdr) / 16;
    if numrecs > maxrecs {
        return Err(bad("too many records".into()));
    }
    if level == 0 {
        return push_records(sb, &b[hdr..], numrecs, ino, space, out);
    }
    if numrecs == 0 {
        return Err(bad("empty interior node".into()));
    }
    let ptr_base = hdr + maxrecs * 8;
    for i in 0..numrecs {
        let ptr = u64_at(&b, ptr_base + i * 8);
        walk(
            sb,
            ptr,
            level - 1,
            ino,
            space,
            verify_crc,
            read,
            out,
            visited,
        )?;
    }
    Ok(())
}

fn check_sorted(v: Vec<Extent>, ino: u64) -> Result<Vec<Extent>> {
    for w in v.windows(2) {
        if !matches!(w[0].off.checked_add(w[0].len), Some(end) if end <= w[1].off) {
            return Err(FsError::corrupt(format!(
                "xfs: inode {ino}: extents overlap or are out of order"
            )));
        }
    }
    if let Some(l) = v.last() {
        // Logical offsets are 54-bit block numbers.
        if !matches!(l.off.checked_add(l.len), Some(e) if e <= 1u64 << 54) {
            return Err(FsError::corrupt(format!(
                "xfs: inode {ino}: extent beyond the maximum file offset"
            )));
        }
    }
    Ok(v)
}

/// Index of the extent containing logical block `lblk`, or the insertion
/// point (first extent after it).
pub fn find(ext: &[Extent], lblk: u64) -> usize {
    ext.partition_point(|e| e.off + e.len <= lblk)
}
