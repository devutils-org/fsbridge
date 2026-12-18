//! Superblock and group descriptors.

use crate::crc32c;
use crate::raw::{u16_at, u32_at, u8_at};
use fsbridge_core::{FsError, Result};

#[allow(dead_code)]
pub mod incompat {
    pub const COMPRESSION: u32 = 0x1;
    pub const FILETYPE: u32 = 0x2;
    pub const RECOVER: u32 = 0x4;
    pub const JOURNAL_DEV: u32 = 0x8;
    pub const META_BG: u32 = 0x10;
    pub const EXTENTS: u32 = 0x40;
    pub const BIT64: u32 = 0x80;
    pub const MMP: u32 = 0x100;
    pub const FLEX_BG: u32 = 0x200;
    pub const EA_INODE: u32 = 0x400;
    pub const DIRDATA: u32 = 0x1000;
    pub const CSUM_SEED: u32 = 0x2000;
    pub const LARGEDIR: u32 = 0x4000;
    pub const INLINE_DATA: u32 = 0x8000;
    pub const ENCRYPT: u32 = 0x10000;
    pub const CASEFOLD: u32 = 0x20000;
    /// Incompat features this reader understands. Anything else => refuse.
    pub const SUPPORTED: u32 = FILETYPE
        | RECOVER
        | META_BG
        | EXTENTS
        | BIT64
        | MMP
        | FLEX_BG
        | EA_INODE
        | CSUM_SEED
        | LARGEDIR
        | INLINE_DATA
        | ENCRYPT
        | CASEFOLD;
}

pub mod ro_compat {
    pub const SPARSE_SUPER: u32 = 0x1;
    pub const HUGE_FILE: u32 = 0x8;
    pub const GDT_CSUM: u32 = 0x10;
    pub const BIGALLOC: u32 = 0x200;
    pub const METADATA_CSUM: u32 = 0x400;
    pub const VERITY: u32 = 0x8000;
}

#[derive(Debug, Clone)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub free_blocks: u64,
    pub free_inodes: u32,
    pub first_data_block: u32,
    pub block_size: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub rev_level: u32,
    pub inode_size: u16,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    pub uuid: [u8; 16],
    pub label: String,
    pub desc_size: u16,
    pub first_meta_bg: u32,
    pub csum_seed: u32,
    pub checksum_ok: Option<bool>,
    pub state: u16,
}

