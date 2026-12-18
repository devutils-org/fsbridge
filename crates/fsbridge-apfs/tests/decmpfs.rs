//! Transparently compressed (decmpfs) files on synthetic APFS containers.
//!
//! The compressed payloads come from independent compressors (Python's
//! zlib, Apple's reference LZVN/LZFSE encoders: committed vectors of
//! `fsbridge-decmpfs`, or produced on the fly by
//! `scripts/decmpfs-vectors.sh` in the Docker test). The Docker test also
//! reads the same image with libfsapfs (`scripts/decmpfs-oracle.sh`), so
//! neither the layout written by the test builder nor our reader is its own
//! reference: the original content is.

mod common;

#[path = "../../fsbridge-decmpfs/tests/support/mod.rs"]
mod support;

use common::synth::*;
use common::*;
use fsbridge_apfs::{fix_checksum, ApfsFs};
use fsbridge_core::{FilesystemReader, FsError, ReaderExt, VPath};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use support::*;

fn build(samples: &[Sample]) -> (Vec<u8>, BTreeMap<String, u64>) {
    let mut fs = Fs::new();
    let dir = fs.dir(2, "c");
    let mut ids = BTreeMap::new();
    for s in samples {
        let id = fs.compressed(dir, &s.name, &s.decmpfs, s.rsrc.as_deref());
        ids.insert(s.name.clone(), id);
    }
    // A plain file and a compressed file with a user attribute next to the
    // hidden ones.
    fs.file(2, "plain.txt", b"not compressed\n");
    if let Some(&id) = ids.get("t3-zlib") {
        fs.xattr(id, "com.example.tag", b"kept");
    }
    (fs.build(16), ids)
}

fn open(img: Vec<u8>) -> ApfsFs {
    ApfsFs::open(mem(img)).expect("open synthetic image")
}

/// Node of `p`, without calling metadata() on it (a broken compressed file
/// makes metadata() fail).
fn node(fs: &ApfsFs, p: &str) -> u64 {
    let (dir, name) = p.rsplit_once('/').unwrap();
    let d = if dir.is_empty() {
        fs.root()
    } else {
        fs.resolve(&VPath::parse(dir).unwrap(), false).unwrap()
    };
    fs.lookup_in(
        d,
        &fsbridge_core::FsName::new(name.as_bytes().to_vec()).unwrap(),
    )
    .unwrap()
    .unwrap_or_else(|| panic!("{p} not found"))
    .node
}

/// Read in odd-sized pieces (crossing chunk boundaries).
fn read_pieces(fs: &ApfsFs, n: u64, size: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 7919];
    while (out.len() as u64) < size {
        let k = fs.read_at(n, out.len() as u64, &mut buf).unwrap();
        assert!(k > 0);
        out.extend_from_slice(&buf[..k]);
    }
    assert_eq!(fs.read_at(n, size, &mut buf).unwrap(), 0);
    out
}

#[test]
fn every_supported_type_reads_back_exactly() {
    let samples = committed_samples();
    let (img, _) = build(&samples);
    let fs = open(img);
    let mut per_type: BTreeMap<u32, usize> = BTreeMap::new();
    for s in &samples {
        let n = node(&fs, &format!("/c/{}", s.name));
        let md = fs.metadata(n).unwrap();
        assert_eq!(md.size, s.content.len() as u64, "{}", s.name);
        let got = read_pieces(&fs, n, md.size);
        assert!(got == s.content, "{}: content differs", s.name);
        assert_eq!(fs.read_all(n, 1 << 24).unwrap(), s.content, "{}", s.name);
        // Dense: no sparse ranges reported for the decompressed stream.
        assert_eq!(fs.data_ranges(n).unwrap(), None, "{}", s.name);
        // decmpfs and the resource fork are hidden, like macOS does.
        let x = fs.xattrs(n).unwrap();
        assert!(
            x.iter().all(|x| !x.name.contains("com.apple.")),
            "{}: {x:?}",
            s.name
        );
        *per_type.entry(s.kind).or_default() += 1;
    }
    // Reads at arbitrary offsets, across chunk boundaries.
    let l = lines(150_000);
    for name in [
        "t4-zlib-fork",
        "t8-lzvn-fork-mixed-06",
        "t12-lzfse-fork-mixed-ff",
    ] {
        let n = node(&fs, &format!("/c/{name}"));
        for (off, len) in [(65530u64, 20usize), (0, 1), (131_071, 2), (149_990, 100)] {
            let mut b = vec![0u8; len];
            let k = fs.read_at(n, off, &mut b).unwrap();
            let end = (off as usize + len).min(l.len());
            assert_eq!(&b[..k], &l[off as usize..end], "{name} @{off}");
        }
    }
    let n = node(&fs, "/c/t3-zlib");
    let x = fs.xattrs(n).unwrap();
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].name, "user.com.example.tag");
    assert_eq!(
        fs.read_all(node(&fs, "/plain.txt"), 100).unwrap(),
        b"not compressed\n"
    );
    eprintln!("decmpfs files read back exactly, per type: {per_type:?}");
    assert_eq!(per_type.len(), 9);
}

