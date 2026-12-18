//! Property tests: hostile boot sectors, directory data and up-case tables
//! never panic.

mod common {
    pub mod case_tz;
}

use fsbridge_block::{DeviceRef, MemDevice};
use fsbridge_core::{FilesystemReader, FsName};
use fsbridge_fat::upcase::{mandatory_upcase, table_checksum, UpcaseTable};
use proptest::prelude::*;
use std::sync::Arc;

/// Case variants of `s` (ASCII and BMP letters), for lookups.
fn variants(s: &str) -> Vec<String> {
    vec![
        s.to_uppercase(),
        s.to_lowercase(),
        s.chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 2 == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect(),
        format!("{s}."),
    ]
}

fn walk(fs: &dyn FilesystemReader) {
    let mut stack = vec![(fs.root(), 0)];
    let mut n = 0;
    while let Some((node, depth)) = stack.pop() {
        if depth > 8 || n > 200 {
            break;
        }
        if let Ok(es) = fs.read_dir(node) {
            for e in es.into_iter().take(20) {
                n += 1;
                let _ = fs.lookup_in(node, &e.name);
                for v in variants(&String::from_utf8_lossy(e.name.as_bytes())) {
                    if let Some(name) = FsName::new(v.into_bytes()) {
                        let _ = fs.lookup_in(node, &name);
                    }
                }
                let _ = fs.metadata(e.node);
                let mut b = [0u8; 8192];
                let _ = fs.read_at(e.node, 0, &mut b);
                stack.push((e.node, depth + 1));
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]
    #[test]
    fn fat_garbage(mut data in proptest::collection::vec(any::<u8>(), 4096..131072), spc in 0u8..4, fat32 in any::<bool>()) {
        data[0] = 0xEB; data[510] = 0x55; data[511] = 0xAA;
        data[11..13].copy_from_slice(&512u16.to_le_bytes());
        data[13] = 1 << spc;
        data[14..16].copy_from_slice(&1u16.to_le_bytes());
        data[16] = 2;
        if fat32 { data[17] = 0; data[18] = 0; data[22] = 0; data[23] = 0; }
        let dev: DeviceRef = Arc::new(MemDevice::new(data));
        if let Ok(fs) = fsbridge_fat::FatFs::open(dev) { walk(&fs); }
    }

    #[test]
    fn exfat_garbage(mut data in proptest::collection::vec(any::<u8>(), 8192..262144)) {
        data[3..11].copy_from_slice(b"EXFAT   ");
        data[11..64].fill(0);
        data[108] = 9; data[109] = 0;
        data[80..84].copy_from_slice(&2u32.to_le_bytes());
        data[88..92].copy_from_slice(&8u32.to_le_bytes());
        let len = data.len() as u32;
        data[92..96].copy_from_slice(&(len / 512 - 10).to_le_bytes());
        data[96..100].copy_from_slice(&2u32.to_le_bytes());
        let dev: DeviceRef = Arc::new(MemDevice::new(data));
        if let Ok(fs) = fsbridge_fat::ExfatFs::open(dev) { walk(&fs); }
    }
}

fn exfat_fixture() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/case-tz/exfat.img.sparse");
    common::case_tz::sparse_decode(&std::fs::read(p).unwrap())
}

/// Checks every successfully parsed table must satisfy.
fn table_invariants(t: &UpcaseTable) {
    for u in 0u16..128 {
        assert_eq!(t.upcase(u), mandatory_upcase(u));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Arbitrary bytes, with the recorded checksum either right or random.
    #[test]
    fn upcase_parse_garbage(raw in proptest::collection::vec(any::<u8>(), 0..8192), sum in any::<u32>(), right in any::<bool>()) {
        let sum = if right { table_checksum(&raw) } else { sum };
        if let Ok(t) = UpcaseTable::parse(&raw, sum) {
            prop_assert_eq!(sum, table_checksum(&raw));
            table_invariants(&t);
        }
    }

    /// Structured compressed tables: identity runs (FFFFh, n) mixed with
    /// mappings, including runs that overflow U+FFFF.
    #[test]
    fn upcase_parse_compressed(parts in proptest::collection::vec((any::<bool>(), any::<u16>()), 0..400)) {
        let mut units: Vec<u16> = Vec::new();
        for (run, v) in parts {
            if run { units.extend([0xFFFF, v]); } else { units.push(v); }
        }
        let raw: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        if let Ok(t) = UpcaseTable::parse(&raw, table_checksum(&raw)) {
            table_invariants(&t);
        }
    }

    /// The recommended table with a few bytes changed: never panics; any
    /// change without a checksum refresh is rejected.
    #[test]
    fn upcase_parse_mutated(edits in proptest::collection::vec((0usize..5836, any::<u8>()), 1..8), refresh in any::<bool>()) {
        let mut raw = UpcaseTable::recommended_raw().to_vec();
        for (i, b) in edits { raw[i] = b; }
        let changed = raw != UpcaseTable::recommended_raw();
        let sum = if refresh { table_checksum(&raw) } else { fsbridge_fat::upcase::RECOMMENDED_CHECKSUM };
        let r = UpcaseTable::parse(&raw, sum);
        if changed && !refresh && table_checksum(&raw) != sum {
            prop_assert!(r.is_err());
        }
        if let Ok(t) = r { table_invariants(&t); }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Mutations of a real exFAT image in the boot sector, the FAT, the root
    /// directory and the up-case table: open + walk + case-variant lookups
    /// never panic.
    #[test]
    fn exfat_fixture_mutations(edits in proptest::collection::vec((0usize..10, 0usize..0x4000, any::<u8>()), 1..32)) {
        // Fixture layout: boot sector at 0, FAT at 0x100000, cluster heap at
        // 0x200000 (up-case table at 0x200200, root directory clusters at
        // 0x201a00 / 0x202200 / 0x202c00, file data).
        let mut d = exfat_fixture();
        for (region, off, b) in edits {
            let i = match region { 0 => off % 512, 1 | 2 => 0x10_0000 + off % 0x200, _ => 0x20_0000 + off };
            d[i] = b;
        }
        let dev: DeviceRef = Arc::new(MemDevice::new(d));
        if let Ok(fs) = fsbridge_fat::ExfatFs::open(dev) { walk(&fs); }
    }
}
