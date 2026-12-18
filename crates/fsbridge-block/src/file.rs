//! File / raw device backed block device.

use crate::{check_bounds, BlockDevice, BlockError, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Options for opening a device.
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    /// Override the logical sector size (otherwise auto-detected or 512).
    pub sector_size: Option<u32>,
}

/// A device backed by a regular file (disk image) or an OS block device node.
///
/// The file is always opened **read-only**.
#[derive(Debug)]
pub struct FileDevice {
    file: File,
    path: PathBuf,
    size: u64,
    sector_size: u32,
    is_block_device: bool,
}

impl FileDevice {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, &OpenOptions::default())
    }

    pub fn open_with(path: impl AsRef<Path>, opts: &OpenOptions) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let open_err = |source| BlockError::Open {
            path: path.display().to_string(),
            source,
        };
        // Read-only by construction: never request write access.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .open(&path)
            .map_err(open_err)?;
        let meta = file.metadata().map_err(open_err)?;
        let is_block_device = is_block_device(&meta);
        let (size, detected_sector) = if meta.is_file() {
            (meta.len(), None)
        } else {
            platform::device_geometry(&file).map_err(open_err)?
        };
        if meta.is_dir() {
            return Err(BlockError::Invalid(format!(
                "{} is a directory, not a device or image",
                path.display()
            )));
        }
        let sector_size = opts.sector_size.or(detected_sector).unwrap_or(512);
        if !sector_size.is_power_of_two() || !(512..=65536).contains(&sector_size) {
            return Err(BlockError::Invalid(format!(
                "invalid sector size {sector_size}"
            )));
        }
        Ok(Self {
            file,
            path,
            size,
            sector_size,
            is_block_device,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_block_device(&self) -> bool {
        self.is_block_device
    }
}

#[cfg(unix)]
fn is_block_device(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt;
    meta.file_type().is_block_device() || meta.file_type().is_char_device()
}
#[cfg(not(unix))]
fn is_block_device(meta: &std::fs::Metadata) -> bool {
    !meta.is_file()
}

impl BlockDevice for FileDevice {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        self.sector_size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size)?;
        platform::read_exact_at(&self.file, buf, offset).map_err(|source| BlockError::Io {
            offset,
            len: buf.len() as u64,
            source,
        })
    }
    fn describe(&self) -> String {
        self.path.display().to_string()
    }
}

/// Open a path as a device, read-only, with sector alignment applied when the
/// target is a raw OS device (some platforms reject unaligned raw reads).
pub fn open_device(path: impl AsRef<Path>) -> Result<crate::DeviceRef> {
    let dev = FileDevice::open(path)?;
    if dev.is_block_device() {
        let ss = dev.sector_size();
        Ok(std::sync::Arc::new(crate::AlignedDevice::new(
            std::sync::Arc::new(dev),
            ss,
        )))
    } else {
        Ok(std::sync::Arc::new(dev))
    }
}

#[cfg(unix)]
mod platform {
    use std::fs::File;
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::FileExt;

    pub fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        f.read_exact_at(buf, off)
    }

    pub fn device_geometry(f: &File) -> std::io::Result<(u64, Option<u32>)> {
        let mut f2 = f.try_clone()?;
        let size = f2.seek(SeekFrom::End(0))?;
        f2.seek(SeekFrom::Start(0))?;
        Ok((size, sector_size(f)))
    }

    #[cfg(target_os = "linux")]
    fn sector_size(f: &File) -> Option<u32> {
        use std::os::fd::AsRawFd;
        // BLKSSZGET = _IO(0x12, 104)
        const BLKSSZGET: libc::c_ulong = 0x1268;
        let mut ss: libc::c_int = 0;
        // SAFETY: BLKSSZGET writes a single c_int to the provided pointer; the
        // fd is valid for the lifetime of `f`. Failure is reported via -1.
        let r = unsafe { libc::ioctl(f.as_raw_fd(), BLKSSZGET as _, &mut ss as *mut libc::c_int) };
        if r == 0 && ss > 0 {
            Some(ss as u32)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    fn sector_size(_f: &File) -> Option<u32> {
        None
    }
}

#[cfg(windows)]
mod platform {
    use std::fs::File;
    use std::io::{Seek, SeekFrom};
    use std::os::windows::fs::FileExt;

    pub fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            match f.seek_read(buf, off) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "short read",
                    ))
                }
                Ok(n) => {
                    buf = &mut buf[n..];
                    off += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn device_geometry(f: &File) -> std::io::Result<(u64, Option<u32>)> {
        let mut f2 = f.try_clone()?;
        let size = f2.seek(SeekFrom::End(0))?;
        Ok((size, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_file_and_rejects_oob() {
        let mut t = tempfile::NamedTempFile::new().unwrap();
        t.write_all(&(0..=255u8).collect::<Vec<_>>()).unwrap();
        let d = FileDevice::open(t.path()).unwrap();
        assert_eq!(d.size(), 256);
        let mut b = [0u8; 4];
        d.read_at(252, &mut b).unwrap();
        assert_eq!(b, [252, 253, 254, 255]);
        assert!(matches!(
            d.read_at(253, &mut b),
            Err(BlockError::OutOfBounds { .. })
        ));
    }
}
