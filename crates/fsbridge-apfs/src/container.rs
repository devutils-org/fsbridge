//! Container level: `nx_superblock_t`, checkpoint selection, object maps and
//! volume superblocks (`apfs_superblock_t`).

use crate::btree::{self, NodeSource, TreeSpec};
use crate::raw::*;
use fsbridge_block::{BlockDeviceExt, DeviceRef};
use fsbridge_core::{FsError, Result};
use std::collections::HashMap;
use std::sync::Mutex;

const NX_MAGIC: u32 = u32::from_le_bytes(*b"NXSB");
const APSB_MAGIC: u32 = u32::from_le_bytes(*b"APSB");
const NX_MAX_FS: usize = 100;
const NX_INCOMPAT_VERSION1: u64 = 0x1;
const NX_INCOMPAT_VERSION2: u64 = 0x2;
const NX_INCOMPAT_FUSION: u64 = 0x100;
/// Largest checkpoint descriptor area we scan.
const MAX_DESC_BLOCKS: u64 = 1 << 16;

const OMAP_VAL_DELETED: u32 = 0x1;
const OMAP_VAL_ENCRYPTED: u32 = 0x4;
const OMAP_VAL_NOHEADER: u32 = 0x8;
const OMAP_ENCRYPTING: u32 = 0x2;
const OMAP_DECRYPTING: u32 = 0x4;
const OMAP_KEYROLLING: u32 = 0x8;

pub const APFS_FS_UNENCRYPTED: u64 = 0x1;
pub const INCOMPAT_CASE_INSENSITIVE: u64 = 0x1;
pub const INCOMPAT_DATALESS_SNAPS: u64 = 0x2;
pub const INCOMPAT_ENC_ROLLED: u64 = 0x4;
pub const INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 0x8;
pub const INCOMPAT_INCOMPLETE_RESTORE: u64 = 0x10;
pub const INCOMPAT_SEALED_VOLUME: u64 = 0x20;

/// Checksum-verified block reader shared by every layer.
pub struct Ctx {
    pub dev: DeviceRef,
    pub bs: u64,
    pub block_count: u64,
    /// Transaction id of the checkpoint in use: newer objects are rejected.
    pub xid: u64,
    /// (omap tree root, virtual oid) -> physical address.
    omap_cache: Mutex<HashMap<(u64, u64), u64>>,
}

const OMAP_CACHE_MAX: usize = 1 << 16;

impl Ctx {
    pub fn block_offset(&self, paddr: u64) -> Result<u64> {
        if paddr == 0 || paddr >= self.block_count {
            return Err(corrupt(format!(
                "block address {paddr:#x} outside the container ({} blocks)",
                self.block_count
            )));
        }
        paddr
            .checked_mul(self.bs)
            .ok_or_else(|| corrupt("block address overflows"))
    }

    /// Read a block and verify its Fletcher-64 checksum.
    pub fn read_block(&self, paddr: u64) -> Result<Vec<u8>> {
        let b = self
            .dev
            .read_vec(self.block_offset(paddr)?, self.bs as usize)?;
        if !checksum_ok(&b) {
            return Err(corrupt(format!("bad checksum on block {paddr:#x}")));
        }
        Ok(b)
    }

    /// Read an object and check that it is `oid` and not from the future.
    pub fn read_obj(&self, paddr: u64, oid: u64) -> Result<Vec<u8>> {
        let b = self.read_block(paddr)?;
        let h = ObjHeader::parse(&b)?;
        if h.oid != oid {
            return Err(corrupt(format!(
                "block {paddr:#x} holds object {:#x}, expected {oid:#x}",
                h.oid
            )));
        }
        if h.xid > self.xid {
            return Err(corrupt(format!(
                "object {oid:#x} has transaction {} newer than the checkpoint ({})",
                h.xid, self.xid
            )));
        }
        if h.ty & OBJ_ENCRYPTED != 0 {
            return Err(FsError::Unsupported(
                "apfs: encrypted metadata object".into(),
            ));
        }
        Ok(b)
    }

    /// Parse an `omap_phys_t` and return the physical root of its tree.
    pub fn omap_tree(&self, omap_paddr: u64) -> Result<u64> {
        let b = self.read_obj(omap_paddr, omap_paddr)?;
        let h = ObjHeader::parse(&b)?;
        if h.kind() != T_OMAP {
            return Err(corrupt(format!(
                "object {omap_paddr:#x} is not an object map"
            )));
        }
        let flags = le32(&b, 32)?;
        if flags & (OMAP_ENCRYPTING | OMAP_DECRYPTING | OMAP_KEYROLLING) != 0 {
            return Err(FsError::Unsupported(
                "apfs: volume is being encrypted, decrypted or re-keyed".into(),
            ));
        }
        let tree_type = le32(&b, 40)?;
        if tree_type & 0xFFFF != T_BTREE || tree_type & OBJ_STORAGE_MASK != OBJ_PHYSICAL {
            return Err(corrupt("object map tree is not a physical B-tree"));
        }
        le64(&b, 48)
    }

