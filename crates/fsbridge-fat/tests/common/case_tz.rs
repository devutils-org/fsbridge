//! Case-insensitive lookup and UTC-offset validation against independent
//! oracles: the Linux kernel vfat/exfat drivers, mtools and fsck.exfat (see
//! `scripts/make-foreign-fixtures.sh --case-tz-build/--case-tz-oracle`).
//!
//! Shared by `fsbridge-fat/tests/case_tz.rs` (committed fixtures, no Docker)
//! and `fsbridge-cli/tests/lab_foreign.rs` (rebuilds everything in Docker
//! and opens the images through the engine).
#![allow(dead_code)]

use fsbridge_core::{FilesystemReader, FsError, ReaderExt, Timestamp, VPath};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// Files of the test volumes: (how, path). `both`: written by mtools to
/// fat.img and by the kernel exfat driver to exfat.img; `fat`: written to
/// fat.img only. Each file contains its own path. `x_Clash.txt` is renamed
/// to `É_clash.txt` by [`fat_patch`] (no driver creates a name differing
/// from `é_clash.txt` only by case).
pub const FILES: &[(&str, &str)] = &[
    ("both", "Latin_Ébène.txt"),
    ("both", "greek_Σοφίας.txt"),
    ("both", "cyr_Жёлтый.txt"),
    ("both", "german_Straße.txt"),
    ("both", "turk_dotless_ı.txt"),
    ("both", "turk_İstanbul.txt"),
    ("both", "fullwidth_ＡＢＣ.txt"),
    ("both", "plain_Readme.TXT"),
    ("both", "SHORT.TXT"),
    ("both", "Dir_Ünïcode/inner_Ωmega.txt"),
    ("both", "é_clash.txt"),
    ("fat", "x_Clash.txt"),
];

/// Looked-up names: exact names and case variants (Latin, Greek incl. final
/// sigma, Cyrillic, German ß/ẞ, Turkish dotted/dotless i, full-width), 8.3
/// aliases, nested paths, a trailing dot and a missing name.
pub const QUERIES: &[&str] = &[
    "Latin_Ébène.txt",
    "LATIN_éBÈNE.TXT",
    "latin_ébène.TXT",
    "latin_Ébène.txt",
    "greek_Σοφίας.txt",
    "GREEK_ΣΟΦΊΑΣ.TXT",
    "greek_σοφίαΣ.txt",
    "cyr_Жёлтый.txt",
    "CYR_ЖЁЛТЫЙ.txt",
    "cyr_жёлтый.txt",
    "german_Straße.txt",
    "GERMAN_STRASSE.txt",
    "german_STRAßE.TXT",
    "german_STRAẞE.TXT",
    "turk_dotless_ı.txt",
    "TURK_DOTLESS_I.txt",
    "TURK_DOTLESS_ı.TXT",
    "turk_İstanbul.txt",
    "turk_istanbul.txt",
    "TURK_İSTANBUL.TXT",
    "fullwidth_ＡＢＣ.txt",
    "FULLWIDTH_ａｂｃ.txt",
    "fullwidth_ABC.txt",
    "plain_Readme.TXT",
    "plain_readme.txt",
    "PLAIN_README.TXT",
    "PLAIN_~1.TXT",
    "plain_~1.txt",
    "plain_Readme.TXT.",
    "SHORT.TXT",
    "short.txt",
    "Short.Txt",
    "Dir_Ünïcode",
    "DIR_üNÏCODE",
    "Dir_Ünïcode/inner_Ωmega.txt",
    "DIR_ÜNÏCODE/INNER_ΩMEGA.TXT",
    "dir_ünïcode/inner_ωmega.txt",
    "Dir_Ünïcode/INNER_OMEGA.txt",
    "é_clash.txt",
    "É_clash.txt",
    "É_CLASH.TXT",
    "é_CLASH.txt",
    "missing.txt",
];

