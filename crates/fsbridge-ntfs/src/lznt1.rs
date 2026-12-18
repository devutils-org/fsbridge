//! LZNT1 decompression (NTFS compressed `$DATA` streams).
//!
//! A compression unit (usually 16 clusters, i.e. 64 KiB with 4 KiB
//! clusters) is stored as a sequence of chunks, each describing 4 KiB of
//! output:
//!
//! * a 16-bit little-endian header: bits 0-11 = chunk size - 3 (header
//!   included), bit 15 = compressed, bits 12-14 = signature (3);
//! * an uncompressed chunk holds exactly 4096 literal bytes;
//! * a compressed chunk is a sequence of groups: one flag byte, then 8
//!   tokens (bit clear = literal byte, bit set = 16-bit back-reference). The
//!   split between offset and length bits of a back-reference depends on the
//!   current position inside the 4 KiB chunk (the offset needs more bits the
//!   further we are), from 4/12 to 12/4 bits.
//!
//! A header of 0 (or the end of the input) terminates the unit; the rest of
//! the output is zero-filled, and a compressed chunk that decodes to fewer
//! than 4096 bytes is zero-padded to 4096 (same semantics as ntfs-3g's
//! `ntfs_decompress`).
//!
//! Every on-disk value is untrusted: all reads and writes are bounds-checked
//! and any inconsistency is an error. The output never exceeds `dst.len()`
//! and every iteration consumes input, so the run time is bounded by the
//! input and output sizes.

/// Size of the output of one LZNT1 chunk.
pub const CHUNK: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lznt1Error(pub &'static str);

impl std::fmt::Display for Lznt1Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LZNT1: {}", self.0)
    }
}