    /// Resolve a virtual oid through the object map rooted at `tree`: the
    /// mapping with the greatest xid not newer than the checkpoint wins.
    pub fn omap_lookup(&self, tree: u64, oid: u64) -> Result<u64> {
        if let Some(p) = self
            .omap_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(tree, oid))
        {
            return Ok(*p);
        }
        let spec = TreeSpec {
            subtype: T_OMAP,
            physical: true,
            fixed: Some((16, 16)),
        };
        let mut best: Option<(u64, u32, u32, u64)> = None;
        let cmp = |k: &[u8]| Ok(le64(k, 0)?.cmp(&oid));
        btree::scan(self, &spec, tree, &cmp, &mut |k, v| {
            let xid = le64(k, 8)?;
            if xid <= self.xid && best.is_none_or(|b| xid >= b.0) {
                best = Some((xid, le32(v, 0)?, le32(v, 4)?, le64(v, 8)?));
            }
            Ok(())
        })?;
        let (_, flags, size, paddr) = best.ok_or_else(|| {
            corrupt(format!(
                "virtual object {oid:#x} missing from the object map"
            ))
        })?;
        if flags & OMAP_VAL_DELETED != 0 {
            return Err(corrupt(format!("virtual object {oid:#x} is deleted")));
        }
        if flags & OMAP_VAL_ENCRYPTED != 0 {
            return Err(FsError::Unsupported(
                "apfs: encrypted volume metadata (FileVault / encrypted volume) is not supported"
                    .into(),
            ));
        }
        if flags & OMAP_VAL_NOHEADER != 0 || u64::from(size) != self.bs {
            return Err(FsError::Unsupported(format!(
                "apfs: object {oid:#x} has an unsupported layout (flags {flags:#x}, size {size})"
            )));
        }
        let mut c = self.omap_cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.len() >= OMAP_CACHE_MAX {
            c.clear();
        }
        c.insert((tree, oid), paddr);
        Ok(paddr)
    }
}

/// Node source for physical trees (object maps): child oids are addresses.
impl NodeSource for Ctx {
    fn node(&self, oid: u64, physical: bool) -> Result<Vec<u8>> {
        if !physical {
            return Err(corrupt("virtual node in a physical tree"));
        }
        self.read_obj(oid, oid)
    }
}

/// Node source for virtual trees resolved through an object map.
pub struct Virt<'a> {
    pub ctx: &'a Ctx,
    pub omap_tree: u64,
}

impl NodeSource for Virt<'_> {
    fn node(&self, oid: u64, physical: bool) -> Result<Vec<u8>> {
        let paddr = if physical {
            oid
        } else {
            self.ctx.omap_lookup(self.omap_tree, oid)?
        };
        self.ctx.read_obj(paddr, oid)
    }
}

pub struct Container {
    pub ctx: Ctx,
    pub uuid: String,
    pub omap_tree: u64,
    pub fs_oids: Vec<u64>,
    pub warnings: Vec<String>,
}

fn parse_nx(b: &[u8]) -> Result<(u64, u64, u64)> {
    if le32(b, 32)? != NX_MAGIC {
        return Err(corrupt("missing NXSB magic"));
    }
    let bs = u64::from(le32(b, 36)?);
    if !(4096..=65536).contains(&bs) || !bs.is_power_of_two() {
        return Err(corrupt(format!("invalid block size {bs}")));
    }
    let count = le64(b, 40)?;
    if count < 2 {
        return Err(corrupt("container has fewer than 2 blocks"));
    }
    Ok((bs, count, ObjHeader::parse(b)?.xid))
}

