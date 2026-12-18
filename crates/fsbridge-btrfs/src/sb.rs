//! Btrfs superblock.

use crate::csum::CsumType;
use crate::raw::{bytes_at, u16_at, u32_at, u64_at, u8_at};
use fsbridge_core::{FsError, Result};

pub const MAGIC: &[u8; 8] = b"_BHRfS_M";
pub const SUPER_SIZE: usize = 4096;
/// Primary superblock and mirrors.
pub const SUPER_OFFSETS: [u64; 3] = [0x1_0000, 0x400_0000, 0x40_0000_0000];

pub mod incompat {
    pub const MIXED_BACKREF: u64 = 1 << 0;
    pub const DEFAULT_SUBVOL: u64 = 1 << 1;
    pub const MIXED_GROUPS: u64 = 1 << 2;
    pub const COMPRESS_LZO: u64 = 1 << 3;
    pub const COMPRESS_ZSTD: u64 = 1 << 4;
    pub const BIG_METADATA: u64 = 1 << 5;
    pub const EXTENDED_IREF: u64 = 1 << 6;
    pub const RAID56: u64 = 1 << 7;
    pub const SKINNY_METADATA: u64 = 1 << 8;
    pub const NO_HOLES: u64 = 1 << 9;
    pub const METADATA_UUID: u64 = 1 << 10;
    pub const RAID1C34: u64 = 1 << 11;
    pub const ZONED: u64 = 1 << 12;
    pub const EXTENT_TREE_V2: u64 = 1 << 13;
    pub const RAID_STRIPE_TREE: u64 = 1 << 14;
    pub const SIMPLE_QUOTA: u64 = 1 << 16;
    /// Features this reader understands. RAID56/RAID1C34 are accepted at
    /// the superblock level; individual chunks with unsupported profiles
    /// are refused when the chunk map is built.
    pub const SUPPORTED: u64 = MIXED_BACKREF
        | DEFAULT_SUBVOL
        | MIXED_GROUPS
        | COMPRESS_LZO
        | COMPRESS_ZSTD
        | BIG_METADATA
        | EXTENDED_IREF
        | RAID56
        | SKINNY_METADATA
        | NO_HOLES
        | METADATA_UUID
        | RAID1C34
        | SIMPLE_QUOTA;
    pub const NAMES: &[(u64, &str)] = &[
        (MIXED_BACKREF, "mixed_backref"),
        (DEFAULT_SUBVOL, "default_subvol"),
        (MIXED_GROUPS, "mixed_groups"),
        (COMPRESS_LZO, "compress_lzo"),
        (COMPRESS_ZSTD, "compress_zstd"),
        (BIG_METADATA, "big_metadata"),
        (EXTENDED_IREF, "extended_iref"),
        (RAID56, "raid56"),
        (SKINNY_METADATA, "skinny_metadata"),
        (NO_HOLES, "no_holes"),
        (METADATA_UUID, "metadata_uuid"),
        (RAID1C34, "raid1c34"),
        (ZONED, "zoned"),
        (EXTENT_TREE_V2, "extent_tree_v2"),
        (RAID_STRIPE_TREE, "raid_stripe_tree"),
        (SIMPLE_QUOTA, "simple_quota"),
    ];
}

pub mod compat_ro {
    pub const NAMES: &[(u64, &str)] = &[
        (1 << 0, "free_space_tree"),
        (1 << 1, "free_space_tree_valid"),
        (1 << 2, "verity"),
        (1 << 3, "block_group_tree"),
    ];
}

/// Superblock flags.
pub const FLAG_SEEDING: u64 = 1 << 32;
pub const FLAG_METADUMP: u64 = 1 << 33;
pub const FLAG_METADUMP_V2: u64 = 1 << 34;
pub const FLAG_CHANGING_FSID: u64 = 1 << 35;
pub const FLAG_CHANGING_FSID_V2: u64 = 1 << 36;

#[derive(Debug, Clone)]
pub struct Superblock {
    pub fsid: [u8; 16],
    pub metadata_uuid: [u8; 16],
    pub bytenr: u64,
    pub flags: u64,
    pub generation: u64,
    pub chunk_root_generation: u64,
    pub root: u64,
    pub chunk_root: u64,
    pub log_root: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
    pub root_dir_objectid: u64,
    pub num_devices: u64,
    pub sectorsize: u32,
    pub nodesize: u32,
    pub sys_chunk_array: Vec<u8>,
    pub compat_ro: u64,
    pub incompat: u64,
    pub csum_type: CsumType,
    pub root_level: u8,
    pub chunk_root_level: u8,
    pub devid: u64,
    /// This device's uuid (`dev_item.uuid`).
    pub dev_uuid: [u8; 16],
    pub label: String,
}

