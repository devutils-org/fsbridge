//! CRC32C (Castagnoli) as used by XFS v5 metadata: seed `!0`, final
//! inversion, stored little-endian, computed with the checksum field zeroed.

const fn table() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

static T: [[u32; 256]; 8] = table();

fn update(mut crc: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = T[7][(lo & 0xFF) as usize]
            ^ T[6][((lo >> 8) & 0xFF) as usize]
            ^ T[5][((lo >> 16) & 0xFF) as usize]
            ^ T[4][(lo >> 24) as usize]
            ^ T[3][(hi & 0xFF) as usize]
            ^ T[2][((hi >> 8) & 0xFF) as usize]
            ^ T[1][((hi >> 16) & 0xFF) as usize]
            ^ T[0][(hi >> 24) as usize];
    }
    for &b in chunks.remainder() {
        crc = T[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// True if the little-endian CRC32C stored at `off` matches `buf` (computed
/// with those 4 bytes treated as zero). False if `off` is out of range.
pub fn verify(buf: &[u8], off: usize) -> bool {
    let Some(end) = off.checked_add(4) else {
        return false;
    };
    if end > buf.len() {
        return false;
    }
    let stored = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
    let mut c = update(!0, &buf[..off]);
    c = update(c, &[0; 4]);
    c = update(c, &buf[end..]);
    !c == stored
}

#[cfg(test)]
pub fn compute(buf: &[u8]) -> u32 {
    !update(!0, buf)
}

#[cfg(test)]
mod tests {
    #[test]
    fn standard_vector() {
        assert_eq!(super::compute(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn verify_roundtrip() {
        let mut b = vec![7u8; 64];
        b[8..12].fill(0);
        let c = super::compute(&b);
        b[8..12].copy_from_slice(&c.to_le_bytes());
        assert!(super::verify(&b, 8));
        b[20] ^= 1;
        assert!(!super::verify(&b, 8));
        assert!(!super::verify(&b, 62));
    }
}
