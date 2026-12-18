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
    (
        "plain_Readme.TXT.",
        "Linux vfat strips trailing dots; this reader does not",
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
];

/// exFAT queries where this reader and the kernel exfat driver answer
/// differently on a valid volume. Checked to be exactly this set.
pub const EXFAT_VS_KERNEL: &[(&str, &str)] = &[(
    "plain_Readme.TXT.",
    "Linux exfat strips trailing dots; this reader does not",
)];

pub fn write_inputs(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let files: String = FILES.iter().map(|(h, p)| format!("{h}\t{p}\n")).collect();
    std::fs::write(dir.join("files.txt"), files).unwrap();
    let q: String = QUERIES.iter().map(|q| format!("{q}\n")).collect();
    std::fs::write(dir.join("queries.txt"), q).unwrap();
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
    for _ in 0..1024 {
        let base = g.heap + (c - 2) * g.cluster;
        out.extend((0..g.cluster / 32).map(|i| base + i * 32));
        let next = u32::from_le_bytes(d[g.fat + 4 * c..g.fat + 4 * c + 4].try_into().unwrap());
        if next >= 0xFFFF_FFF8 {
            return out;
        }
        c = next as usize;
    }
    panic!("root directory chain loop");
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
    let slots = root_slots(d);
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
    panic!("{name} not in the root directory");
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
        if img == "exfat-hash.img" && corrupt != 3 {
            fails.push(format!("{img}: {corrupt} NameHash reports, expected 3"));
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

    let s = rep.join("\n");
    assert!(fails.is_empty(), "{s}\nFAILURES:\n{}", fails.join("\n"));
    s
}
