//! Robustness: hostile images never panic or hang.
//!
//! * `mutate_real_image`: flips bytes of the real macOS image in memory. In
//!   half of the mutants the Fletcher-64 checksum of every touched object is
//!   recomputed, so the corruption gets past checksum verification and
//!   reaches the B-tree / record parsers.
//! * `garbage_containers`: proptest with random blocks behind a valid NXSB.
//!
//! `APFS_FUZZ_ITERS` overrides the number of mutants (default 3000).

mod common;

use common::*;
use fsbridge_apfs::{fix_checksum, ApfsFs};
use fsbridge_core::{FileType, FilesystemReader};
use proptest::prelude::*;

/// Bounded walk touching every reader entry point.
fn walk(fs: &dyn FilesystemReader) -> usize {
    let _ = fs.info();
    let mut stack = vec![(fs.root(), 0)];
    let mut n = 0;
    while let Some((node, depth)) = stack.pop() {
        if depth > 12 || n > 500 {
            break;
        }
        if let Ok(es) = fs.read_dir(node) {
            for e in es.into_iter().take(64) {
                n += 1;
                let _ = fs.xattrs(e.node);
                let _ = fs.data_ranges(e.node);
                match fs.metadata(e.node) {
                    Ok(m) if m.file_type == FileType::Directory => stack.push((e.node, depth + 1)),
                    Ok(m) if m.file_type == FileType::Symlink => {
                        let _ = fs.read_link(e.node);
                    }
                    _ => {
                        let mut b = vec![0u8; 9000];
                        let _ = fs.read_at(e.node, 0, &mut b);
                        let _ = fs.read_at(e.node, 4000, &mut b);
                    }
                }
            }
        }
    }
    n
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn mutate_real_image() {
    let Some(img) = fixture("apfs.raw") else {
        return;
    };
    let bs = 4096;
    // Metadata objects = blocks whose checksum is valid.
    let meta: Vec<usize> = (0..img.len() / bs)
        .filter(|&i| {
            let b = &img[i * bs..(i + 1) * bs];
            let mut c = b.to_vec();
            fix_checksum(&mut c);
            c[..8] == b[..8] && b.iter().any(|&x| x != 0)
        })
        .collect();
    assert!(
        meta.len() >= 10,
        "only {} metadata blocks found",
        meta.len()
    );
    let iters: usize = std::env::var("APFS_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000);
    let (mut opened, mut walked, mut entries) = (0usize, 0usize, 0usize);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for it in 0..iters {
        let mut m = img.clone();
        let fixup = it % 2 == 0;
        let nmut = 1 + rng.below(8);
        let mut touched = Vec::new();
        for _ in 0..nmut {
            let blk = meta[rng.below(meta.len())];
            // Bias towards headers/TOC/keys at the start of the object.
            let off = if rng.below(2) == 0 {
                rng.below(256)
            } else {
                rng.below(bs)
            };
            let v = match rng.below(4) {
                0 => 0xFF,
                1 => 0x00,
                2 => (rng.next() & 0xFF) as u8,
                _ => m[blk * bs + off] ^ (1 << rng.below(8)),
            };
            m[blk * bs + off] = v;
            touched.push(blk);
        }
        if fixup {
            for blk in touched {
                fix_checksum(&mut m[blk * bs..(blk + 1) * bs]);
            }
        }
        let res = std::panic::catch_unwind(|| match ApfsFs::open(mem(m)) {
            Ok(fs) => (true, walk(&fs)),
            Err(_) => (false, 0),
        });
        match res {
            Ok((o, n)) => {
                opened += o as usize;
                walked += (n > 0) as usize;
                entries += n;
            }
            Err(_) => panic!("panic on mutant #{it} (fixup={fixup})"),
        }
    }
    eprintln!(
        "apfs mutation fuzz: {iters} mutants over {} metadata blocks, {opened} opened, {walked} walked ({entries} entries visited), 0 panics",
        meta.len()
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]
    #[test]
    fn garbage_containers(mut data in proptest::collection::vec(any::<u8>(), 8 * 4096..24 * 4096),
                          omap in 1u64..8, fs_oid in 1u64..2000) {
        let bs = 4096usize;
        let blocks = (data.len() / bs) as u64;
        data.truncate(blocks as usize * bs);
        // Valid NXSB in block 0 pointing at random blocks, random everything else
        // (with valid checksums so parsing proceeds past verification).
        let b0 = &mut data[..bs];
        b0[32..36].copy_from_slice(b"NXSB");
        b0[36..40].copy_from_slice(&4096u32.to_le_bytes());
        b0[40..48].copy_from_slice(&blocks.to_le_bytes());
        b0[64..72].copy_from_slice(&2u64.to_le_bytes());
        b0[104..108].copy_from_slice(&0u32.to_le_bytes());
        b0[160..168].copy_from_slice(&omap.to_le_bytes());
        b0[180..184].copy_from_slice(&1u32.to_le_bytes());
        b0[184..192].copy_from_slice(&fs_oid.to_le_bytes());
        b0[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        for i in 0..blocks as usize {
            fix_checksum(&mut data[i * bs..(i + 1) * bs]);
        }
        if let Ok(fs) = ApfsFs::open(mem(data)) {
            walk(&fs);
        }
    }
}
