//! Name validity, deterministic translation and collision keys.

use fsbridge_core::{caps::NameEncoding, CaseSensitivity, FsName, NameRules};
use serde::Serialize;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "detail")]
pub enum NameProblem {
    NotUnicode,
    ForbiddenChar(char),
    ControlChar,
    ReservedName,
    TrailingDotOrSpace,
    TooLong(usize),
}

impl std::fmt::Display for NameProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NameProblem::NotUnicode => write!(f, "name is not valid UTF-8"),
            NameProblem::ForbiddenChar(c) => write!(f, "forbidden character {c:?}"),
            NameProblem::ControlChar => write!(f, "control character"),
            NameProblem::ReservedName => write!(f, "reserved device name"),
            NameProblem::TrailingDotOrSpace => write!(f, "trailing dot or space"),
            NameProblem::TooLong(n) => write!(f, "name too long ({n} units)"),
        }
    }
}

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "COM¹", "COM²",
    "COM³", "LPT¹", "LPT²", "LPT³", "CONIN$", "CONOUT$",
];

fn is_reserved(s: &str) -> bool {
    let base = s.split('.').next().unwrap_or("").trim_end_matches(' ');
    RESERVED.iter().any(|r| r.eq_ignore_ascii_case(base))
}

/// Length in the destination's unit.
pub fn name_len(s: &str, enc: NameEncoding) -> usize {
    match enc {
        NameEncoding::Utf16 => s.encode_utf16().count(),
        _ => s.len(),
    }
}

pub fn validate(name: &FsName, rules: &NameRules) -> Vec<NameProblem> {
    let mut out = Vec::new();
    let s = match name.to_str() {
        Some(s) => s,
        None => {
            if rules.encoding != NameEncoding::Bytes {
                out.push(NameProblem::NotUnicode);
            }
            if name.as_bytes().len() > rules.max_name_len {
                out.push(NameProblem::TooLong(name.as_bytes().len()));
            }
            return out;
        }
    };
    for c in s.chars() {
        if rules.forbidden_chars.contains(&c) {
            out.push(NameProblem::ForbiddenChar(c));
        } else if rules.forbid_control && (c as u32) < 0x20 {
            out.push(NameProblem::ControlChar);
        }
    }
    if rules.reserved_names && is_reserved(s) {
        out.push(NameProblem::ReservedName);
    }
    if rules.no_trailing_dot_space && (s.ends_with('.') || s.ends_with(' ')) {
        out.push(NameProblem::TrailingDotOrSpace);
    }
    let len = name_len(s, rules.encoding);
    if len > rules.max_name_len {
        out.push(NameProblem::TooLong(len));
    }
    out.dedup();
    out
}

fn fullwidth(c: char) -> char {
    match c {
        '<' => '\u{FF1C}',
        '>' => '\u{FF1E}',
        ':' => '\u{FF1A}',
        '"' => '\u{FF02}',
        '\\' => '\u{FF3C}',
        '|' => '\u{FF5C}',
        '?' => '\u{FF1F}',
        '*' => '\u{FF0A}',
        c => c,
    }
}

/// Deterministically translate a name into one valid under `rules`.
/// Returns `None` if no change is needed. The translation is not meant to be
/// inverted mechanically: the original bytes are kept in the sidecar
/// manifest (preserve policy) and in the transfer report.
pub fn translate(name: &FsName, rules: &NameRules) -> Option<FsName> {
    let problems = validate(name, rules);
    if problems.is_empty() {
        return None;
    }
    // 1. bytes -> text
    let mut s = String::new();
    let mut bytes = name.as_bytes();
    while !bytes.is_empty() {
        match std::str::from_utf8(bytes) {
            Ok(v) => {
                s.push_str(v);
                break;
            }
            Err(e) => {
                let (ok, rest) = bytes.split_at(e.valid_up_to());
                s.push_str(std::str::from_utf8(ok).unwrap_or(""));
                let bad = e.error_len().unwrap_or(rest.len());
                for b in &rest[..bad] {
                    s.push_str(&format!("%{b:02X}"));
                }
                bytes = &rest[bad..];
            }
        }
    }
    // 2. characters
    let mut t: String = s
        .chars()
        .map(|c| {
            if rules.forbidden_chars.contains(&c) {
                fullwidth(c)
            } else if rules.forbid_control && (c as u32) < 0x20 {
                char::from_u32(0x2400 + c as u32).unwrap_or('_')
            } else {
                c
            }
        })
        .collect();
    // 3. reserved names: CON.txt -> CON_.txt
    if rules.reserved_names && is_reserved(&t) {
        let (base, ext) = match t.find('.') {
            Some(i) => (t[..i].to_string(), t[i..].to_string()),
            None => (t.clone(), String::new()),
        };
        t = format!("{base}_{ext}");
    }
    // 4. trailing dot / space
    if rules.no_trailing_dot_space && (t.ends_with('.') || t.ends_with(' ')) {
        let c = t.pop().unwrap();
        t.push(if c == '.' { '\u{FF0E}' } else { '\u{2420}' });
    }
    // 5. length: keep extension, add a short hash for uniqueness.
    if name_len(&t, rules.encoding) > rules.max_name_len {
        let h = blake3::hash(name.as_bytes()).to_hex();
        let suffix = format!("~{}", &h[..8]);
        let ext = t
            .rfind('.')
            .map(|i| t[i..].to_string())
            .filter(|e| e.chars().count() <= 16)
            .unwrap_or_default();
        let budget = rules
            .max_name_len
            .saturating_sub(name_len(&suffix, rules.encoding) + name_len(&ext, rules.encoding));
        let mut base = String::new();
        for c in t[..t.len() - ext.len()].chars() {
            if name_len(&base, rules.encoding)
                + name_len(c.encode_utf8(&mut [0; 4]), rules.encoding)
                > budget
            {
                break;
            }
            base.push(c);
        }
        t = format!("{base}{suffix}{ext}");
    }
    FsName::new(t)
}

