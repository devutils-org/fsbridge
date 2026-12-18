//! Bounds-checked little-endian accessors. Every on-disk value is hostile:
//! out-of-range reads become `FsError::Corrupt`, never a panic.

use fsbridge_core::{FsError, Result};

fn slice<const N: usize>(b: &[u8], off: usize) -> Result<[u8; N]> {
    off.checked_add(N)
        .and_then(|end| b.get(off..end))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| FsError::corrupt(format!("btrfs: truncated structure (offset {off})")))
}

pub fn u8_at(b: &[u8], off: usize) -> Result<u8> {
    Ok(slice::<1>(b, off)?[0])
}
pub fn u16_at(b: &[u8], off: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(slice(b, off)?))
}
pub fn u32_at(b: &[u8], off: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(slice(b, off)?))
}
pub fn u64_at(b: &[u8], off: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(slice(b, off)?))
}
pub fn i64_at(b: &[u8], off: usize) -> Result<i64> {
    Ok(i64::from_le_bytes(slice(b, off)?))
}
pub fn bytes_at(b: &[u8], off: usize, len: usize) -> Result<&[u8]> {
    off.checked_add(len)
        .and_then(|end| b.get(off..end))
        .ok_or_else(|| {
            FsError::corrupt(format!(
                "btrfs: truncated structure (offset {off}, length {len})"
            ))
        })
}
