//! Extended attributes: shortform (in-inode), leaf and node (da-btree)
//! attribute forks, remote values, and XFS ACL → Linux VFS ACL conversion.

use crate::be::{u16_at, u32_at, u64_at, u8_at};
use crate::crc;
use fsbridge_core::{FsError, Result};

pub const LEAF_MAGIC_V4: u16 = 0xFBEE;
pub const LEAF_MAGIC_V5: u16 = 0x3BEE;
pub const NODE_MAGIC_V4: u16 = 0xFEBE;
pub const NODE_MAGIC_V5: u16 = 0x3EBE;
pub const RMT_MAGIC: u32 = 0x5841_524D; // "XARM"
/// Largest attribute value XFS allows.
pub const MAX_VALUE: u32 = 65536;

/// Attribute entry flags.
pub mod aflags {
    pub const LOCAL: u8 = 0x01;
    pub const ROOT: u8 = 0x02;
    pub const SECURE: u8 = 0x04;
    pub const PARENT: u8 = 0x08;
    pub const INCOMPLETE: u8 = 0x80;
}

#[derive(Debug, Clone)]
pub enum Value {
    Local(Vec<u8>),
    /// Value stored in attribute-fork blocks starting at `blk`.
    Remote {
        blk: u32,
        len: u32,
    },
}

#[derive(Debug, Clone)]
pub struct RawAttr {
    pub flags: u8,
    pub name: Vec<u8>,
    pub value: Value,
}

impl RawAttr {
    /// User-visible name with its namespace prefix, or `None` for entries
    /// that are not extended attributes (parent pointers, incomplete).
    pub fn full_name(&self) -> Option<String> {
        if self.flags & (aflags::PARENT | aflags::INCOMPLETE) != 0 {
            return None;
        }
        let n = String::from_utf8_lossy(&self.name);
        Some(if self.flags & aflags::ROOT != 0 {
            match n.as_ref() {
                "SGI_ACL_FILE" => "system.posix_acl_access".into(),
                "SGI_ACL_DEFAULT" => "system.posix_acl_default".into(),
                _ => format!("trusted.{n}"),
            }
        } else if self.flags & aflags::SECURE != 0 {
            format!("security.{n}")
        } else {
            format!("user.{n}")
        })
    }

    pub fn is_acl(&self) -> bool {
        self.flags & aflags::ROOT != 0
            && (self.name == b"SGI_ACL_FILE" || self.name == b"SGI_ACL_DEFAULT")
    }
}

/// Shortform attribute list (`xfs_attr_shortform`) from the attribute fork.
pub fn parse_shortform(fork: &[u8], ino: u64) -> Result<Vec<RawAttr>> {
    let bad = |m: &str| {
        Err(FsError::corrupt(format!(
            "xfs: inode {ino}: shortform attr {m}"
        )))
    };
    let total = usize::from(u16_at(fork, 0));
    if fork.len() < 4 || total < 4 || total > fork.len() {
        return bad("size out of range");
    }
    let count = usize::from(u8_at(fork, 2));
    let mut out = Vec::with_capacity(count);
    let mut pos = 4;
    for _ in 0..count {
        if pos + 3 > total {
            return bad("entry truncated");
        }
        let namelen = usize::from(fork[pos]);
        let valuelen = usize::from(fork[pos + 1]);
        let flags = fork[pos + 2];
        let end = pos + 3 + namelen + valuelen;
        if namelen == 0 || end > total {
            return bad("entry overruns the fork");
        }
        out.push(RawAttr {
            flags,
            name: fork[pos + 3..pos + 3 + namelen].to_vec(),
            value: Value::Local(fork[pos + 3 + namelen..end].to_vec()),
        });
        pos = end;
    }
    Ok(out)
}

/// Common da-block header checks. Returns the header size and the magic.
pub fn check_da_block(
    buf: &[u8],
    v5: bool,
    ino: u64,
    daddr: u64,
    meta_uuid: &[u8; 16],
    verify_crc: bool,
) -> Result<u16> {
    let magic = u16_at(buf, 8);
    if v5 {
        if u64_at(buf, 16) != daddr
            || buf.get(32..48) != Some(&meta_uuid[..])
            || u64_at(buf, 48) != ino
        {
            return Err(FsError::corrupt(format!(
                "xfs: inode {ino}: attr block number, UUID or owner mismatch"
            )));
        }
        if verify_crc && !crc::verify(buf, 12) {
            return Err(FsError::corrupt(format!(
                "xfs: inode {ino}: attr block checksum mismatch"
            )));
        }
    }
    Ok(magic)
}

/// For a da node block: `(level, first child block)`.
pub fn node_first_child(buf: &[u8], v5: bool, ino: u64) -> Result<(u16, u32)> {
    let (count_off, ents) = if v5 { (56, 64) } else { (12, 16) };
    let count = u16_at(buf, count_off);
    let level = u16_at(buf, count_off + 2);
    if count == 0 || ents + usize::from(count) * 8 > buf.len() || level == 0 {
        return Err(FsError::corrupt(format!(
            "xfs: inode {ino}: invalid attr node block"
        )));
    }
    Ok((level, u32_at(buf, ents + 4)))
}

