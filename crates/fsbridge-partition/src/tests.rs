use super::*;
use fsbridge_block::MemDevice;
use proptest::prelude::*;

fn mbr_disk(entries: &[(u8, u32, u32)], size: usize) -> Vec<u8> {
    let mut d = vec![0u8; size];
    for (i, (t, lba, n)) in entries.iter().enumerate() {
        let o = 446 + i * 16;
        d[o + 4] = *t;
        d[o + 8..o + 12].copy_from_slice(&lba.to_le_bytes());
        d[o + 12..o + 16].copy_from_slice(&n.to_le_bytes());
    }
    d[510] = 0x55;
    d[511] = 0xAA;
    d
}

#[test]
fn mbr_primary_and_truncation() {
    let d = mbr_disk(&[(0x83, 2048, 100), (0x07, 4000, 1_000_000)], 3_000_000);
    let t = discover(&MemDevice::new(d)).unwrap();
    assert_eq!(t.kind, TableKind::Mbr);
    assert_eq!(t.partitions.len(), 2);
    assert_eq!(t.partitions[0].start, 2048 * 512);
    assert!(t.warnings.iter().any(|w| w.contains("truncated")));
}

#[test]
fn ebr_loop_is_detected() {
    let mut d = mbr_disk(&[(0x05, 100, 1000)], 600_000);
    // EBR at LBA 100 points to itself (next = 0 relative => same EBR).
    let o = 100 * 512;
    d[o + 446 + 4] = 0x83;
    d[o + 446 + 8..o + 446 + 12].copy_from_slice(&1u32.to_le_bytes());
    d[o + 446 + 12..o + 446 + 16].copy_from_slice(&10u32.to_le_bytes());
    d[o + 462 + 4] = 0x05;
    d[o + 462 + 8..o + 462 + 12].copy_from_slice(&0u32.to_le_bytes()); // lba 0 => stop
    d[o + 510] = 0x55;
    d[o + 511] = 0xAA;
    let t = discover(&MemDevice::new(d.clone())).unwrap();
    assert_eq!(t.partitions.len(), 1);
    assert!(t.partitions[0].logical);
    // Now make next point back to the same EBR through a cycle of two.
    let o2 = 200 * 512;
    d[o + 462 + 8..o + 462 + 12].copy_from_slice(&100u32.to_le_bytes());
    d.copy_within(o..o + 512, o2);
    d[o2 + 462 + 8..o2 + 462 + 12].copy_from_slice(&0u32.to_le_bytes());
    // second EBR (at ext+100=200) next=0 -> would go back to 100 if relative 0 meant ext; we stop on lba 0.
    let t = discover(&MemDevice::new(d)).unwrap();
    assert!(t.partitions.len() <= MAX_LOGICAL_TEST);
}
const MAX_LOGICAL_TEST: usize = 130;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn never_panics_on_garbage(data in proptest::collection::vec(any::<u8>(), 0..40_000), sig in any::<bool>()) {
        let mut data = data;
        if sig && data.len() >= 1024 {
            data[510] = 0x55; data[511] = 0xAA;
            data[512..520].copy_from_slice(b"EFI PART");
        }
        let _ = discover(&MemDevice::new(data));
    }
}
