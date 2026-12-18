//! Decompression of btrfs compressed extents (zlib, LZO, zstd), following
//! the on-disk framing used by the Linux kernel (fs/btrfs/{zlib,lzo,zstd}.c).
//!
//! As in the kernel, only the first `ram_bytes` of output are used (the
//! kernel compresses whole pages, so e.g. a 55-byte inline extent may hold a
//! zstd frame of 4096 bytes); a stream that ends cleanly before `ram_bytes`
//! is zero-filled up to `ram_bytes`; any decoding error is `Corrupt`.

use crate::lzo;
use fsbridge_core::{FsError, Result};
use std::io::Read;

pub const COMPRESS_NONE: u8 = 0;
pub const COMPRESS_ZLIB: u8 = 1;
pub const COMPRESS_LZO: u8 = 2;
pub const COMPRESS_ZSTD: u8 = 3;

/// Upper bound on the uncompressed size of one compressed extent. The
/// kernel limit is 128 KiB (`BTRFS_MAX_UNCOMPRESSED`); we accept up to
/// 1 MiB to tolerate other writers while keeping allocations bounded.
pub const MAX_RAM_BYTES: u64 = 1 << 20;

pub fn name(alg: u8) -> &'static str {
    match alg {
        COMPRESS_ZLIB => "zlib",
        COMPRESS_LZO => "lzo",
        COMPRESS_ZSTD => "zstd",
        _ => "unknown",
    }
}

/// Decompress `input` (one compressed extent) to exactly `ram_bytes` bytes.
pub fn decompress(alg: u8, input: &[u8], ram_bytes: u64, sectorsize: u32) -> Result<Vec<u8>> {
    if ram_bytes > MAX_RAM_BYTES {
        return Err(FsError::corrupt(format!(
            "btrfs: compressed extent claims {ram_bytes} uncompressed bytes (limit {MAX_RAM_BYTES})"
        )));
    }
    let max = ram_bytes as usize;
    // Third-party decoders are additionally fenced against panics.
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match alg {
        COMPRESS_ZLIB => zlib(input, max),
        COMPRESS_LZO => btrfs_lzo(input, max, sectorsize),
        COMPRESS_ZSTD => zstd(input, max),
        _ => Err(FsError::Unsupported(format!(
            "btrfs: unknown compression type {alg}"
        ))),
    }));
    let mut out = match res {
        Ok(r) => r?,
        Err(_) => {
            return Err(FsError::corrupt(format!(
                "btrfs: {} decoder panicked on hostile input",
                name(alg)
            )))
        }
    };
    out.truncate(max);
    out.resize(max, 0);
    Ok(out)
}

fn bad(alg: &str, why: impl std::fmt::Display) -> FsError {
    FsError::corrupt(format!("btrfs: invalid {alg} compressed extent: {why}"))
}