/// Types not decoded are refused (never read as wrong data); the size is
/// still reported from the header.
#[test]
fn unsupported_types_are_refused() {
    let mut samples = Vec::new();
    for t in [5u32, 13, 14, 2, 0x8000_0001] {
        samples.push(Sample::inline(
            &format!("type{t}"),
            t,
            b"abc",
            b"\x00\x00\x00\x00",
        ));
    }
    samples[0].decmpfs = header(5, 4096, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let (img, _) = build(&samples);
    let fs = open(img);
    for s in &samples {
        let n = node(&fs, &format!("/c/{}", s.name));
        let size = fs.metadata(n).unwrap().size;
        assert!(size == 3 || size == 4096);
        match fs.read_at(n, 0, &mut [0u8; 16]) {
            Err(FsError::Unsupported(m)) => assert!(m.contains("not supported"), "{m}"),
            r => panic!("{}: {r:?}", s.name),
        }
    }
}

/// Hostile layouts: each is an error, never content.
#[test]
fn hostile_compressed_files_are_errors() {
    let l = lines(150_000);
    let good = committed_samples()
        .into_iter()
        .find(|s| s.name == "t8-lzvn-fork")
        .unwrap();
    let mut cases: Vec<(Sample, &str)> = Vec::new();
    // Declared size disagreeing with the chunk table.
    let mut s = good.clone();
    s.name = "size-mismatch".into();
    s.decmpfs = header(8, 300_000, &[]);
    cases.push((s, "chunk table"));
    // Resource fork truncated.
    let mut s = good.clone();
    s.name = "truncated-fork".into();
    let r = s.rsrc.as_mut().unwrap();
    r.truncate(r.len() - 100);
    cases.push((s, "past"));
    // Resource fork missing.
    let mut s = good.clone();
    s.name = "no-fork".into();
    s.rsrc = None;
    cases.push((s, "without a resource fork"));
    // A chunk that decodes to more than 64 KiB.
    let mut s = good.clone();
    s.name = "chunk-too-long".into();
    let mut chunks: Vec<Vec<u8>> = l.chunks(CHUNK).map(|c| stored(0x06, c)).collect();
    chunks[0].push(b'x');
    s.rsrc = Some(resource_fork(8, &chunks));
    cases.push((s, "compressed chunk of 65538 bytes"));
    // Inline zlib stream with a corrupted checksum.
    let small = vector("small/original");
    let mut z = vector("small/whole.zlib");
    let k = z.len() - 1;
    z[k] ^= 1;
    cases.push((Sample::inline("bad-adler", 3, &small, &z), "zlib"));
    // Header shorter than 16 bytes.
    let mut s = Sample::inline("short-header", 3, b"", b"");
    s.decmpfs.truncate(12);
    cases.push((s, "fpmc"));
    let samples: Vec<Sample> = cases.iter().map(|c| c.0.clone()).collect();
    let (img, _) = build(&samples);
    let fs = open(img);
    for (s, want) in &cases {
        let n = node(&fs, &format!("/c/{}", s.name));
        let e = match fs.metadata(n) {
            Err(e) => e,
            Ok(md) => fs
                .read_all(n, md.size.max(1))
                .expect_err(&format!("{} accepted", s.name)),
        };
        assert!(e.to_string().contains(want), "{}: {e}", s.name);
    }
}

/// `UF_COMPRESSED` with a non-empty data stream is ambiguous: refused.
#[test]
fn compressed_flag_with_data_stream_is_refused() {
    let mut fs = Fs::new();
    let id = fs.file(2, "both", b"data stream content");
    fs.inodes.get_mut(&id).unwrap().bsd_flags = 0x20;
    fs.xattr(id, "com.apple.decmpfs", &header(1, 3, b"abc"));
    let fs = open(fs.build(16));
    let n = node(&fs, "/both");
    assert_eq!(fs.metadata(n).unwrap().size, 3);
    assert!(matches!(
        fs.read_at(n, 0, &mut [0u8; 4]),
        Err(FsError::Unsupported(_))
    ));
    // Flag without any decmpfs attribute: no size can be trusted.
    let mut m = Fs::new();
    let id = m.file(2, "noattr", b"");
    m.inodes.get_mut(&id).unwrap().bsd_flags = 0x20;
    let fs = open(m.build(16));
    let n = node(&fs, "/noattr");
    assert_eq!(fs.metadata(n).unwrap().size, 0);
    assert!(matches!(
        fs.read_at(n, 0, &mut [0u8; 4]),
        Err(FsError::Corrupt(m)) if m.contains("no com.apple.decmpfs")
    ));
}

/// Mutation fuzz of an image full of compressed files (test profile, with
/// overflow checks): no panic, and a decoded file is never longer than its
/// reported size.
#[test]
fn mutate_compressed_image() {
    let (img, _) = build(&committed_samples());
    let iters: usize = std::env::var("APFS_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let blocks = img.len() / BS;
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = |n: usize| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s % n as u64) as usize
    };
    let mut reads = 0;
    for it in 0..iters {
        let mut m = img.clone();
        let mut touched = Vec::new();
        for _ in 0..1 + rnd(8) {
            let blk = rnd(blocks);
            let off = rnd(BS);
            m[blk * BS + off] = match rnd(3) {
                0 => 0xFF,
                1 => 0,
                _ => m[blk * BS + off] ^ (1 << rnd(8)),
            };
            touched.push(blk);
        }
        for b in touched {
            fix_checksum(&mut m[b * BS..(b + 1) * BS]);
        }
        let r = std::panic::catch_unwind(|| {
            let Ok(fs) = ApfsFs::open(mem(m)) else {
                return 0;
            };
            let mut ok = 0;
            let Ok(c) = fs.resolve(&VPath::parse("/c").unwrap(), false) else {
                return 0;
            };
            for e in fs.read_dir(c).unwrap_or_default() {
                let _ = fs.xattrs(e.node);
                if let Ok(md) = fs.metadata(e.node) {
                    let mut b = vec![0u8; 70_000];
                    if let Ok(k) = fs.read_at(e.node, 0, &mut b) {
                        assert!(k as u64 <= md.size);
                        ok += 1;
                    }
                    let _ = fs.read_at(e.node, 65_000, &mut b);
                }
            }
            ok
        });
        match r {
            Ok(n) => reads += n,
            Err(_) => panic!("panic on compressed-image mutant #{it}"),
        }
    }
    eprintln!(
        "compressed-image mutation fuzz: {iters} mutants, {reads} successful reads, 0 panics"
    );
}

