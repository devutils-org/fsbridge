//! Test support shared by the APFS and HFS+ decmpfs tests (included with
//! `#[path]`): the independent test vectors of `tests/data`, and the
//! assembly of a `com.apple.decmpfs` attribute and resource fork around
//! compressed chunks.
//!
//! The chunks come from independent compressors; the layout is written from
//! the published descriptions (libfsapfs documentation, afsctool's zlib
//! resource fork with its 50-byte resource map) and is checked by
//! independent readers (libfsapfs, libfshfs, hfsfuse) in the Docker tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub const CHUNK: usize = 65536;

pub fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../fsbridge-decmpfs/tests/data")
}

/// A committed test vector (`<input>/<file>`).
pub fn vector(p: &str) -> Vec<u8> {
    std::fs::read(data_dir().join(p)).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// The `lines` input of the vectors (see tests/data/README.md).
pub fn lines(n: usize) -> Vec<u8> {
    let mut s = Vec::new();
    let mut i = 0;
    while s.len() < n {
        s.extend_from_slice(
            format!("line {i:05}: the quick brown fox jumps over the lazy dog\n").as_bytes(),
        );
        i += 1;
    }
    s.truncate(n);
    s
}

/// `xorshift64` bytes (incompressible).
pub fn random(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// `com.apple.decmpfs` value: header + inline payload.
pub fn header(kind: u32, size: u64, payload: &[u8]) -> Vec<u8> {
    let mut v = b"fpmc".to_vec();
    v.extend_from_slice(&kind.to_le_bytes());
    v.extend_from_slice(&size.to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// A chunk stored uncompressed after a one-byte marker.
pub fn stored(marker: u8, data: &[u8]) -> Vec<u8> {
    let mut v = vec![marker];
    v.extend_from_slice(data);
    v
}

/// Resource fork of a chunked type: zlib (4) uses the resource-fork layout
/// with a chunk table of `(offset, size)` pairs; LZVN (8), raw (10) and
/// LZFSE (12) a table of `n + 1` offsets.
pub fn resource_fork(kind: u32, chunks: &[Vec<u8>]) -> Vec<u8> {
    if kind == 4 {
        let n = chunks.len() as u32;
        let mut res = n.to_le_bytes().to_vec();
        let mut off = 4 + 8 * n;
        for c in chunks {
            res.extend_from_slice(&off.to_le_bytes());
            res.extend_from_slice(&(c.len() as u32).to_le_bytes());
            off += c.len() as u32;
        }
        for c in chunks {
            res.extend_from_slice(c);
        }
        let data_len = 4 + res.len() as u32;
        let mut f = vec![0u8; 0x100];
        f[0..4].copy_from_slice(&0x100u32.to_be_bytes());
        f[4..8].copy_from_slice(&(0x100 + data_len).to_be_bytes());
        f[8..12].copy_from_slice(&data_len.to_be_bytes());
        f[12..16].copy_from_slice(&50u32.to_be_bytes());
        f.extend_from_slice(&(res.len() as u32).to_be_bytes());
        f.extend_from_slice(&res);
        // 50-byte resource map, as written by afsctool.
        let mut map = vec![0u8; 24];
        map.extend_from_slice(&0x1Cu16.to_be_bytes());
        map.extend_from_slice(&0x32u16.to_be_bytes());
        map.extend_from_slice(&0u16.to_be_bytes());
        map.extend_from_slice(b"cmpf");
        map.extend_from_slice(&0xAu32.to_be_bytes());
        map.extend_from_slice(&0xFFFF_0100u64.to_le_bytes());
        map.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(map.len(), 50);
        f.extend_from_slice(&map);
        f
    } else {
        let n = chunks.len();
        let mut off = 4 * (n as u32 + 1);
        let mut f = off.to_le_bytes().to_vec();
        for c in chunks {
            off += c.len() as u32;
            f.extend_from_slice(&off.to_le_bytes());
        }
        for c in chunks {
            f.extend_from_slice(c);
        }
        f
    }
}

/// One compressed test file: its name, original content, decmpfs value and
/// resource fork.
#[derive(Clone)]
pub struct Sample {
    pub name: String,
    pub kind: u32,
    pub content: Vec<u8>,
    pub decmpfs: Vec<u8>,
    pub rsrc: Option<Vec<u8>>,
}

impl Sample {
    pub fn inline(name: &str, kind: u32, content: &[u8], payload: &[u8]) -> Self {
        Self {
            name: name.into(),
            kind,
            content: content.to_vec(),
            decmpfs: header(kind, content.len() as u64, payload),
            rsrc: None,
        }
    }
    pub fn forked(name: &str, kind: u32, content: &[u8], chunks: &[Vec<u8>]) -> Self {
        assert_eq!(chunks.len(), content.len().div_ceil(CHUNK));
        Self {
            name: name.into(),
            kind,
            content: content.to_vec(),
            decmpfs: header(kind, content.len() as u64, &[]),
            rsrc: Some(resource_fork(kind, chunks)),
        }
    }
}

/// Files built from the committed vectors only (no Docker needed): every
/// supported type, stored markers, an attribute large enough to leave the
/// inode (APFS: data stream), multi-chunk resource forks.
pub fn committed_samples() -> Vec<Sample> {
    let small = vector("small/original");
    let text = vector("text/original");
    let rnd = vector("random/original");
    let l = lines(150_000);
    let lc = |a: &str| -> Vec<Vec<u8>> {
        (0..3)
            .map(|i| vector(&format!("lines/chunk-{i:05}.{a}")))
            .collect()
    };
    let raw_chunks: Vec<Vec<u8>> = l.chunks(CHUNK).map(|c| stored(0xCC, c)).collect();
    let mixed = |a: &str, marker: u8| {
        let mut c = lc(a);
        c[1] = stored(marker, &l[CHUNK..2 * CHUNK]);
        c
    };
    vec![
        Sample::inline("t1-uncompressed", 1, &small[..200], &small[..200]),
        Sample::inline("t1-empty", 1, b"", b""),
        Sample::inline("t3-zlib", 3, &small, &vector("small/whole.zlib")),
        Sample::inline("t3-zlib-text", 3, &text, &vector("text/whole.zlib")),
        Sample::inline("t3-stored-ff", 3, &rnd, &stored(0xFF, &rnd)),
        Sample::inline("t7-lzvn", 7, &small, &vector("small/whole.lzvn")),
        Sample::inline("t7-lzvn-random", 7, &rnd, &vector("random/whole.lzvn")),
        Sample::inline("t7-stored-06", 7, &small, &stored(0x06, &small)),
        Sample::inline("t9-raw-cc", 9, &small, &stored(0xCC, &small)),
        Sample::inline("t11-lzfse-bvxn", 11, &small, &vector("small/whole.lzfse")),
        Sample::inline("t11-lzfse-bvx2", 11, &text, &vector("text/whole.lzfse")),
        Sample::inline(
            "t11-lzfse-raw-block",
            11,
            &rnd,
            &vector("random/whole.lzfse"),
        ),
        Sample::forked("t4-zlib-fork", 4, &l, &lc("zlib")),
        Sample::forked("t4-zlib-fork-mixed-ff", 4, &l, &mixed("zlib", 0xFF)),
        Sample::forked("t8-lzvn-fork", 8, &l, &lc("lzvn")),
        Sample::forked("t8-lzvn-fork-mixed-06", 8, &l, &mixed("lzvn", 0x06)),
        Sample::forked("t10-raw-fork", 10, &l, &raw_chunks),
        Sample::forked("t12-lzfse-fork", 12, &l, &lc("lzfse")),
        Sample::forked("t12-lzfse-fork-mixed-ff", 12, &l, &mixed("lzfse", 0xFF)),
        Sample::forked("t12-lzfse-fork-mixed-06", 12, &l, &mixed("lzfse", 0x06)),
    ]
}

/// Inputs of the Docker test (bigger than the committed vectors).
pub fn docker_inputs() -> Vec<(&'static str, Vec<u8>)> {
    let mut mixed = lines(200_000);
    mixed[70_000..140_000].copy_from_slice(&random(70_000, 7));
    vec![
        ("lines300k", lines(300_000)),
        ("exact64k", lines(CHUNK)),
        ("exact64k1", lines(CHUNK + 1)),
        ("mixed", mixed),
        ("random70k", random(70_000, 11)),
        ("tiny", b"x".to_vec()),
        ("small", lines(3000)),
    ]
}

/// Chunks of `data` compressed with `algo` by the independent encoders;
/// a chunk the encoder refused or that does not shrink is stored with
/// `marker` (as Apple's writers do).
pub fn chunks_of(
    dir: &std::path::Path,
    name: &str,
    data: &[u8],
    algo: &str,
    marker: u8,
) -> (Vec<Vec<u8>>, usize) {
    let mut stored_n = 0;
    let c = data
        .chunks(CHUNK)
        .enumerate()
        .map(
            |(i, c)| match std::fs::read(dir.join(format!("{name}/chunk-{i:05}.{algo}"))) {
                Ok(z) if z.len() < c.len() => z,
                _ => {
                    stored_n += 1;
                    stored(marker, c)
                }
            },
        )
        .collect();
    (c, stored_n)
}

pub fn docker_samples(vec_dir: &std::path::Path, lzfse_marker: u8) -> Vec<Sample> {
    let mut out = Vec::new();
    for (name, data) in docker_inputs() {
        for (algo, inline_t, fork_t, marker) in [
            ("zlib", 3u32, 4u32, 0xFFu8),
            ("lzvn", 7, 8, 0x06),
            ("lzfse", 11, 12, lzfse_marker),
        ] {
            if data.len() <= CHUNK {
                let whole = std::fs::read(vec_dir.join(format!("{name}/whole.{algo}")));
                let payload = match whole {
                    Ok(z) if z.len() < data.len() => z,
                    _ => stored(marker, &data),
                };
                out.push(Sample::inline(
                    &format!("{name}.{inline_t}"),
                    inline_t,
                    &data,
                    &payload,
                ));
            }
            let (chunks, _) = chunks_of(vec_dir, name, &data, algo, marker);
            out.push(Sample::forked(
                &format!("{name}.{fork_t}"),
                fork_t,
                &data,
                &chunks,
            ));
        }
        let raw: Vec<Vec<u8>> = data.chunks(CHUNK).map(|c| stored(0xCC, c)).collect();
        out.push(Sample::forked(&format!("{name}.10"), 10, &data, &raw));
        // Uncompressed inline data only for small files (as a writer would
        // do: it lives in the attribute).
        if data.len() <= 4096 {
            out.push(Sample::inline(
                &format!("{name}.9"),
                9,
                &data,
                &stored(0xCC, &data),
            ));
            out.push(Sample::inline(&format!("{name}.1"), 1, &data, &data));
        }
    }
    out
}

/// Write the Docker inputs to `<tmp>/in` and compress them with the
/// independent encoders (`scripts/decmpfs-vectors.sh`) into `<tmp>/vec`.
pub fn compress_docker_inputs(tmp: &Path) -> PathBuf {
    let inputs = tmp.join("in");
    std::fs::create_dir_all(&inputs).unwrap();
    for (n, d) in docker_inputs() {
        std::fs::write(inputs.join(n), d).unwrap();
    }
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let vecs = tmp.join("vec");
    let st = std::process::Command::new(scripts.join("decmpfs-vectors.sh"))
        .arg(&inputs)
        .arg(&vecs)
        .status()
        .unwrap();
    assert!(st.success(), "decmpfs-vectors.sh failed");
    vecs
}
