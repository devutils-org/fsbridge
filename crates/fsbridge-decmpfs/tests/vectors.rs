//! FSBridge's decoders against streams written by independent encoders
//! (Python's zlib, Apple's reference LZVN / LZFSE encoders: see
//! `tests/data/README.md`), plus mutation and random-input fuzzing of every
//! decoder (no panic, never more output than expected).

use fsbridge_decmpfs::{lzfse, lzvn, Decmpfs};
use proptest::prelude::*;
use std::path::{Path, PathBuf};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

fn read(p: &str) -> Vec<u8> {
    std::fs::read(dir().join(p)).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// `lines` input (same formula as tests/data/README.md).
fn lines(n: usize) -> Vec<u8> {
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

fn zlib(src: &[u8], expected: usize) -> fsbridge_core::Result<Vec<u8>> {
    // Through the decmpfs layer: an inline type-3 file.
    let mut x = b"fpmc".to_vec();
    x.extend_from_slice(&3u32.to_le_bytes());
    x.extend_from_slice(&(expected as u64).to_le_bytes());
    x.extend_from_slice(src);
    Decmpfs::open(&x, None)?.read_all(None, 1 << 24)
}

type Decoder = fn(&[u8], usize) -> fsbridge_core::Result<Vec<u8>>;

const DECODERS: [(&str, Decoder); 3] = [
    ("zlib", zlib),
    ("lzvn", lzvn::decode),
    ("lzfse", lzfse::decode),
];

/// (stream file, expected content)
fn vectors() -> Vec<(String, Vec<u8>)> {
    let mut v = Vec::new();
    for n in ["small", "text", "random"] {
        let orig = read(&format!("{n}/original"));
        for a in ["zlib", "lzvn", "lzfse"] {
            v.push((format!("{n}/whole.{a}"), orig.clone()));
        }
    }
    let l = lines(150_000);
    v.push(("lines/whole.zlib".into(), l.clone()));
    v.push(("lines/whole.lzfse".into(), l.clone()));
    for (i, c) in l.chunks(65536).enumerate() {
        for a in ["zlib", "lzvn", "lzfse"] {
            v.push((format!("lines/chunk-{i:05}.{a}"), c.to_vec()));
        }
    }
    v
}

fn decoder(file: &str) -> Decoder {
    let ext = file.rsplit('.').next().unwrap();
    DECODERS.iter().find(|d| d.0 == ext).unwrap().1
}

#[test]
fn independent_vectors_decode_exactly() {
    assert_eq!(lines(1500), read("small/original"));
    let mut n = 0;
    for (f, want) in vectors() {
        let got = decoder(&f)(&read(&f), want.len()).unwrap_or_else(|e| panic!("{f}: {e}"));
        assert!(got == want, "{f}: content differs");
        // One byte less or more than the stream holds is refused.
        assert!(decoder(&f)(&read(&f), want.len() + 1).is_err(), "{f}: +1");
        if !want.is_empty() {
            assert!(decoder(&f)(&read(&f), want.len() - 1).is_err(), "{f}: -1");
        }
        n += 1;
    }
    eprintln!("{n} independent streams decoded, all identical to their input");
    assert_eq!(n, 20);
}

/// The vectors cover every LZFSE block kind the reference encoder writes.
#[test]
fn lzfse_block_kinds_are_covered() {
    assert_eq!(&read("small/whole.lzfse")[..4], b"bvxn");
    assert_eq!(&read("text/whole.lzfse")[..4], b"bvx2");
    assert_eq!(&read("random/whole.lzfse")[..4], b"bvx-");
    assert_eq!(&read("lines/chunk-00000.lzfse")[..4], b"bvx2");
}

/// `bvx1` (uncompressed frequency tables): no encoder writes it; the `bvx2`
/// header of a reference stream is rewritten in the `bvx1` layout of
/// `lzfse_internal.h` and must decode to the same bytes.
#[test]
fn bvx1_layout_decodes_like_bvx2() {
    let s = read("text/whole.lzfse");
    let le64 = |o: usize| u64::from_le_bytes(s[o..o + 8].try_into().unwrap());
    let f = |v: u64, off: u32, n: u32| ((v >> off) & ((1u64 << n) - 1)) as u32;
    let (v0, v1, v2) = (le64(8), le64(16), le64(24));
    let header_size = f(v2, 0, 32) as usize;
    // Decode the frequency tables (same coding as the decoder; checked by
    // the decoded output).
    let mut freq = Vec::new();
    let (mut acc, mut nb, mut p) = (0u32, 0u32, 32usize);
    const NBITS: [u32; 32] = [
        2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3, 2, 14, 2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3,
        2, 14,
    ];
    const VAL: [u16; 32] = [
        0, 2, 1, 4, 0, 3, 1, 0, 0, 2, 1, 5, 0, 3, 1, 0, 0, 2, 1, 6, 0, 3, 1, 0, 0, 2, 1, 7, 0, 3,
        1, 0,
    ];
    for _ in 0..360 {
        while p < header_size && nb + 8 <= 32 {
            acc |= u32::from(s[p]) << nb;
            nb += 8;
            p += 1;
        }
        let b = (acc & 31) as usize;
        let n = NBITS[b];
        freq.push(match n {
            8 => 8 + ((acc >> 4) & 0xF) as u16,
            14 => 24 + ((acc >> 4) & 0x3FF) as u16,
            _ => VAL[b],
        });
        acc >>= n;
        nb -= n;
    }
    let mut h = vec![0u8; 772];
    h[0..4].copy_from_slice(b"bvx1");
    h[4..8].copy_from_slice(&s[4..8]);
    let put32 = |h: &mut Vec<u8>, o: usize, v: u32| h[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let put16 =
        |h: &mut Vec<u8>, o: usize, v: u32| h[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
    let (nlp, nlmd) = (f(v0, 20, 20), f(v1, 40, 20));
    put32(&mut h, 8, nlp + nlmd);
    put32(&mut h, 12, f(v0, 0, 20));
    put32(&mut h, 16, f(v0, 40, 20));
    put32(&mut h, 20, nlp);
    put32(&mut h, 24, nlmd);
    put32(&mut h, 28, (f(v0, 60, 3) as i32 - 7) as u32);
    for i in 0..4 {
        put16(&mut h, 32 + 2 * i, f(v1, 10 * i as u32, 10));
    }
    put32(&mut h, 40, (f(v1, 60, 3) as i32 - 7) as u32);
    put16(&mut h, 44, f(v2, 32, 10));
    put16(&mut h, 46, f(v2, 42, 10));
    put16(&mut h, 48, f(v2, 52, 10));
    for (i, v) in freq.iter().enumerate() {
        put16(&mut h, 50 + 2 * i, u32::from(*v));
    }
    let mut v1s = h;
    v1s.extend_from_slice(&s[header_size..]);
    let want = read("text/original");
    assert_eq!(lzfse::decode(&v1s, want.len()).unwrap(), want);
}

fn mutate_all(iters_per_vector: usize) -> (usize, usize) {
    let mut seed = 0x1234_5678_9ABC_DEF1u64;
    let mut rnd = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n.max(1) as u64) as usize
    };
    let (mut total, mut ok) = (0, 0);
    for (f, want) in vectors() {
        let src = read(&f);
        let dec = decoder(&f);
        for _ in 0..iters_per_vector {
            let mut m = src.clone();
            match rnd(4) {
                0 => m.truncate(rnd(m.len() + 1)),
                1 => {
                    for _ in 0..1 + rnd(4) {
                        let i = rnd(m.len());
                        m[i] ^= 1 << rnd(8);
                    }
                }
                2 => {
                    let i = rnd(m.len());
                    m[i] = [0, 0xFF, 0x7F, 0x80][rnd(4)];
                }
                _ => {
                    let i = rnd(m.len());
                    let extra: Vec<u8> = (0..1 + rnd(16)).map(|_| rnd(256) as u8).collect();
                    m.splice(i..i, extra);
                }
            }
            let expected = if rnd(8) == 0 {
                rnd(2 * want.len() + 2)
            } else {
                want.len()
            };
            let r = std::panic::catch_unwind(|| dec(&m, expected));
            match r {
                Err(_) => panic!("{f}: decoder panicked on a mutant"),
                Ok(Ok(out)) => {
                    assert_eq!(out.len(), expected, "{f}: wrong output size accepted");
                    ok += 1;
                }
                Ok(Err(_)) => {}
            }
            total += 1;
        }
    }
    (total, ok)
}

#[test]
fn mutated_streams_never_panic_nor_overflow() {
    let iters: usize = std::env::var("DECMPFS_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let (total, ok) = mutate_all(iters);
    eprintln!("decmpfs mutation fuzz: {total} mutants, {ok} decoded (exact size), 0 panics");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn random_input_is_bounded(data in proptest::collection::vec(any::<u8>(), 0..2048), expected in 0usize..100_000) {
        for (_, d) in DECODERS {
            if let Ok(out) = d(&data, expected) {
                prop_assert_eq!(out.len(), expected);
            }
        }
    }

    /// Streams with valid LZFSE / LZVN framing and random bodies.
    #[test]
    fn framed_random_bodies_are_bounded(body in proptest::collection::vec(any::<u8>(), 0..1024), kind in 0u8..3, raw in 0u32..200_000) {
        let mut s = match kind {
            0 => b"bvx2".to_vec(),
            1 => b"bvx1".to_vec(),
            _ => b"bvxn".to_vec(),
        };
        s.extend_from_slice(&raw.to_le_bytes());
        s.extend_from_slice(&body);
        if let Ok(out) = lzfse::decode(&s, raw as usize) {
            prop_assert_eq!(out.len(), raw as usize);
        }
    }
}