/// FAT queries where this reader and the kernel vfat driver (mounted with
/// the built-in `iocharset=ascii`, so it folds ASCII letters only) answer
/// differently, and why. Checked to be exactly this set.
pub const FAT_VS_KERNEL: &[(&str, &str)] = &[
    (
        "LATIN_éBÈNE.TXT",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "latin_ébène.TXT",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "GREEK_ΣΟΦΊΑΣ.TXT",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "greek_σοφίαΣ.txt",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "CYR_ЖЁЛТЫЙ.txt",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "cyr_жёлтый.txt",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "FULLWIDTH_ａｂｃ.txt",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    ("DIR_üNÏCODE", "non-ASCII case folding (kernel: ASCII only)"),
    (
        "DIR_ÜNÏCODE/INNER_ΩMEGA.TXT",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "dir_ünïcode/inner_ωmega.txt",
        "non-ASCII case folding (kernel: ASCII only)",
    ),
    (
        "É_CLASH.TXT",
        "é_clash.txt and É_clash.txt both match: refused as ambiguous",
    ),
    (
        "é_CLASH.txt",
        "é_clash.txt and É_clash.txt both match: refused as ambiguous",
    ),
];

/// FAT queries where this reader and mtools (C library towupper/towlower
/// folding) answer differently. Checked to be exactly this set.
pub const FAT_VS_MTOOLS: &[(&str, &str)] = &[
    (
        "german_STRAẞE.TXT",
        "towlower(ẞ) = ß; the exFAT up-case table does not relate ẞ and ß",
    ),
    (
        "TURK_DOTLESS_I.txt",
        "towupper(ı) = I; the exFAT up-case table maps ı to itself",
    ),
    (
        "é_clash.txt",
        "exact name wins here; mtools prints both case-insensitive matches",
    ),
    (
        "É_clash.txt",
        "exact name wins here; mtools prints both case-insensitive matches",
    ),
    (
        "É_CLASH.TXT",
        "ambiguous: refused here; mtools prints both matches",
    ),
    (
        "é_CLASH.txt",
        "ambiguous: refused here; mtools prints both matches",
    ),
    (
        "plain_Readme.TXT.",
        "mtools keeps trailing dots; this reader (like Linux vfat) strips them",
    ),
];

/// exFAT queries where this reader and the kernel exfat driver answer
/// differently on a valid volume. Checked to be exactly this set.
pub const EXFAT_VS_KERNEL: &[(&str, &str)] = &[];

pub fn write_inputs(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let files: String = FILES.iter().map(|(h, p)| format!("{h}\t{p}\n")).collect();
    std::fs::write(dir.join("files.txt"), files).unwrap();
    let q: String = QUERIES.iter().map(|q| format!("{q}\n")).collect();
    std::fs::write(dir.join("queries.txt"), q).unwrap();
    let x: String = extras()
        .iter()
        .map(|e| format!("{}\t{}\t{}\n", e.how, e.created, e.epoch))
        .collect();
    std::fs::write(dir.join("extra.txt"), x).unwrap();
    let q: String = extra_queries().iter().map(|q| format!("{q}\n")).collect();
    std::fs::write(dir.join("xqueries.txt"), q).unwrap();
}

// ------------------------------------------- extra files (wide, trail)

/// An empty file of the `wide/` (broad Unicode case folding) or `trail/`
/// (trailing dots and spaces) directories. Oracles identify which file a
/// lookup reached by its mtime (`epoch`, unique, even: exact on FAT).
#[derive(Debug, Clone)]
pub struct Extra {
    /// `both` (fat.img via mtools and exfat.img via the kernel) or `exfat`
    /// (non-BMP names: mtools truncates them to 16 bits).
    pub how: &'static str,
    /// Path as created by the tools.
    pub created: String,
    /// Path as found on disk after [`fat_patch`] / [`exfat_patch`].
    pub disk: String,
    pub epoch: i64,
}

/// `trail/` names that no tool creates (Linux strips trailing dots and
/// refuses trailing spaces on vfat): created with a placeholder tail, then
/// patched in the directory entries. (created, on disk).
pub const TRAIL: &[(&str, &str)] = &[
    ("foo", "foo"),
    ("fooX", "foo."),
    ("dotX", "dot."),
    ("BarX", "Bar."),
    ("spX", "sp "),
    ("trXY", "tr.."),
    ("tsXY", "ts. "),
    ("ÉtéX", "Été."),
];

/// Trailing-dot/space lookups in `trail/`: (query, what the Linux vfat and
/// exfat drivers answer, what this reader answers), as on-disk names. The
/// kernel answers are checked against the oracle (both drivers agree);
/// ours are checked for both readers. Policy (see `common::lookup_forms`):
/// exact name first, then the query without trailing dots (as Linux and
/// Win32), then the query as given; spaces are never stripped.
pub const TRAIL_EXPECT: &[(&str, Option<&str>, Option<&str>)] = &[
    ("foo", Some("foo"), Some("foo")),
    ("FOO", Some("foo"), Some("foo")),
    // Exact on-disk name: Linux strips the dot and reaches `foo`.
    ("foo.", Some("foo"), Some("foo.")),
    ("FOO.", Some("foo"), Some("foo")),
    ("foo..", Some("foo"), Some("foo")),
    // Listed by Linux but unreachable there: reachable here.
    ("dot.", None, Some("dot.")),
    ("DOT.", None, Some("dot.")),
    ("dot", None, None),
    ("dot..", None, None),
    ("Bar.", None, Some("Bar.")),
    ("bar.", None, Some("Bar.")),
    ("bar", None, None),
    ("sp ", Some("sp "), Some("sp ")),
    ("SP ", Some("sp "), Some("sp ")),
    ("sp", None, None),
    ("tr..", None, Some("tr..")),
    ("TR..", None, Some("tr..")),
    ("tr.", None, None),
    ("tr", None, None),
    ("ts. ", Some("ts. "), Some("ts. ")),
    ("TS. ", Some("ts. "), Some("ts. ")),
    ("ts.", None, None),
    ("ts", None, None),
    ("Été.", None, Some("Été.")),
    ("ÉTÉ.", None, Some("Été.")),
    ("été", None, None),
];

/// Characters of the broad case-folding set: Latin-1, Latin Extended-A,
/// Greek, Cyrillic in full; samples of Latin Extended-B/C/D, IPA,
/// Armenian, Georgian, Cherokee, Latin/Greek Extended, letterlike
/// symbols, Roman numerals, circled and full-width letters, ligatures,
/// Glagolitic, Coptic; ASCII i/k/s (Turkish i, Kelvin sign, long s); and
/// non-BMP scripts (Deseret, Osage, Adlam; exFAT only).
pub fn wide_chars() -> Vec<char> {
    let mut v: Vec<u32> = Vec::new();
    v.extend((0xC0..=0xFF).filter(|&c| c != 0xD7 && c != 0xF7));
    v.push(0xB5);
    v.extend(0x100..=0x17F);
    v.extend(0x370..=0x3FF);
    v.extend(0x400..=0x4FF);
    v.extend([
        b'i' as u32,
        b'I' as u32,
        b'k' as u32,
        b's' as u32,
        // Latin Extended-B, IPA
        0x180,
        0x181,
        0x184,
        0x185,
        0x18F,
        0x19A,
        0x1C4,
        0x1C5,
        0x1C6,
        0x1C7,
        0x1C8,
        0x1C9,
        0x1CA,
        0x1F0,
        0x1F1,
        0x1F2,
        0x1F3,
        0x1F6,
        0x23A,
        0x23D,
        0x23F,
        0x240,
        0x250,
        0x251,
        0x252,
        0x253,
        0x25C,
        0x261,
        0x265,
        0x266,
        0x26A,
        0x282,
        0x287,
        0x29E,
        // Armenian
        0x531,
        0x535,
        0x556,
        0x561,
        0x565,
        0x586,
        0x587,
        // Georgian (Asomtavruli, Nuskhuri, Mkhedruli, Mtavruli)
        0x10A0,
        0x10C5,
        0x2D00,
        0x2D25,
        0x10D0,
        0x10FA,
        0x1C90,
        0x1CBA,
        // Cherokee
        0x13A0,
        0x13F5,
        0x13F8,
        0xAB70,
        0xABBF,
        // Latin Extended Additional, Greek Extended
        0x1E00,
        0x1E01,
        0x1E9B,
        0x1E9E,
        0x1EA0,
        0x1EA1,
        0x1EFF,
        0x1F00,
        0x1F08,
        0x1F80,
        0x1F88,
        0x1FB3,
        0x1FBC,
        0x1FE5,
        0x1FEC,
        // Letterlike, number forms, enclosed alphanumerics
        0x2126,
        0x212A,
        0x212B,
        0x2132,
        0x214E,
        0x2160,
        0x2170,
        0x2183,
        0x2184,
        0x24B6,
        0x24D0,
        // Glagolitic, Latin Extended-C, Coptic
        0x2C00,
        0x2C30,
        0x2C2F,
        0x2C5F,
        0x2C60,
        0x2C61,
        0x2C62,
        0x2C63,
        0x2C64,
        0x2C6D,
        0x2C6E,
        0x2C6F,
        0x2C70,
        0x2C80,
        0x2C81,
        // Cyrillic Extended-B, Latin Extended-D
        0xA640,
        0xA641,
        0xA722,
        0xA723,
        0xA78B,
        0xA78C,
        0xA7B4,
        0xA7B5,
        // Full-width, ligatures
        0xFF21,
        0xFF3A,
        0xFF41,
        0xFF5A,
        0xFB00,
        0xFB01,
        0xFB02,
        0xFB03,
        0xFB06,
        // Non-BMP: Deseret, Osage, Adlam
        0x10400,
        0x10428,
        0x104B0,
        0x104D8,
        0x1E900,
        0x1E922,
    ]);
    // ж is left out: exfat-custom.img re-maps it, which would make the
    // NameHash of a stored ж name wrong there.
    v.into_iter()
        .filter_map(char::from_u32)
        .filter(|c| c.is_alphabetic() && *c != 'ж')
        .collect()
}

fn wide_name(tag: char, v: &str) -> String {
    format!("wide/w_{:04X}_{v}_x.txt", tag as u32)
}

/// Case variants looked up for a stored character: simple and full
/// Unicode upper/lower case, their round trips, and pairs that only
/// special rules relate (Turkish i, ß/ẞ, Kelvin/Ångström/Ohm signs, long s,
/// Greek symbol variants).
pub fn wide_variants(c: char) -> Vec<String> {
    let up: String = c.to_uppercase().collect();
    let lo: String = c.to_lowercase().collect();
    let mut v = vec![up.clone(), lo.clone(), up.to_lowercase(), lo.to_uppercase()];
    let extra: &[&str] = match c {
        'ß' => &["ẞ", "SS", "ss"],
        'ẞ' => &["ß"],
        'ı' => &["I", "i"],
        'İ' => &["i", "I", "ı"],
        'i' => &["İ", "ı"],
        'I' => &["ı", "İ"],
        'k' => &["\u{212A}"],
        's' => &["ſ"],
        'ſ' => &["s"],
        'å' => &["\u{212B}"],
        'ω' => &["\u{2126}"],
        'µ' => &["μ", "Μ"],
        'ς' => &["σ", "Σ"],
        'σ' => &["ς"],
        'ϐ' => &["β", "Β"],
        'ϑ' => &["θ", "Θ"],
        'ϕ' => &["φ", "Φ"],
        'ϖ' => &["π", "Π"],
        'ϰ' => &["κ"],
        'ϱ' => &["ρ"],
        'ϵ' => &["ε"],
        'ǅ' => &["Ǆ", "ǆ"],
        'ǈ' => &["Ǉ", "ǉ"],
        _ => &[],
    };
    v.extend(extra.iter().map(|s| s.to_string()));
    let me = c.to_string();
    let mut out: Vec<String> = Vec::new();
    for x in v {
        if x != me && !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

pub fn extras() -> Vec<Extra> {
    let mut out = Vec::new();
    let mut epoch = 1_700_000_000i64;
    for (created, disk) in TRAIL {
        out.push(Extra {
            how: "both",
            created: format!("trail/{created}"),
            disk: format!("trail/{disk}"),
            epoch,
        });
        epoch += 60;
    }
    for c in wide_chars() {
        let p = wide_name(c, &c.to_string());
        out.push(Extra {
            how: if (c as u32) > 0xFFFF { "exfat" } else { "both" },
            created: p.clone(),
            disk: p,
            epoch,
        });
        epoch += 60;
    }
    out
}

pub fn extra_queries() -> Vec<String> {
    let mut q: Vec<String> = TRAIL_EXPECT
        .iter()
        .map(|t| format!("trail/{}", t.0))
        .collect();
    for c in wide_chars() {
        q.push(wide_name(c, &c.to_string()));
        for v in wide_variants(c) {
            q.push(wide_name(c, &v));
        }
    }
    q
}

// ---------------------------------------------------------------- sparse

/// `b"FSBSPRS1"`, total size (u64 LE), then `(offset u64, len u32, bytes)`
/// runs of non-zero 512-byte sectors.
pub fn sparse_encode(data: &[u8]) -> Vec<u8> {
    let mut out = b"FSBSPRS1".to_vec();
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    let zero = |i: usize| data[i..(i + 512).min(data.len())].iter().all(|&b| b == 0);
    let mut i = 0;
    while i < data.len() {
        if zero(i) {
            i += 512;
            continue;
        }
        let start = i;
        while i < data.len() && !zero(i) {
            i += 512;
        }
        let end = i.min(data.len());
        out.extend_from_slice(&(start as u64).to_le_bytes());
        out.extend_from_slice(&((end - start) as u32).to_le_bytes());
        out.extend_from_slice(&data[start..end]);
    }
    out
}

pub fn sparse_decode(b: &[u8]) -> Vec<u8> {
    assert_eq!(&b[..8], b"FSBSPRS1");
    let size = u64::from_le_bytes(b[8..16].try_into().unwrap()) as usize;
    let mut out = vec![0u8; size];
    let mut i = 16;
    while i < b.len() {
        let off = u64::from_le_bytes(b[i..i + 8].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(b[i + 8..i + 12].try_into().unwrap()) as usize;
        out[off..off + len].copy_from_slice(&b[i + 12..i + 12 + len]);
        i += 12 + len;
    }
    out
}

// --------------------------------------------------- FAT image patching

/// Rename the long name `x_Clash.txt` (mixed case, so mtools records a
/// long name) to `É_clash.txt` in place: same length, the first five UTF-16
/// units of the LFN entry change; the LFN checksum covers the short name
/// only, so it stays valid.
pub fn fat_patch(d: &mut [u8]) {
    let units = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect() };
    let (want, new) = (units("x_Cla"), units("É_cla"));
    let mut hits = 0;
    let mut o = 0;
    while o + 32 <= d.len() {
        if d[o + 11] == 0x0F && d[o + 1..o + 11] == want[..] {
            d[o + 1..o + 11].copy_from_slice(&new);
            hits += 1;
        }
        o += 32;
    }
    assert_eq!(hits, 1, "x_Clash.txt LFN entry");
    // trail/: replace the whole (short, single-slot) long name, terminator
    // included so that no longer name matches.
    for (from, to) in TRAIL.iter().filter(|t| t.0 != t.1) {
        let (want, new) = (units(&format!("{from}\0")), units(&format!("{to}\0")));
        assert!(want.len() <= 10 && want.len() == new.len());
        let mut hits = 0;
        let mut o = 0;
        while o + 32 <= d.len() {
            if d[o + 11] == 0x0F && d[o + 1..o + 1 + want.len()] == want[..] {
                d[o + 1..o + 1 + new.len()].copy_from_slice(&new);
                hits += 1;
            }
            o += 32;
        }
        assert_eq!(hits, 1, "trail/{from} LFN entry");
    }
}

// ------------------------------------------------- exFAT image patching
// Written independently of the reader (straight from the specification).

struct Geo {
    heap: usize,
    cluster: usize,
    fat: usize,
    root_cluster: usize,
}

fn geo(d: &[u8]) -> Geo {
    let bps = 1usize << d[108];
    let cluster = bps << d[109];
    let rd = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) as usize;
    Geo {
        heap: rd(88) * bps,
        cluster,
        fat: rd(80) * bps,
        root_cluster: rd(96),
    }
}

/// Absolute offsets of the 32-byte slots of the root directory, following
/// its FAT chain.
fn root_slots(d: &[u8]) -> Vec<usize> {
    let g = geo(d);
    let mut out = Vec::new();
    let mut c = g.root_cluster;
    chain_slots(d, &g, &mut c, &mut out);
    out
}

/// Slots of a subdirectory given its stream extension entry.
fn subdir_slots(d: &[u8], stream: usize) -> Vec<usize> {
    let g = geo(d);
    let first = u32::from_le_bytes(d[stream + 20..stream + 24].try_into().unwrap()) as usize;
    let len = u64::from_le_bytes(d[stream + 24..stream + 32].try_into().unwrap()) as usize;
    if d[stream + 1] & 2 != 0 {
        // NoFatChain: contiguous clusters.
        let base = g.heap + (first - 2) * g.cluster;
        return (0..len / 32).map(|i| base + i * 32).collect();
    }
    let mut out = Vec::new();
    let mut c = first;
    chain_slots(d, &g, &mut c, &mut out);
    out
}

fn chain_slots(d: &[u8], g: &Geo, c: &mut usize, out: &mut Vec<usize>) {
    for _ in 0..1024 {
        let base = g.heap + (*c - 2) * g.cluster;
        out.extend((0..g.cluster / 32).map(|i| base + i * 32));
        let next = u32::from_le_bytes(d[g.fat + 4 * *c..g.fat + 4 * *c + 4].try_into().unwrap());
        if next >= 0xFFFF_FFF8 {
            return;
        }
        *c = next as usize;
    }
    panic!("directory chain loop");
}

fn upcase_entry(d: &[u8]) -> usize {
    root_slots(d)
        .into_iter()
        .find(|&o| d[o] == 0x82)
        .expect("up-case table entry")
}

fn table_checksum(t: &[u8]) -> u32 {
    t.iter().fold(0u32, |c, &b| {
        (if c & 1 != 0 { 0x8000_0000u32 } else { 0 })
            .wrapping_add(c >> 1)
            .wrapping_add(u32::from(b))
    })
}

/// (entry offset, table offset, table length); the table is contiguous on
/// the volumes mkfs.exfat writes.
fn upcase_table(d: &[u8]) -> (usize, usize, usize) {
    let e = upcase_entry(d);
    let g = geo(d);
    let first = u32::from_le_bytes(d[e + 20..e + 24].try_into().unwrap()) as usize;
    let len = u64::from_le_bytes(d[e + 24..e + 32].try_into().unwrap()) as usize;
    (e, g.heap + (first - 2) * g.cluster, len)
}

fn refresh_table_checksum(d: &mut [u8]) {
    let (e, t, len) = upcase_table(d);
    let c = table_checksum(&d[t..t + len]);
    d[e + 4..e + 8].copy_from_slice(&c.to_le_bytes());
}

/// Slot offsets of the entry set (File entry first) named `name` in the
/// root directory.
fn file_set(d: &[u8], name: &str) -> Vec<usize> {
    find_set(d, &root_slots(d), name)
}

fn find_set(d: &[u8], slots: &[usize], name: &str) -> Vec<usize> {
    let want: Vec<u16> = name.encode_utf16().collect();
    let mut i = 0;
    while i < slots.len() {
        let o = slots[i];
        if d[o] == 0x85 {
            let set: Vec<usize> = slots[i..=i + d[o + 1] as usize].to_vec();
            let len = d[set[1] + 3] as usize;
            let mut units = Vec::new();
            for &ne in &set[2..] {
                for c in 0..15 {
                    if units.len() < len {
                        units.push(u16::from_le_bytes([d[ne + 2 + 2 * c], d[ne + 3 + 2 * c]]));
                    }
                }
            }
            if units == want {
                return set;
            }
            i += set.len();
        } else {
            i += 1;
        }
    }
    panic!("{name} not in the directory");
}

fn refresh_set_checksum(d: &mut [u8], set: &[usize]) {
    let mut sum: u16 = 0;
    for (k, b) in set
        .iter()
        .flat_map(|&o| d[o..o + 32].iter().copied())
        .enumerate()
    {
        if k == 2 || k == 3 {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(u16::from(b));
    }
    d[set[0] + 2..set[0] + 4].copy_from_slice(&sum.to_le_bytes());
}

/// The volume's up-case table as a 65536-entry map (compressed or not).
fn upcase_map(d: &[u8]) -> Vec<u16> {
    let (_, t, len) = upcase_table(d);
    let mut map: Vec<u16> = (0..=u16::MAX).collect();
    let (mut idx, mut run) = (0usize, false);
    for c in d[t..t + len].chunks_exact(2) {
        let u = u16::from_le_bytes([c[0], c[1]]);
        if run {
            idx += usize::from(u);
            run = false;
        } else if u == 0xFFFF && idx != 0xFFFF {
            run = true;
        } else {
            map[idx] = u;
            idx += 1;
        }
    }
    map
}

/// Rename the `trail/` entries of the kernel-written exfat.img to their
/// on-disk names ([`TRAIL`]): name units, NameHash (7.6.4, over the
/// up-cased name) and SetChecksum are rewritten.
pub fn exfat_patch(d: &mut [u8]) {
    let map = upcase_map(d);
    let trail = file_set(d, "trail");
    let slots = subdir_slots(d, trail[1]);
    for (from, to) in TRAIL.iter().filter(|t| t.0 != t.1) {
        let set = find_set(d, &slots, from);
        let new: Vec<u16> = to.encode_utf16().collect();
        assert_eq!(usize::from(d[set[1] + 3]), new.len());
        assert!(new.len() <= 15 && set.len() == 3);
        for (k, u) in new.iter().enumerate() {
            d[set[2] + 2 + 2 * k..set[2] + 4 + 2 * k].copy_from_slice(&u.to_le_bytes());
        }
        let mut h: u16 = 0;
        for u in &new {
            for b in map[usize::from(*u)].to_le_bytes() {
                h = (if h & 1 != 0 { 0x8000u16 } else { 0 })
                    .wrapping_add(h >> 1)
                    .wrapping_add(u16::from(b));
            }
        }
        d[set[1] + 4..set[1] + 6].copy_from_slice(&h.to_le_bytes());
        refresh_set_checksum(d, &set);
    }
}

/// Edited copies of the kernel-written exfat.img.
pub fn exfat_variants(base: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let mut v = Vec::new();
    // Custom (valid) table: ж (U+0436) up-cases to З (U+0417) instead of Ж.
    // No stored name contains ж, so every recorded NameHash stays valid.
    let mut d = base.to_vec();
    let (_, t, len) = upcase_table(&d);
    let units: Vec<u16> = d[t..t + len]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let (mut idx, mut run, mut patched) = (0u32, false, false);
    for (k, &u) in units.iter().enumerate() {
        if run {
            idx += u32::from(u);
            run = false;
        } else if u32::from(u) == idx {
            idx += 1;
        } else if u == 0xFFFF {
            run = true;
        } else {
            if idx == 0x436 {
                assert_eq!(u, 0x416);
                d[t + 2 * k..t + 2 * k + 2].copy_from_slice(&0x417u16.to_le_bytes());
                patched = true;
                break;
            }
            idx += 1;
        }
    }
    assert!(patched, "ж mapping not found in the up-case table");
    refresh_table_checksum(&mut d);
    v.push(("exfat-custom.img", d));
    // Wrong TableChecksum.
    let mut d = base.to_vec();
    let e = upcase_entry(&d);
    d[e + 4] ^= 1;
    v.push(("exfat-badsum.img", d));
    // No up-case table entry (marked not in use).
    let mut d = base.to_vec();
    let e = upcase_entry(&d);
    d[e] = 0x02;
    v.push(("exfat-noupcase.img", d));
    // Mandatory mapping violated (U+0002 -> 'B'), checksum refreshed.
    let mut d = base.to_vec();
    let (_, t, _) = upcase_table(&d);
    assert_eq!(
        &d[t + 4..t + 6],
        &[2, 0],
        "table does not start with literal identities"
    );
    d[t + 4..t + 6].copy_from_slice(&0x42u16.to_le_bytes());
    refresh_table_checksum(&mut d);
    v.push(("exfat-mandatory.img", d));
    // Table shortened by 200 bytes (incomplete BMP coverage), checksum refreshed.
    let mut d = base.to_vec();
    let (e, _, len) = upcase_table(&d);
    d[e + 24..e + 32].copy_from_slice(&((len - 200) as u64).to_le_bytes());
    refresh_table_checksum(&mut d);
    v.push(("exfat-short.img", d));
    // Wrong NameHash on plain_Readme.TXT (set checksum refreshed).
    let mut d = base.to_vec();
    let set = file_set(&d, "plain_Readme.TXT");
    d[set[1] + 4] ^= 0x5A;
    refresh_set_checksum(&mut d, &set);
    v.push(("exfat-hash.img", d));
    // plain_Readme.TXT timestamps without UTC offset (OffsetValid = 0).
    let mut d = base.to_vec();
    let set = file_set(&d, "plain_Readme.TXT");
    for k in 22..25 {
        assert_eq!(
            d[set[0] + k] & 0x80,
            0x80,
            "kernel-written stamp without offset"
        );
        d[set[0] + k] = 0;
    }
    refresh_set_checksum(&mut d, &set);
    v.push(("exfat-localtime.img", d));
    v
}

// ---------------------------------------------------------------- oracle

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Hit(String),
    Miss,
}

#[derive(Debug, Default)]
pub struct Oracle {
    pub kernel_vfat: bool,
    pub kernel_exfat: bool,
    /// (image, query) -> kernel answer.
    pub lookup: BTreeMap<(String, String), Answer>,
    /// (image, offset, path) -> (mtime, atime, btime) from stat(1).
    pub time: BTreeMap<(String, i32, String), (Timestamp, Timestamp, Option<Timestamp>)>,
    pub fsck: BTreeMap<String, String>,
    pub mtools: BTreeMap<String, Answer>,
    pub mdir: Vec<String>,
    /// (image, extra query) -> mtime (secs) of the file the kernel reached.
    pub xlookup: BTreeMap<(String, String), Option<i64>>,
    /// extra query -> `mdir` lines of the entries mtools matched.
    pub xmtools: BTreeMap<String, Vec<String>>,
    /// image -> names the kernel lists in `trail/`.
    pub xls: BTreeMap<String, Vec<String>>,
}

fn ts(s: &str) -> Option<Timestamp> {
    if s == "-" {
        return None;
    }
    let (a, b) = s.split_once('.').unwrap_or((s, "0"));
    let secs: i64 = a.parse().ok()?;
    let nanos: u32 = format!("{b:0<9}")[..9].parse().ok()?;
    (secs != 0 || nanos != 0).then(|| Timestamp::new(secs, nanos))
}

impl Oracle {
    pub fn parse(text: &str) -> Self {
        let mut o = Oracle::default();
        let ans = |h: &str, c: &str| {
            if h == "HIT" {
                Answer::Hit(c.to_string())
            } else {
                Answer::Miss
            }
        };
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            match f[0] {
                "kernel" if f[1] == "vfat" => o.kernel_vfat = f[2] == "yes",
                "kernel" => o.kernel_exfat = f[2] == "yes",
                "lookup" => {
                    o.lookup.insert(
                        (f[1].into(), f[2].into()),
                        ans(f[3], f.get(4).unwrap_or(&"")),
                    );
                }
                "time" => {
                    o.time.insert(
                        (f[1].into(), f[2].parse().unwrap(), f[3].into()),
                        (ts(f[4]).unwrap(), ts(f[5]).unwrap(), ts(f[6])),
                    );
                }
                "fsck" => {
                    o.fsck.insert(f[1].into(), f[2].into());
                }
                "mtools" => {
                    o.mtools
                        .insert(f[2].into(), ans(f[3], f.get(4).unwrap_or(&"")));
                }
                "mdir" => o.mdir.push(f[1..].join("\t")),
                "xlookup" => {
                    let hit = (f[3] == "HIT").then(|| f[4].parse().unwrap());
                    o.xlookup.insert((f[1].into(), f[2].into()), hit);
                }
                "xls" => o.xls.entry(f[1].into()).or_default().push(f[2].into()),
                "xmtools" => {
                    let lines = match f[2] {
                        "HIT" => f[3].split('|').map(String::from).collect(),
                        _ => Vec::new(),
                    };
                    o.xmtools.insert(f[1].into(), lines);
                }
                other => panic!("unknown oracle line kind {other:?}"),
            }
        }
        o
    }
}

/// What this reader answers for a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ours {
    Hit(String),
    Miss,
    Unsupported(String),
    Corrupt(String),
}

