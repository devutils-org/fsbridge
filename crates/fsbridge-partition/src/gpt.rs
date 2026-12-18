use crate::{le32, le64, Partition, PartitionError, PartitionTable, Result, TableKind};
use fsbridge_block::{BlockDevice, BlockDeviceExt};
use std::fmt;

/// Mixed-endian GUID as stored in GPT.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    pub fn is_zero(&self) -> bool {
        self.0.iter().all(|&b| b == 0)
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
        )
    }
}

pub fn gpt_type_name(guid: &str) -> &'static str {
    match guid {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI System",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem",
        "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709" => "Linux root (x86-64)",
        "B921B045-1DF0-41C3-AF44-4C6F280D3FAE" => "Linux root (ARM64)",
        "933AC7E1-2EB4-4F13-B844-0E14E2AEF915" => "Linux home",
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
        "E6D6D379-F507-44C2-A23C-238F2A3DF928" => "Linux LVM",
        "A19D880F-05FC-4D3B-A006-743F0F84911E" => "Linux RAID",
        "CA7D7CCB-63ED-4C53-861C-1742536059CC" => "Linux LUKS",
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Microsoft basic data",
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => "Windows recovery",
        "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" => "Windows LDM metadata",
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => "Apple APFS",
        "48465300-0000-11AA-AA11-00306543ECAC" => "Apple HFS+",
        "426F6F74-0000-11AA-AA11-00306543ECAC" => "Apple boot",
        "6A898CC3-1DD2-11B2-99A6-080020736631" => "ZFS / Apple ZFS",
        "21686148-6449-6E6F-744E-656564454649" => "BIOS boot",
        "516E7CB6-6ECF-11D6-8FF8-00022D09712B" => "FreeBSD data",
        _ => "Unknown",
    }
}

const MAX_ENTRIES: u32 = 1024;

struct Header {
    entries_lba: u64,
    num_entries: u32,
    entry_size: u32,
    entries_crc: u32,
    disk_guid: Guid,
    first_usable: u64,
    last_usable: u64,
}

fn parse_header(dev: &dyn BlockDevice, lba: u64, ss: u64) -> Result<Option<Header>> {
    let off = match lba.checked_mul(ss) {
        Some(o) if o.saturating_add(ss) <= dev.size() => o,
        _ => return Ok(None),
    };
    let b = dev.read_vec(off, 512.min(ss as usize))?;
    if &b[0..8] != b"EFI PART" {
        return Ok(None);
    }
    let hsize = le32(&b, 12) as usize;
    if !(92..=b.len()).contains(&hsize) {
        return Err(PartitionError::Corrupt(format!(
            "GPT header size {hsize} invalid"
        )));
    }
    let stored = le32(&b, 16);
    let mut h = b[..hsize].to_vec();
    h[16..20].fill(0);
    if crc32fast::hash(&h) != stored {
        return Err(PartitionError::Corrupt(format!(
            "GPT header CRC mismatch at LBA {lba}"
        )));
    }
    let num_entries = le32(&b, 80);
    let entry_size = le32(&b, 84);
    if num_entries > MAX_ENTRIES
        || !(128..=4096).contains(&entry_size)
        || !entry_size.is_multiple_of(8)
    {
        return Err(PartitionError::Corrupt(format!(
            "GPT entry geometry invalid ({num_entries} x {entry_size})"
        )));
    }
    let mut g = [0u8; 16];
    g.copy_from_slice(&b[56..72]);
    Ok(Some(Header {
        entries_lba: le64(&b, 72),
        num_entries,
        entry_size,
        entries_crc: le32(&b, 88),
        disk_guid: Guid(g),
        first_usable: le64(&b, 40),
        last_usable: le64(&b, 48),
    }))
}

