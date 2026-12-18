//! exFAT up-case tables (Microsoft exFAT specification, section 7.2) and the
//! case-insensitive name comparison built on them.
//!
//! * [`UpcaseTable::parse`] decodes a table as stored on a volume, in either
//!   the uncompressed or the compressed (`FFFFh, count` identity runs)
//!   format, and validates it: `TableChecksum` (7.2.2), the 128 mandatory
//!   mappings of Table 24 (7.2.5: "an up-case table which has any other
//!   character mapping for any of the first 128 Unicode characters is
//!   invalid") and coverage of the whole BMP (7.2.5.1). Like the Linux exfat
//!   driver, a table that stops at U+FFFE is accepted (U+FFFF, a
//!   noncharacter, then maps to itself).
//! * [`UpcaseTable::recommended`] is the specification's recommended table
//!   (Table 25, `TableChecksum` E619D30Dh), byte for byte as `mkfs.exfat`
//!   (exfatprogs) and Windows record it. The FAT reader uses it to fold long
//!   names, since FAT itself stores no up-case table.
//! * [`name_hash`] is the `NameHash` of the stream extension entry (7.6.4).
//!
//! Up-casing is a 1:1 mapping of UTF-16 code units: no full case folding
//! (`ß` stays `ß`), no locale rules (Turkish `ı`/`i` are not merged with `I`),
//! surrogate halves map to themselves.

use std::sync::OnceLock;

/// `TableChecksum` of the recommended (compressed) up-case table.
pub const RECOMMENDED_CHECKSUM: u32 = 0xE619_D30D;

static RECOMMENDED_RAW: &[u8] = include_bytes!("upcase_recommended.bin");

/// Longest accepted on-disk table: an uncompressed table of 65536 entries.
pub const MAX_TABLE_BYTES: u64 = 0x2_0000;

/// A decoded up-case table (65536 entries).
#[derive(Clone)]
pub struct UpcaseTable {
    map: Vec<u16>,
}

impl std::fmt::Debug for UpcaseTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mapped = self
            .map
            .iter()
            .enumerate()
            .filter(|(i, &u)| *i != usize::from(u))
            .count();
        write!(f, "UpcaseTable({mapped} non-identity mappings)")
    }
}

/// `TableChecksum` (exFAT specification, Figure 3 / section 7.2.2).
pub fn table_checksum(raw: &[u8]) -> u32 {
    raw.iter().fold(0u32, |c, &b| {
        (if c & 1 != 0 { 0x8000_0000u32 } else { 0 })
            .wrapping_add(c >> 1)
            .wrapping_add(u32::from(b))
    })
}

/// `NameHash` of an already up-cased name (section 7.6.4, Figure 4): the
/// hash runs over the little-endian bytes of the UTF-16 code units.
pub fn name_hash(upcased: &[u16]) -> u16 {
    let mut h: u16 = 0;
    for u in upcased {
        for b in u.to_le_bytes() {
            h = (if h & 1 != 0 { 0x8000u16 } else { 0 })
                .wrapping_add(h >> 1)
                .wrapping_add(u16::from(b));
        }
    }
    h
}

/// Mandatory mapping of the first 128 characters (Table 24).
pub fn mandatory_upcase(u: u16) -> u16 {
    if (0x61..=0x7A).contains(&u) {
        u - 0x20
    } else {
        u
    }
}

