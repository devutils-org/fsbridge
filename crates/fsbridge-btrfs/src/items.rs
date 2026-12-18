//! Item payloads: inode, root, dir/xattr, file extent.

use crate::raw::{bytes_at, i64_at, u16_at, u32_at, u64_at, u8_at};
use crate::tree::Key;
use fsbridge_core::{FsError, Result, Timestamp};

pub const INODE_ITEM: u8 = 1;
pub const XATTR_ITEM: u8 = 24;
pub const DIR_ITEM: u8 = 84;
pub const DIR_INDEX: u8 = 96;
pub const EXTENT_DATA: u8 = 108;
pub const EXTENT_CSUM: u8 = 128;
pub const ROOT_ITEM: u8 = 132;
pub const INODE_REF: u8 = 12;
pub const ROOT_BACKREF: u8 = 144;
pub const DEV_ITEM: u8 = 216;

pub const DEV_ITEMS_OBJECTID: u64 = 1;

pub const FS_TREE_OBJECTID: u64 = 5;
pub const ROOT_TREE_OBJECTID: u64 = 1;
pub const CHUNK_TREE_OBJECTID: u64 = 3;
pub const CSUM_TREE_OBJECTID: u64 = 7;
pub const FIRST_FREE_OBJECTID: u64 = 256;
pub const LAST_FREE_OBJECTID: u64 = u64::MAX - 255; // -256
pub const EXTENT_CSUM_OBJECTID: u64 = u64::MAX - 9; // -10

pub mod inode_flags {
    pub const NODATASUM: u64 = 1 << 0;
}

#[derive(Debug, Clone)]
pub struct InodeItem {
    pub size: u64,
    pub nbytes: u64,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub rdev: u64,
    pub flags: u64,
    pub atime: Timestamp,
    pub ctime: Timestamp,
    pub mtime: Timestamp,
    pub otime: Timestamp,
}

fn ts(b: &[u8], off: usize) -> Result<Timestamp> {
    let nsec = u32_at(b, off + 8)?;
    if nsec > 999_999_999 {
        return Err(FsError::corrupt(format!(
            "btrfs: timestamp nanoseconds {nsec} out of range"
        )));
    }
    Ok(Timestamp::new(i64_at(b, off)?, nsec))
}