/// Decompress one compression unit from `src` into `dst`, filling `dst`
/// completely (zero padding past the end of the stream). `dst.len()` must be
/// a multiple of [`CHUNK`].
pub fn decompress(src: &[u8], dst: &mut [u8]) -> Result<(), Lznt1Error> {
    if !dst.len().is_multiple_of(CHUNK) {
        return Err(Lznt1Error("output size is not a multiple of 4096"));
    }
    let mut s = 0usize;
    let mut d = 0usize;
    loop {
        if d == dst.len() || s + 2 > src.len() {
            break;
        }
        let hdr = u16::from_le_bytes([src[s], src[s + 1]]);
        if hdr == 0 {
            break;
        }
        let chunk_end = s + usize::from(hdr & 0x0FFF) + 3;
        if chunk_end > src.len() {
            return Err(Lznt1Error("chunk extends past the compressed data"));
        }
        let sb_start = d;
        let sb_end = d + CHUNK;
        if sb_end > dst.len() {
            return Err(Lznt1Error("more chunks than the compression unit holds"));
        }
        s += 2;
        if hdr & 0x8000 == 0 {
            // Stored chunk: exactly 4096 literal bytes.
            if chunk_end - s != CHUNK {
                return Err(Lznt1Error("uncompressed chunk is not 4096 bytes"));
            }
            dst[d..sb_end].copy_from_slice(&src[s..chunk_end]);
            s = chunk_end;
            d = sb_end;
            continue;
        }
        while s < chunk_end {
            let tag = src[s];
            s += 1;
            for bit in 0..8 {
                if s >= chunk_end {
                    break;
                }
                if (tag >> bit) & 1 == 0 {
                    if d >= sb_end {
                        return Err(Lznt1Error("literal past the end of the chunk"));
                    }
                    dst[d] = src[s];
                    d += 1;
                    s += 1;
                    continue;
                }
                if s + 2 > chunk_end {
                    return Err(Lznt1Error("truncated back-reference"));
                }
                let pos = d - sb_start;
                if pos == 0 {
                    return Err(Lznt1Error("back-reference at the start of a chunk"));
                }
                // Offset bits grow with the position in the chunk.
                let mut lg = 0u32;
                let mut i = pos - 1;
                while i >= 0x10 {
                    lg += 1;
                    i >>= 1;
                }
                let pt = u16::from_le_bytes([src[s], src[s + 1]]);
                let back = usize::from(pt >> (12 - lg)) + 1;
                let len = usize::from(pt & (0x0FFF >> lg)) + 3;
                if back > pos {
                    return Err(Lznt1Error("back-reference before the start of the chunk"));
                }
                if len > sb_end - d {
                    return Err(Lznt1Error("back-reference past the end of the chunk"));
                }
                // Overlapping copy (run-length style), byte by byte.
                for k in d..d + len {
                    dst[k] = dst[k - back];
                }
                d += len;
                s += 2;
            }
        }
        // A short chunk is zero-padded to 4096 bytes.
        dst[d..sb_end].fill(0);
        d = sb_end;
    }
    dst[d..].fill(0);
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Simple greedy LZNT1 compressor (test-only), used to check the
    /// decompressor on round trips. Emits stored chunks when compression
    /// does not pay off, like Windows / ntfs-3g.
    pub(crate) fn compress(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in data.chunks(CHUNK) {
            let mut body = Vec::new();
            let mut p = 0;
            while p < chunk.len() {
                let tag_at = body.len();
                body.push(0u8);
                for bit in 0..8 {
                    if p >= chunk.len() {
                        break;
                    }
                    let mut lg = 0u32;
                    if p > 0 {
                        let mut i = p - 1;
                        while i >= 0x10 {
                            lg += 1;
                            i >>= 1;
                        }
                    }
                    let max_back = 1usize << (4 + lg);
                    let max_len = (0x0FFFusize >> lg) + 3;
                    let (mut best_len, mut best_back) = (0, 0);
                    for back in 1..=max_back.min(p) {
                        let mut l = 0;
                        while l < max_len
                            && p + l < chunk.len()
                            && chunk[p + l] == chunk[p + l - back]
                        {
                            l += 1;
                        }
                        if l > best_len {
                            best_len = l;
                            best_back = back;
                        }
                    }
                    if best_len >= 3 {
                        let pt = (((best_back - 1) as u16) << (12 - lg)) | (best_len - 3) as u16;
                        body.extend_from_slice(&pt.to_le_bytes());
                        body[tag_at] |= 1 << bit;
                        p += best_len;
                    } else {
                        body.push(chunk[p]);
                        p += 1;
                    }
                }
            }
            if body.len() >= CHUNK {
                // Stored chunks are always 4096 bytes (zero-padded).
                out.extend_from_slice(&(0x3000u16 | (CHUNK as u16 + 2 - 3)).to_le_bytes());
                out.extend_from_slice(chunk);
                out.resize(out.len() + CHUNK - chunk.len(), 0);
            } else {
                let h = 0xB000u16 | (body.len() as u16 + 2 - 3);
                out.extend_from_slice(&h.to_le_bytes());
                out.extend_from_slice(&body);
            }
        }
        out.extend_from_slice(&[0, 0]);
        out
    }

    #[test]
    fn literal_and_backref() {
        // "abcabcabc": 3 literals, then a back-reference (distance 3,
        // length 6). Near the chunk start (pos <= 16) the split is 4 offset
        // bits / 12 length bits.
        let pt: u16 = (2u16 << 12) | (6 - 3);
        let mut body = vec![0b0000_1000u8, b'a', b'b', b'c'];
        body.extend_from_slice(&pt.to_le_bytes());
        let mut src = (0xB000u16 | (body.len() as u16 + 2 - 3))
            .to_le_bytes()
            .to_vec();
        src.extend_from_slice(&body);
        src.extend_from_slice(&[0, 0]);
        let mut dst = vec![0xFFu8; 2 * CHUNK];
        decompress(&src, &mut dst).unwrap();
        assert_eq!(&dst[..9], b"abcabcabc");
        assert!(dst[9..].iter().all(|&b| b == 0));
    }

    #[test]
    fn stored_chunk() {
        let data: Vec<u8> = (0..CHUNK).map(|i| (i * 7) as u8).collect();
        let mut src = 0x3FFFu16.to_le_bytes().to_vec();
        src.extend_from_slice(&data);
        let mut dst = vec![1u8; CHUNK];
        decompress(&src, &mut dst).unwrap();
        assert_eq!(dst, data);
    }

    #[test]
    fn rejects_bad_streams() {
        let mut dst = vec![0u8; CHUNK];
        // Chunk longer than the input.
        assert!(decompress(&[0xFF, 0xBF, 0], &mut dst).is_err());
        // Back-reference as the first token.
        assert!(decompress(&[0x02, 0xB0, 0x01, 0x00, 0x00], &mut dst).is_err());
        // Stored chunk of the wrong size.
        assert!(decompress(&[0x03, 0x30, 1, 2, 3, 4], &mut dst).is_err());
        // Data past a full unit is ignored (ntfs-3g semantics).
        let two = compress(&[vec![7u8; CHUNK], vec![8u8; CHUNK]].concat());
        decompress(&two, &mut dst).unwrap();
        assert!(dst.iter().all(|&b| b == 7));
        // Bad output size.
        assert!(decompress(&[], &mut [0u8; 100]).is_err());
    }

    #[test]
    fn round_trip_text() {
        let text: Vec<u8> = (0..20_000)
            .flat_map(|i: u32| format!("line {i} of some compressible text\n").into_bytes())
            .take(16 * CHUNK)
            .collect();
        let c = compress(&text);
        assert!(c.len() < text.len() / 2);
        let mut dst = vec![0u8; 16 * CHUNK];
        decompress(&c, &mut dst).unwrap();
        assert_eq!(dst, text);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn garbage_never_panics(src in proptest::collection::vec(any::<u8>(), 0..20_000), chunks in 1usize..17) {
            let mut dst = vec![0xAAu8; chunks * CHUNK];
            let _ = decompress(&src, &mut dst);
            prop_assert_eq!(dst.len(), chunks * CHUNK);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]
        #[test]
        fn mutated_streams_never_panic(
            data in proptest::collection::vec(0u8..4, 0..(4 * CHUNK)),
            flips in proptest::collection::vec((any::<usize>(), any::<u8>()), 0..16),
        ) {
            let mut c = compress(&data);
            for (i, x) in flips {
                let n = c.len();
                c[i % n] ^= x;
            }
            let mut dst = vec![0u8; 4 * CHUNK];
            let _ = decompress(&c, &mut dst);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]
        #[test]
        fn round_trip(data in proptest::collection::vec(prop_oneof![Just(0u8), Just(b'a'), any::<u8>()], 0..(3 * CHUNK))) {
            let c = compress(&data);
            let mut dst = vec![0xAAu8; 3 * CHUNK];
            decompress(&c, &mut dst).unwrap();
            prop_assert_eq!(&dst[..data.len()], &data[..]);
            prop_assert!(dst[data.len()..].iter().all(|&b| b == 0));
        }
    }
}
