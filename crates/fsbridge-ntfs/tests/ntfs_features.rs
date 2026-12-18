//! LZNT1 compression, sparse files and case-insensitive lookup, validated
//! against volumes written by ntfs-3g (scripts/make-ntfs-feature-fixtures.sh)
//! and what ntfs-3g / ntfsprogs report about them:
//!
//! * content: byte-for-byte against the source files, and sha256 against
//!   the files read back through the ntfs-3g mount;
//! * compression: ntfs-3g's attribute flags (0x800) and ntfsinfo's
//!   `$DATA` flags / compressed size prove the files really are compressed;
//! * sparse: `data_ranges` against the runlists decoded by libntfs-3g
//!   (`ntfsinfo -v`);
//! * names: case-insensitive lookup of every entry, exact match preferred.
//!
//! Needs Docker: `cargo test -p fsbridge-ntfs --test ntfs_features -- --ignored`.
#![cfg(unix)]

use fsbridge_block::{DeviceRef, FileDevice, MemDevice};
use fsbridge_core::{FileType, FilesystemReader, FsName, NodeId, ReaderExt, VPath};
use fsbridge_ntfs::NtfsFs;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn text(rng: &mut Rng, n: usize) -> Vec<u8> {
    const WORDS: &[&str] = &[
        "ntfs",
        "cluster",
        "compression",
        "unit",
        "chunk",
        "lznt1",
        "sparse",
        "run",
        "the",
        "of",
        "volume",
        "record",
        "attribute",
        "index",
        "bridge",
        "\n",
    ];
    let mut v = Vec::with_capacity(n + 16);
    while v.len() < n {
        v.extend_from_slice(WORDS[(rng.next() % WORDS.len() as u64) as usize].as_bytes());
        v.push(if rng.next().is_multiple_of(9) {
            b'\n'
        } else {
            b' '
        });
        if rng.next().is_multiple_of(50) {
            v.extend_from_slice(format!("{}", rng.next() % 100_000).as_bytes());
        }
    }
    v.truncate(n);
    v
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

/// Sparse file: `size` bytes, `chunks` of data at the given offsets.
fn write_sparse(root: &Path, rel: &str, size: u64, chunks: &[(u64, Vec<u8>)]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut f = std::fs::File::create(p).unwrap();
    f.set_len(size).unwrap();
    for (o, d) in chunks {
        f.seek(SeekFrom::Start(*o)).unwrap();
        f.write_all(d).unwrap();
    }
}

fn make_source(root: &Path) {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    // comp/: copied into the compressed directory. big_* only in the big image.
    write(
        root,
        "comp/big_text.txt",
        &text(&mut rng, 6 * 1024 * 1024 + 123),
    );
    let mut mixed = Vec::new();
    for i in 0..40 {
        match i % 4 {
            0 => mixed.extend(text(&mut rng, 65536)),
            1 => mixed.extend(rng.bytes(65536)),
            2 => mixed.extend(vec![0u8; 65536]),
            _ => mixed.extend(text(&mut rng, 20_000 + i * 7)),
        }
    }
    mixed.truncate(mixed.len() - 3);
    write(root, "comp/big_mixed.bin", &mixed);
    write(root, "comp/rand.bin", &rng.bytes(300_001));
    write(root, "comp/zeros.bin", &vec![0u8; 1 << 20]);
    write(root, "comp/small.txt", b"tiny resident file\n");
    write(root, "comp/empty.txt", b"");
    write(root, "comp/exact_64k.txt", &text(&mut rng, 65536));
    write(root, "comp/b4097.txt", &text(&mut rng, 4097));
    let mut runs = Vec::new();
    for i in 0..3000u32 {
        runs.extend(std::iter::repeat_n(
            b"abcdefgh"[(i % 8) as usize],
            (i % 37) as usize,
        ));
    }
    write(root, "comp/runlength.txt", &runs);
    write(root, "comp/sub/deep.txt", &text(&mut rng, 150_000));
    write(
        root,
        "comp/sub/sub2/Ünïcödé Comp.txt",
        &text(&mut rng, 70_000),
    );
    // sparse/: cp --sparse=always
    write_sparse(
        root,
        "sparse/mid.bin",
        8 << 20,
        &[(3 << 20, rng.bytes(10_000))],
    );
    write_sparse(
        root,
        "sparse/start_end.bin",
        6 << 20,
        &[(0, rng.bytes(5000)), ((6 << 20) - 100, rng.bytes(100))],
    );
    write_sparse(root, "sparse/all_hole.bin", 2 << 20, &[]);
    write_sparse(
        root,
        "sparse/unaligned.bin",
        1_000_003,
        &[(4095, rng.bytes(2)), (500_000, rng.bytes(70_001))],
    );
    let many: Vec<(u64, Vec<u8>)> = (0..40)
        .map(|i| {
            (
                i * (1 << 20) + (i % 5) * 4096,
                rng.bytes(4096 * (1 + i as usize % 3)),
            )
        })
        .collect();
    write_sparse(root, "sparse/big_many.bin", 48 << 20, &many);
    // case/: names for case-insensitive lookup.
    write(root, "case/Readme.TXT", b"readme");
    write(root, "case/Ärger.txt", b"umlaut");
    write(root, "case/σίσυφος.txt", b"greek");
    write(root, "case/straße.txt", b"sharp s");
    write(root, "case/MiXeD/Inner.Txt", b"inner");
    write(root, "case/dup/Same.txt", b"upper S");
    write(root, "case/dup/same.txt", b"lower s");
}

fn build(dir: &Path) -> (PathBuf, PathBuf) {
    let src = dir.join("src");
    make_source(&src);
    let out = dir.join("img");
    // Case-insensitive lookups to resolve through lowntfs-3g (oracle).
    let mut q = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in std::fs::read_dir(src.join(&rel)).unwrap() {
            let e = e.unwrap();
            let r = rel.join(e.file_name());
            let s = r.to_str().unwrap().to_string();
            q.extend([simple_upper(&s), simple_lower(&s), alternate(&s), s]);
            if e.file_type().unwrap().is_dir() {
                stack.push(r);
            }
        }
    }
    q.extend(
        [
            "comp/HOLEY_IN_COMP.BIN",
            "case/STRASSE.TXT",
            "case/nope",
            "CASE/MIXED/INNER.TXT/x",
        ]
        .map(String::from),
    );
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("lookups.query"), q.join("\n") + "\n").unwrap();
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/make-ntfs-feature-fixtures.sh");
    let st = std::process::Command::new(script)
        .arg(&src)
        .arg(&out)
        .status()
        .unwrap();
    assert!(st.success(), "fixture build failed");
    (src, out)
}