impl InodeItem {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 160 {
            return Err(FsError::corrupt("btrfs: short inode item"));
        }
        Ok(Self {
            size: u64_at(b, 16)?,
            nbytes: u64_at(b, 24)?,
            nlink: u32_at(b, 40)?,
            uid: u32_at(b, 44)?,
            gid: u32_at(b, 48)?,
            mode: u32_at(b, 52)?,
            rdev: u64_at(b, 56)?,
            flags: u64_at(b, 64)?,
            atime: ts(b, 112)?,
            ctime: ts(b, 124)?,
            mtime: ts(b, 136)?,
            otime: ts(b, 148)?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RootItem {
    pub generation: u64,
    pub refs: u32,
    pub root_dirid: u64,
    pub bytenr: u64,
    pub flags: u64,
    pub level: u8,
    /// Subvolume uuid and the uuid of the subvolume it is a snapshot of
    /// (only when the extended root item is current: `generation_v2`).
    pub uuid: Option<[u8; 16]>,
    pub parent_uuid: Option<[u8; 16]>,
}

pub const ROOT_SUBVOL_RDONLY: u64 = 1;

impl RootItem {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 239 {
            return Err(FsError::corrupt("btrfs: short root item"));
        }
        let mut r = Self {
            generation: u64_at(b, 160)?,
            refs: u32_at(b, 216)?,
            root_dirid: u64_at(b, 168)?,
            bytenr: u64_at(b, 176)?,
            flags: u64_at(b, 208)?,
            level: u8_at(b, 238)?,
            uuid: None,
            parent_uuid: None,
        };
        if b.len() >= 279 && u64_at(b, 239)? == r.generation {
            let u = |o: usize| -> Result<Option<[u8; 16]>> {
                let mut x = [0u8; 16];
                x.copy_from_slice(bytes_at(b, o, 16)?);
                Ok((x != [0u8; 16]).then_some(x))
            };
            r.uuid = u(247)?;
            r.parent_uuid = u(263)?;
        }
        if r.level >= crate::tree::MAX_LEVEL {
            return Err(FsError::corrupt("btrfs: root item level >= 8"));
        }
        Ok(r)
    }
}

/// DIR_ITEM / DIR_INDEX / XATTR_ITEM entry.
#[derive(Debug, Clone)]
pub struct DirItem {
    pub location: Key,
    pub ty: u8,
    pub name: Vec<u8>,
    pub data: Vec<u8>,
}

/// Parse the (possibly several, packed) entries of one item.
pub fn parse_dir_items(b: &[u8]) -> Result<Vec<DirItem>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < b.len() {
        let location = Key::parse(b, pos)?;
        let data_len = usize::from(u16_at(b, pos + 25)?);
        let name_len = usize::from(u16_at(b, pos + 27)?);
        let ty = u8_at(b, pos + 29)?;
        let name = bytes_at(b, pos + 30, name_len)?.to_vec();
        let data = bytes_at(b, pos + 30 + name_len, data_len)?.to_vec();
        pos += 30 + name_len + data_len;
        out.push(DirItem {
            location,
            ty,
            name,
            data,
        });
    }
    Ok(out)
}

pub const FILE_EXTENT_INLINE: u8 = 0;
pub const FILE_EXTENT_REG: u8 = 1;
pub const FILE_EXTENT_PREALLOC: u8 = 2;

#[derive(Debug, Clone)]
pub struct FileExtentItem {
    pub ram_bytes: u64,
    pub compression: u8,
    pub encryption: u8,
    pub other_encoding: u16,
    pub ty: u8,
    /// Inline payload (possibly compressed).
    pub inline: Vec<u8>,
    pub disk_bytenr: u64,
    pub disk_num_bytes: u64,
    pub offset: u64,
    pub num_bytes: u64,
}

impl FileExtentItem {
    pub fn parse(b: &[u8]) -> Result<Self> {
        let ty = u8_at(b, 20)?;
        let mut e = Self {
            ram_bytes: u64_at(b, 8)?,
            compression: u8_at(b, 16)?,
            encryption: u8_at(b, 17)?,
            other_encoding: u16_at(b, 18)?,
            ty,
            inline: Vec::new(),
            disk_bytenr: 0,
            disk_num_bytes: 0,
            offset: 0,
            num_bytes: 0,
        };
        match ty {
            FILE_EXTENT_INLINE => e.inline = b[21..].to_vec(),
            FILE_EXTENT_REG | FILE_EXTENT_PREALLOC => {
                e.disk_bytenr = u64_at(b, 21)?;
                e.disk_num_bytes = u64_at(b, 29)?;
                e.offset = u64_at(b, 37)?;
                e.num_bytes = u64_at(b, 45)?;
            }
            _ => {
                return Err(FsError::corrupt(format!(
                    "btrfs: unknown file extent type {ty}"
                )))
            }
        }
        Ok(e)
    }
}

/// ROOT_BACKREF (key: child id, ROOT_BACKREF, parent id): directory of the
/// parent subvolume holding the child, and its name.
#[derive(Debug, Clone)]
pub struct RootRef {
    pub dirid: u64,
    pub name: Vec<u8>,
}

impl RootRef {
    pub fn parse(b: &[u8]) -> Result<Self> {
        let n = usize::from(u16_at(b, 16)?);
        Ok(Self {
            dirid: u64_at(b, 0)?,
            name: bytes_at(b, 18, n)?.to_vec(),
        })
    }
}

/// First name of an INODE_REF item (key: inode, INODE_REF, parent dir).
pub fn inode_ref_name(b: &[u8]) -> Result<Vec<u8>> {
    let n = usize::from(u16_at(b, 8)?);
    Ok(bytes_at(b, 10, n)?.to_vec())
}
