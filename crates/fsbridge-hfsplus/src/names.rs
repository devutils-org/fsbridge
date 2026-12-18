//! HFS+ names: UTF-16 (as stored, normally NFD) to FSBridge names, and the
//! catalog key orderings.
//!
//! * HFS+ (`H+`) and HFSX with key compare type `0xCF` order names with
//!   Apple's `FastUnicodeCompare`: a case-folding comparison that skips
//!   "ignorable" code points and sorts U+0000 last.
//! * HFSX with key compare type `0xBC` compares UTF-16 code units in binary.
//!
//! The case-folding function below is written from Unicode case data, not
//! copied from Apple's table: it folds exactly the characters the HFS+
//! table folds (the Unicode 2.0-era letters of the Latin, Greek, Cyrillic,
//! Armenian and Georgian blocks, Roman numerals and full-width Latin
//! letters), but not precomposed letters (HFS+ names are decomposed). It
//! was checked exhaustively (all 65 536 code units) against the HFS+
//! case-folding table as shipped by NetBSD's libhfs (see the crate tests).

use std::cmp::Ordering;

/// Code points FastUnicodeCompare ignores entirely.
fn ignorable(c: u16) -> bool {
    matches!(c, 0x200C..=0x200F | 0x202A..=0x202E | 0x206A..=0x206F | 0xFEFF)
}

/// Ranges of code units that HFS+ folds to lower case (when Unicode has a
/// simple lower-case mapping and no canonical decomposition).
const FOLD_RANGES: &[(u16, u16)] = &[
    (0x0041, 0x005A),
    (0x00C6, 0x00C6),
    (0x00D0, 0x00D0),
    (0x00D8, 0x00D8),
    (0x00DE, 0x00DE),
    (0x0110, 0x0110),
    (0x0126, 0x0126),
    (0x0132, 0x0132),
    (0x013F, 0x0141),
    (0x014A, 0x014A),
    (0x0152, 0x0152),
    (0x0166, 0x0166),
    (0x0181, 0x018B),
    (0x018E, 0x0198),
    (0x019C, 0x019F),
    (0x01A2, 0x01A4),
    (0x01A7, 0x01A9),
    (0x01AC, 0x01AE),
    (0x01B1, 0x01B8),
    (0x01BC, 0x01BC),
    (0x01C4, 0x01CB),
    (0x01E4, 0x01E4),
    (0x01F1, 0x01F2),
    (0x0391, 0x03A9),
    (0x03E2, 0x03EE),
    (0x0402, 0x040B),
    (0x040F, 0x042F),
    (0x0460, 0x0474),
    (0x0478, 0x0480),
    (0x0490, 0x04BE),
    (0x04C3, 0x04C3),
    (0x04C7, 0x04C7),
    (0x04CB, 0x04CB),
    (0x0531, 0x0556),
    (0x2160, 0x216F),
    (0xFF21, 0xFF3A),
];

/// HFS+ case folding of one UTF-16 code unit: 0 = ignorable, U+0000 sorts
/// after everything (0xFFFF).
pub fn fold(c: u16) -> u16 {
    match c {
        0 => 0xFFFF,
        _ if ignorable(c) => 0,
        // Canonically decomposable Cyrillic letters inside folded ranges.
        0x0403 | 0x0407 | 0x0419 => c,
        // Georgian capitals fold to the Mkhedruli letters.
        0x10A0..=0x10C5 => c + 0x30,
        _ => {
            let i = FOLD_RANGES.partition_point(|r| r.1 < c);
            match FOLD_RANGES.get(i) {
                Some(&(lo, _)) if lo <= c => {
                    let ch = char::from_u32(u32::from(c)).unwrap_or('\0');
                    let mut l = ch.to_lowercase();
                    match (l.next(), l.next()) {
                        (Some(x), None) if (x as u32) < 0x1_0000 => x as u16,
                        _ => c,
                    }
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

    /// Exhaustive check against the HFS+ case-folding table exported as one
    /// decimal value per line (65 536 lines, e.g. produced from NetBSD's
    /// libhfs `hfs_gcft`). Not run by default: the table is not shipped here.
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
        let diffs: Vec<_> = (0..=u16::MAX)
            .filter(|&c| fold(c) != t[c as usize])
            .map(|c| format!("{c:04X}: {:04X} != {:04X}", fold(c), t[c as usize]))
            .collect();
        assert!(diffs.is_empty(), "{} differences: {diffs:?}", diffs.len());
    }
}