impl UpcaseTable {
    /// Decode and validate an on-disk table. `Err` carries a human-readable
    /// reason; the caller decides what to do with an unusable table.
    pub fn parse(raw: &[u8], expected_checksum: u32) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("empty up-case table".into());
        }
        if raw.len() as u64 > MAX_TABLE_BYTES {
            return Err(format!(
                "up-case table of {} bytes is larger than an uncompressed table",
                raw.len()
            ));
        }
        if !raw.len().is_multiple_of(2) {
            return Err(format!("up-case table length {} is odd", raw.len()));
        }
        let sum = table_checksum(raw);
        if sum != expected_checksum {
            return Err(format!(
                "up-case table checksum mismatch (recorded {expected_checksum:#010x}, computed {sum:#010x})"
            ));
        }
        let mut map: Vec<u16> = (0..=u16::MAX).collect();
        // Same decoding for both formats (as the Linux driver does): a value
        // equal to its own index is an identity mapping, FFFFh at any other
        // index starts an identity run whose length follows.
        let mut index: u32 = 0;
        let mut run_next = false;
        for c in raw.chunks_exact(2) {
            let v = u16::from_le_bytes([c[0], c[1]]);
            if index > 0xFFFF {
                return Err("up-case table has data past U+FFFF".into());
            }
            if run_next {
                run_next = false;
                index += u32::from(v);
                if index > 0x1_0000 {
                    return Err("up-case table identity run goes past U+FFFF".into());
                }
            } else if u32::from(v) == index {
                index += 1;
            } else if v == 0xFFFF {
                run_next = true;
            } else {
                map[index as usize] = v;
                index += 1;
            }
        }
        if run_next {
            return Err("up-case table ends inside an identity run marker".into());
        }
        if index < 0xFFFF {
            return Err(format!(
                "up-case table covers only U+0000..U+{:04X} (the whole BMP is required)",
                index.saturating_sub(1)
            ));
        }
        for u in 0u16..128 {
            if map[usize::from(u)] != mandatory_upcase(u) {
                return Err(format!(
                    "up-case table maps U+{u:04X} to U+{:04X}, against the mandatory mapping",
                    map[usize::from(u)]
                ));
            }
        }
        Ok(Self { map })
    }

    /// The specification's recommended table (Table 25).
    pub fn recommended() -> &'static UpcaseTable {
        static T: OnceLock<UpcaseTable> = OnceLock::new();
        T.get_or_init(|| {
            UpcaseTable::parse(RECOMMENDED_RAW, RECOMMENDED_CHECKSUM)
                .expect("embedded recommended up-case table is valid")
        })
    }

    /// Raw bytes of the recommended table as recorded on disk.
    pub fn recommended_raw() -> &'static [u8] {
        RECOMMENDED_RAW
    }

    #[inline]
    pub fn upcase(&self, u: u16) -> u16 {
        self.map[usize::from(u)]
    }

    pub fn upcase_all(&self, units: &[u16]) -> Vec<u16> {
        units.iter().map(|&u| self.upcase(u)).collect()
    }

    /// Up-cased equality of two names.
    pub fn eq_ignore_case(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(&x, &y)| self.upcase(x) == self.upcase(y))
    }
}

/// Comparison of two names when no valid up-case table is available, using
/// only the mandatory mappings (section 7.2.5, partial up-casing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialMatch {
    /// Equal under any valid up-case table.
    Equal,
    /// Equal or not depending on the (unknown) mappings of characters
    /// outside U+0000..U+007F.
    Unknown,
    /// Different under any valid up-case table.
    Different,
}