pub fn ours(r: &dyn FilesystemReader, q: &str) -> Ours {
    let p = VPath::parse(&format!("/{q}")).unwrap();
    match r.resolve(&p, false) {
        Ok(n) => {
            let md = r.metadata(n).unwrap();
            if md.is_dir() {
                Ours::Hit("<dir>".into())
            } else {
                Ours::Hit(String::from_utf8(r.read_all(n, 1 << 20).unwrap()).unwrap())
            }
        }
        Err(FsError::NotFound(_)) => Ours::Miss,
        Err(FsError::Unsupported(m)) => Ours::Unsupported(m),
        Err(FsError::Corrupt(m)) => Ours::Corrupt(m),
        Err(e) => panic!("{q}: unexpected error {e}"),
    }
}

fn same(o: &Ours, a: &Answer) -> bool {
    match (o, a) {
        (Ours::Hit(x), Answer::Hit(y)) => x == y,
        (Ours::Miss, Answer::Miss) => true,
        _ => false,
    }
}

pub type Open<'a> = &'a dyn Fn(&str, i32) -> Arc<dyn FilesystemReader>;

const UNUSABLE: &[&str] = &[
    "exfat-badsum.img",
    "exfat-noupcase.img",
    "exfat-mandatory.img",
    "exfat-short.img",
];

