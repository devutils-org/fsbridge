//! Extended attributes (in-inode and external block).

use crate::raw::{u16_at, u32_at, u8_at};
use fsbridge_core::{FsError, Result};

pub const XATTR_MAGIC: u32 = 0xEA02_0000;

pub struct RawXattr {
    pub name: String,
    /// Inline value, or `None` if stored in an EA inode.
    pub value: Option<Vec<u8>>,
    pub value_inum: u32,
    pub value_size: u32,
}

fn prefix(idx: u8) -> Option<&'static str> {
    Some(match idx {
        0 => "",
        1 => "user.",
        2 => "system.posix_acl_access",
        3 => "system.posix_acl_default",
        4 => "trusted.",
        6 => "security.",
        7 => "system.",
        8 => "system.richacl",
        _ => return None,
    })
}

/// Parse entries in `buf[entries_start..]`; value offsets are relative to `value_base`.
pub fn parse_entries(
    buf: &[u8],
    entries_start: usize,
    value_base: usize,
    out: &mut Vec<RawXattr>,
) -> Result<()> {
    let mut off = entries_start;
    let mut count = 0;
    while off + 16 <= buf.len() {
        if u32_at(buf, off) == 0 {
            break;
        }
        count += 1;
        if count > 4096 {
            return Err(FsError::corrupt("ext4: too many xattr entries"));
        }
        let name_len = u8_at(buf, off) as usize;
        let idx = u8_at(buf, off + 1);
        let value_offs = u16_at(buf, off + 2) as usize;
        let value_inum = u32_at(buf, off + 4);
        let value_size = u32_at(buf, off + 8);
        let name_end = off + 16 + name_len;
        if name_end > buf.len() {
            return Err(FsError::corrupt("ext4: xattr name out of bounds"));
        }
        let suffix = String::from_utf8_lossy(&buf[off + 16..name_end]).into_owned();
        let name = match prefix(idx) {
            Some(p) => format!("{p}{suffix}"),
            None => format!("unknown{idx}.{suffix}"),
        };
        let value = if value_inum == 0 {
            let s = value_base + value_offs;
            let e = s
                .checked_add(value_size as usize)
                .filter(|&e| e <= buf.len());
            match e {
                Some(e) => Some(buf[s..e].to_vec()),
                None => return Err(FsError::corrupt("ext4: xattr value out of bounds")),
            }
        } else {
            None
        };
        out.push(RawXattr {
            name,
            value,
            value_inum,
            value_size,
        });
        off = (name_end + 3) & !3;
    }
    Ok(())
}

/// Convert ext4's compact on-disk POSIX ACL to the Linux VFS xattr format
/// (`posix_acl_xattr_header` v2), which is what `setxattr(2)` expects.
pub fn acl_disk_to_vfs(v: &[u8]) -> Result<Vec<u8>> {
    if v.len() < 4 || u32_at(v, 0) != 1 {
        return Err(FsError::corrupt("ext4: bad ACL header"));
    }
    let mut out = 2u32.to_le_bytes().to_vec();
    let mut off = 4;
    while off < v.len() {
        if off + 4 > v.len() {
            return Err(FsError::corrupt("ext4: truncated ACL entry"));
        }
        let tag = u16_at(v, off);
        let perm = u16_at(v, off + 2);
        let (id, sz) = match tag {
            0x02 | 0x08 => {
                if off + 8 > v.len() {
                    return Err(FsError::corrupt("ext4: truncated ACL entry"));
                }
                (u32_at(v, off + 4), 8)
            }
            0x01 | 0x04 | 0x10 | 0x20 => (u32::MAX, 4),
            _ => return Err(FsError::corrupt(format!("ext4: unknown ACL tag {tag:#x}"))),
        };
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
        off += sz;
    }
    Ok(out)
}