pub fn partial_compare(a: &[u16], b: &[u16]) -> PartialMatch {
    if a.len() != b.len() {
        return PartialMatch::Different;
    }
    let mut unknown = false;
    for (&x, &y) in a.iter().zip(b) {
        if x == y {
            continue;
        }
        if x < 0x80 && y < 0x80 {
            if mandatory_upcase(x) != mandatory_upcase(y) {
                return PartialMatch::Different;
            }
        } else {
            // A non-mandatory character may map to anything, even to an
            // ASCII letter.
            unknown = true;
        }
    }
    if unknown {
        PartialMatch::Unknown
    } else {
        PartialMatch::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(s: &str) -> String {
        let t = UpcaseTable::recommended();
        String::from_utf16(&t.upcase_all(&s.encode_utf16().collect::<Vec<_>>())).unwrap()
    }

    #[test]
    fn recommended_table_matches_the_specification_checksum() {
        assert_eq!(
            table_checksum(UpcaseTable::recommended_raw()),
            RECOMMENDED_CHECKSUM
        );
        assert_eq!(UpcaseTable::recommended_raw().len(), 5836);
        let t = UpcaseTable::recommended();
        let mapped = (0..=u16::MAX).filter(|&u| t.upcase(u) != u).count();
        // 26 ASCII letters + the rest of the BMP case pairs of Table 25.
        assert_eq!(mapped, 874);
    }

    #[test]
    fn recommended_folding() {
        assert_eq!(up("Latin_Ébène"), "LATIN_ÉBÈNE");
        assert_eq!(up("σοφίας"), "ΣΟΦΊΑΣ"); // final sigma too
        assert_eq!(up("жёлтый"), "ЖЁЛТЫЙ");
        assert_eq!(up("straße"), "STRAßE"); // no full folding
        assert_eq!(up("ẞ"), "ẞ"); // capital sharp s is not related to ß
        assert_eq!(up("ı"), "ı"); // dotless i is not folded to I
        assert_eq!(up("i"), "I");
        assert_eq!(up("İ"), "İ");
        assert_eq!(up("ａｂｃ"), "ＡＢＣ"); // full-width
        assert_eq!(up("ÿ"), "Ÿ");
        assert_eq!(up("µ"), "µ");
        assert_eq!(up("🚀"), "🚀"); // surrogates untouched
    }

    fn uncompressed(t: &UpcaseTable) -> Vec<u8> {
        t.map.iter().flat_map(|u| u.to_le_bytes()).collect()
    }

    #[test]
    fn uncompressed_and_compressed_forms_decode_identically() {
        let rec = UpcaseTable::recommended();
        let raw = uncompressed(rec);
        assert_eq!(raw.len() as u64, MAX_TABLE_BYTES);
        let t = UpcaseTable::parse(&raw, table_checksum(&raw)).unwrap();
        assert_eq!(t.map, rec.map);
        // Fully compressed: mappings for a..z only, then one identity run.
        let mut c: Vec<u16> = vec![0xFFFF, 0x61];
        c.extend(0x41..=0x5A);
        c.extend([0xFFFF, (0x1_0000u32 - 0x7B) as u16]);
        let raw: Vec<u8> = c.iter().flat_map(|u| u.to_le_bytes()).collect();
        let t = UpcaseTable::parse(&raw, table_checksum(&raw)).unwrap();
        assert_eq!(t.upcase(u16::from(b'q')), u16::from(b'Q'));
        assert_eq!(t.upcase(0xE9), 0xE9);
        assert_eq!(t.upcase(0xFFFF), 0xFFFF);
    }

    #[test]
    fn invalid_tables_are_rejected() {
        let rec = UpcaseTable::recommended_raw();
        // Checksum.
        let e = UpcaseTable::parse(rec, RECOMMENDED_CHECKSUM ^ 1).unwrap_err();
        assert!(e.contains("checksum"), "{e}");
        // Mandatory range: map U+0002 to 'B' (re-checksummed).
        let mut m = rec.to_vec();
        m[4..6].copy_from_slice(&0x42u16.to_le_bytes());
        let e = UpcaseTable::parse(&m, table_checksum(&m)).unwrap_err();
        assert!(e.contains("mandatory"), "{e}");
        // Coverage: drop the last 200 bytes.
        let s = &rec[..rec.len() - 200];
        let e = UpcaseTable::parse(s, table_checksum(s)).unwrap_err();
        assert!(e.contains("covers only"), "{e}");
        // Odd length, empty, oversized, dangling run marker, run overflow.
        assert!(UpcaseTable::parse(&rec[..5], table_checksum(&rec[..5])).is_err());
        assert!(UpcaseTable::parse(&[], 0).is_err());
        let big = vec![0u8; MAX_TABLE_BYTES as usize + 2];
        assert!(UpcaseTable::parse(&big, table_checksum(&big)).is_err());
        let d = [0xFFu8, 0xFF];
        assert!(UpcaseTable::parse(&d, table_checksum(&d)).is_err());
        let o: Vec<u8> = [0xFFFFu16, 0xFFFF, 0xFFFF, 0x10]
            .iter()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let e = UpcaseTable::parse(&o, table_checksum(&o)).unwrap_err();
        assert!(e.contains("past U+FFFF"), "{e}");
        // Data after full coverage.
        let mut x = uncompressed(UpcaseTable::recommended());
        x.extend_from_slice(&[0x41, 0]);
        assert!(UpcaseTable::parse(&x, table_checksum(&x)).is_err());
    }

    #[test]
    fn name_hash_of_upcased_names() {
        // Bytes of "A" (41 00): h = 0x41, then rotate: (0x41 odd) 0x8000 + 0x20 + 0.
        assert_eq!(name_hash(&[0x41]), 0x8020);
        assert_eq!(name_hash(&[]), 0);
    }

    #[test]
    fn partial_compare_is_conservative() {
        let u = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            partial_compare(&u("Readme"), &u("README")),
            PartialMatch::Equal
        );
        assert_eq!(partial_compare(&u("é_a"), &u("é_A")), PartialMatch::Equal);
        assert_eq!(partial_compare(&u("é"), &u("É")), PartialMatch::Unknown);
        assert_eq!(partial_compare(&u("Ａ"), &u("A")), PartialMatch::Unknown);
        assert_eq!(partial_compare(&u("ab"), &u("ac")), PartialMatch::Different);
        assert_eq!(partial_compare(&u("é"), &u("éé")), PartialMatch::Different);
        assert_eq!(
            partial_compare(&u("é_b"), &u("É_c")),
            PartialMatch::Different
        );
    }
}