fn open(img: &Path) -> NtfsFs {
    let dev: DeviceRef = Arc::new(FileDevice::open(img).unwrap());
    NtfsFs::open(dev).unwrap()
}

fn read_all(r: &dyn FilesystemReader, node: NodeId, size: u64) -> Vec<u8> {
    let mut v = vec![0u8; size as usize];
    let mut off = 0usize;
    // Odd chunk size so reads straddle compression units.
    while off < v.len() {
        let end = (off + 100_003).min(v.len());
        let n = r.read_at(node, off as u64, &mut v[off..end]).unwrap();
        assert!(n > 0);
        off += n;
    }
    v
}

/// path -> node, for every entry.
fn walk(r: &dyn FilesystemReader) -> BTreeMap<String, NodeId> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(String::new(), r.root())];
    while let Some((p, n)) = stack.pop() {
        for e in r.read_dir(n).unwrap() {
            let name = e.name.to_str().unwrap().to_string();
            let path = if p.is_empty() {
                name
            } else {
                format!("{p}/{name}")
            };
            if e.file_type == Some(FileType::Directory) {
                stack.push((path.clone(), e.node));
            }
            out.insert(path, e.node);
        }
    }
    out
}

/// `ntfsinfo -v` facts about the unnamed $DATA of one file.
#[derive(Debug, Default)]
struct Info {
    resident: bool,
    flags: u16,
    data_size: u64,
    init_size: u64,
    compressed_size: Option<u64>,
    cu: u8,
    runs: Vec<(u64, Option<u64>, u64)>,
}

