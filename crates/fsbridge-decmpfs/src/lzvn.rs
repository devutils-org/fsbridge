//! LZVN decoder (safe Rust).
//!
//! Written from the description of the format in Apple's reference
//! implementation (`lzvn_decode_base.c` of <https://github.com/lzfse/lzfse>,
//! Copyright (c) 2015-2016 Apple Inc., BSD-3-Clause): no code is copied, the
//! opcode table and the semantics of each opcode follow that description.
//!
//! An LZVN stream is a sequence of opcodes, each carrying a literal length
//! `L` (bytes copied from the stream), a match length `M` and a match
//! distance `D` (bytes copied from `D` bytes back in the output, byte by
//! byte, so overlapping copies repeat a pattern). Some opcodes reuse the
//! previous distance. The stream ends with the end-of-stream opcode `0x06`
//! followed by 7 zero bytes.
//!
//! Every length and distance is checked: the output never grows beyond
//! `limit`, a match never reaches before the start of the output, and a
//! truncated stream or an undefined opcode is an error.

use crate::{bad, Result};

/// End-of-stream opcode (also the "stored uncompressed" marker of decmpfs
/// LZVN chunks).
pub const EOS: u8 = 0x06;

/// Decode an LZVN stream from `src`, appending to `out`. Matches may refer
/// to any byte already in `out` (an LZFSE `bvxn` block continues the output
/// of the blocks before it). The output may not grow beyond `limit` bytes in
/// total. Decoding stops after the end-of-stream opcode, or when `src` is
/// exhausted at an opcode boundary.
///
/// Returns `(bytes of src consumed, end-of-stream seen)`.
pub fn decode_into(src: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<(usize, bool)> {
    let mut i = 0usize;
    // Previous match distance (0 = none yet: a match using it is invalid).
    let mut d = 0usize;
    loop {
        let Some(&op) = src.get(i) else {
            return Ok((i, false));
        };
        let rest = src.len() - i;
        let byte = |k: usize| -> Result<usize> {
            src.get(i + k)
                .map(|&b| usize::from(b))
                .ok_or_else(|| bad("lzvn: truncated opcode"))
        };
        // (opcode length, literal length, match length, new distance)
        let (oplen, l, m, nd): (usize, usize, usize, Option<usize>) = match op {
            EOS => {
                if rest < 8 {
                    return Err(bad("lzvn: truncated end-of-stream opcode"));
                }
                return Ok((i + 8, true));
            }
            0x0E | 0x16 => (1, 0, 0, None), // nop
            0xF0 => (2, 0, byte(1)? + 16, None),
            0xF1..=0xFF => (1, 0, usize::from(op & 0xF), None),
            0xE0 => (2, byte(1)? + 16, 0, None),
            0xE1..=0xEF => (1, usize::from(op & 0xF), 0, None),
            0xA0..=0xBF => {
                // medium distance: 101LLMMM DDDDDDMM DDDDDDDD
                let w = byte(1)? | (byte(2)? << 8);
                let m = ((usize::from(op & 7) << 2) | (w & 3)) + 3;
                (3, usize::from((op >> 3) & 3), m, Some(w >> 2))
            }
            0x70..=0x7F | 0xD0..=0xDF => {
                return Err(bad(format!("lzvn: undefined opcode {op:#04x}")))
            }
            _ => {
                let l = usize::from(op >> 6);
                let m = usize::from((op >> 3) & 7) + 3;
                match op & 7 {
                    // large distance: LLMMM111 DDDDDDDD DDDDDDDD
                    7 => (3, l, m, Some(byte(1)? | (byte(2)? << 8))),
                    6 if op < 0x40 => return Err(bad(format!("lzvn: undefined opcode {op:#04x}"))),
                    // previous distance: LLMMM110
                    6 => (1, l, m, None),
                    // small distance: LLMMMDDD DDDDDDDD
                    _ => (2, l, m, Some((usize::from(op & 7) << 8) | byte(1)?)),
                }
            }
        };
        let lit_end = i
            .checked_add(oplen)
            .and_then(|s| s.checked_add(l))
            .filter(|&e| e <= src.len())
            .ok_or_else(|| bad("lzvn: truncated literal"))?;
        if out.len().saturating_add(l).saturating_add(m) > limit {
            return Err(bad("lzvn: output larger than expected"));
        }
        out.extend_from_slice(&src[i + oplen..lit_end]);
        i = lit_end;
        if let Some(nd) = nd {
            d = nd;
        }
        if m > 0 {
            copy_match(out, d, m).map_err(|_| bad("lzvn: invalid match distance"))?;
        }
    }
}

/// Append `m` bytes copied from `d` bytes back (overlapping copies repeat
/// the pattern, as a byte-by-byte forward copy would).
pub(crate) fn copy_match(out: &mut Vec<u8>, d: usize, m: usize) -> std::result::Result<(), ()> {
    if d == 0 || d > out.len() {
        return Err(());
    }
    let start = out.len() - d;
    if d >= m {
        out.extend_from_within(start..start + m);
    } else {
        for k in 0..m {
            let b = out[start + k];
            out.push(b);
        }
    }
    Ok(())
}

/// Decode a complete LZVN stream that must produce exactly `expected`
/// bytes.
pub fn decode(src: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected);
    decode_into(src, &mut out, expected)?;
    if out.len() != expected {
        return Err(bad(format!(
            "lzvn: stream decodes to {} bytes, {expected} expected",
            out.len()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const END: [u8; 8] = [6, 0, 0, 0, 0, 0, 0, 0];

    fn s(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn literals_and_matches() {
        // sml_l "abc", then sml_d L=0 M=3 D=3 (0b00_000_000, 3), then pre_d L=1 'x' M=4
        let src = s(&[&[0xE3], b"abc", &[0x00, 0x03], &[0x4E], b"x", &END]);
        // pre_d: LL=01 MMM=001 110 = 0b01001110 = 0x4E: L=1, M=4, D=3
        assert_eq!(decode(&src, 3 + 3 + 1 + 4).unwrap(), b"abcabcxbcxb");
    }

    #[test]
    fn overlapping_match_repeats() {
        // 'a' then sml_m with previous distance unset: invalid
        let bad_src = s(&[&[0xE1], b"a", &[0xF5], &END]);
        assert!(decode(&bad_src, 6).is_err());
        // sml_d L=1 'a' M=5 D=1: 0b01_010_000 0x01 -> L=1, M=2+3=5
        let src = s(&[&[0x50, 0x01], b"a", &END]);
        assert_eq!(decode(&src, 6).unwrap(), b"aaaaaa");
    }

    #[test]
    fn medium_and_large_distance() {
        let lit: Vec<u8> = (0..20u8).collect();
        // lrg_l: 0xE0, L-16
        let mut src = vec![0xE0, 4];
        src.extend_from_slice(&lit);
        // lrg_d L=0 M=3 D=20: 0b00_000_111, D le16
        src.extend_from_slice(&[0x07, 20, 0]);
        // med_d L=0 MMM=000 + low bits 01 -> M=1+3=4, D=10: w = (10<<2)|1
        let w: u16 = (10 << 2) | 1;
        src.extend_from_slice(&[0xA0, w as u8, (w >> 8) as u8]);
        // lrg_m M = 16+2 with previous distance 10
        src.extend_from_slice(&[0xF0, 2]);
        src.extend_from_slice(&END);
        let mut want = lit.clone();
        want.extend_from_slice(&lit[0..3]);
        for _ in 0..(4 + 18) {
            let b = want[want.len() - 10];
            want.push(b);
        }
        assert_eq!(decode(&src, want.len()).unwrap(), want);
    }

    #[test]
    fn hostile_streams_are_errors() {
        // distance beyond the output
        assert!(decode(&s(&[&[0xE1], b"a", &[0x00, 0x05], &END]), 4).is_err());
        // output larger than expected
        assert!(decode(&s(&[&[0xE3], b"abc", &END]), 2).is_err());
        // shorter than expected
        assert!(decode(&s(&[&[0xE3], b"abc", &END]), 4).is_err());
        // truncated literal, opcode, end of stream
        assert!(decode(&[0xE3, b'a'], 3).is_err());
        assert!(decode(&[0xF0], 3).is_err());
        assert!(decode(&[0x06, 0, 0], 0).is_err());
        // undefined opcodes
        for op in [0x1E, 0x3E, 0x70, 0x7F, 0xD0, 0xDF] {
            assert!(decode(&s(&[&[op, 0, 0], &END]), 0).is_err(), "{op:#x}");
        }
        // empty stream decodes to nothing
        assert_eq!(decode(&END, 0).unwrap(), b"");
        assert_eq!(decode(&[], 0).unwrap(), b"");
    }

    #[test]
    fn nops_are_skipped() {
        let src = s(&[&[0x0E, 0x16, 0xE2], b"hi", &[0x0E], &END]);
        assert_eq!(decode(&src, 2).unwrap(), b"hi");
    }
}
