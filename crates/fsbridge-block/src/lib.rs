//! Block device abstraction.
//!
//! Every filesystem parser in FSBridge reads storage exclusively through the
//! [`BlockDevice`] trait. The trait is deliberately small:
//!
//! * reads are **positional** (`read_at`), so a device can be shared between
//!   threads without a seek cursor;
//! * reads are **bounds-checked** against the device size and any overflow in
//!   `offset + len` is reported as an error instead of wrapping;
//! * devices are **read-only**: there is no write method. Writing to foreign
//!   filesystems is out of scope for the MVP (see ADR-0004).
//!
//! Composable wrappers provide partition views ([`SliceDevice`]), sector
//! alignment for raw devices ([`AlignedDevice`]), a bounded LRU cache
//! ([`CachedDevice`]) and I/O statistics ([`CountingDevice`]).

use std::fmt;
use std::sync::Arc;

mod cache;
mod file;
mod wrappers;

pub use cache::{CacheStats, CachedDevice};
pub use file::{open_device, FileDevice, OpenOptions};
pub use wrappers::{AlignedDevice, CountingDevice, FaultyDevice, MemDevice, SliceDevice};

/// Errors produced by block devices.
#[derive(Debug, thiserror::Error)]
pub enum BlockError {
    #[error("read out of bounds: offset {offset} + len {len} exceeds device size {size}")]
    OutOfBounds { offset: u64, len: u64, size: u64 },
    #[error("I/O error at offset {offset} (len {len}): {source}")]
    Io {
        offset: u64,
        len: u64,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot open {path}: {source}")]
    Open {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, BlockError>;

/// A read-only, randomly addressable storage device.
pub trait BlockDevice: Send + Sync + fmt::Debug {
    /// Total size in bytes.
    fn size(&self) -> u64;

    /// Logical sector size in bytes (512 if unknown).
    fn sector_size(&self) -> u32 {
        512
    }

    /// Fill `buf` entirely with bytes starting at `offset`.
    ///
    /// Implementations must return [`BlockError::OutOfBounds`] if the range is
    /// not fully inside the device; short reads are never returned.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;

    /// Human-readable description (path, partition index, ...).
    fn describe(&self) -> String;
}

/// Shared handle to a device.
pub type DeviceRef = Arc<dyn BlockDevice>;

/// Check that `[offset, offset+len)` lies within `size`, guarding against overflow.
pub fn check_bounds(offset: u64, len: u64, size: u64) -> Result<()> {
    match offset.checked_add(len) {
        Some(end) if end <= size => Ok(()),
        _ => Err(BlockError::OutOfBounds { offset, len, size }),
    }
}

/// Convenience helpers available on every device.
pub trait BlockDeviceExt: BlockDevice {
    /// Read `len` bytes at `offset` into a new vector.
    fn read_vec(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        check_bounds(offset, len as u64, self.size())?;
        let mut v = vec![0u8; len];
        self.read_at(offset, &mut v)?;
        Ok(v)
    }
}

impl<T: BlockDevice + ?Sized> BlockDeviceExt for T {}

impl<T: BlockDevice + ?Sized> BlockDevice for Arc<T> {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn sector_size(&self) -> u32 {
        (**self).sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_at(offset, buf)
    }
    fn describe(&self) -> String {
        (**self).describe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn bounds_overflow_detected() {
        assert!(check_bounds(u64::MAX, 1, u64::MAX).is_err());
        assert!(check_bounds(10, 0, 10).is_ok());
        assert!(check_bounds(10, 1, 10).is_err());
    }

    proptest! {
        #[test]
        fn slice_cache_aligned_equivalent(data in proptest::collection::vec(any::<u8>(), 1..8192),
                                          off in 0u64..9000, len in 0usize..5000,
                                          slice_off in 0u64..100) {
            let mem: DeviceRef = Arc::new(MemDevice::new(data.clone()));
            let size = data.len() as u64;
            let soff = slice_off.min(size);
            let slice = SliceDevice::new(mem.clone(), soff, size - soff, "s").unwrap();
            let cached = CachedDevice::new(Arc::new(slice) as DeviceRef, 64, 8);
            let aligned = AlignedDevice::new(Arc::new(cached) as DeviceRef, 512);
            let mut buf = vec![0u8; len];
            let res = aligned.read_at(off, &mut buf);
            let end = off.checked_add(len as u64).unwrap();
            if end <= size - soff {
                prop_assert!(res.is_ok());
                prop_assert_eq!(&buf[..], &data[(soff + off) as usize..(soff + end) as usize]);
            } else {
                prop_assert!(res.is_err());
            }
        }
    }
}