fn num(line: &str) -> u64 {
    // "\tData size:\t\t 200000 (0x30d40)"
    line.split_whitespace()
        .find_map(|w| w.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("no number in {line:?}"))
}

fn hex(w: &str) -> u64 {
    u64::from_str_radix(w.trim_start_matches("0x"), 16).unwrap()
}

fn parse_ntfsinfo(text: &str) -> BTreeMap<String, Info> {
    let mut out = BTreeMap::new();
    for block in text.split("=== /").skip(1) {
        let (path, body) = block.split_once('\n').unwrap();
        let mut info = None::<Info>;
        let mut in_data = false;
        let mut in_runs = false;
        for line in body.lines() {
            if line.starts_with("Dumping attribute") {
                in_runs = false;
                in_data = line.starts_with("Dumping attribute $DATA");
                if in_data && info.is_none() {
                    info = Some(Info::default());
                }
                continue;
            }
            if !in_data {
                continue;
            }
            let i = info.as_mut().unwrap();
            let t = line.trim();
            if t.starts_with("Name length:") && num(t) != 0 {
                panic!("named stream in {path}: not expected by this test");
            } else if t.starts_with("Resident:") {
                i.resident = t.ends_with("Yes");
            } else if t.starts_with("Attribute flags:") {
                i.flags = hex(t.split_whitespace().last().unwrap()) as u16;
            } else if t.starts_with("Compression unit:") {
                i.cu = num(t) as u8;
            } else if t.starts_with("Data size:") && i.data_size == 0 {
                i.data_size = num(t);
            } else if t.starts_with("Initialized size:") && i.init_size == 0 {
                i.init_size = num(t);
            } else if t.starts_with("Compressed size:") && i.compressed_size.is_none() {
                i.compressed_size = Some(num(t));
            } else if t.starts_with("Runlist:") {
                in_runs = true;
            } else if in_runs {
                let w: Vec<&str> = t.split_whitespace().collect();
                if w.len() == 3 && w[0].starts_with("0x") {
                    let lcn = (w[1] != "<HOLE>").then(|| hex(w[1]));
                    i.runs.push((hex(w[0]), lcn, hex(w[2])));
                } else {
                    in_runs = false;
                }
            }
        }
        out.insert(path.to_string(), info.unwrap_or_default());
    }
    out
}

/// Ranges the reader should report, computed from libntfs-3g's runlist.
fn expected_ranges(i: &Info, cluster: u64) -> Option<Vec<(u64, u64)>> {
    if i.resident {
        return None;
    }
    let limit = i.init_size.min(i.data_size);
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut add = |s: u64, e: u64| {
        let e = e.min(limit);
        if s >= e {
            return;
        }
        match out.last_mut() {
            Some(l) if l.0 + l.1 >= s => l.1 = l.1.max(e - l.0),
            _ => out.push((s, e - s)),
        }
    };
    for &(vcn, lcn, len) in &i.runs {
        if lcn.is_none() {
            continue;
        }
        if i.flags & 1 != 0 {
            let u = 1u64 << i.cu;
            add(
                vcn / u * u * cluster,
                ((vcn + len - 1) / u + 1) * u * cluster,
            );
        } else {
            add(vcn * cluster, (vcn + len) * cluster);
        }
    }
    Some(out)
}

/// Upper-cases with single-character mappings only (like the NTFS $UpCase
/// table, which maps each UTF-16 unit to one unit: "ß" stays "ß").
fn simple_upper(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut u = c.to_uppercase();
            match (u.next(), u.next()) {
                (Some(x), None) => x,
                _ => c,
            }
        })
        .collect()
}
fn alternate(s: &str) -> String {
    s.chars()
        .enumerate()
        .map(|(i, c)| {
            if i % 2 == 0 {
                simple_upper(&c.to_string())
            } else {
                simple_lower(&c.to_string())
            }
        })
        .collect()
}
fn simple_lower(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut u = c.to_lowercase();
            match (u.next(), u.next()) {
                (Some(x), None) => x,
                _ => c,
            }
        })
        .collect()
}