impl Superblock {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 1024 || u16_at(b, 0x38) != 0xEF53 {
            return Err(FsError::corrupt("ext4: bad superblock magic"));
        }
        let log = u32_at(b, 0x18);
        if log > 6 {
            return Err(FsError::corrupt(format!(
                "ext4: invalid s_log_block_size {log}"
            )));
        }
        let block_size = 1024u32 << log;
        let incompat_f = u32_at(b, 0x60);
        let bit64 = incompat_f & incompat::BIT64 != 0;
        let blocks_count = u64::from(u32_at(b, 0x4))
            | if bit64 {
                u64::from(u32_at(b, 0x150)) << 32
            } else {
                0
            };
        let free_blocks = u64::from(u32_at(b, 0xC))
            | if bit64 {
                u64::from(u32_at(b, 0x158)) << 32
            } else {
                0
            };
        let rev_level = u32_at(b, 0x4C);
        let inode_size = if rev_level == 0 { 128 } else { u16_at(b, 0x58) };
        if inode_size < 128 || !inode_size.is_power_of_two() || u32::from(inode_size) > block_size {
            return Err(FsError::corrupt(format!(
                "ext4: invalid inode size {inode_size}"
            )));
        }
        let desc_size = if bit64 {
            let d = u16_at(b, 0xFE);
            if d < 32 || !d.is_power_of_two() || u32::from(d) > block_size {
                return Err(FsError::corrupt(format!("ext4: invalid desc_size {d}")));
            }
            d
        } else {
            32
        };
        let blocks_per_group = u32_at(b, 0x20);
        let inodes_per_group = u32_at(b, 0x28);
        if blocks_per_group == 0 || inodes_per_group == 0 || blocks_count == 0 {
            return Err(FsError::corrupt("ext4: zero group geometry"));
        }
        if inodes_per_group > block_size * 8 {
            return Err(FsError::corrupt("ext4: inodes_per_group too large"));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[0x68..0x78]);
        let label_raw = &b[0x78..0x88];
        let end = label_raw.iter().position(|&c| c == 0).unwrap_or(16);
        let label = String::from_utf8_lossy(&label_raw[..end]).into_owned();
        let ro = u32_at(b, 0x64);
        let csum_seed = if incompat_f & incompat::CSUM_SEED != 0 {
            u32_at(b, 0x270)
        } else {
            crc32c::update(!0, &uuid)
        };
        let checksum_ok = if ro & ro_compat::METADATA_CSUM != 0 && u8_at(b, 0x175) == 1 {
            Some(crc32c::update(!0, &b[..0x3FC]) == u32_at(b, 0x3FC))
        } else {
            None
        };
        Ok(Self {
            inodes_count: u32_at(b, 0x0),
            blocks_count,
            free_blocks,
            free_inodes: u32_at(b, 0x10),
            first_data_block: u32_at(b, 0x14),
            block_size,
            blocks_per_group,
            inodes_per_group,
            rev_level,
            inode_size,
            feature_compat: u32_at(b, 0x5C),
            feature_incompat: incompat_f,
            feature_ro_compat: ro,
            uuid,
            label,
            desc_size,
            first_meta_bg: u32_at(b, 0x104),
            csum_seed,
            checksum_ok,
            state: u16_at(b, 0x3A),
        })
    }

    pub fn has_incompat(&self, f: u32) -> bool {
        self.feature_incompat & f != 0
    }
    pub fn has_ro(&self, f: u32) -> bool {
        self.feature_ro_compat & f != 0
    }
    pub fn metadata_csum(&self) -> bool {
        self.has_ro(ro_compat::METADATA_CSUM)
    }
    pub fn group_count(&self) -> u64 {
        (self.blocks_count - u64::from(self.first_data_block))
            .div_ceil(u64::from(self.blocks_per_group))
    }

    /// Does group `g` carry a superblock backup (sparse_super rule)?
    fn group_has_super(&self, g: u64) -> bool {
        if g == 0 || !self.has_ro(ro_compat::SPARSE_SUPER) {
            return true;
        }
        if g == 1 {
            return true;
        }
        for base in [3u64, 5, 7] {
            let mut p = base;
            while p < g {
                p *= base;
            }
            if p == g {
                return true;
            }
        }
        false
    }

    /// Absolute byte offset of group descriptor `g`.
    pub fn group_desc_offset(&self, g: u64) -> u64 {
        let bs = u64::from(self.block_size);
        let ds = u64::from(self.desc_size);
        let per_block = bs / ds;
        // Like the kernel's descriptor_loc(): the GDT follows the block holding
        // the superblock (block 1 for 1 KiB blocks, block 0 otherwise). Note
        // that first_data_block is 0 on bigalloc volumes even with 1 KiB blocks.
        let sb_block = if self.block_size == 1024 { 1 } else { 0 };
        let first_gdt_block = sb_block + 1;
        if self.has_incompat(incompat::META_BG) && g / per_block >= u64::from(self.first_meta_bg) {
            let mg = g / per_block;
            let first_group = mg * per_block;
            let group_start =
                u64::from(self.first_data_block) + first_group * u64::from(self.blocks_per_group);
            let blk = group_start + u64::from(self.group_has_super(first_group));
            blk * bs + (g % per_block) * ds
        } else {
            first_gdt_block * bs + g * ds
        }
    }

    pub fn features(&self) -> Vec<String> {
        let mut v = Vec::new();
        let names_inc = [
            (incompat::FILETYPE, "filetype"),
            (incompat::RECOVER, "needs_recovery"),
            (incompat::META_BG, "meta_bg"),
            (incompat::EXTENTS, "extents"),
            (incompat::BIT64, "64bit"),
            (incompat::MMP, "mmp"),
            (incompat::FLEX_BG, "flex_bg"),
            (incompat::EA_INODE, "ea_inode"),
            (incompat::CSUM_SEED, "metadata_csum_seed"),
            (incompat::LARGEDIR, "large_dir"),
            (incompat::INLINE_DATA, "inline_data"),
            (incompat::ENCRYPT, "encrypt"),
            (incompat::CASEFOLD, "casefold"),
        ];
        for (f, n) in names_inc {
            if self.has_incompat(f) {
                v.push(n.to_string());
            }
        }
        let names_ro = [
            (ro_compat::SPARSE_SUPER, "sparse_super"),
            (0x2, "large_file"),
            (ro_compat::HUGE_FILE, "huge_file"),
            (ro_compat::GDT_CSUM, "uninit_bg"),
            (0x20, "dir_nlink"),
            (0x40, "extra_isize"),
            (0x100, "quota"),
            (ro_compat::BIGALLOC, "bigalloc"),
            (ro_compat::METADATA_CSUM, "metadata_csum"),
            (0x2000, "project"),
            (ro_compat::VERITY, "verity"),
        ];
        for (f, n) in names_ro {
            if self.has_ro(f) {
                v.push(n.to_string());
            }
        }
        if self.feature_compat & 0x4 != 0 {
            v.push("has_journal".into());
        }
        if self.feature_compat & 0x20 != 0 {
            v.push("dir_index".into());
        }
        v
    }
}
