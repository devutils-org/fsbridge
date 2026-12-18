//! Big-endian (and the few little-endian CRC) field access on untrusted
//! buffers. Out-of-range reads return 0: callers bound-check the structures
//! they walk, these helpers only guarantee the absence of panics.

#[inline]
pub fn u8_at(b: &[u8], o: usize) -> u8 {
    b.get(o).copied().unwrap_or(0)
}
#[inline]
pub fn u16_at(b: &[u8], o: usize) -> u16 {
    o.checked_add(2)
        .and_then(|e| b.get(o..e))
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .unwrap_or(0)
}
#[inline]
pub fn u32_at(b: &[u8], o: usize) -> u32 {
    o.checked_add(4)
        .and_then(|e| b.get(o..e))
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .unwrap_or(0)
}
#[inline]
pub fn u64_at(b: &[u8], o: usize) -> u64 {
    o.checked_add(8)
        .and_then(|e| b.get(o..e))
        .map(|s| u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
        .unwrap_or(0)
}
