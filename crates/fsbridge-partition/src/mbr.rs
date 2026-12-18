use crate::{le32, Partition, PartitionTable, Result, TableKind};
use fsbridge_block::{BlockDevice, BlockDeviceExt};

pub struct MbrHeader {
    pub protective: bool,
    pub entries: Vec<RawEntry>,
    pub disk_sig: u32,
}

#[derive(Clone, Copy)]
pub struct RawEntry {
    pub boot: u8,
    pub ptype: u8,
    pub lba: u32,
    pub sectors: u32,
}

fn raw_entries(sector: &[u8]) -> Vec<RawEntry> {
    (0..4)
        .map(|i| {
            let o = 446 + i * 16;
            RawEntry {
                boot: sector[o],
                ptype: sector[o + 4],
                lba: le32(sector, o + 8),
                sectors: le32(sector, o + 12),
            }
        })
        .collect()
}

pub fn parse_mbr_header(sector: &[u8]) -> Option<MbrHeader> {
    if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
        return None;
    }
    let entries = raw_entries(sector);
    // A FAT/NTFS boot sector also ends with 55AA. Require plausible entries:
    // boot flag is 0x00 or 0x80 and at least one non-empty entry.
    if entries.iter().any(|e| e.boot != 0 && e.boot != 0x80) {
        return None;
    }
    if entries.iter().all(|e| e.ptype == 0) {
        return None;
    }
    let protective = entries.iter().any(|e| e.ptype == 0xEE);
    Some(MbrHeader {
        protective,
        entries,
        disk_sig: le32(sector, 440),
    })
}

fn is_extended(t: u8) -> bool {
    matches!(t, 0x05 | 0x0F | 0x85)
}

pub fn mbr_type_name(t: u8) -> &'static str {
    match t {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x05 | 0x0F | 0x85 => "Extended",
        0x07 => "NTFS/exFAT/HPFS",
        0x0B | 0x0C => "FAT32",
        0x27 => "Windows RE",
        0x82 => "Linux swap",
        0x83 => "Linux",
        0x8E => "Linux LVM",
        0xA5 => "FreeBSD",
        0xA8 => "Apple UFS",
        0xAB => "Apple boot",
        0xAF => "HFS/HFS+",
        0xEE => "GPT protective",
        0xEF => "EFI System",
        0xFD => "Linux RAID",
        _ => "Unknown",
    }
}

const MAX_LOGICAL: usize = 128;

pub fn parse(dev: &dyn BlockDevice, h: MbrHeader, ss: u32) -> Result<PartitionTable> {
    let ss = u64::from(ss);
    let size = dev.size();
    let mut parts = Vec::new();
    let mut warnings = Vec::new();
    let push = |parts: &mut Vec<Partition>,
                warnings: &mut Vec<String>,
                index: u32,
                e: &RawEntry,
                base: u64,
                logical: bool| {
        let start = (base + u64::from(e.lba)) * ss;
        let mut psize = u64::from(e.sectors) * ss;
        if start >= size {
            warnings.push(format!(
                "partition {index} starts beyond end of device; ignored"
            ));
            return;
        }
        if start + psize > size {
            warnings.push(format!(
                "partition {index} extends beyond end of device; truncated to device size"
            ));
            psize = size - start;
        }
        parts.push(Partition {
            index,
            start,
            size: psize,
            type_id: format!("0x{:02x}", e.ptype),
            type_name: mbr_type_name(e.ptype).to_string(),
            name: None,
            uuid: None,
            bootable: e.boot == 0x80,
            logical,
        });
    };
    let mut ext_base: Option<u64> = None;
    for (i, e) in h.entries.iter().enumerate() {
        if e.ptype == 0 || e.sectors == 0 {
            continue;
        }
        if is_extended(e.ptype) {
            if ext_base.is_some() {
                warnings.push("multiple extended partitions; only the first is followed".into());
                continue;
            }
            ext_base = Some(u64::from(e.lba));
            continue;
        }
        push(&mut parts, &mut warnings, i as u32 + 1, e, 0, false);
    }
    // Logical partitions: EBR linked list, relative to the extended partition start.
    if let Some(ext) = ext_base {
        let mut next = 0u64;
        let mut seen = std::collections::HashSet::new();
        let mut idx = 5u32;
        loop {
            let ebr_lba = ext + next;
            if !seen.insert(ebr_lba) {
                warnings.push("EBR chain loop detected; stopped".into());
                break;
            }
            if seen.len() > MAX_LOGICAL {
                warnings.push(format!(
                    "more than {MAX_LOGICAL} logical partitions; stopped"
                ));
                break;
            }
            let off = ebr_lba * ss;
            if off.saturating_add(512) > size {
                warnings.push("EBR beyond end of device; stopped".into());
                break;
            }
            let sec = dev.read_vec(off, 512)?;
            if sec[510] != 0x55 || sec[511] != 0xAA {
                warnings.push(format!("invalid EBR signature at LBA {ebr_lba}"));
                break;
            }
            let ents = raw_entries(&sec);
            if ents[0].ptype != 0 && ents[0].sectors != 0 {
                push(&mut parts, &mut warnings, idx, &ents[0], ebr_lba, true);
                idx += 1;
            }
            if is_extended(ents[1].ptype) && ents[1].lba != 0 {
                next = u64::from(ents[1].lba);
            } else {
                break;
            }
        }
    }
    Ok(PartitionTable {
        kind: TableKind::Mbr,
        sector_size: ss as u32,
        disk_uuid: Some(format!("{:08x}", h.disk_sig)),
        partitions: parts,
        warnings,
    })
}
