//! Transparently compressed (decmpfs) files on crafted HFS+ volumes.
//!
//! The volume is `mkfs-plain.img` (hfsprogs `mkfs.hfsplus`) with compressed
//! files added the way macOS lays them out: `UF_COMPRESSED`, an inline
//! `com.apple.decmpfs` attribute, the chunks in the resource fork. The
//! compressed payloads come from independent compressors (Python's zlib,
//! Apple's reference LZVN/LZFSE encoders); the Docker test also reads the
//! volume with libfshfs and hfsfuse (`scripts/decmpfs-oracle.sh`).

mod common;

#[path = "../../fsbridge-decmpfs/tests/support/mod.rs"]
mod support;

use common::craft::{add_compressed, Img, NewCompressed, MAX_INLINE_ATTR};
use common::*;
use fsbridge_core::{FilesystemReader, FsError, FsName, NodeId, ReaderExt};
use std::collections::BTreeMap;
use support::*;

/// `mkfs-plain.img` with `samples` added to the root folder; samples whose
/// decmpfs attribute cannot be inline (as macOS would never write them) are
/// left out.
fn build(samples: &[Sample]) -> (Vec<u8>, Vec<Sample>) {
    let mut img = Img::new(fixture("mkfs-plain.img"));
    let kept: Vec<Sample> = samples
        .iter()
        .filter(|s| s.decmpfs.len() <= MAX_INLINE_ATTR)
        .cloned()
        .collect();
    let files: Vec<NewCompressed> = kept
        .iter()
        .map(|s| NewCompressed {
            name: &s.name,
            decmpfs: &s.decmpfs,
            rsrc: s.rsrc.as_deref(),
            data: b"",
        })
        .collect();
    add_compressed(&mut img, 2, &files);
    (img.d, kept)
}

fn node(fs: &dyn FilesystemReader, name: &str) -> NodeId {
    fs.lookup_in(fs.root(), &FsName::new(name.as_bytes().to_vec()).unwrap())
        .unwrap()
        .unwrap_or_else(|| panic!("{name} not found"))
        .node
}

fn read_pieces(fs: &dyn FilesystemReader, n: NodeId, size: u64) -> Vec<u8> {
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
    let (img, samples) = build(&committed_samples());
    let fs = open_mem(img).unwrap();
    let mut per_type: BTreeMap<u32, usize> = BTreeMap::new();
    for s in &samples {
        let n = node(&fs, &s.name);
        let md = fs.metadata(n).unwrap();
        assert_eq!(md.size, s.content.len() as u64, "{}", s.name);
        assert!(read_pieces(&fs, n, md.size) == s.content, "{}", s.name);
        assert_eq!(fs.data_ranges(n).unwrap(), None, "{}", s.name);
        assert!(fs.xattrs(n).unwrap().is_empty(), "{}", s.name);
        *per_type.entry(s.kind).or_default() += 1;
    }
    let l = lines(150_000);
    for name in [
        "t4-zlib-fork-mixed-ff",
        "t8-lzvn-fork",
        "t12-lzfse-fork-mixed-06",
    ] {
        let n = node(&fs, name);
        for (off, len) in [(65530u64, 20usize), (0, 1), (131_071, 2), (149_990, 100)] {
            let mut b = vec![0u8; len];
            let k = fs.read_at(n, off, &mut b).unwrap();
            let end = (off as usize + len).min(l.len());
            assert_eq!(&b[..k], &l[off as usize..end], "{name} @{off}");
        }
    }
    eprintln!(
        "HFS+ decmpfs files read back exactly ({} of {} samples inline-able): per type {per_type:?}",
        samples.len(),
        committed_samples().len()
    );
    assert_eq!(per_type.len(), 9);
}

#[test]
fn unsupported_and_hostile_files_are_errors() {
    let l = lines(150_000);
    let mut cases: Vec<(Sample, &str)> = Vec::new();
    for t in [5u32, 13, 14, 2] {
        cases.push((
            Sample::inline(&format!("type{t}"), t, b"abc", b"\x00\x00\x00\x00"),
            "not supported",
        ));
    }
    let good = Sample::forked(
        "x",
        12,
        &l,
        &(0..3)
            .map(|i| vector(&format!("lines/chunk-{i:05}.lzfse")))
            .collect::<Vec<_>>(),
    );
    let mut s = good.clone();
    s.name = "size-mismatch".into();
    s.decmpfs = header(12, 1 << 20, &[]);
    cases.push((s, "chunk table"));
    let mut s = good.clone();
    s.name = "no-fork".into();
    s.rsrc = None;
    cases.push((s, "without a resource fork"));
    let mut s = good.clone();
    s.name = "corrupt-chunk".into();
    let r = s.rsrc.as_mut().unwrap();
    let k = r.len() - 40;
    r[k] ^= 0x55;
    cases.push((s, "decmpfs"));
    let samples: Vec<Sample> = cases.iter().map(|c| c.0.clone()).collect();
    let (img, kept) = build(&samples);
    assert_eq!(kept.len(), samples.len());
    let fs = open_mem(img).unwrap();
    for (s, want) in &cases {
        let n = node(&fs, &s.name);
        let e = match fs.metadata(n) {
            Err(e) => e,
            Ok(md) => fs
                .read_all(n, md.size.max(1))
                .expect_err(&format!("{} accepted", s.name)),
        };
        assert!(e.to_string().contains(want), "{}: {e}", s.name);
        if s.name.starts_with("type") {
            assert!(matches!(e, FsError::Unsupported(_)), "{e}");
        }
    }
}

