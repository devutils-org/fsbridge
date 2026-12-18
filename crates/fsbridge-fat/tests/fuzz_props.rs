//! Property tests: hostile boot sectors and directory data never panic.

use fsbridge_block::{DeviceRef, MemDevice};
use fsbridge_core::FilesystemReader;
use proptest::prelude::*;
use std::sync::Arc;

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
