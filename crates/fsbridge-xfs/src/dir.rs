//! Directory v2/v3 entries: shortform (in-inode) and data blocks
//! (block, leaf and node directories all keep their entries in data blocks
//! below the 32 GiB leaf offset; the hash index is not needed to list them).

use crate::be::{u16_at, u32_at, u64_at, u8_at};
use crate::crc;
use fsbridge_core::{FileType, FsError, Result};

pub const BLOCK_MAGIC_V4: u32 = 0x5844_3242; // "XD2B"
pub const BLOCK_MAGIC_V5: u32 = 0x5844_4233; // "XDB3"
pub const DATA_MAGIC_V4: u32 = 0x5844_3244; // "XD2D"
pub const DATA_MAGIC_V5: u32 = 0x5844_4433; // "XDD3"
/// Byte offset of the first leaf block in a directory's address space.
pub const LEAF_OFFSET: u64 = 1 << 35;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub name: Vec<u8>,
    pub ino: u64,
    pub ftype: Option<FileType>,
}

fn ftype(v: u8) -> Option<FileType> {
    Some(match v {
        1 => FileType::Regular,
        2 => FileType::Directory,
        3 => FileType::CharDevice,
        4 => FileType::BlockDevice,
        5 => FileType::Fifo,
        6 => FileType::Socket,
        7 => FileType::Symlink,
        _ => return None,
    })
}

fn is_dot(name: &[u8]) -> bool {
    name == b"." || name == b".."
}

/// Shortform directory stored in the inode data fork (`di_size` bytes).
pub fn parse_shortform(
    data: &[u8],
    has_ftype: bool,
    ino: u64,
    out: &mut Vec<RawEntry>,
) -> Result<()> {
    let bad = |m: &str| {
        Err(FsError::corrupt(format!(
            "xfs: dir inode {ino}: shortform {m}"
        )))
    };
    if data.len() < 6 {
        return bad("header truncated");
    }
    let count = usize::from(data[0]);
    let i8 = data[1] != 0;
    let isz = if i8 { 8 } else { 4 };
    let mut pos = 2 + isz; // header: count, i8count, parent
    for _ in 0..count {
        let namelen = usize::from(u8_at(data, pos));
        if namelen == 0 {
            return bad("entry with empty name");
        }
        let name_start = pos + 3; // namelen + 2-byte offset tag
        let name_end = name_start + namelen;
        let ft_len = usize::from(has_ftype);
        let ino_end = name_end + ft_len + isz;
        if ino_end > data.len() {
            return bad("entry overruns the inode");
        }
        let name = data[name_start..name_end].to_vec();
        let ft = if has_ftype {
            ftype(data[name_end])
        } else {
            None
        };
        let child = if i8 {
            u64_at(data, name_end + ft_len)
        } else {
            u64::from(u32_at(data, name_end + ft_len))
        };
        if !is_dot(&name) {
            out.push(RawEntry {
                name,
                ino: child,
                ftype: ft,
            });
        }
        pos = ino_end;
    }
    Ok(())
}

/// Parse one directory data block (or the single block of a block-format
/// directory) of `buf.len()` bytes. `daddr` is the 512-byte sector address
/// of its first filesystem block (checked on v5), `first` is true for the
/// block at directory offset 0 (the only one allowed to be in block format).
#[allow(clippy::too_many_arguments)]
pub fn parse_data_block(
    buf: &[u8],
    v5: bool,
    has_ftype: bool,
    ino: u64,
    daddr: u64,
    meta_uuid: &[u8; 16],
    verify_crc: bool,
    first: bool,
    out: &mut Vec<RawEntry>,
) -> Result<()> {
    let bad = |m: String| Err(FsError::corrupt(format!("xfs: dir inode {ino}: {m}")));
    let magic = u32_at(buf, 0);
    let (block_fmt, hdr) = match (v5, magic) {
        (false, BLOCK_MAGIC_V4) => (true, 16),
        (false, DATA_MAGIC_V4) => (false, 16),
        (true, BLOCK_MAGIC_V5) => (true, 64),
        (true, DATA_MAGIC_V5) => (false, 64),
        _ => return bad(format!("bad data block magic {magic:#x}")),
    };
    if block_fmt && !first {
        return bad("block-format header in a multi-block directory".into());
    }
    if v5 {
        if u64_at(buf, 8) != daddr
            || buf.get(24..40) != Some(&meta_uuid[..])
            || u64_at(buf, 40) != ino
        {
            return bad("data block number, UUID or owner mismatch".into());
        }
        if verify_crc && !crc::verify(buf, 4) {
            return bad("data block checksum mismatch".into());
        }
    }
    let mut end = buf.len();
    if block_fmt {
        // Tail: leaf entry count and stale count, preceded by the leaf entries.
        let count = u32_at(buf, buf.len() - 8) as usize;
        let leaf = count
            .checked_mul(8)
            .and_then(|l| l.checked_add(8))
            .filter(|&l| l + hdr <= buf.len())
            .ok_or_else(|| FsError::corrupt(format!("xfs: dir inode {ino}: bad block tail")))?;
        end = buf.len() - leaf;
    }
    let mut pos = hdr;
    while pos < end {
        if u16_at(buf, pos) == 0xFFFF {
            let len = usize::from(u16_at(buf, pos + 2));
            if len < 8 || len % 8 != 0 || pos + len > end {
                return bad(format!("bad free entry at {pos}"));
            }
            pos += len;
            continue;
        }
        if pos + 12 > end {
            return bad(format!("entry truncated at {pos}"));
        }
        let child = u64_at(buf, pos);
        let namelen = usize::from(buf[pos + 8]);
        if namelen == 0 {
            return bad(format!("empty name at {pos}"));
        }
        let ft_len = usize::from(has_ftype);
        let entsize = (8 + 1 + namelen + ft_len + 2 + 7) & !7;
        if pos + entsize > end {
            return bad(format!("entry overruns the block at {pos}"));
        }
        if usize::from(u16_at(buf, pos + entsize - 2)) != pos {
            return bad(format!("entry tag mismatch at {pos}"));
        }
        let name = buf[pos + 9..pos + 9 + namelen].to_vec();
        let ft = if has_ftype {
            ftype(buf[pos + 9 + namelen])
        } else {
            None
        };
        if !is_dot(&name) {
            out.push(RawEntry {
                name,
                ino: child,
                ftype: ft,
            });
        }
        pos += entsize;
    }
    Ok(())
}