impl Container {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        let b0 = dev.read_vec(0, 4096)?;
        let (bs, _, _) = parse_nx(&b0)?;
        let b0 = dev.read_vec(0, bs as usize)?;
        if !checksum_ok(&b0) {
            return Err(corrupt("bad checksum on the block-0 container superblock"));
        }
        let (_, count0, _) = parse_nx(&b0)?;
        let mut warnings = Vec::new();
        // Pick the newest valid superblock of the checkpoint descriptor area.
        let mut best = b0.clone();
        let mut best_xid = ObjHeader::parse(&b0)?.xid;
        let desc_blocks = le32(&b0, 104)?;
        let desc_base = le64(&b0, 112)?;
        if desc_blocks & 0x8000_0000 != 0 {
            warnings.push(
                "checkpoint descriptor area is a B-tree (not scanned); using the block-0 superblock"
                    .into(),
            );
        } else {
            let n = u64::from(desc_blocks).min(MAX_DESC_BLOCKS);
            for i in 0..n {
                let Some(p) = desc_base.checked_add(i).filter(|p| *p < count0) else {
                    break;
                };
                let Some(at) = p.checked_mul(bs) else {
                    break;
                };
                let Ok(b) = dev.read_vec(at, bs as usize) else {
                    continue;
                };
                if !checksum_ok(&b) {
                    continue;
                }
                let Ok(h) = ObjHeader::parse(&b) else {
                    continue;
                };
                if h.kind() != T_NX_SUPERBLOCK || le32(&b, 32)? != NX_MAGIC {
                    continue;
                }
                if parse_nx(&b).ok().map(|x| x.0) != Some(bs) {
                    continue;
                }
                if h.xid > best_xid {
                    best_xid = h.xid;
                    best = b;
                }
            }
        }
        let b = best;
        let (bs, block_count, xid) = parse_nx(&b)?;
        let incompat = le64(&b, 64)?;
        if incompat & NX_INCOMPAT_FUSION != 0 {
            return Err(FsError::Unsupported(
                "apfs: Fusion containers are not supported".into(),
            ));
        }
        if incompat & NX_INCOMPAT_VERSION1 != 0 {
            return Err(FsError::Unsupported(
                "apfs: pre-release APFS version 1 container".into(),
            ));
        }
        if incompat & !NX_INCOMPAT_VERSION2 != 0 {
            return Err(FsError::Unsupported(format!(
                "apfs: unknown container incompatible features {incompat:#x}"
            )));
        }
        let dev_blocks = dev.size() / bs;
        if dev_blocks < block_count {
            warnings.push(format!(
                "device holds {dev_blocks} blocks but the container declares {block_count}: truncated image?"
            ));
        }
        let ctx = Ctx {
            dev,
            bs,
            block_count,
            xid,
            omap_cache: Mutex::new(HashMap::new()),
        };
        let omap_tree = ctx.omap_tree(le64(&b, 160)?)?;
        let max_fs = (le32(&b, 180)? as usize).min(NX_MAX_FS);
        let mut fs_oids = Vec::new();
        for i in 0..max_fs {
            let oid = le64(&b, 184 + 8 * i)?;
            if oid != 0 {
                fs_oids.push(oid);
            }
        }
        let mut u = [0u8; 16];
        u.copy_from_slice(slice(&b, 72, 16)?);
        Ok(Self {
            ctx,
            uuid: uuid(&u),
            omap_tree,
            fs_oids,
            warnings,
        })
    }

    /// Read and verify the superblock of volume `index` (0-based among the
    /// non-empty `nx_fs_oid` slots).
    pub fn volume(&self, index: usize) -> Result<VolumeSb> {
        let oid = *self.fs_oids.get(index).ok_or_else(|| {
            FsError::NotFound(format!(
                "apfs volume {index} (container has {})",
                self.fs_oids.len()
            ))
        })?;
        let paddr = self.ctx.omap_lookup(self.omap_tree, oid)?;
        let b = self.ctx.read_obj(paddr, oid)?;
        if ObjHeader::parse(&b)?.kind() != T_FS || le32(&b, 32)? != APSB_MAGIC {
            return Err(corrupt(format!(
                "volume {index} superblock lacks APSB magic"
            )));
        }
        let name_raw = slice(&b, 704, 256)?;
        let name_len = name_raw.iter().position(|&c| c == 0).unwrap_or(256);
        let name = String::from_utf8_lossy(&name_raw[..name_len]).into_owned();
        let mut u = [0u8; 16];
        u.copy_from_slice(slice(&b, 240, 16)?);
        Ok(VolumeSb {
            name,
            uuid: uuid(&u),
            incompat: le64(&b, 56)?,
            root_tree_type: le32(&b, 116)?,
            omap_oid: le64(&b, 128)?,
            root_tree_oid: le64(&b, 136)?,
            num_files: le64(&b, 184)?,
            num_dirs: le64(&b, 192)?,
            num_symlinks: le64(&b, 200)?,
            num_other: le64(&b, 208)?,
            num_snapshots: le64(&b, 216)?,
            alloc_blocks: le64(&b, 88)?,
            reserve_blocks: le64(&b, 72)?,
            fs_flags: le64(&b, 264)?,
            role: le16(&b, 964)?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct VolumeSb {
    pub name: String,
    pub uuid: String,
    pub incompat: u64,
    pub root_tree_type: u32,
    pub omap_oid: u64,
    pub root_tree_oid: u64,
    pub num_files: u64,
    pub num_dirs: u64,
    pub num_symlinks: u64,
    pub num_other: u64,
    pub num_snapshots: u64,
    pub alloc_blocks: u64,
    pub reserve_blocks: u64,
    pub fs_flags: u64,
    pub role: u16,
}

impl VolumeSb {
    pub fn encrypted(&self) -> bool {
        self.fs_flags & APFS_FS_UNENCRYPTED == 0
    }
}
