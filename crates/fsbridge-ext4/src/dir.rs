//! Directory entry parsing (linear format; htree blocks are skipped
//! naturally because their fake dirents carry inode 0).

use crate::raw::{u16_at, u32_at, u8_at};
use fsbridge_core::{FileType, FsError, Result};

pub struct RawDirent {
    pub ino: u32,
    pub ftype: Option<FileType>,
    pub name: Vec<u8>,
}

fn rec_len(raw: u16, block_size: usize) -> usize {
    if block_size < 65536 {
        raw as usize
    } else if raw == 65535 || raw == 0 {
        block_size
    } else {
        (raw as usize & 65532) | ((raw as usize & 3) << 16)
    }
}

fn ftype(t: u8) -> Option<FileType> {
    Some(match t {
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

/// Parse dirents in `buf`. `max_ino` bounds inode numbers.
pub fn parse_block(
    buf: &[u8],
    filetype: bool,
    block_size: usize,
    max_ino: u32,
    out: &mut Vec<RawDirent>,
) -> Result<()> {
    let mut off = 0usize;
    while off + 8 <= buf.len() {
        let ino = u32_at(buf, off);
        let rl = rec_len(u16_at(buf, off + 4), block_size);
        let (name_len, ft) = if filetype {
            (u8_at(buf, off + 6) as usize, u8_at(buf, off + 7))
        } else {
            (u16_at(buf, off + 6) as usize, 0)
        };
        if rl < 8 || !rl.is_multiple_of(4) || off + rl > buf.len() {
            return Err(FsError::corrupt(format!(
                "ext4: invalid dirent rec_len {rl} at offset {off}"
            )));
        }
        if ino != 0 {
            if name_len == 0 || 8 + name_len > rl {
                return Err(FsError::corrupt("ext4: dirent name exceeds record"));
            }
            if ino > max_ino {
                return Err(FsError::corrupt(format!(
                    "ext4: dirent inode {ino} out of range"
                )));
            }
            let name = buf[off + 8..off + 8 + name_len].to_vec();
            if name != b"." && name != b".." {
                out.push(RawDirent {
                    ino,
                    ftype: if filetype { ftype(ft) } else { None },
                    name,
                });
            }
        }
        off += rl;
    }
    Ok(())
}
