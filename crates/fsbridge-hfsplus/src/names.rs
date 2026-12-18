//! HFS+ names: UTF-16 (as stored, normally NFD) to FSBridge names, and the
//! catalog key orderings.
//!
//! * HFS+ (`H+`) and HFSX with key compare type `0xCF` order names with
//!   Apple's `FastUnicodeCompare`: a case-folding comparison that skips
//!   "ignorable" code points and sorts U+0000 last.
//! * HFSX with key compare type `0xBC` compares UTF-16 code units in binary.
//!
//! The case-folding table below is explicit (it does not depend on the
//! Unicode version of the Rust toolchain). It folds the Unicode 2.0-era
//! capitals of the Latin, Greek, Cyrillic, Armenian and Georgian blocks,
//! Roman numerals and full-width Latin letters, but not precomposed
//! letters (HFS+ names are decomposed). It was generated from, and checked
//! exhaustively (all 65 536 code units) against, the HFS+ case-folding
//! table as shipped in hfsfuse's copy of NetBSD's libhfs. That table is not
//! redistributed here; the crate tests instead pin the BLAKE3 digest of the
//! whole 65 536-entry mapping (`FOLD_TABLE_BLAKE3`), which is the digest of
//! the reference table, so any change to [`fold`] fails `cargo test`, and
//! the ignored test `fold_matches_reference_table` re-checks the digest and
//! every entry when the reference table is supplied.

use std::cmp::Ordering;

/// Code points FastUnicodeCompare ignores entirely.
fn ignorable(c: u16) -> bool {
    matches!(c, 0x200C..=0x200F | 0x202A..=0x202E | 0x206A..=0x206F | 0xFEFF)
}

/// HFS+ case folding as runs `(first, last, step, delta)`: every code unit
/// `c` in `first..=last` with `(c - first) % step == 0` folds to
/// `c + delta`. Sorted, non-overlapping.
const FOLD_RUNS: &[(u16, u16, u16, u16)] = &[
    (0x0041, 0x005A, 1, 32),
    (0x00C6, 0x00C6, 1, 32),
    (0x00D0, 0x00D0, 1, 32),
    (0x00D8, 0x00D8, 1, 32),
    (0x00DE, 0x00DE, 1, 32),
    (0x0110, 0x0110, 1, 1),
    (0x0126, 0x0126, 1, 1),
    (0x0132, 0x0132, 1, 1),
    (0x013F, 0x0141, 2, 1),
    (0x014A, 0x014A, 1, 1),
    (0x0152, 0x0152, 1, 1),
    (0x0166, 0x0166, 1, 1),
    (0x0181, 0x0181, 1, 210),
    (0x0182, 0x0184, 2, 1),
    (0x0186, 0x0186, 1, 206),
    (0x0187, 0x0187, 1, 1),
    (0x0189, 0x018A, 1, 205),
    (0x018B, 0x018B, 1, 1),
    (0x018E, 0x018E, 1, 79),
    (0x018F, 0x018F, 1, 202),
    (0x0190, 0x0190, 1, 203),
    (0x0191, 0x0191, 1, 1),
    (0x0193, 0x0193, 1, 205),
    (0x0194, 0x0194, 1, 207),
    (0x0196, 0x0196, 1, 211),
    (0x0197, 0x0197, 1, 209),
    (0x0198, 0x0198, 1, 1),
    (0x019C, 0x019C, 1, 211),
    (0x019D, 0x019D, 1, 213),
    (0x019F, 0x019F, 1, 214),
    (0x01A2, 0x01A4, 2, 1),
    (0x01A7, 0x01A7, 1, 1),
    (0x01A9, 0x01A9, 1, 218),
    (0x01AC, 0x01AC, 1, 1),
    (0x01AE, 0x01AE, 1, 218),
    (0x01B1, 0x01B2, 1, 217),
    (0x01B3, 0x01B5, 2, 1),
    (0x01B7, 0x01B7, 1, 219),
    (0x01B8, 0x01B8, 1, 1),
    (0x01BC, 0x01BC, 1, 1),
    (0x01C4, 0x01C4, 1, 2),
    (0x01C5, 0x01C5, 1, 1),
    (0x01C7, 0x01C7, 1, 2),
    (0x01C8, 0x01C8, 1, 1),
    (0x01CA, 0x01CA, 1, 2),
    (0x01CB, 0x01CB, 1, 1),
    (0x01E4, 0x01E4, 1, 1),
    (0x01F1, 0x01F1, 1, 2),
    (0x01F2, 0x01F2, 1, 1),
    (0x0391, 0x03A1, 1, 32),
    (0x03A3, 0x03A9, 1, 32),
    (0x03E2, 0x03EE, 2, 1),
    (0x0402, 0x0404, 2, 80),
    (0x0405, 0x0406, 1, 80),
    (0x0408, 0x040B, 1, 80),
    (0x040F, 0x040F, 1, 80),
    (0x0410, 0x0418, 1, 32),
    (0x041A, 0x042F, 1, 32),
    (0x0460, 0x0474, 2, 1),
    (0x0478, 0x0480, 2, 1),
    (0x0490, 0x04BE, 2, 1),
    (0x04C3, 0x04C3, 1, 1),
    (0x04C7, 0x04C7, 1, 1),
    (0x04CB, 0x04CB, 1, 1),
    (0x0531, 0x0556, 1, 48),
    (0x10A0, 0x10C5, 1, 48),
    (0x2160, 0x216F, 1, 16),
    (0xFF21, 0xFF3A, 1, 32),
];

