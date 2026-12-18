use crate::{check_bounds, BlockDevice, BlockError, DeviceRef, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// In-memory device (tests, fuzzing, small images).
#[derive(Debug, Clone)]
pub struct MemDevice {
    data: Arc<Vec<u8>>,
}

impl MemDevice {
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            data: Arc::new(data),
        }
    }
}

impl BlockDevice for MemDevice {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size())?;
        let o = offset as usize;
        buf.copy_from_slice(&self.data[o..o + buf.len()]);
        Ok(())
    }
    fn describe(&self) -> String {
        format!("memory({} bytes)", self.data.len())
    }
}

/// A window `[offset, offset+len)` of a parent device, e.g. a partition.
#[derive(Debug)]
pub struct SliceDevice {
    parent: DeviceRef,
    offset: u64,
    len: u64,
    label: String,
}

impl SliceDevice {
    pub fn new(parent: DeviceRef, offset: u64, len: u64, label: impl Into<String>) -> Result<Self> {
        check_bounds(offset, len, parent.size()).map_err(|_| {
            BlockError::Invalid(format!(
                "slice [{offset}, +{len}) exceeds parent size {}",
                parent.size()
            ))
        })?;
        Ok(Self {
            parent,
            offset,
            len,
            label: label.into(),
        })
    }
    pub fn offset(&self) -> u64 {
        self.offset
    }
}

impl BlockDevice for SliceDevice {
    fn size(&self) -> u64 {
        self.len
    }
    fn sector_size(&self) -> u32 {
        self.parent.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.len)?;
        self.parent.read_at(self.offset + offset, buf)
    }
    fn describe(&self) -> String {
        format!("{}{}", self.parent.describe(), self.label)
    }
}

/// Rounds every read to sector boundaries. Required for raw devices on
/// platforms (Windows, macOS raw nodes) that reject unaligned access.
#[derive(Debug)]
pub struct AlignedDevice {
    inner: DeviceRef,
    align: u64,
}

impl AlignedDevice {
    pub fn new(inner: DeviceRef, align: u32) -> Self {
        let align = u64::from(align.max(1));
        Self { inner, align }
    }
}

impl BlockDevice for AlignedDevice {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let size = self.size();
        check_bounds(offset, buf.len() as u64, size)?;
        if buf.is_empty() {
            return Ok(());
        }
        let start = offset - offset % self.align;
        let end_req = offset + buf.len() as u64;
        let end = end_req
            .div_ceil(self.align)
            .saturating_mul(self.align)
            .min(size);
        if start == offset && end == end_req {
            return self.inner.read_at(offset, buf);
        }
        let mut tmp = vec![0u8; (end - start) as usize];
        self.inner.read_at(start, &mut tmp)?;
        let s = (offset - start) as usize;
        buf.copy_from_slice(&tmp[s..s + buf.len()]);
        Ok(())
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
}

/// Counts reads and bytes (benchmarks, tests).
#[derive(Debug)]
pub struct CountingDevice {
    inner: DeviceRef,
    pub reads: AtomicU64,
    pub bytes: AtomicU64,
}

impl CountingDevice {
    pub fn new(inner: DeviceRef) -> Self {
        Self {
            inner,
            reads: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }
}

impl BlockDevice for CountingDevice {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.inner.read_at(offset, buf)
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
}

/// Fault injection: fails every read that touches `[bad_start, bad_end)`, or
/// every read after `fail_after` successful reads (simulated disconnection).
#[derive(Debug)]
pub struct FaultyDevice {
    inner: DeviceRef,
    bad: Option<(u64, u64)>,
    fail_after: Option<u64>,
    count: AtomicU64,
}

impl FaultyDevice {
    pub fn bad_range(inner: DeviceRef, start: u64, end: u64) -> Self {
        Self {
            inner,
            bad: Some((start, end)),
            fail_after: None,
            count: AtomicU64::new(0),
        }
    }
    pub fn disconnect_after(inner: DeviceRef, reads: u64) -> Self {
        Self {
            inner,
            bad: None,
            fail_after: Some(reads),
            count: AtomicU64::new(0),
        }
    }
}

impl BlockDevice for FaultyDevice {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let n = self.count.fetch_add(1, Ordering::SeqCst);
        let io_err = |msg: &str| BlockError::Io {
            offset,
            len: buf.len() as u64,
            source: std::io::Error::other(msg.to_string()),
        };
        if let Some(limit) = self.fail_after {
            if n >= limit {
                return Err(io_err("injected: device disconnected"));
            }
        }
        if let Some((s, e)) = self.bad {
            let end = offset.saturating_add(buf.len() as u64);
            if offset < e && end > s {
                return Err(io_err("injected: unreadable sector"));
            }
        }
        self.inner.read_at(offset, buf)
    }
    fn describe(&self) -> String {
        format!("faulty({})", self.inner.describe())
    }
}