/// Compare this reader with every recorded oracle answer; panics on any
/// unexplained difference. Returns a human-readable summary with counts.
pub fn check(o: &Oracle, open: Open<'_>) -> String {
    let mut fails: Vec<String> = Vec::new();
    let mut rep: Vec<String> = Vec::new();
    assert!(o.kernel_exfat, "fixtures need the kernel exfat oracle");

    // ---- FAT lookups vs kernel vfat and mtools
    let fat = open("fat.img", 0);
    let mut div_k = BTreeSet::new();
    let mut div_m = BTreeSet::new();
    let (mut agree_k, mut agree_m) = (0, 0);
    for q in QUERIES {
        let got = ours(fat.as_ref(), q);
        if o.kernel_vfat {
            let k = &o.lookup[&("fat.img".to_string(), q.to_string())];
            if same(&got, k) {
                agree_k += 1;
            } else {
                div_k.insert(q.to_string());
                // Never a different file than the kernel found.
                if let (Ours::Hit(x), Answer::Hit(y)) = (&got, k) {
                    fails.push(format!("fat {q}: ours {x}, kernel vfat {y}"));
                }
            }
        }
        let m = &o.mtools[*q];
        let known = |c: &str| c == "<dir>" || FILES.iter().any(|f| f.1 == c);
        let m_ambiguous = matches!(m, Answer::Hit(c) if !known(c));
        if same(&got, m) {
            agree_m += 1;
        } else {
            div_m.insert(q.to_string());
            if let (Ours::Hit(x), Answer::Hit(y)) = (&got, m) {
                // mtools prints every file the name matches.
                if !(m_ambiguous && y.contains(x.as_str())) {
                    fails.push(format!("fat {q}: ours {x}, mtools {y}"));
                }
            }
        }
        match &got {
            Ours::Corrupt(m) => fails.push(format!("fat {q}: corrupt {m}")),
            Ours::Unsupported(m) if !m.contains("case-insensitively") => {
                fails.push(format!("fat {q}: unsupported {m}"))
            }
            _ => {}
        }
    }
    let want = |l: &[(&str, &str)]| l.iter().map(|x| x.0.to_string()).collect::<BTreeSet<_>>();
    if o.kernel_vfat {
        if div_k != want(FAT_VS_KERNEL) {
            fails.push(format!(
                "fat vs kernel vfat: divergent queries {div_k:?}, documented {:?}",
                want(FAT_VS_KERNEL)
            ));
        }
        rep.push(format!(
            "fat lookups vs kernel vfat: {agree_k}/{} identical, {} documented differences",
            QUERIES.len(),
            div_k.len()
        ));
    } else {
        rep.push("fat lookups vs kernel vfat: SKIPPED (vfat not registered)".into());
    }
    if div_m != want(FAT_VS_MTOOLS) {
        fails.push(format!(
            "fat vs mtools: divergent queries {div_m:?}, documented {:?}",
            want(FAT_VS_MTOOLS)
        ));
    }
    rep.push(format!(
        "fat lookups vs mtools: {agree_m}/{} identical, {} documented differences",
        QUERIES.len(),
        div_m.len()
    ));
    // Every non-ASCII-folding difference with the kernel is confirmed by mtools.
    for (q, why) in FAT_VS_KERNEL {
        if why.starts_with("non-ASCII") {
            let got = ours(fat.as_ref(), q);
            if !matches!(&got, Ours::Hit(_)) || !same(&got, &o.mtools[*q]) {
                fails.push(format!("fat {q}: {got:?} not confirmed by mtools"));
            }
        }
    }

    // ---- exFAT lookups vs kernel exfat
    for img in [
        "exfat.img",
        "exfat-custom.img",
        "exfat-hash.img",
        "exfat-localtime.img",
        "exfat-badsum.img",
        "exfat-noupcase.img",
        "exfat-mandatory.img",
        "exfat-short.img",
    ] {
        let r = open(img, 0);
        let unusable = r
            .info()
            .warnings
            .iter()
            .any(|w| w.contains("up-case table unusable"));
        if unusable != UNUSABLE.contains(&img) {
            fails.push(format!("{img}: up-case table unusable = {unusable}"));
        }
        let (mut same_n, mut refused, mut corrupt, mut documented) = (0, 0, 0, 0);
        for q in QUERIES {
            let got = ours(r.as_ref(), q);
            let k = &o.lookup[&(img.to_string(), q.to_string())];
            if same(&got, k) {
                same_n += 1;
                continue;
            }
            if EXFAT_VS_KERNEL.iter().any(|e| e.0 == *q)
                && *k == Answer::Hit("plain_Readme.TXT".into())
                && got == Ours::Miss
            {
                documented += 1;
                continue;
            }
            match (&got, img) {
                // Unusable table: refusing is allowed, a different answer is not.
                (Ours::Unsupported(_), i) if UNUSABLE.contains(&i) => refused += 1,
                // Corrupted NameHash: the kernel skips the entry, we report it.
                (Ours::Corrupt(m), "exfat-hash.img")
                    if m.contains("NameHash")
                        && *k == Answer::Miss
                        && o.lookup[&("exfat.img".to_string(), q.to_string())]
                            == Answer::Hit("plain_Readme.TXT".into()) =>
                {
                    corrupt += 1
                }
                _ => fails.push(format!("{img} {q}: ours {got:?}, kernel exfat {k:?}")),
            }
        }
        rep.push(format!(
            "{img}: {same_n}/{} identical to kernel exfat, {documented} documented difference(s), {refused} refused (unusable up-case table), {corrupt} reported corrupt (NameHash); fsck.exfat: {}",
            QUERIES.len(),
            o.fsck.get(img).map(String::as_str).unwrap_or("?")
        ));
        if UNUSABLE.contains(&img) && (refused == 0 || same_n == 0) {
            fails.push(format!("{img}: expected both answered and refused queries"));
        }
        if documented != EXFAT_VS_KERNEL.len() && img != "exfat-hash.img" {
            fails.push(format!("{img}: {documented} documented differences"));
        }
        // plain_Readme.TXT in 4 case variants, and with a trailing dot.
        if img == "exfat-hash.img" && corrupt != 4 {
            fails.push(format!("{img}: {corrupt} NameHash reports, expected 4"));
        }
    }
    // The volume's own table is used: the custom table (ж -> З) turns a
    // hit into a miss, exactly as for the kernel.
    let q = "cyr_жёлтый.txt";
    let (b, c) = (
        ours(open("exfat.img", 0).as_ref(), q),
        ours(open("exfat-custom.img", 0).as_ref(), q),
    );
    if b != Ours::Hit("cyr_Жёлтый.txt".into()) || c != Ours::Miss {
        fails.push(format!("custom up-case table not honoured: {b:?} / {c:?}"));
    }
    // fsck.exfat agrees on the checksum / presence rules; the mandatory and
    // coverage rules of the specification are not checked by fsck.exfat.
    for (img, st) in [
        ("exfat.img", "clean"),
        ("exfat-custom.img", "clean"),
        ("exfat-badsum.img", "corrupted"),
        ("exfat-noupcase.img", "corrupted"),
        ("exfat-mandatory.img", "clean"),
        ("exfat-short.img", "clean"),
    ] {
        if o.fsck.get(img).map(String::as_str) != Some(st) {
            fails.push(format!(
                "fsck.exfat {img}: {:?}, expected {st}",
                o.fsck.get(img)
            ));
        }
    }

    // ---- timestamps vs kernel time_offset=
    let mut n_time = 0;
    let mut readers: BTreeMap<(String, i32), Arc<dyn FilesystemReader>> = BTreeMap::new();
    for ((img, off, path), (m, a, b)) in &o.time {
        let r = readers
            .entry((img.clone(), *off))
            .or_insert_with(|| open(img, *off))
            .clone();
        let node = r.resolve(&VPath::parse(&format!("/{path}")).unwrap(), false);
        let Ok(node) = node else {
            fails.push(format!("{img} {path}: {node:?}"));
            continue;
        };
        let md = r.metadata(node).unwrap();
        let mut cmp = |what: &str, ours: Option<Timestamp>, k: Option<Timestamp>| {
            if ours != k {
                fails.push(format!(
                    "{img} offset {off} {path} {what}: ours {ours:?}, kernel {k:?}"
                ));
            }
        };
        cmp("mtime", md.mtime, Some(*m));
        cmp("atime", md.atime, Some(*a));
        if b.is_some() {
            cmp("btime", md.btime, *b);
        }
        n_time += 1;
    }
    rep.push(format!(
        "timestamps vs kernel time_offset=: {n_time} (image, offset, file) rows compared (mtime, atime, btime when reported)"
    ));
    // The kernel itself shifts only the stamp without offset.
    let k = |img: &str, off: i32, p: &str| o.time[&(img.to_string(), off, p.to_string())].0;
    for (_, p) in FILES.iter().filter(|f| f.0 == "both") {
        let d = k("exfat-localtime.img", 0, p).secs - k("exfat-localtime.img", 120, p).secs;
        let want = if *p == "plain_Readme.TXT" { 7200 } else { 0 };
        if d != want {
            fails.push(format!(
                "kernel exfat-localtime {p}: shift {d}, expected {want}"
            ));
        }
    }
    if o.kernel_vfat {
        let p = "plain_Readme.TXT";
        if k("fat.img", 0, p).secs - k("fat.img", 120, p).secs != 7200
            || k("fat.img", -330, p).secs - k("fat.img", 0, p).secs != 19800
        {
            fails.push("kernel vfat time_offset arithmetic".into());
        }
    }

    // ---- mdir (mtools) shows the raw local time: equal to ours at offset 0.
    let mut n_mdir = 0;
    for line in &o.mdir {
        let t: Vec<&str> = line.split_whitespace().collect();
        let Some(di) = t
            .iter()
            .position(|x| x.len() == 10 && x.as_bytes()[4] == b'-' && x.as_bytes()[7] == b'-')
        else {
            continue;
        };
        let name = if t.len() > di + 2 {
            t[di + 2..].join(" ")
        } else if t[1].chars().all(|c| c.is_ascii_alphanumeric()) && di == 3 {
            format!("{}.{}", t[0], t[1])
        } else {
            t[0].to_string()
        };
        let shown = format!("{} {}", t[di], t[di + 1]);
        let node = fat
            .resolve(&VPath::parse(&format!("/{name}")).unwrap(), false)
            .unwrap();
        let mt = fat.metadata(node).unwrap().mtime.unwrap();
        let mine = mt.to_rfc3339()[..16].replace('T', " ");
        if mine != shown {
            fails.push(format!("mdir {name}: {shown}, ours {mine}"));
        }
        let shifted = open("fat.img", 120);
        let n2 = shifted
            .resolve(&VPath::parse(&format!("/{name}")).unwrap(), false)
            .unwrap();
        if shifted.metadata(n2).unwrap().mtime.unwrap().secs != mt.secs - 7200 {
            fails.push(format!("{name}: +02:00 is not local - 2 h"));
        }
        n_mdir += 1;
    }
    rep.push(format!(
        "mdir raw local times: {n_mdir} root entries equal to ours at offset 0, and exactly 2 h earlier at +02:00"
    ));
    if n_mdir < 10 {
        fails.push(format!("only {n_mdir} mdir rows parsed"));
    }

    check_extra(o, open, &mut rep, &mut fails);

    let s = rep.join("\n");
    assert!(fails.is_empty(), "{s}\nFAILURES:\n{}", fails.join("\n"));
    s
}