/// zlib: like the kernel, validate the 2-byte zlib header then inflate the
/// raw deflate stream (the trailing adler32 is not required).
fn zlib(input: &[u8], max: usize) -> Result<Vec<u8>> {
    if input.len() < 2 {
        return Err(bad("zlib", "too short"));
    }
    let (cmf, flg) = (input[0], input[1]);
    if cmf & 0x0F != 8 || (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 || flg & 0x20 != 0 {
        return Err(bad("zlib", "bad zlib header"));
    }
    use miniz_oxide::inflate::core::{decompress, inflate_flags, DecompressorOxide};
    use miniz_oxide::inflate::TINFLStatus;
    let mut out = vec![0u8; max];
    let mut st = DecompressorOxide::new();
    let (status, _, written) = decompress(
        &mut st,
        &input[2..],
        &mut out,
        0,
        inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    match status {
        TINFLStatus::Done | TINFLStatus::HasMoreOutput => {
            out.truncate(written);
            Ok(out)
        }
        s => Err(bad("zlib", format!("{s:?}"))),
    }
}

/// LZO: `[u32 total_len]` then segments `[u32 seg_len][lzo1x data]`, each
/// decompressing to at most one sector; a segment header never straddles a
/// sector boundary (padding is skipped).
fn btrfs_lzo(input: &[u8], max: usize, sectorsize: u32) -> Result<Vec<u8>> {
    let ss = sectorsize as usize;
    let rd = |off: usize| -> Result<usize> {
        input
            .get(off..off + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .ok_or_else(|| bad("lzo", "truncated header"))
    };
    let total = rd(0)?;
    if total > input.len() || total < 4 {
        return Err(bad(
            "lzo",
            format!("total length {total} vs {} bytes", input.len()),
        ));
    }
    let mut out = Vec::with_capacity(max);
    let mut cur = 4usize;
    while cur < total {
        let left_in_sector = ss - cur % ss;
        if left_in_sector < 4 {
            cur += left_in_sector;
            if cur >= total {
                break;
            }
        }
        let seg = rd(cur)?;
        cur += 4;
        // lzo1x worst case for one sector of input.
        if seg > ss + ss / 16 + 64 + 3 {
            return Err(bad("lzo", format!("segment of {seg} bytes")));
        }
        let end = cur
            .checked_add(seg)
            .filter(|&e| e <= total)
            .ok_or_else(|| bad("lzo", "segment past the end"))?;
        let d = lzo::decompress(&input[cur..end], ss).map_err(|e| bad("lzo", e))?;
        out.extend_from_slice(&d);
        cur = end;
        if out.len() >= max {
            break;
        }
    }
    Ok(out)
}

/// Window size declared by a zstd frame header (to cap allocations before
/// handing the frame to the decoder).
fn zstd_window(input: &[u8]) -> Option<u64> {
    if input.get(0..4)? != [0x28, 0xB5, 0x2F, 0xFD] {
        return None;
    }
    let fhd = *input.get(4)?;
    let single = fhd & 0x20 != 0;
    let did_len = [0usize, 1, 2, 4][usize::from(fhd & 3)];
    let fcs_len = match fhd >> 6 {
        0 => usize::from(single),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    if !single {
        let wd = *input.get(5)?;
        let log = 10 + u64::from(wd >> 3);
        let base = 1u64 << log;
        return Some(base + (base / 8) * u64::from(wd & 7));
    }
    let off = 5 + did_len;
    let b = input.get(off..off + fcs_len)?;
    let mut v = 0u64;
    for (i, x) in b.iter().enumerate() {
        v |= u64::from(*x) << (8 * i);
    }
    if fcs_len == 2 {
        v += 256;
    }
    Some(v)
}

fn zstd(input: &[u8], max: usize) -> Result<Vec<u8>> {
    let w = zstd_window(input).ok_or_else(|| bad("zstd", "bad frame header"))?;
    if w > 8 << 20 {
        return Err(bad("zstd", format!("window of {w} bytes")));
    }
    let mut src = input;
    let dec = ruzstd::decoding::StreamingDecoder::new(&mut src)
        .map_err(|e| bad("zstd", format!("{e:?}")))?;
    let mut out = Vec::with_capacity(max);
    dec.take(max as u64)
        .read_to_end(&mut out)
        .map_err(|e| bad("zstd", e))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn zlib_roundtrip_and_padding() {
        let data = b"hello hello hello hello hello".repeat(50);
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&data, 6);
        let out = decompress(COMPRESS_ZLIB, &z, 4096, 4096).unwrap();
        assert_eq!(&out[..data.len()], &data[..]);
        assert!(out[data.len()..].iter().all(|&b| b == 0));
        // Only the first ram_bytes are used (kernel semantics).
        assert_eq!(
            decompress(COMPRESS_ZLIB, &z, 10, 4096).unwrap(),
            &data[..10]
        );
        // Truncated stream: error, not silent zeros.
        assert!(decompress(COMPRESS_ZLIB, &z[..z.len() / 2], 4096, 4096).is_err());
    }

    #[test]
    fn unknown_algorithm_is_unsupported() {
        assert!(matches!(
            decompress(9, b"xx", 10, 4096),
            Err(FsError::Unsupported(_))
        ));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(500))]
        #[test]
        fn garbage_never_panics(alg in 1u8..4, mut d in proptest::collection::vec(any::<u8>(), 0..8192), ram in 0u64..200_000) {
            if alg == COMPRESS_ZSTD && d.len() > 6 {
                d[0..4].copy_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]);
            }
            if alg == COMPRESS_ZLIB && d.len() > 2 {
                d[0] = 0x78; d[1] = 0x9C;
            }
            let _ = decompress(alg, &d, ram, 4096);
        }
    }
}