#[test]
#[ignore = "needs docker"]
fn compression_sparse_and_case_match_ntfs3g() {
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = build(dir.path());
    if std::env::var_os("NTFS_KEEP_FIXTURES").is_some() {
        eprintln!("fixtures kept in {}", dir.keep().display());
        return;
    }
    for (img, big) in [("ntfs-feat.img", true), ("ntfs-feat-small.img", false)] {
        check_image(&out.join(img), &src, big);
    }
    truncated_runs_are_refused(&out.join("ntfs-feat-small.img"));
    compressed_runs_decoded_once(&out.join("ntfs-feat.img"));
    mutation_fuzz(&out.join("ntfs-feat-small.img"));
}

/// Byte offset (in the image) of the first mapping-pair byte of the
/// unnamed non-resident `$DATA` of MFT record `rec`, as `(record start,
/// offset in record)`. Applies fixups on a copy to parse.
fn data_mapping_pairs(img: &[u8], rec: u64) -> Option<(usize, usize)> {
    let cluster = u64::from(u16::from_le_bytes([img[11], img[12]])) * u64::from(img[13]);
    let mft = u64::from_le_bytes(img[0x30..0x38].try_into().unwrap()) * cluster;
    let rs = 1usize << (256 - usize::from(img[0x40]));
    let start = (mft as usize) + rec as usize * rs;
    let mut r = img[start..start + rs].to_vec();
    assert_eq!(&r[0..4], b"FILE");
    let usa = usize::from(u16::from_le_bytes([r[4], r[5]]));
    let cnt = usize::from(u16::from_le_bytes([r[6], r[7]]));
    for i in 1..cnt {
        r[i * 512 - 2] = r[usa + 2 * i];
        r[i * 512 - 1] = r[usa + 2 * i + 1];
    }
    let mut a = usize::from(u16::from_le_bytes([r[0x14], r[0x15]]));
    while a + 0x40 <= rs {
        let ty = u32::from_le_bytes(r[a..a + 4].try_into().unwrap());
        let len = u32::from_le_bytes(r[a + 4..a + 8].try_into().unwrap()) as usize;
        if ty == 0xFFFF_FFFF || len == 0 {
            return None;
        }
        if ty == 0x80 && r[a + 8] == 1 && r[a + 9] == 0 {
            let mp = usize::from(u16::from_le_bytes([r[a + 0x20], r[a + 0x21]]));
            return Some((start, a + mp));
        }
        a += len;
    }
    None
}

/// Set byte `off` of the (fixed-up) record at `start` to `v`, going through
/// the update sequence array when the byte sits at a sector end.
fn poke_record(img: &mut [u8], start: usize, off: usize, v: u8) {
    if off % 512 >= 510 {
        let usa = usize::from(u16::from_le_bytes([img[start + 4], img[start + 5]]));
        img[start + usa + 2 * (off / 512 + 1) + off % 512 - 510] = v;
    } else {
        img[start + off] = v;
    }
}