// ---- Docker: independent compressors and libfsapfs --------------------

fn sha256(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

#[test]
#[ignore = "needs docker (Alpine: Apple's lzfse built from source, python3 zlib, pyfsapfs)"]
fn decmpfs_vs_independent_compressors_and_libfsapfs() {
    let tmp = std::env::temp_dir().join(format!("fsbridge-apfs-decmpfs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let vecs = compress_docker_inputs(&tmp);
    // libfsapfs takes 0xFF as the LZFSE "stored" marker.
    let samples = docker_samples(&vecs, 0xFF);
    let (img, _) = build(&samples);
    let file = tmp.join("decmpfs.apfs");
    std::fs::write(&file, &img).unwrap();
    let fs = open(img);
    let out = std::process::Command::new(scripts.join("decmpfs-oracle.sh"))
        .arg("apfs")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let oracle: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ents = &oracle["libfsapfs"]["entries"];
    let mut per_type: BTreeMap<u32, (usize, usize)> = BTreeMap::new();
    let mut disagree = Vec::new();
    for s in &samples {
        let p = format!("c/{}", s.name);
        let n = node(&fs, &format!("/{p}"));
        let ours = fs.read_all(n, 1 << 24).unwrap();
        assert!(
            ours == s.content,
            "{p}: FSBridge content differs from the original"
        );
        let e = &ents[&p];
        let theirs = e["sha256"].as_str();
        let t = per_type.entry(s.kind).or_default();
        t.0 += 1;
        if theirs == Some(sha256(&s.content).as_str())
            && e["size"].as_u64() == Some(s.content.len() as u64)
        {
            t.1 += 1;
        } else {
            disagree.push(format!("{p}: libfsapfs {e}"));
        }
        // libfsapfs lists the decmpfs attributes; macOS (and we) hide them.
        let names: Vec<&str> = e["xattrs"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert!(names.contains(&"com.apple.decmpfs"), "{p}: {names:?}");
        assert!(fs.xattrs(n).unwrap().is_empty(), "{p}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "APFS decmpfs vs originals and libfsapfs {} ({} files): per type (files, libfsapfs identical): {per_type:?}",
        oracle["libfsapfs"]["version"],
        samples.len()
    );
    eprintln!(
        "libfsapfs differences ({}):\n{}",
        disagree.len(),
        disagree.join("\n")
    );
    // Every difference must be one of two known libfsapfs limitations,
    // checked in its source (libfsapfs_file_entry.c,
    // libfsapfs_internal_file_entry_get_data_stream): type 1 is not in its
    // list of methods, and type 12 is read from com.apple.decmpfs instead of
    // the resource fork (only 4, 8 and 10 are). Anything else fails.
    for d in &disagree {
        let known = (d.contains(".1:") && d.contains("unsupported compression method: 1"))
            || (d.contains(".12:") && d.contains("libfmos_lzfse_decompress"));
        assert!(known, "unexpected libfsapfs disagreement: {d}");
    }
    let n12 = samples.iter().filter(|s| s.kind == 12).count();
    let n1 = samples.iter().filter(|s| s.kind == 1).count();
    assert_eq!(disagree.len(), n12 + n1);
}