fn uuid16(b: &[u8], off: usize) -> Result<[u8; 16]> {
    let mut u = [0u8; 16];
    u.copy_from_slice(bytes_at(b, off, 16)?);
    Ok(u)
}

impl Superblock {
    /// Parse and validate a 4 KiB superblock read at `offset`.
    pub fn parse(b: &[u8], offset: u64, verify_csum: bool) -> Result<Self> {
        if b.len() < SUPER_SIZE || &b[0x40..0x48] != MAGIC {
            return Err(FsError::corrupt("btrfs: bad superblock magic"));
        }
        let csum_type = CsumType::from_raw(u16_at(b, 0xC4)?)?;
        if verify_csum && !csum_type.matches(&b[0x20..SUPER_SIZE], &b[..32]) {
            return Err(FsError::corrupt(format!(
                "btrfs: superblock checksum mismatch ({})",
                csum_type.name()
            )));
        }
        let sb = Superblock {
            fsid: uuid16(b, 0x20)?,
            bytenr: u64_at(b, 0x30)?,
            flags: u64_at(b, 0x38)?,
            generation: u64_at(b, 0x48)?,
            chunk_root_generation: u64_at(b, 0xA4)?,
            root: u64_at(b, 0x50)?,
            chunk_root: u64_at(b, 0x58)?,
            log_root: u64_at(b, 0x60)?,
            total_bytes: u64_at(b, 0x70)?,
            bytes_used: u64_at(b, 0x78)?,
            root_dir_objectid: u64_at(b, 0x80)?,
            num_devices: u64_at(b, 0x88)?,
            sectorsize: u32_at(b, 0x90)?,
            nodesize: u32_at(b, 0x94)?,
            sys_chunk_array: {
                let n = u32_at(b, 0xA0)? as usize;
                if n > 2048 {
                    return Err(FsError::corrupt("btrfs: sys_chunk_array_size > 2048"));
                }
                bytes_at(b, 0x32B, n)?.to_vec()
            },
            compat_ro: u64_at(b, 0xB4)?,
            incompat: u64_at(b, 0xBC)?,
            csum_type,
            root_level: u8_at(b, 0xC6)?,
            chunk_root_level: u8_at(b, 0xC7)?,
            devid: u64_at(b, 0xC9)?,
            dev_uuid: uuid16(b, 0xC9 + 66)?,
            label: {
                let l = bytes_at(b, 0x12B, 256)?;
                let end = l.iter().position(|&c| c == 0).unwrap_or(l.len());
                String::from_utf8_lossy(&l[..end]).into_owned()
            },
            metadata_uuid: uuid16(b, 0x23B)?,
        };
        if sb.bytenr != offset {
            return Err(FsError::corrupt(format!(
                "btrfs: superblock bytenr {} does not match its location {offset}",
                sb.bytenr
            )));
        }
        let pow2 = |v: u32, lo: u32, hi: u32| v.is_power_of_two() && (lo..=hi).contains(&v);
        if !pow2(sb.sectorsize, 512, 65536) {
            return Err(FsError::corrupt(format!(
                "btrfs: invalid sectorsize {}",
                sb.sectorsize
            )));
        }
        if !pow2(sb.nodesize, 4096, 65536) || sb.nodesize < sb.sectorsize {
            return Err(FsError::corrupt(format!(
                "btrfs: invalid nodesize {}",
                sb.nodesize
            )));
        }
        if sb.root_level >= 8 || sb.chunk_root_level >= 8 {
            return Err(FsError::corrupt("btrfs: tree level >= 8"));
        }
        Ok(sb)
    }

    pub fn has_incompat(&self, f: u64) -> bool {
        self.incompat & f != 0
    }

    /// fsid stamped in every tree block header.
    pub fn meta_fsid(&self) -> [u8; 16] {
        if self.has_incompat(incompat::METADATA_UUID) {
            self.metadata_uuid
        } else {
            self.fsid
        }
    }

    pub fn features(&self) -> Vec<String> {
        let mut v: Vec<String> = incompat::NAMES
            .iter()
            .filter(|(b, _)| self.incompat & b != 0)
            .map(|(_, n)| (*n).to_string())
            .collect();
        v.extend(
            compat_ro::NAMES
                .iter()
                .filter(|(b, _)| self.compat_ro & b != 0)
                .map(|(_, n)| (*n).to_string()),
        );
        v.push(format!("csum_{}", self.csum_type.name()));
        v.push(format!("nodesize_{}", self.nodesize));
        v.push(format!("sectorsize_{}", self.sectorsize));
        v
    }
}

pub fn fmt_uuid(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