/// A run list that ends before the valid data length (truncated mapping
/// pairs) must make `data_ranges` fail: reporting the missing tail as a hole
/// would let the copier write zeros where data was lost, while `read_at`
/// reports the corruption.
fn truncated_runs_are_refused(img: &Path) {
    let base = std::fs::read(img).unwrap();
    let infos =
        parse_ntfsinfo(&std::fs::read_to_string(img.with_extension("img.ntfsinfo")).unwrap());
    let fs = open(img);
    let tree = walk(&fs);
    let (mut checked, mut compressed) = (0, 0);
    for (path, info) in &infos {
        let Some(&node) = tree.get(path.as_str()) else {
            continue;
        };
        if info.resident || info.init_size == 0 || info.runs.iter().all(|r| r.1.is_none()) {
            continue;
        }
        let Some((start, mp)) = data_mapping_pairs(&base, node) else {
            continue;
        };
        let mut data = base.clone();
        poke_record(&mut data, start, mp, 0); // run list now ends at once
        let dev: DeviceRef = Arc::new(MemDevice::new(data));
        let fs = NtfsFs::open(dev).unwrap();
        let got = fs.data_ranges(node);
        assert!(
            matches!(got, Err(fsbridge_core::FsError::Corrupt(_))),
            "{path}: truncated run list must be corrupt, got {got:?}"
        );
        let mut b = vec![0u8; 4096];
        assert!(fs.read_at(node, 0, &mut b).is_err(), "{path}: read_at");
        checked += 1;
        compressed += usize::from(info.flags & 1 != 0);
    }
    eprintln!(
        "truncated run lists: {checked} files ({compressed} compressed) refused by data_ranges and read_at"
    );
    assert!(checked >= 8 && compressed >= 4, "{checked} {compressed}");
}

/// Reading a compressed file in many chunks decodes its run list once.
fn compressed_runs_decoded_once(img: &Path) {
    let fs = open(img);
    let tree = walk(&fs);
    let node = tree["comp/big_text.txt"];
    let md = fs.metadata(node).unwrap();
    assert!(md.size > 1 << 20);
    let before = fs.runs_decoded();
    let mut buf = vec![0u8; 8192];
    let mut off = 0;
    while off < md.size {
        off += fs.read_at(node, off, &mut buf).unwrap() as u64;
    }
    let _ = fs.data_ranges(node).unwrap();
    let n = fs.runs_decoded() - before;
    eprintln!(
        "comp/big_text.txt: {} chunked reads, run list decoded {n} time(s)",
        md.size.div_ceil(8192)
    );
    assert_eq!(n, 1);
}

fn read_sha(p: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| {
            let (h, p) = l.split_once("  ").unwrap();
            (p.to_string(), h.to_string())
        })
        .collect()
}