/// HFS+ case folding of one UTF-16 code unit: 0 = ignorable, U+0000 sorts
/// after everything (0xFFFF).
pub fn fold(c: u16) -> u16 {
    match c {
        0 => 0xFFFF,
        _ if ignorable(c) => 0,
        _ => {
            let i = FOLD_RUNS.partition_point(|r| r.1 < c);
            match FOLD_RUNS.get(i) {
                Some(&(lo, _, step, delta)) if lo <= c && (c - lo).is_multiple_of(step) => {
                    c + delta
                }
                _ => c,
            }
        }
    }
}

/// Apple's FastUnicodeCompare (case-insensitive, ignorable-skipping).
pub fn fast_unicode_compare(a: &[u16], b: &[u16]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    loop {
        let mut ca = 0;
        while ca == 0 && i < a.len() {
            ca = fold(a[i]);
            i += 1;
        }
        let mut cb = 0;
        while cb == 0 && j < b.len() {
            cb = fold(b[j]);
            j += 1;
        }
        if ca != cb {
            return ca.cmp(&cb);
        }
        if ca == 0 {
            return Ordering::Equal;
        }
    }
}

/// HFSX binary comparison.
pub fn binary_compare(a: &[u16], b: &[u16]) -> Ordering {
    a.cmp(b)
}

/// Decode a big-endian UTF-16 byte string into code units.
pub fn units_be(b: &[u8]) -> Vec<u16> {
    b.chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect()
}

/// Convert a catalog name to the bytes FSBridge exposes, as the macOS BSD
/// layer and the Linux hfsplus driver do: `/` (legal in HFS+ names, the
/// Carbon separator being `:`) becomes `:`, U+0000 becomes U+2400. Unpaired
/// surrogates are kept as WTF-8 so distinct names never collapse. No
/// Unicode normalization is applied: names stay as stored (NFD).
pub fn to_bytes(units: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    for r in char::decode_utf16(units.iter().copied()) {
        match r {
            Ok(c) => {
                let c = match c {
                    '/' => ':',
                    '\0' => '\u{2400}',
                    c => c,
                };
                let mut b = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            }
            Err(e) => {
                let u = u32::from(e.unpaired_surrogate());
                out.push(0xE0 | (u >> 12) as u8);
                out.push(0x80 | ((u >> 6) & 0x3F) as u8);
                out.push(0x80 | (u & 0x3F) as u8);
            }
        }
    }
    out
}