/// Parse an attribute leaf block. Returns the entries and the forward
/// sibling block number (0 = last leaf).
pub fn parse_leaf(buf: &[u8], v5: bool, ino: u64) -> Result<(Vec<RawAttr>, u32)> {
    let bad = |m: String| Err(FsError::corrupt(format!("xfs: inode {ino}: attr leaf {m}")));
    let (count_off, ents) = if v5 { (56, 80) } else { (12, 32) };
    let count = usize::from(u16_at(buf, count_off));
    if ents + count * 8 > buf.len() {
        return bad("entry table overruns the block".into());
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let e = ents + i * 8;
        let nameidx = usize::from(u16_at(buf, e + 4));
        let flags = buf[e + 6];
        if nameidx < ents + count * 8 || nameidx >= buf.len() {
            return bad(format!("name index {nameidx} out of range"));
        }
        if flags & aflags::LOCAL != 0 {
            let valuelen = usize::from(u16_at(buf, nameidx));
            let namelen = usize::from(u8_at(buf, nameidx + 2));
            let start = nameidx + 3;
            let end = start + namelen + valuelen;
            if namelen == 0 || end > buf.len() {
                return bad(format!("local entry {i} overruns the block"));
            }
            out.push(RawAttr {
                flags,
                name: buf[start..start + namelen].to_vec(),
                value: Value::Local(buf[start + namelen..end].to_vec()),
            });
        } else {
            let blk = u32_at(buf, nameidx);
            let len = u32_at(buf, nameidx + 4);
            let namelen = usize::from(u8_at(buf, nameidx + 8));
            let start = nameidx + 9;
            if namelen == 0 || start + namelen > buf.len() {
                return bad(format!("remote entry {i} overruns the block"));
            }
            if len > MAX_VALUE || (blk == 0 && flags & aflags::INCOMPLETE == 0) {
                return bad(format!("remote entry {i} has an invalid value location"));
            }
            out.push(RawAttr {
                flags,
                name: buf[start..start + namelen].to_vec(),
                value: Value::Remote { blk, len },
            });
        }
    }
    Ok((out, u32_at(buf, 0)))
}

/// Convert an XFS on-disk ACL (big-endian `xfs_acl`) to the Linux VFS
/// `system.posix_acl_*` xattr format (little-endian, version 2).
pub fn acl_xfs_to_vfs(v: &[u8]) -> Result<Vec<u8>> {
    let count = u32_at(v, 0) as usize;
    if v.len() < 4 || count > 8192 || v.len() != 4 + count * 12 {
        return Err(FsError::corrupt("xfs: malformed ACL"));
    }
    let mut out = Vec::with_capacity(4 + count * 8);
    out.extend_from_slice(&2u32.to_le_bytes());
    for i in 0..count {
        let e = 4 + i * 12;
        let tag = u32_at(v, e);
        let id = u32_at(v, e + 4);
        let perm = u16_at(v, e + 8);
        if tag > 0x20 || !(tag as u16).is_power_of_two() || perm > 7 {
            return Err(FsError::corrupt("xfs: invalid ACL entry"));
        }
        // ACL_USER (2) and ACL_GROUP (8) carry an id; others are undefined.
        let id = if tag == 2 || tag == 8 { id } else { u32::MAX };
        out.extend_from_slice(&(tag as u16).to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_conversion() {
        let mut d = 3u32.to_be_bytes().to_vec();
        for (tag, id, perm) in [(1u32, 0u32, 6u16), (2, 1000, 4), (0x20, 0, 0)] {
            d.extend_from_slice(&tag.to_be_bytes());
            d.extend_from_slice(&id.to_be_bytes());
            d.extend_from_slice(&perm.to_be_bytes());
            d.extend_from_slice(&[0, 0]);
        }
        let v = acl_xfs_to_vfs(&d).unwrap();
        assert_eq!(v.len(), 4 + 3 * 8);
        assert_eq!(&v[..4], &2u32.to_le_bytes());
        assert_eq!(&v[4..8], &[1, 0, 6, 0]);
        assert_eq!(&v[8..12], &u32::MAX.to_le_bytes());
        assert_eq!(&v[16..20], &1000u32.to_le_bytes());
        assert!(acl_xfs_to_vfs(&d[..10]).is_err());
    }

    #[test]
    fn shortform_names() {
        let mut f = vec![0u8; 4];
        for (flags, n, v) in [
            (0u8, "a", "1"),
            (aflags::ROOT, "SGI_ACL_FILE", ""),
            (aflags::PARENT, "p", "x"),
        ] {
            f.extend_from_slice(&[n.len() as u8, v.len() as u8, flags]);
            f.extend_from_slice(n.as_bytes());
            f.extend_from_slice(v.as_bytes());
        }
        let total = f.len() as u16;
        f[0..2].copy_from_slice(&total.to_be_bytes());
        f[2] = 3;
        let a = parse_shortform(&f, 1).unwrap();
        let names: Vec<_> = a.iter().map(|x| x.full_name()).collect();
        assert_eq!(
            names,
            vec![
                Some("user.a".to_string()),
                Some("system.posix_acl_access".to_string()),
                None
            ]
        );
        f[0..2].copy_from_slice(&200u16.to_be_bytes());
        assert!(parse_shortform(&f, 1).is_err());
    }
}