fn check_image(img: &Path, src: &Path, big: bool) {
    let name = img.file_name().unwrap().to_string_lossy().to_string();
    let fs = open(img);
    let r: &dyn FilesystemReader = &fs;
    let cluster = u64::from(r.info().block_size);
    assert_eq!(cluster, 4096);
    let tree = walk(r);
    let sha_oracle = read_sha(&img.with_extension("img.sha256"));
    let attrs: BTreeMap<String, u32> = std::fs::read_to_string(img.with_extension("img.attrs"))
        .unwrap()
        .lines()
        .map(|l| {
            let (h, p) = l.split_once('\t').unwrap();
            (p.to_string(), u32::from_str_radix(h, 16).unwrap())
        })
        .collect();
    let infos =
        parse_ntfsinfo(&std::fs::read_to_string(img.with_extension("img.ntfsinfo")).unwrap());

    // 1. Same set of entries as ntfs-3g reports.
    let got: BTreeSet<&String> = tree.keys().collect();
    let want: BTreeSet<&String> = attrs.keys().collect();
    assert_eq!(got, want, "{name}: entry set differs from ntfs-3g");

    let session = read_sha(&img.with_extension("img.sha256-session"));
    let (mut files, mut compressed_files, mut compressed_nonres, mut sparse_files) = (0, 0, 0, 0);
    let mut source_equal = 0;
    let mut ntfs3g_write_errors = Vec::new();
    let mut range_checks = 0;
    for (path, &node) in &tree {
        let md = r.metadata(node).unwrap();
        // 2. Attributes as ntfs-3g reports them (0x800 = compressed, 0x200 = sparse).
        let a = attrs[path];
        assert_eq!(
            md.dos_attributes.unwrap() & 0xA00,
            a & 0xA00,
            "{name}:{path}: compressed/sparse attribute bits"
        );
        if md.file_type != FileType::Regular {
            continue;
        }
        files += 1;
        // 3. Content: ntfs-3g's sha256 and, when the file comes from the
        // source tree, the source bytes.
        let data = read_all(r, node, md.size);
        let h = format!("{:x}", Sha256::digest(&data));
        assert_eq!(
            h, sha_oracle[path],
            "{name}:{path}: sha256 differs from ntfs-3g"
        );
        let srcf = src.join(path);
        if srcf.exists() {
            let want = std::fs::read(&srcf).unwrap();
            if format!("{:x}", Sha256::digest(&want)) == sha_oracle[path] {
                assert!(want == data, "{name}:{path}: content differs from source");
                source_equal += 1;
            } else {
                // ntfs-3g itself did not store the source content: we must
                // match what is on disk (checked above), not the source.
                let first = want.iter().zip(&data).position(|(a, b)| a != b);
                ntfs3g_write_errors.push(format!(
                    "{path} (first difference at byte {first:?}; in-session ntfs-3g view {})",
                    if session[path] == h {
                        "= on-disk"
                    } else {
                        "= source"
                    }
                ));
            }
        }
        // 4. Allocated ranges vs libntfs-3g's runlist.
        let info = &infos[path];
        assert_eq!(info.data_size, md.size, "{name}:{path}: size");
        if a & 0x800 != 0 {
            compressed_files += 1;
            if !info.resident {
                assert_eq!(info.flags & 1, 1, "{name}:{path}: $DATA not compressed");
                compressed_nonres += 1;
            }
        }
        if a & 0x200 != 0 {
            sparse_files += 1;
        }
        let got = r.data_ranges(node).unwrap();
        assert_eq!(
            got,
            expected_ranges(info, cluster),
            "{name}:{path}: data ranges vs ntfsinfo runlist"
        );
        range_checks += 1;
    }
    assert!(attrs["comp"] & 0x800 != 0);
    eprintln!(
        "{name}: {} entries (same set as ntfs-3g), {files} files: sha256 = ntfs-3g on-disk view for {files}, bytes = source for {source_equal}, data ranges = ntfsinfo runlist for {range_checks}; {compressed_files} compressed ({compressed_nonres} non-resident LZNT1), {sparse_files} sparse",
        tree.len()
    );
    eprintln!(
        "{name}: {} file(s) where ntfs-3g did not write the source content (we match the disk): {ntfs3g_write_errors:#?}",
        ntfs3g_write_errors.len()
    );
    assert!(compressed_nonres >= if big { 9 } else { 7 });
    assert!(sparse_files >= 4);
    if big {
        // Really compressed on disk (not stored): ntfsinfo's compressed size.
        let i = &infos["comp/big_text.txt"];
        assert!(i.compressed_size.unwrap() < i.data_size / 2, "{i:?}");
        let i = &infos["comp/zeros.bin"];
        assert_eq!(
            r.data_ranges(tree["comp/zeros.bin"]).unwrap(),
            Some(vec![]),
            "{i:?}"
        );
    }

    // 5. Case-insensitive lookups vs lowntfs-3g -o ignore_case (same
    // $UpCase table semantics). Exception: when names differ only by case
    // (case/dup, POSIX namespace), we prefer the exact name while
    // lowntfs-3g returns the first match: checked separately below.
    let lookups = std::fs::read_to_string(img.with_extension("img.lookups")).unwrap();
    let (mut agree, mut found) = (0, 0);
    for l in lookups.lines() {
        let (ino, q) = l.split_once('\t').unwrap();
        if simple_lower(q).starts_with("case/dup/") {
            continue;
        }
        let want = (ino != "-").then(|| ino.parse::<u64>().unwrap());
        let got = r
            .resolve(&VPath::parse(&format!("/{q}")).unwrap(), false)
            .ok();
        assert_eq!(got, want, "{name}: lookup {q:?} vs lowntfs-3g ignore_case");
        agree += 1;
        found += usize::from(want.is_some());
    }
    assert!(found > 80, "{found}");
    let dup = tree["case/dup"];
    for (n, want) in [
        ("Same.txt", "case/dup/Same.txt"),
        ("same.txt", "case/dup/same.txt"),
    ] {
        let e = r.lookup_in(dup, &FsName::new(n).unwrap()).unwrap().unwrap();
        assert_eq!(e.node, tree[want]);
        assert_eq!(e.name.as_bytes(), n.as_bytes(), "exact name returned");
    }
    let any = r
        .lookup_in(dup, &FsName::new("SAME.TXT").unwrap())
        .unwrap()
        .unwrap();
    assert!(any.node == tree["case/dup/Same.txt"] || any.node == tree["case/dup/same.txt"]);
    let case_dir = tree["case"];
    assert!(r
        .lookup_in(case_dir, &FsName::new("STRASSE.TXT").unwrap())
        .unwrap()
        .is_none());
    assert!(r
        .lookup_in(case_dir, &FsName::new("STRAßE.TXT").unwrap())
        .unwrap()
        .is_some());
    assert!(r
        .lookup_in(case_dir, &FsName::new("nope").unwrap())
        .unwrap()
        .is_none());
    // read_dir keeps the exact on-disk names.
    let names: BTreeSet<String> = r
        .read_dir(case_dir)
        .unwrap()
        .into_iter()
        .map(|e| e.name.to_string_lossy())
        .collect();
    assert!(names.contains("Readme.TXT") && names.contains("Ärger.txt"));
    eprintln!("{name}: {agree} case-insensitive lookups agree with lowntfs-3g ignore_case ({found} found, {} not found)", agree - found);
}