/// Key under which the destination considers two names identical.
pub fn collision_key(name: &FsName, rules: &NameRules) -> Vec<u8> {
    let Some(s) = name.to_str() else {
        return name.as_bytes().to_vec();
    };
    let norm: String = match rules.normalization.as_str() {
        "nfd" | "insensitive" => s.nfd().collect(),
        _ => s.to_string(),
    };
    let folded: String = match rules.case {
        CaseSensitivity::Sensitive => norm,
        CaseSensitivity::InsensitivePreserving => norm
            .chars()
            .map(|c| {
                let mut up = c.to_uppercase();
                match (up.next(), up.next()) {
                    (Some(u), None) => u,
                    _ => c, // multi-char mappings (ß) are not folded by NTFS/APFS simple folding
                }
            })
            .collect(),
    };
    folded.into_bytes()
}

/// Derive a non-colliding alternative: `name (fsbridge-N).ext`.
pub fn dedupe(name: &FsName, n: u32) -> FsName {
    let s = name.to_string_lossy();
    let (base, ext) = match s.rfind('.') {
        Some(i) if i > 0 => (&s[..i], &s[i..]),
        _ => (s.as_str(), ""),
    };
    FsName::new(format!("{base} (fsbridge-{n}){ext}")).expect("valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn n(s: &str) -> FsName {
        FsName::new(s).unwrap()
    }

    #[test]
    fn windows_rules() {
        let w = NameRules::windows();
        assert!(validate(&n("ok.txt"), &w).is_empty());
        assert_eq!(
            validate(&n("a:b"), &w),
            vec![NameProblem::ForbiddenChar(':')]
        );
        assert_eq!(validate(&n("con.txt"), &w), vec![NameProblem::ReservedName]);
        assert_eq!(
            validate(&n("dot."), &w),
            vec![NameProblem::TrailingDotOrSpace]
        );
        assert_eq!(
            translate(&n("a:b?"), &w).unwrap().to_str().unwrap(),
            "a\u{FF1A}b\u{FF1F}"
        );
        assert_eq!(
            translate(&n("CON.txt"), &w).unwrap().to_str().unwrap(),
            "CON_.txt"
        );
        let bad = FsName::new(vec![b'a', 0xFF]).unwrap();
        assert_eq!(translate(&bad, &w).unwrap().to_str().unwrap(), "a%FF");
    }

    #[test]
    fn keys() {
        let w = NameRules::windows();
        assert_eq!(
            collision_key(&n("README"), &w),
            collision_key(&n("readme"), &w)
        );
        let m = NameRules::macos_apfs();
        assert_eq!(
            collision_key(&n("caf\u{e9}"), &m),
            collision_key(&n("cafe\u{301}"), &m)
        );
        let p = NameRules::posix();
        assert_ne!(
            collision_key(&n("caf\u{e9}"), &p),
            collision_key(&n("cafe\u{301}"), &p)
        );
    }

    proptest! {
        /// Translation always yields a valid name.
        #[test]
        fn translate_produces_valid(bytes in proptest::collection::vec(1u8..=255, 1..400)) {
            prop_assume!(!bytes.contains(&b'/'));
            let Some(name) = FsName::new(bytes) else { return Ok(()); };
            for rules in [NameRules::windows(), NameRules::macos_apfs(), NameRules::posix()] {
                let t = translate(&name, &rules).unwrap_or(name.clone());
                prop_assert!(validate(&t, &rules).is_empty(), "{:?} -> {:?}: {:?}", name, t, validate(&t, &rules));
            }
        }
    }
}