fn read_entries(dev: &dyn BlockDevice, h: &Header, ss: u64) -> Result<Vec<u8>> {
    let len = u64::from(h.num_entries) * u64::from(h.entry_size);
    let off = h
        .entries_lba
        .checked_mul(ss)
        .filter(|o| o.saturating_add(len) <= dev.size())
        .ok_or_else(|| PartitionError::Corrupt("GPT entry array out of bounds".into()))?;
    let data = dev.read_vec(off, len as usize)?;
    if crc32fast::hash(&data) != h.entries_crc {
        return Err(PartitionError::Corrupt(
            "GPT entry array CRC mismatch".into(),
        ));
    }
    Ok(data)
}

pub fn parse(dev: &dyn BlockDevice, ss: u32) -> Result<Option<PartitionTable>> {
    let ssz = u64::from(ss);
    let mut warnings = Vec::new();
    let last_lba = (dev.size() / ssz).saturating_sub(1);
    let primary = parse_header(dev, 1, ssz);
    let (header, entries) = match primary {
        Ok(Some(h)) => match read_entries(dev, &h, ssz) {
            Ok(e) => (h, e),
            Err(PartitionError::Corrupt(msg)) => {
                warnings.push(format!("primary GPT: {msg}; using backup"));
                backup(dev, last_lba, ssz)?
            }
            Err(e) => return Err(e),
        },
        Ok(None) => return Ok(None),
        Err(PartitionError::Corrupt(msg)) => {
            warnings.push(format!("primary GPT: {msg}; using backup"));
            backup(dev, last_lba, ssz)?
        }
        Err(e) => return Err(e),
    };
    // Check backup presence (informational).
    if warnings.is_empty() && !matches!(parse_header(dev, last_lba, ssz), Ok(Some(_))) {
        warnings.push("backup GPT header missing or invalid".into());
    }
    let mut parts = Vec::new();
    for i in 0..header.num_entries as usize {
        let e = &entries[i * header.entry_size as usize..][..128];
        let mut t = [0u8; 16];
        t.copy_from_slice(&e[0..16]);
        let type_guid = Guid(t);
        if type_guid.is_zero() {
            continue;
        }
        let mut u = [0u8; 16];
        u.copy_from_slice(&e[16..32]);
        let first = le64(e, 32);
        let last = le64(e, 40);
        if last < first {
            warnings.push(format!("partition {} has end < start; ignored", i + 1));
            continue;
        }
        if first < header.first_usable || last > header.last_usable {
            warnings.push(format!(
                "partition {} lies outside the usable LBA range",
                i + 1
            ));
        }
        let start = first.checked_mul(ssz);
        let size = (last - first + 1).checked_mul(ssz);
        let (start, mut size) = match (start, size) {
            (Some(s), Some(z)) if s < dev.size() => (s, z),
            _ => {
                warnings.push(format!("partition {} beyond end of device; ignored", i + 1));
                continue;
            }
        };
        if start + size > dev.size() {
            warnings.push(format!("partition {} truncated to device size", i + 1));
            size = dev.size() - start;
        }
        let name_units: Vec<u16> = e[56..128]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        let name = String::from_utf16_lossy(&name_units);
        let tid = type_guid.to_string();
        parts.push(Partition {
            index: i as u32 + 1,
            start,
            size,
            type_name: gpt_type_name(&tid).to_string(),
            type_id: tid,
            name: (!name.is_empty()).then_some(name),
            uuid: Some(Guid(u).to_string()),
            bootable: le64(e, 48) & 0x4 != 0,
            logical: false,
        });
    }
    Ok(Some(PartitionTable {
        kind: TableKind::Gpt,
        sector_size: ss,
        disk_uuid: Some(header.disk_guid.to_string()),
        partitions: parts,
        warnings,
    }))
}

fn backup(dev: &dyn BlockDevice, last_lba: u64, ss: u64) -> Result<(Header, Vec<u8>)> {
    match parse_header(dev, last_lba, ss)? {
        Some(h) => {
            let e = read_entries(dev, &h, ss)?;
            Ok((h, e))
        }
        None => Err(PartitionError::Corrupt(
            "primary GPT invalid and no backup header".into(),
        )),
    }
}
