//! Logical -> physical block mapping (extent trees and legacy block maps).

use crate::raw::{u16_at, u32_at};
use fsbridge_core::{FsError, Result};

/// A contiguous run of logical blocks. `phys == 0` never appears; holes are
/// simply absent from the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub logical: u64,
    pub len: u64,
    pub phys: u64,
    /// Unwritten (preallocated) extent: reads as zeros.
    pub uninit: bool,
}

pub const EXT_MAGIC: u16 = 0xF30A;
pub const MAX_DEPTH: u16 = 5;

pub struct Header {
    pub entries: u16,
    pub max: u16,
    pub depth: u16,
}

pub fn header(b: &[u8]) -> Result<Header> {
    if u16_at(b, 0) != EXT_MAGIC {
        return Err(FsError::corrupt("ext4: bad extent header magic"));
    }
    let h = Header {
        entries: u16_at(b, 2),
        max: u16_at(b, 4),
        depth: u16_at(b, 6),
    };
    if h.entries > h.max || 12 + 12 * h.max as usize > b.len() {
        return Err(FsError::corrupt("ext4: extent header entries out of range"));
    }
    if h.depth > MAX_DEPTH {
        return Err(FsError::corrupt("ext4: extent tree too deep"));
    }
    Ok(h)
}

/// Walk an extent tree. `read_block(phys)` reads (and checksum-verifies) a tree block.
pub fn walk_extents(
    root: &[u8],
    blocks_count: u64,
    max_logical: u64,
    read_block: &mut dyn FnMut(u64) -> Result<Vec<u8>>,
) -> Result<Vec<Extent>> {
    let mut out = Vec::new();
    let mut visited = 0usize;
    walk_node(
        root,
        None,
        blocks_count,
        max_logical,
        read_block,
        &mut out,
        &mut visited,
    )?;
    out.sort_by_key(|e| e.logical);
    // Overlapping extents would make reads ambiguous.
    for w in out.windows(2) {
        if w[0].logical + w[0].len > w[1].logical {
            return Err(FsError::corrupt("ext4: overlapping extents"));
        }
    }
    Ok(out)
}

fn walk_node(
    node: &[u8],
    expect_depth: Option<u16>,
    blocks_count: u64,
    max_logical: u64,
    read_block: &mut dyn FnMut(u64) -> Result<Vec<u8>>,
    out: &mut Vec<Extent>,
    visited: &mut usize,
) -> Result<()> {
    let h = header(node)?;
    if let Some(d) = expect_depth {
        if h.depth != d {
            return Err(FsError::corrupt("ext4: inconsistent extent tree depth"));
        }
    }
    *visited += 1;
    if *visited > 1_000_000 {
        return Err(FsError::corrupt("ext4: extent tree too large"));
    }
    for i in 0..h.entries as usize {
        let e = &node[12 + i * 12..12 + i * 12 + 12];
        if h.depth == 0 {
            let logical = u64::from(u32_at(e, 0));
            let raw_len = u16_at(e, 4);
            let (len, uninit) = if raw_len > 32768 {
                (u64::from(raw_len - 32768), true)
            } else {
                (u64::from(raw_len), false)
            };
            let phys = (u64::from(u16_at(e, 6)) << 32) | u64::from(u32_at(e, 8));
            if len == 0 {
                continue;
            }
            if phys == 0 || phys.checked_add(len).is_none_or(|end| end > blocks_count) {
                return Err(FsError::corrupt(format!(
                    "ext4: extent points outside the volume (block {phys}, len {len})"
                )));
            }
            if logical >= max_logical {
                // Beyond EOF (e.g. fallocate KEEP_SIZE); irrelevant for reads.
                continue;
            }
            out.push(Extent {
                logical,
                len,
                phys,
                uninit,
            });
            if out.len() > 50_000_000 {
                return Err(FsError::corrupt("ext4: too many extents"));
            }
        } else {
            let leaf = (u64::from(u16_at(e, 8)) << 32) | u64::from(u32_at(e, 4));
            if leaf == 0 || leaf >= blocks_count {
                return Err(FsError::corrupt(
                    "ext4: extent index points outside the volume",
                ));
            }
            let child = read_block(leaf)?;
            walk_node(
                &child,
                Some(h.depth - 1),
                blocks_count,
                max_logical,
                read_block,
                out,
                visited,
            )?;
        }
    }
    Ok(())
}

/// Legacy ext2/ext3 direct/indirect block map, converted to extents.
pub fn walk_blockmap(
    i_block: &[u8],
    block_size: u32,
    blocks_count: u64,
    nblocks: u64,
    read_block: &mut dyn FnMut(u64) -> Result<Vec<u8>>,
) -> Result<Vec<Extent>> {
    let per = u64::from(block_size / 4);
    let mut out: Vec<Extent> = Vec::new();
    let mut push = |out: &mut Vec<Extent>, logical: u64, phys: u64| -> Result<()> {
        if phys == 0 || logical >= nblocks {
            return Ok(());
        }
        if phys >= blocks_count {
            return Err(FsError::corrupt(
                "ext4: block map points outside the volume",
            ));
        }
        if let Some(last) = out.last_mut() {
            if last.logical + last.len == logical && last.phys + last.len == phys {
                last.len += 1;
                return Ok(());
            }
        }
        out.push(Extent {
            logical,
            len: 1,
            phys,
            uninit: false,
        });
        Ok(())
    };
    for i in 0..12u64 {
        push(&mut out, i, u64::from(u32_at(i_block, i as usize * 4)))?;
    }
    // Recursive indirect levels: (pointer slot, depth, first logical).
    let levels = [
        (12usize, 1u32, 12u64),
        (13, 2, 12 + per),
        (14, 3, 12 + per + per * per),
    ];
    for (slot, depth, first) in levels {
        if first >= nblocks {
            break;
        }
        let ptr = u64::from(u32_at(i_block, slot * 4));
        indirect(
            ptr,
            depth,
            first,
            per,
            nblocks,
            blocks_count,
            read_block,
            &mut out,
            &mut push,
        )?;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn indirect(
    ptr: u64,
    depth: u32,
    first: u64,
    per: u64,
    nblocks: u64,
    blocks_count: u64,
    read_block: &mut dyn FnMut(u64) -> Result<Vec<u8>>,
    out: &mut Vec<Extent>,
    push: &mut dyn FnMut(&mut Vec<Extent>, u64, u64) -> Result<()>,
) -> Result<()> {
    if ptr == 0 || first >= nblocks {
        return Ok(());
    }
    if ptr >= blocks_count {
        return Err(FsError::corrupt("ext4: indirect block outside the volume"));
    }
    let blk = read_block(ptr)?;
    let span = per.pow(depth - 1);
    for i in 0..per {
        let p = u64::from(u32_at(&blk, i as usize * 4));
        let logical = first + i * span;
        if logical >= nblocks {
            break;
        }
        if depth == 1 {
            push(out, logical, p)?;
        } else {
            indirect(
                p,
                depth - 1,
                logical,
                per,
                nblocks,
                blocks_count,
                read_block,
                out,
                push,
            )?;
        }
    }
    Ok(())
}