/// The on-disk path (see [`Extra::disk`]) of the extra file a reader
/// reached, identified by its mtime; `None` for a miss.
fn ours_extra(
    r: &dyn FilesystemReader,
    q: &str,
    by_epoch: &BTreeMap<i64, String>,
) -> Result<Option<String>, String> {
    match r.resolve(&VPath::parse(&format!("/{q}")).unwrap(), false) {
        Ok(n) => {
            let t = r.metadata(n).unwrap().mtime.unwrap().secs;
            Ok(Some(
                by_epoch.get(&t).cloned().unwrap_or(format!("mtime {t}")),
            ))
        }
        Err(FsError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Name shown by an `mdir` line: the long name after the time column, or
/// the first column when the entry has none.
fn mdir_name(line: &str) -> String {
    let b = line.as_bytes();
    for i in 0..b.len().saturating_sub(5) {
        // `H:MM` or `HH:MM`, then two spaces and the long name.
        if b[i].is_ascii_digit()
            && b[i + 1] == b':'
            && b[i + 2].is_ascii_digit()
            && b[i + 3].is_ascii_digit()
        {
            if let Some(rest) = line.get(i + 4..).and_then(|r| r.strip_prefix("  ")) {
                if !rest.is_empty() {
                    return rest.to_string();
                }
            }
        }
    }
    line.split_whitespace().next().unwrap_or("").to_string()
}

/// Trailing dots/spaces (`trail/`) and broad Unicode case folding
/// (`wide/`) against the kernel vfat/exfat drivers and mtools.
fn check_extra(o: &Oracle, open: Open<'_>, rep: &mut Vec<String>, fails: &mut Vec<String>) {
    let ex = extras();
    let by_epoch: BTreeMap<i64, String> = ex.iter().map(|e| (e.epoch, e.disk.clone())).collect();
    let fat = open("fat.img", 0);
    let exf = open("exfat.img", 0);
    let k = |img: &str, q: &str| -> Option<Option<String>> {
        o.xlookup
            .get(&(img.to_string(), q.to_string()))
            .map(|t| t.map(|t| by_epoch[&t].clone()))
    };
    let mut imgs = vec!["exfat.img"];
    if o.kernel_vfat {
        imgs.push("fat.img");
    }

    // ---- trailing dots and spaces
    let (mut n_trail, mut diverge) = (0, 0);
    for (q, kernel, mine) in TRAIL_EXPECT {
        let q = format!("trail/{q}");
        let want_k = kernel.map(|x| format!("trail/{x}"));
        let want_o = mine.map(|x| format!("trail/{x}"));
        for img in &imgs {
            let Some(got) = k(img, &q) else {
                fails.push(format!("{img} {q:?}: no kernel answer recorded"));
                continue;
            };
            if got != want_k {
                fails.push(format!(
                    "kernel {img} {q:?}: {got:?}, documented {want_k:?}"
                ));
            }
        }
        for (name, r) in [("fat", &fat), ("exfat", &exf)] {
            match ours_extra(r.as_ref(), &q, &by_epoch) {
                Ok(got) if got == want_o => {}
                other => fails.push(format!(
                    "{name} {q:?}: ours {other:?}, documented {want_o:?}"
                )),
            }
        }
        if want_k != want_o {
            diverge += 1;
        }
        n_trail += 1;
    }
    // Every on-disk name is listed exactly as recorded, and resolves.
    for (name, r) in [("fat", &fat), ("exfat", &exf)] {
        let dir = r.resolve(&VPath::parse("/trail").unwrap(), false).unwrap();
        let mut listed: Vec<String> = r
            .read_dir(dir)
            .unwrap()
            .iter()
            .map(|e| String::from_utf8(e.name.as_bytes().to_vec()).unwrap())
            .collect();
        listed.sort();
        let mut want: Vec<String> = TRAIL.iter().map(|t| t.1.to_string()).collect();
        want.sort();
        if listed != want {
            fails.push(format!(
                "{name} trail/ listing {listed:?}, expected {want:?}"
            ));
        }
    }
    // The kernel drivers list the same names (including those they cannot
    // open).
    for img in &imgs {
        let mut k = o.xls.get(*img).cloned().unwrap_or_default();
        k.sort();
        let mut want: Vec<String> = TRAIL.iter().map(|t| t.1.to_string()).collect();
        want.sort();
        if k != want {
            fails.push(format!(
                "kernel {img} trail/ listing {k:?}, expected {want:?}"
            ));
        }
    }
    rep.push(format!(
        "trailing dots/spaces: {n_trail} lookups, kernel vfat/exfat answers as documented; ours as documented for FAT and exFAT ({diverge} intended differences with the kernel: exact on-disk names win)"
    ));

    // ---- broad Unicode case folding
    let wide: Vec<&Extra> = ex.iter().filter(|e| e.disk.starts_with("wide/")).collect();
    let on_fat = |p: &str| wide.iter().any(|e| e.how == "both" && p == e.disk);
    let (mut n, mut hits, mut fat_n, mut vfat_hits, mut m_same, mut m_n) = (0, 0, 0, 0, 0, 0);
    let mut m_diff: Vec<String> = Vec::new();
    let mut not_folded: Vec<String> = Vec::new();
    for c in wide_chars() {
        let stored = format!("wide/w_{:04X}_{c}_x.txt", c as u32);
        let mut qs = vec![(stored.clone(), c.to_string())];
        qs.extend(
            wide_variants(c)
                .into_iter()
                .map(|v| (format!("wide/w_{:04X}_{v}_x.txt", c as u32), v)),
        );
        for (q, v) in qs {
            n += 1;
            let Some(kx) = k("exfat.img", &q) else {
                fails.push(format!("exfat.img {q:?}: no kernel answer recorded"));
                continue;
            };
            if kx.as_ref().is_some_and(|x| *x != stored) {
                fails.push(format!("kernel exfat {q:?} reached {kx:?}"));
            }
            if kx.is_some() {
                hits += 1;
            } else if v.chars().count() == 1
                && (c.to_uppercase().eq(v.chars().flat_map(char::to_uppercase))
                    || c.to_lowercase().eq(v.chars().flat_map(char::to_lowercase)))
            {
                not_folded.push(format!("{c}/{v}"));
            }
            match ours_extra(exf.as_ref(), &q, &by_epoch) {
                Ok(got) if got == kx => {}
                other => fails.push(format!("exfat {q:?}: ours {other:?}, kernel exfat {kx:?}")),
            }
            if !on_fat(&stored) {
                continue;
            }
            // FAT stores no up-case table: this reader folds with the
            // recommended table, which mkfs.exfat wrote to exfat.img, so the
            // kernel exfat driver is the oracle for FAT long names too.
            fat_n += 1;
            let got = ours_extra(fat.as_ref(), &q, &by_epoch);
            if got.as_ref() != Ok(&kx) {
                fails.push(format!("fat {q:?}: ours {got:?}, kernel exfat {kx:?}"));
            }
            if o.kernel_vfat {
                match k("fat.img", &q) {
                    Some(Some(kv)) => {
                        vfat_hits += 1;
                        if got.as_ref() != Ok(&Some(kv.clone())) {
                            fails.push(format!("fat {q:?}: ours {got:?}, kernel vfat {kv}"));
                        }
                    }
                    Some(None) => {}
                    None => fails.push(format!("fat.img {q:?}: no kernel answer recorded")),
                }
            }
            if let Some(lines) = o.xmtools.get(&q) {
                m_n += 1;
                let names: Vec<String> = lines
                    .iter()
                    .map(|l| format!("wide/{}", mdir_name(l)))
                    .collect();
                let mine = got.clone().ok().flatten();
                if names.len() > 1 || names.iter().any(|x| *x != stored) {
                    fails.push(format!("mtools {q:?}: matched {names:?} {lines:?}"));
                } else if names.first() == mine.as_ref() {
                    m_same += 1;
                } else {
                    m_diff.push(format!(
                        "{v} for {c}: mtools {}, ours {}",
                        if names.is_empty() { "miss" } else { "hit" },
                        if mine.is_some() { "hit" } else { "miss" }
                    ));
                }
            } else {
                fails.push(format!("mtools {q:?}: no answer recorded"));
            }
        }
    }
    rep.push(format!(
        "wide case folding: {n} lookups over {} characters; exFAT identical to kernel exfat on all ({hits} hits); FAT identical to kernel exfat on {fat_n} (same table){}; mtools {m_same}/{m_n} identical",
        wide_chars().len(),
        if o.kernel_vfat {
            format!(", and to kernel vfat on its {vfat_hits} (ASCII-folded) hits")
        } else {
            String::new()
        }
    ));
    rep.push(format!(
        "  single-character Unicode case pairs the up-case table does not fold ({}): {}",
        not_folded.len(),
        not_folded.join(" ")
    ));
    rep.push(format!(
        "  mtools (C library towupper) differences ({}): {}",
        m_diff.len(),
        m_diff.join("; ")
    ));
    if n < 1000 || hits < 500 {
        fails.push(format!("wide set too small: {n} lookups, {hits} hits"));
    }
}
