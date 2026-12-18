//! Fork data (HFSPlusForkData) and extent mapping.

use crate::be::{be32, be64};

/// Maximum number of extents accepted for a single fork (guards memory and
/// time against hostile extents-overflow trees).
pub const MAX_EXTENTS: usize = 1 << 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Extent {
    pub start: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForkData {
    pub logical_size: u64,
    pub total_blocks: u32,
    pub extents: [Extent; 8],
}

impl ForkData {
    /// `b` must be at least 80 bytes long.
    pub fn parse(b: &[u8]) -> Self {
        let mut extents = [Extent::default(); 8];
        for (i, e) in extents.iter_mut().enumerate() {
            e.start = be32(b, 16 + 8 * i);
            e.count = be32(b, 20 + 8 * i);
        }
        Self {
            logical_size: be64(b, 0),
            total_blocks: be32(b, 12),
            extents,
        }
    }
}

/// Parse the 8 extent descriptors of an extents-overflow record (64 bytes).
pub fn parse_extent_record(b: &[u8]) -> [Extent; 8] {
    let mut extents = [Extent::default(); 8];
    for (i, e) in extents.iter_mut().enumerate() {
        e.start = be32(b, 8 * i);
        e.count = be32(b, 4 + 8 * i);
    }
    extents
}

/// A fork whose extents have been fully resolved (inline + overflow) and
/// validated against the volume size.
#[derive(Debug, Clone, Default)]
pub struct Mapped {
    pub logical_size: u64,
    /// `(first logical block, physical start block, block count)`, sorted
    /// and contiguous in logical blocks.
    pub runs: Vec<(u64, u32, u32)>,
    /// Number of blocks covered by `runs`.
    pub blocks: u64,
}

impl Mapped {
    /// Find the run containing logical block `lb`.
    pub fn find(&self, lb: u64) -> Option<&(u64, u32, u32)> {
        let i = self.runs.partition_point(|r| r.0 <= lb);
        let r = self.runs.get(i.checked_sub(1)?)?;
        (lb < r.0 + u64::from(r.2)).then_some(r)
    }
}

/// Raw volume access in allocation blocks.
#[derive(Debug, Clone)]
pub struct Vol {
    pub dev: fsbridge_block::DeviceRef,
    /// Byte offset of the HFS+ volume on `dev`.
    pub offset: u64,
    pub block_size: u64,
    pub total_blocks: u32,
}

impl Vol {
    /// Append the extents in `ext` to `m` (stops at the first empty extent
    /// or when `limit` blocks are covered). Returns false if an empty
    /// extent was met before `limit`.
    pub fn push_extents(
        &self,
        m: &mut Mapped,
        ext: &[Extent],
        limit: u64,
    ) -> fsbridge_core::Result<bool> {
        for e in ext {
            if m.blocks >= limit {
                return Ok(true);
            }
            if e.count == 0 {
                return Ok(false);
            }
            let end = u64::from(e.start) + u64::from(e.count);
            // A fork can never be larger than the volume: this also bounds
            // every later `blocks * block_size` product below 2^52.
            if end > u64::from(self.total_blocks)
                || m.blocks + u64::from(e.count) > u64::from(self.total_blocks)
            {
                return Err(fsbridge_core::FsError::corrupt(format!(
                    "hfsplus: extent {}+{} beyond the volume ({} blocks)",
                    e.start, e.count, self.total_blocks
                )));
            }
            if m.runs.len() >= MAX_EXTENTS {
                return Err(fsbridge_core::FsError::corrupt(
                    "hfsplus: too many extents in one fork",
                ));
            }
            m.runs.push((m.blocks, e.start, e.count));
            m.blocks += u64::from(e.count);
        }
        Ok(m.blocks >= limit)
    }

    /// Read from a mapped fork at `offset`; returns bytes read (0 at EOF).
    pub fn read(&self, m: &Mapped, offset: u64, buf: &mut [u8]) -> fsbridge_core::Result<usize> {
        use fsbridge_block::BlockDevice;
        if offset >= m.logical_size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(m.logical_size - offset) as usize;
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let lb = pos / self.block_size;
            let within = pos % self.block_size;
            let Some(&(l0, p0, n)) = m.find(lb) else {
                return Err(fsbridge_core::FsError::corrupt(
                    "hfsplus: fork extents shorter than its logical size",
                ));
            };
            let run_end = (l0 + u64::from(n)) * self.block_size; // logical byte end of run
            let k = ((run_end - pos).min((want - done) as u64)) as usize;
            let phys = (u64::from(p0) + (lb - l0)) * self.block_size + within;
            let dev_off = self.offset.checked_add(phys).ok_or_else(|| {
                fsbridge_core::FsError::corrupt("hfsplus: device offset overflow")
            })?;
            self.dev.read_at(dev_off, &mut buf[done..done + k])?;
            done += k;
        }
        Ok(want)
    }

    /// Read `len` bytes at `offset` of a mapped fork (all or error).
    pub fn read_exact(
        &self,
        m: &Mapped,
        offset: u64,
        len: usize,
    ) -> fsbridge_core::Result<Vec<u8>> {
        let mut v = vec![0u8; len];
        let n = self.read(m, offset, &mut v)?;
        if n != len {
            return Err(fsbridge_core::FsError::corrupt(
                "hfsplus: read past the end of a fork",
            ));
        }
        Ok(v)
    }
}
