//! Hostile input: random volumes and mutated real images must never panic
//! (errors are expected), and walks must terminate.
//!
//! The mutation pass is the in-crate equivalent of
//! `cargo run --release --example mutfuzz -p fsbridge-cli -- <image> N 1`:
//! flip bytes of the real fixture images in memory, open, walk.
//! `HFSPLUS_MUTFUZZ_ITERS=<n>` raises the number of mutants per image.

#[path = "common/mod.rs"]
mod common;

use common::*;
use proptest::prelude::*;

/// A volume header with plausible geometry and random B-tree content.
fn synthetic(mut data: Vec<u8>, node_size_shift: u8, depth: u8) -> Vec<u8> {
    let bs = 4096u32;
    let total = (data.len() / bs as usize) as u32;
    let vh = &mut data[1024..1536];
    vh[0..2].copy_from_slice(b"H+");
    vh[2..4].copy_from_slice(&4u16.to_be_bytes());
    vh[40..44].copy_from_slice(&bs.to_be_bytes());
    vh[44..48].copy_from_slice(&total.to_be_bytes());
    // extents file: block 1; catalog: blocks 2..6; attributes: blocks 6..8.
    let fork = |vh: &mut [u8], off: usize, start: u32, n: u32| {
        vh[off..off + 8].copy_from_slice(&(u64::from(n) * u64::from(bs)).to_be_bytes());
        vh[off + 12..off + 16].copy_from_slice(&n.to_be_bytes());
        vh[off + 16..off + 20].copy_from_slice(&start.to_be_bytes());
        vh[off + 20..off + 24].copy_from_slice(&n.to_be_bytes());
    };
    fork(vh, 192, 1, 1);
    fork(vh, 272, 2, 4);
    fork(vh, 352, 6, 2);
    let ns = 512u16 << (node_size_shift % 4);
    for (start, n) in [(1usize, 1u32), (2, 4), (6, 2)] {
        let h = &mut data[start * bs as usize..start * bs as usize + 64];
        h[8] = 1; // header node
        h[14..16].copy_from_slice(&u16::from(depth % 4).to_be_bytes());
        h[16..20].copy_from_slice(&u32::from(depth & 3 != 0).to_be_bytes());
        h[32..34].copy_from_slice(&ns.to_be_bytes());
        h[36..40].copy_from_slice(&(n * bs / u32::from(ns)).to_be_bytes());
        h[52..56].copy_from_slice(&6u32.to_be_bytes());
    }
    data
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]
    #[test]
    fn random_volumes_never_panic(
        data in proptest::collection::vec(any::<u8>(), 40960..131072),
        ns in 0u8..4,
        depth in 0u8..4,
    ) {
        if let Ok(fs) = open_mem(synthetic(data, ns, depth)) {
            walk_lenient(&fs);
        }
    }

    #[test]
    fn random_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..8192)) {
        if let Ok(fs) = open_mem(data) {
            walk_lenient(&fs);
        }
    }
}

/// xorshift64*: deterministic, dependency-free.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Mutate bytes inside non-zero 512-byte sectors (where the metadata is)
/// and walk every mutant. Returns (mutants, opened).
fn mutate(base: Vec<u8>, iters: u64, seed: u64) -> (u64, u64) {
    let sectors: Vec<usize> = (0..base.len() / 512)
        .filter(|&s| base[s * 512..s * 512 + 512].iter().any(|&b| b != 0))
        .collect();
    let mut rng = Rng(seed);
    let mut opened = 0;
    for _ in 0..iters {
        let mut img = base.clone();
        let flips = 1 + rng.below(16);
        for _ in 0..flips {
            let s = sectors[rng.below(sectors.len() as u64) as usize];
            let o = s * 512 + rng.below(512) as usize;
            img[o] = match rng.below(4) {
                0 => img[o] ^ (1 << rng.below(8)),
                1 => 0xFF,
                2 => 0,
                _ => rng.next() as u8,
            };
        }
        if let Ok(fs) = open_mem(img) {
            opened += 1;
            walk_lenient(&fs);
        }
    }
    (iters, opened)
}

#[test]
fn mutated_fixtures_never_panic() {
    let iters: u64 = std::env::var("HFSPLUS_MUTFUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(150);
    for (i, name) in [
        "dfvfs-hfsplus.raw",
        "dfvfs-apm.dmg",
        "mkfs-jnl.img",
        "xorriso-mini.iso",
        "dfvfs-crafted",
    ]
    .iter()
    .enumerate()
    {
        let base = if *name == "dfvfs-crafted" {
            common::craft::craft_dfvfs(fixture("dfvfs-hfsplus.raw"))
        } else {
            fixture(name)
        };
        let (n, ok) = mutate(base, iters, 0x5EED_0000 + i as u64);
        eprintln!("{name}: {n} mutants, {ok} opened and walked, 0 panics");
    }
}

/// Truncated images: every prefix length class fails cleanly.
#[test]
fn truncated_images_never_panic() {
    let base = fixture("dfvfs-hfsplus.raw");
    for len in [0, 1023, 1024, 1536, 4096, 8192, 65536, 200_000, 1 << 20] {
        if let Ok(fs) = open_mem(base[..len.min(base.len())].to_vec()) {
            walk_lenient(&fs);
        }
    }
}