/// Inverse of [`to_bytes`] for valid UTF-8 input (`:` becomes `/`, U+2400
/// becomes U+0000). `None` for names that are not valid UTF-8.
pub fn from_bytes(b: &[u8]) -> Option<Vec<u16>> {
    let s = std::str::from_utf8(b).ok()?;
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        let c = match c {
            ':' => '/',
            '\u{2400}' => '\0',
            c => c,
        };
        let mut buf = [0u16; 2];
        out.extend_from_slice(c.encode_utf16(&mut buf));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_basics() {
        assert_eq!(fold(u16::from(b'A')), u16::from(b'a'));
        assert_eq!(fold(0x00C0), 0x00C0); // precomposed: never folded
        assert_eq!(fold(0x00C6), 0x00E6);
        assert_eq!(fold(0x03A3), 0x03C3);
        assert_eq!(fold(0x0419), 0x0419);
        assert_eq!(fold(0x0418), 0x0438);
        assert_eq!(fold(0x10A0), 0x10D0);
        assert_eq!(fold(0xFF21), 0xFF41);
        assert_eq!(fold(0x200D), 0);
        assert_eq!(fold(0), 0xFFFF);
        assert_eq!(fold(0x212A), 0x212A); // Kelvin sign: not folded by HFS+
    }

    #[test]
    fn compare() {
        let u = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(fast_unicode_compare(&u("ABC"), &u("abc")), Ordering::Equal);
        assert_eq!(
            fast_unicode_compare(&u("a\u{200D}b"), &u("AB")),
            Ordering::Equal
        );
        assert_eq!(fast_unicode_compare(&u("a"), &u("ab")), Ordering::Less);
        // The private-data folder (four NULs) sorts after every name.
        assert_eq!(
            fast_unicode_compare(&u("\0\0\0\0HFS+ Private Data"), &u("zzz")),
            Ordering::Greater
        );
        assert_eq!(binary_compare(&u("B"), &u("a")), Ordering::Less);
    }

    #[test]
    fn name_mapping_roundtrip() {
        let units: Vec<u16> = "a/b\0c".encode_utf16().collect();
        let b = to_bytes(&units);
        assert_eq!(b, "a:b\u{2400}c".as_bytes());
        assert_eq!(from_bytes(&b).unwrap(), units);
        // Unpaired surrogate: kept distinct.
        assert_ne!(to_bytes(&[0xD800]), to_bytes(&[0xDC00]));
    }

    /// BLAKE3 of the reference HFS+ case-folding table (65 536 entries,
    /// each a little-endian u16), see the module documentation.
    const FOLD_TABLE_BLAKE3: &str =
        "f2333a122461ffcd7466e7348450920744a2b014d1208f65afb64ddde9d6caea";

    fn table_digest(t: impl Iterator<Item = u16>) -> String {
        let mut h = blake3::Hasher::new();
        for v in t {
            h.update(&v.to_le_bytes());
        }
        h.finalize().to_hex().to_string()
    }

    /// Exhaustive: [`fold`] over all 65 536 code units equals the reference
    /// table (pinned by its digest). Runs in CI.
    #[test]
    fn fold_matches_reference_digest() {
        assert_eq!(table_digest((0..=u16::MAX).map(fold)), FOLD_TABLE_BLAKE3);
    }

    /// Runs are sorted, non-overlapping and never fold to an ignorable.
    #[test]
    fn fold_runs_well_formed() {
        for w in FOLD_RUNS.windows(2) {
            assert!(w[0].1 < w[1].0, "{w:?}");
        }
        for &(lo, hi, step, delta) in FOLD_RUNS {
            assert!(lo <= hi && step >= 1 && (hi - lo).is_multiple_of(step));
            assert!(hi.checked_add(delta).is_some());
        }
    }

    /// Exhaustive check against the HFS+ case-folding table exported as one
    /// decimal value per line (65 536 lines, e.g. produced from libhfs's
    /// `hfs_gcft` in hfsfuse). Not run by default: the table is not shipped
    /// here; its digest is pinned in [`FOLD_TABLE_BLAKE3`] instead.
    #[test]
    #[ignore = "needs HFSPLUS_FOLD_ORACLE=<file>"]
    fn fold_matches_reference_table() {
        let p = std::env::var("HFSPLUS_FOLD_ORACLE").expect("HFSPLUS_FOLD_ORACLE");
        let t: Vec<u16> = std::fs::read_to_string(p)
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(t.len(), 65536);
        assert_eq!(table_digest(t.iter().copied()), FOLD_TABLE_BLAKE3);
        let diffs: Vec<_> = (0..=u16::MAX)
            .filter(|&c| fold(c) != t[c as usize])
            .map(|c| format!("{c:04X}: {:04X} != {:04X}", fold(c), t[c as usize]))
            .collect();
        assert!(diffs.is_empty(), "{} differences: {diffs:?}", diffs.len());
    }
}