/// Mutation fuzz of a volume with compressed files: no panic, and a
/// decoded read never exceeds the reported size.
#[test]
fn mutate_compressed_volume() {
    let (img, _) = build(&committed_samples());
    let iters: usize = std::env::var("HFSPLUS_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    // Mutate the metadata (volume header, catalog, attributes) and the
    // resource forks: every 4 KiB block that differs from the blank volume.
    let blank = fixture("mkfs-plain.img");
    let hot: Vec<usize> = (0..img.len() / 4096)
        .filter(|b| img[b * 4096..(b + 1) * 4096] != blank[b * 4096..(b + 1) * 4096])
        .collect();
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    let mut rnd = |n: usize| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s % n as u64) as usize
    };
    let mut reads = 0;
    for it in 0..iters {
        let mut m = img.clone();
        for _ in 0..1 + rnd(8) {
            let o = hot[rnd(hot.len())] * 4096 + rnd(4096);
            m[o] = match rnd(3) {
                0 => 0xFF,
                1 => 0,
                _ => m[o] ^ (1 << rnd(8)),
            };
        }
        let r = std::panic::catch_unwind(|| {
            let Ok(fs) = open_mem(m) else { return 0 };
            let mut ok = 0;
            for e in fs.read_dir(fs.root()).unwrap_or_default() {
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
            Err(_) => panic!("panic on compressed-volume mutant #{it}"),
        }
    }
    eprintln!(
        "HFS+ compressed-volume mutation fuzz: {iters} mutants over {} blocks, {reads} successful reads, 0 panics",
        hot.len()
    );
}

#[test]
#[ignore = "needs docker (Alpine: Apple's lzfse built from source, python3 zlib, libfshfs, hfsfuse via /dev/fuse + CAP_SYS_ADMIN)"]
fn decmpfs_vs_independent_compressors_libfshfs_and_hfsfuse() {
    use sha2::{Digest, Sha256};
    let tmp = std::env::temp_dir().join(format!("fsbridge-hfsplus-decmpfs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let vecs = compress_docker_inputs(&tmp);
    // hfsfuse takes 0x06 as the LZFSE "stored" marker.
    let all = docker_samples(&vecs, 0x06);
    let (img, samples) = build(&all);
    let file = tmp.join("decmpfs.hfsplus");
    std::fs::write(&file, &img).unwrap();
    let fs = open_mem(img).unwrap();
    let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let out = std::process::Command::new(scripts.join("decmpfs-oracle.sh"))
        .arg("hfsplus")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let oracle: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut per_type: BTreeMap<u32, [usize; 3]> = BTreeMap::new();
    let mut disagree = Vec::new();
    for s in &samples {
        let n = node(&fs, &s.name);
        let ours = fs.read_all(n, 1 << 24).unwrap();
        assert!(
            ours == s.content,
            "{}: FSBridge content differs from the original",
            s.name
        );
        let want: String = Sha256::digest(&s.content)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let t = per_type.entry(s.kind).or_default();
        t[0] += 1;
        for (i, who) in [(1, "libfshfs"), (2, "hfsfuse")] {
            let e = &oracle[who]["entries"][&s.name];
            if e["sha256"].as_str() == Some(want.as_str())
                && e["size"].as_u64() == Some(s.content.len() as u64)
            {
                t[i] += 1;
            } else {
                disagree.push((who, s, e.clone()));
            }
        }
    }
    // Every difference must be one of the documented behaviours of the
    // independent readers, checked in their sources; anything else fails.
    // * libfshfs (libfshfs_compression.c) takes only 0xFF as the "stored"
    //   marker of an LZFSE chunk, hfsfuse (and these samples) 0x06; and it
    //   has no type 1 (libfshfs_file_entry.c).
    // * hfsfuse (lib/libhfsuser/decmpfs.c, hfs_decmpfs_compression_supported)
    //   has no type 1 nor 9/10, and shows such a file as empty.
    let unexplained: Vec<String> = disagree
        .iter()
        .filter(|(who, s, e)| {
            let err = e["error"].as_str().unwrap_or("");
            let known = match *who {
                "libfshfs" => {
                    (s.kind == 1 && err.contains("unsupported compression method: 1"))
                        || (matches!(s.kind, 11 | 12)
                            && lzfse_chunk_stored_with_06(s)
                            && err.contains("libfmos_lzfse_decompress"))
                }
                _ => matches!(s.kind, 1 | 9 | 10) && e["size"].as_u64() == Some(0),
            };
            !known
        })
        .map(|(who, s, e)| format!("{who} {}: {e}", s.name))
        .collect();
    eprintln!(
        "HFS+ decmpfs vs originals, libfshfs {} and hfsfuse {} ({} files; {} samples not inline-able left out): \
         per type [files, libfshfs identical, hfsfuse identical]: {per_type:?}",
        oracle["libfshfs"]["version"],
        oracle["hfsfuse_version"],
        samples.len(),
        all.len() - samples.len()
    );
    let mut known: BTreeMap<String, usize> = BTreeMap::new();
    for (who, s, _) in &disagree {
        *known.entry(format!("{who} type {}", s.kind)).or_default() += 1;
    }
    eprintln!("documented oracle differences: {known:?}");
    assert!(
        unexplained.is_empty(),
        "independent readers disagree (image kept: {}):\n{}",
        file.display(),
        unexplained.join("\n")
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Whether an LZFSE sample has a chunk stored with the 0x06 marker.
fn lzfse_chunk_stored_with_06(s: &Sample) -> bool {
    match &s.rsrc {
        None => s.decmpfs.get(16) == Some(&0x06),
        Some(r) => {
            let at =
                |i: usize| u32::from_le_bytes(r[4 * i..4 * i + 4].try_into().unwrap()) as usize;
            let n = at(0) / 4 - 1;
            (0..n).any(|i| r.get(at(i)) == Some(&0x06))
        }
    }
}
