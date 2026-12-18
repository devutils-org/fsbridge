//! Bounds-checked little-endian accessors, Fletcher-64 and object headers.

use fsbridge_core::{FsError, Result};

pub fn corrupt(msg: impl std::fmt::Display) -> FsError {
    FsError::corrupt(format!("apfs: {msg}"))
}

pub fn bytes<const N: usize>(b: &[u8], off: usize) -> Result<[u8; N]> {
    off.checked_add(N)
        .and_then(|end| b.get(off..end))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| corrupt(format!("structure truncated (need {N} bytes at {off})")))
}
pub fn le16(b: &[u8], off: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(b, off)?))
}
pub fn le32(b: &[u8], off: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(b, off)?))
}
pub fn le64(b: &[u8], off: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(b, off)?))
}
pub fn slice(b: &[u8], off: usize, len: usize) -> Result<&[u8]> {
    off.checked_add(len)
        .and_then(|end| b.get(off..end))
        .ok_or_else(|| {
            corrupt(format!(
                "range {off}+{len} outside a {}-byte structure",
                b.len()
            ))
        })
}

/// Fletcher-64 as used by APFS object headers, over 32-bit little-endian words.
pub fn fletcher64(data: &[u8]) -> u64 {
    const M: u64 = 0xFFFF_FFFF;
    let (mut s1, mut s2) = (0u64, 0u64);
    for w in data.chunks_exact(4) {
        let v = u64::from(u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
        s1 = (s1 + v) % M;
        s2 = (s2 + s1) % M;
    }
    let c1 = M - ((s1 + s2) % M);
    let c2 = M - ((s1 + c1) % M);
    (c2 << 32) | c1
}

/// Checksum of a whole object (the first 8 bytes hold the stored checksum).
pub fn checksum_ok(block: &[u8]) -> bool {
    block.len() >= 32
        && block.len().is_multiple_of(4)
        && le64(block, 0).ok() == Some(fletcher64(&block[8..]))
}

/// Recompute and store the checksum of an object (used by tests/fuzzers).
pub fn fix_checksum(block: &mut [u8]) {
    if block.len() >= 32 {
        let c = fletcher64(&block[8..]);
        block[..8].copy_from_slice(&c.to_le_bytes());
    }
}

pub const OBJ_PHYSICAL: u32 = 0x4000_0000;
pub const OBJ_STORAGE_MASK: u32 = 0xC000_0000;
pub const OBJ_ENCRYPTED: u32 = 0x1000_0000;

pub const T_NX_SUPERBLOCK: u32 = 0x1;
pub const T_BTREE: u32 = 0x2;
pub const T_BTREE_NODE: u32 = 0x3;
pub const T_OMAP: u32 = 0xb;
pub const T_FS: u32 = 0xd;
pub const T_FSTREE: u32 = 0xe;

#[derive(Debug, Clone, Copy)]
pub struct ObjHeader {
    pub oid: u64,
    pub xid: u64,
    pub ty: u32,
    pub subtype: u32,
}

impl ObjHeader {
    pub fn parse(b: &[u8]) -> Result<Self> {
        Ok(Self {
            oid: le64(b, 8)?,
            xid: le64(b, 16)?,
            ty: le32(b, 24)?,
            subtype: le32(b, 28)?,
        })
    }
    pub fn kind(&self) -> u32 {
        self.ty & 0xFFFF
    }
}

/// Format a 16-byte UUID as stored by APFS (big-endian byte order).
pub fn uuid(b: &[u8; 16]) -> String {
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fletcher_roundtrip() {
        let mut b = vec![0u8; 4096];
        for (i, x) in b.iter_mut().enumerate() {
            *x = (i * 7 % 251) as u8;
        }
        assert!(!checksum_ok(&b));
        fix_checksum(&mut b);
        assert!(checksum_ok(&b));
        b[100] ^= 1;
        assert!(!checksum_ok(&b));
    }

    #[test]
    fn all_zero_block_is_invalid() {
        assert!(!checksum_ok(&[0u8; 4096]));
    }

    #[test]
    fn accessors_are_bounds_checked() {
        let b = [1u8, 2, 3];
        assert!(le32(&b, 0).is_err());
        assert!(le16(&b, usize::MAX).is_err());
        assert!(slice(&b, 2, usize::MAX).is_err());
        assert_eq!(le16(&b, 1).unwrap(), 0x0302);
    }
}