/// Flip bytes of the real image in memory (MFT records, compressed
/// clusters, anywhere non-zero), open + walk + read everything: no panic in
/// this crate, no hang. Panics inside the `ntfs` crate are contained by the
/// backend and counted.
fn mutation_fuzz(img: &Path) {
    let iters: usize = std::env::var("NTFS_MUTFUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let base = std::fs::read(img).unwrap();
    let infos =
        parse_ntfsinfo(&std::fs::read_to_string(img.with_extension("img.ntfsinfo")).unwrap());
    let cluster = 4096u64;
    let le64 = |o: usize| u64::from_le_bytes(base[o..o + 8].try_into().unwrap());
    let mft = (le64(0x30) * cluster) as usize;
    let mut comp_bytes: Vec<usize> = Vec::new();
    for i in infos.values().filter(|i| i.flags & 1 != 0 && !i.resident) {
        for &(_, lcn, len) in &i.runs {
            if let Some(l) = lcn {
                let s = (l * cluster) as usize;
                comp_bytes.extend(s..s + (len * cluster) as usize);
            }
        }
    }
    let nonzero: Vec<usize> = (0..base.len()).filter(|&i| base[i] != 0).collect();
    assert!(!comp_bytes.is_empty());

    let ours = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let foreign = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let (ours, foreign) = (ours.clone(), foreign.clone());
        std::panic::set_hook(Box::new(move |p| {
            let loc = p.location().map(|l| l.to_string()).unwrap_or_default();
            if loc.contains("fsbridge-ntfs") || loc.contains("fsbridge_ntfs") {
                ours.lock().unwrap().push(format!("{loc}: {p}"));
            } else {
                foreign.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }));
    }
    let mut rng = Rng(0xDEAD_BEEF_1234_5678);
    let (mut opened, mut errors, mut bytes_read) = (0usize, 0usize, 0u64);
    let (mut hole_checks, mut hole_bad) = (0usize, Vec::<String>::new());
    let t0 = std::time::Instant::now();
    for it in 0..iters {
        let mut data = base.clone();
        let flips = 1 + (rng.next() % 8) as usize;
        for _ in 0..flips {
            let pos = match rng.next() % 3 {
                0 => mft + (rng.next() % (160 * 1024)) as usize,
                1 => comp_bytes[(rng.next() % comp_bytes.len() as u64) as usize],
                _ => nonzero[(rng.next() % nonzero.len() as u64) as usize],
            };
            data[pos] ^= (1 + rng.next() % 255) as u8;
        }
        let dev: DeviceRef = Arc::new(MemDevice::new(data));
        let t = std::time::Instant::now();
        let Ok(fs) = NtfsFs::open(dev) else {
            errors += 1;
            continue;
        };
        opened += 1;
        let r: &dyn FilesystemReader = &fs;
        let mut stack = vec![(r.root(), 0usize)];
        let mut seen = 0usize;
        while let Some((n, depth)) = stack.pop() {
            let Ok(ents) = r.read_dir(n) else {
                errors += 1;
                continue;
            };
            for e in ents {
                seen += 1;
                if seen > 10_000 {
                    break;
                }
                let _ = r.lookup_in(n, &e.name);
                if let Some(up) = e.name.to_str().map(simple_upper).and_then(FsName::new) {
                    let _ = r.lookup_in(n, &up);
                }
                let Ok(md) = r.metadata(e.node) else {
                    errors += 1;
                    continue;
                };
                let _ = r.xattrs(e.node);
                match md.file_type {
                    FileType::Directory if depth < 16 => stack.push((e.node, depth + 1)),
                    FileType::Regular => {
                        match r.data_ranges(e.node) {
                            Err(_) => errors += 1,
                            Ok(ranges) => {
                                hole_bad.extend(check_holes(r, e.node, md.size, ranges.as_deref()));
                                hole_checks += 1;
                            }
                        }
                        let mut buf = vec![0u8; 1 << 20];
                        let mut off = 0u64;
                        while off < md.size.min(16 << 20) {
                            match r.read_at(e.node, off, &mut buf) {
                                Ok(0) => break,
                                Err(_) => {
                                    errors += 1;
                                    break;
                                }
                                Ok(k) => {
                                    off += k as u64;
                                    bytes_read += k as u64;
                                }
                            }
                        }
                    }
                    FileType::Symlink => {
                        let _ = r.read_link(e.node);
                    }
                    _ => {}
                }
            }
        }
        assert!(
            t.elapsed().as_secs() < 30,
            "iteration {it} took {:?} (hang?)",
            t.elapsed()
        );
    }
    let _ = std::panic::take_hook();
    let ours = ours.lock().unwrap();
    eprintln!(
        "mutation fuzz: {iters} iterations in {:?}, {opened} opened, {errors} errors, {} MiB read, {} contained panics in the ntfs crate, {} panics in fsbridge-ntfs",
        t0.elapsed(),
        bytes_read >> 20,
        foreign.load(std::sync::atomic::Ordering::Relaxed),
        ours.len()
    );
    assert!(ours.is_empty(), "panics in fsbridge-ntfs: {ours:#?}");
    eprintln!("mutation fuzz: holes checked for {hole_checks} files");
    assert!(
        hole_bad.is_empty(),
        "holes reported by data_ranges that do not read as zeros: {hole_bad:#?}"
    );
}

/// The copier writes zeros for every byte outside `data_ranges` without
/// reading it: those bytes must read back as zeros, without error (else
/// data or a corruption report would be silently lost). Checks the first
/// 16 MiB.
fn check_holes(
    r: &dyn FilesystemReader,
    node: NodeId,
    size: u64,
    ranges: Option<&[(u64, u64)]>,
) -> Vec<String> {
    let Some(ranges) = ranges else {
        return Vec::new();
    };
    let size = size.min(16 << 20);
    let mut holes = Vec::new();
    let mut pos = 0u64;
    for &(s, l) in ranges {
        if s > pos {
            holes.push((pos, s.min(size)));
        }
        pos = pos.max(s.saturating_add(l));
    }
    if pos < size {
        holes.push((pos, size));
    }
    let mut bad = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    for (s, e) in holes {
        let mut off = s;
        while off < e {
            let n = ((e - off) as usize).min(buf.len());
            match r.read_at(node, off, &mut buf[..n]) {
                Ok(0) => break,
                Ok(k) if buf[..k].iter().all(|&b| b == 0) => off += k as u64,
                Ok(_) => {
                    bad.push(format!("node {node}: non-zero bytes in hole at {off}"));
                    break;
                }
                Err(err) => {
                    bad.push(format!("node {node}: hole at {off} fails to read: {err}"));
                    break;
                }
            }
        }
    }
    bad
}
