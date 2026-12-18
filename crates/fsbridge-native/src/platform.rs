//! Platform-specific syscalls, isolated here. All `unsafe` of this crate
//! lives in this file.

use fsbridge_core::{FsError, Metadata, Result, Timestamp};
use std::ffi::OsString;
use std::path::Path;

#[cfg(unix)]
pub fn os_name(b: &[u8]) -> Result<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(b.to_vec()))
}

#[cfg(not(unix))]
pub fn os_name(b: &[u8]) -> Result<OsString> {
    std::str::from_utf8(b).map(OsString::from).map_err(|_| {
        FsError::InvalidPath(format!(
            "name is not valid UTF-8: {}",
            String::from_utf8_lossy(b)
        ))
    })
}

#[cfg(unix)]
pub fn name_bytes(n: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    n.as_bytes().to_vec()
}
#[cfg(not(unix))]
pub fn name_bytes(n: &std::ffi::OsStr) -> Vec<u8> {
    n.to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
pub fn link_target_bytes(p: &Path) -> std::io::Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::fs::read_link(p)?.as_os_str().as_bytes().to_vec())
}
#[cfg(not(unix))]
pub fn link_target_bytes(p: &Path) -> std::io::Result<Vec<u8>> {
    Ok(std::fs::read_link(p)?
        .to_string_lossy()
        .replace('\\', "/")
        .into_bytes())
}

pub fn metadata_from_std(m: &std::fs::Metadata) -> Metadata {
    use fsbridge_core::FileType;
    let ft = m.file_type();
    let t = if ft.is_symlink() {
        FileType::Symlink
    } else if ft.is_dir() {
        FileType::Directory
    } else if ft.is_file() {
        FileType::Regular
    } else {
        special_type(&ft)
    };
    let mut md = Metadata::new(t, if t == FileType::Directory { 0 } else { m.len() });
    md.mtime = m.modified().ok().map(Timestamp::from_system_time);
    md.atime = m.accessed().ok().map(Timestamp::from_system_time);
    md.btime = m.created().ok().map(Timestamp::from_system_time);
    fill_platform(&mut md, m);
    md
}

#[cfg(unix)]
fn special_type(ft: &std::fs::FileType) -> fsbridge_core::FileType {
    use fsbridge_core::FileType;
    use std::os::unix::fs::FileTypeExt;
    if ft.is_block_device() {
        FileType::BlockDevice
    } else if ft.is_char_device() {
        FileType::CharDevice
    } else if ft.is_fifo() {
        FileType::Fifo
    } else if ft.is_socket() {
        FileType::Socket
    } else {
        FileType::Unknown
    }
}
#[cfg(not(unix))]
fn special_type(_ft: &std::fs::FileType) -> fsbridge_core::FileType {
    fsbridge_core::FileType::Unknown
}

#[cfg(unix)]
fn fill_platform(md: &mut Metadata, m: &std::fs::Metadata) {
    use std::os::unix::fs::MetadataExt;
    md.mode = Some(m.mode() & 0o7777);
    md.uid = Some(m.uid());
    md.gid = Some(m.gid());
    md.nlink = Some(m.nlink() as u32);
    md.file_id = Some(m.ino());
    md.ctime = Some(Timestamp::new(m.ctime(), m.ctime_nsec() as u32));
    md.mtime = Some(Timestamp::new(m.mtime(), m.mtime_nsec() as u32));
    md.atime = Some(Timestamp::new(m.atime(), m.atime_nsec() as u32));
    md.allocated = Some(m.blocks() * 512);
    if md.file_type == fsbridge_core::FileType::BlockDevice
        || md.file_type == fsbridge_core::FileType::CharDevice
    {
        md.rdev = Some(m.rdev());
    }
}
#[cfg(windows)]
fn fill_platform(md: &mut Metadata, m: &std::fs::Metadata) {
    use std::os::windows::fs::MetadataExt;
    md.dos_attributes = Some(m.file_attributes());
}
#[cfg(not(any(unix, windows)))]
fn fill_platform(_md: &mut Metadata, _m: &std::fs::Metadata) {}

// ---------------------------------------------------------------- unix ----

#[cfg(unix)]
fn cpath(p: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| FsError::InvalidPath(p.display().to_string()))
}

#[cfg(unix)]
fn last_err(p: &Path) -> FsError {
    crate::io_err(p, std::io::Error::last_os_error())
}

/// Set atime/mtime without following symlinks.
#[cfg(unix)]
pub fn set_times(p: &Path, atime: Option<Timestamp>, mtime: Option<Timestamp>) -> Result<()> {
    let ts = |t: Option<Timestamp>| match t {
        Some(t) => libc::timespec {
            tv_sec: t.secs as _,
            tv_nsec: t.nanos as _,
        },
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
    };
    let times = [ts(atime), ts(mtime)];
    let c = cpath(p)?;
    // SAFETY: `c` is a valid NUL-terminated path, `times` points to two
    // initialized timespec values as utimensat requires.
    let r = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if r != 0 {
        return Err(last_err(p));
    }
    Ok(())
}

#[cfg(windows)]
pub fn set_times(p: &Path, atime: Option<Timestamp>, mtime: Option<Timestamp>) -> Result<()> {
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(p)
        .map_err(|e| crate::io_err(p, e))?;
    let mut t = std::fs::FileTimes::new();
    if let Some(a) = atime.and_then(|a| a.to_system_time()) {
        t = t.set_accessed(a);
    }
    if let Some(m) = mtime.and_then(|m| m.to_system_time()) {
        t = t.set_modified(m);
    }
    f.set_times(t).map_err(|e| crate::io_err(p, e))
}

#[cfg(windows)]
pub fn set_btime(p: &Path, btime: Timestamp) -> Result<bool> {
    use std::os::windows::fs::FileTimesExt;
    let Some(b) = btime.to_system_time() else {
        return Ok(false);
    };
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(p)
        .map_err(|e| crate::io_err(p, e))?;
    f.set_times(std::fs::FileTimes::new().set_created(b))
        .map_err(|e| crate::io_err(p, e))?;
    Ok(true)
}
#[cfg(not(windows))]
pub fn set_btime(_p: &Path, _btime: Timestamp) -> Result<bool> {
    // Linux has no API to set birth time; macOS would need setattrlist (not implemented).
    Ok(false)
}

#[cfg(unix)]
pub fn chmod(p: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
        .map_err(|e| crate::io_err(p, e))
}
#[cfg(not(unix))]
pub fn chmod(p: &Path, mode: u32) -> Result<()> {
    // Windows: only the read-only attribute maps (no owner write bit => read-only).
    let mut perm = std::fs::metadata(p)
        .map_err(|e| crate::io_err(p, e))?
        .permissions();
    perm.set_readonly(mode & 0o200 == 0);
    std::fs::set_permissions(p, perm).map_err(|e| crate::io_err(p, e))
}

#[cfg(unix)]
pub fn lchown(p: &Path, uid: u32, gid: u32) -> Result<()> {
    std::os::unix::fs::lchown(p, Some(uid), Some(gid)).map_err(|e| crate::io_err(p, e))
}
#[cfg(not(unix))]
pub fn lchown(_p: &Path, _uid: u32, _gid: u32) -> Result<()> {
    Err(FsError::Unsupported(
        "ownership (uid/gid) on this host".into(),
    ))
}

#[cfg(target_os = "linux")]
pub fn set_xattr(p: &Path, name: &str, value: &[u8]) -> Result<()> {
    let c = cpath(p)?;
    let n = std::ffi::CString::new(name).map_err(|_| FsError::InvalidPath(name.into()))?;
    // SAFETY: valid C strings and a value buffer of the given length.
    let r = unsafe {
        libc::lsetxattr(
            c.as_ptr(),
            n.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if r != 0 {
        return Err(last_err(p));
    }
    Ok(())
}
#[cfg(target_os = "macos")]
pub fn set_xattr(p: &Path, name: &str, value: &[u8]) -> Result<()> {
    let c = cpath(p)?;
    let n = std::ffi::CString::new(name).map_err(|_| FsError::InvalidPath(name.into()))?;
    // SAFETY: valid C strings and a value buffer of the given length.
    let r = unsafe {
        libc::setxattr(
            c.as_ptr(),
            n.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if r != 0 {
        return Err(last_err(p));
    }
    Ok(())
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn set_xattr(_p: &Path, _name: &str, _value: &[u8]) -> Result<()> {
    Err(FsError::Unsupported(
        "extended attributes on this host".into(),
    ))
}

#[cfg(target_os = "linux")]
pub fn list_xattrs(p: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let c = cpath(p)?;
    // SAFETY: probing call with a null buffer returns the required size.
    let n = unsafe { libc::llistxattr(c.as_ptr(), std::ptr::null_mut(), 0) };
    if n < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOTSUP) {
            return Ok(vec![]);
        }
        return Err(crate::io_err(p, e));
    }
    let mut names = vec![0u8; n as usize];
    // SAFETY: buffer has the size returned by the probing call.
    let n = unsafe { libc::llistxattr(c.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    if n < 0 {
        return Err(last_err(p));
    }
    names.truncate(n as usize);
    let mut out = Vec::new();
    for name in names.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let cn = std::ffi::CString::new(name).unwrap_or_default();
        // SAFETY: probing call.
        let sz = unsafe { libc::lgetxattr(c.as_ptr(), cn.as_ptr(), std::ptr::null_mut(), 0) };
        if sz < 0 {
            continue;
        }
        let mut v = vec![0u8; sz as usize];
        // SAFETY: buffer sized by the probing call.
        let sz =
            unsafe { libc::lgetxattr(c.as_ptr(), cn.as_ptr(), v.as_mut_ptr().cast(), v.len()) };
        if sz < 0 {
            continue;
        }
        v.truncate(sz as usize);
        out.push((String::from_utf8_lossy(name).into_owned(), v));
    }
    Ok(out)
}
#[cfg(target_os = "macos")]
pub fn list_xattrs(p: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let c = cpath(p)?;
    let opt = libc::XATTR_NOFOLLOW;
    // SAFETY: probing call.
    let n = unsafe { libc::listxattr(c.as_ptr(), std::ptr::null_mut(), 0, opt) };
    if n < 0 {
        return Err(last_err(p));
    }
    let mut names = vec![0u8; n as usize];
    // SAFETY: sized buffer.
    let n = unsafe { libc::listxattr(c.as_ptr(), names.as_mut_ptr().cast(), names.len(), opt) };
    if n < 0 {
        return Err(last_err(p));
    }
    names.truncate(n as usize);
    let mut out = Vec::new();
    for name in names.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let cn = std::ffi::CString::new(name).unwrap_or_default();
        // SAFETY: probing call.
        let sz =
            unsafe { libc::getxattr(c.as_ptr(), cn.as_ptr(), std::ptr::null_mut(), 0, 0, opt) };
        if sz < 0 {
            continue;
        }
        let mut v = vec![0u8; sz as usize];
        // SAFETY: sized buffer.
        let sz = unsafe {
            libc::getxattr(
                c.as_ptr(),
                cn.as_ptr(),
                v.as_mut_ptr().cast(),
                v.len(),
                0,
                opt,
            )
        };
        if sz < 0 {
            continue;
        }
        v.truncate(sz as usize);
        out.push((String::from_utf8_lossy(name).into_owned(), v));
    }
    Ok(out)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn list_xattrs(_p: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    Ok(vec![])
}

#[cfg(unix)]
pub fn available_space(p: &Path) -> Option<u64> {
    let c = cpath(p).ok()?;
    // SAFETY: zeroed statvfs is a valid out-parameter.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid path and out pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some(s.f_bavail as u64 * s.f_frsize as u64)
}
#[cfg(not(unix))]
pub fn available_space(_p: &Path) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
pub fn fs_type(p: &Path) -> Option<String> {
    let c = cpath(p).ok()?;
    // SAFETY: zeroed statfs is a valid out-parameter.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid path and out pointer.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some(
        match s.f_type as u64 {
            0xEF53 => "ext4",
            0x9123_683E => "btrfs",
            0x5846_5342 => "xfs",
            0x4d44 => "vfat",
            0x2011_BAB0 => "exfat",
            0x5346_544e | 0x7366_746e => "ntfs",
            0x6573_5546 => "fuseblk",
            0x0102_1994 => "tmpfs",
            0x2FC1_2FC1 => "zfs",
            0x794c_7630 => "overlayfs",
            0xF2F5_2010 => "f2fs",
            0x4244 => "hfsplus",
            0x6969 => "nfs",
            _ => return Some(format!("unknown(0x{:x})", s.f_type)),
        }
        .to_string(),
    )
}
#[cfg(target_os = "macos")]
pub fn fs_type(p: &Path) -> Option<String> {
    let c = cpath(p).ok()?;
    // SAFETY: zeroed statfs is a valid out-parameter.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid path and out pointer.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let name: Vec<u8> = s
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    Some(String::from_utf8_lossy(&name).into_owned())
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn fs_type(_p: &Path) -> Option<String> {
    if cfg!(windows) {
        Some("ntfs?".into())
    } else {
        None
    }
}

/// Rename `from` to `to` without ever replacing an existing `to`.
pub fn rename_noreplace(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let a = cpath(from)?;
        let b = cpath(to)?;
        // SAFETY: valid C strings; renameat2 with RENAME_NOREPLACE is atomic.
        let r = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EEXIST) => return Err(FsError::AlreadyExists(to.display().to_string())),
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {} // fall through
            _ => return Err(crate::io_err(to, e)),
        }
    }
    // Portable fallback 1: hard link (fails atomically if `to` exists), then unlink.
    match std::fs::hard_link(from, to) {
        Ok(()) => {
            let _ = std::fs::remove_file(from);
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(FsError::AlreadyExists(to.display().to_string()))
        }
        Err(_) => {}
    }
    // Fallback 2 (filesystems without hard links: FAT, exFAT): check then
    // rename. There is a race window; documented in docs/LIMITATIONS.md.
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(FsError::AlreadyExists(to.display().to_string()));
    }
    std::fs::rename(from, to).map_err(|e| crate::io_err(to, e))
}

#[cfg(unix)]
pub fn symlink(target: &[u8], at: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), at)
        .map_err(|e| crate::io_err(at, e))
}
#[cfg(windows)]
pub fn symlink(target: &[u8], at: &Path) -> Result<()> {
    let t = std::str::from_utf8(target)
        .map_err(|_| FsError::InvalidPath("non-UTF-8 symlink target".into()))?;
    // Windows needs to know whether the target is a directory; we create a
    // file symlink (requires Developer Mode or SeCreateSymbolicLinkPrivilege).
    std::os::windows::fs::symlink_file(t.replace('/', "\\"), at).map_err(|e| crate::io_err(at, e))
}

#[cfg(unix)]
pub fn sync_dir(p: &Path) -> std::io::Result<()> {
    std::fs::File::open(p)?.sync_all()
}
#[cfg(not(unix))]
pub fn sync_dir(_p: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn mkfifo(p: &Path, mode: u32) -> Result<()> {
    let c = cpath(p)?;
    // SAFETY: valid path.
    if unsafe { libc::mkfifo(c.as_ptr(), mode as libc::mode_t) } != 0 {
        return Err(last_err(p));
    }
    Ok(())
}
#[cfg(not(unix))]
pub fn mkfifo(_p: &Path, _mode: u32) -> Result<()> {
    Err(FsError::Unsupported("FIFOs on this host".into()))
}

#[cfg(unix)]
pub fn pread(f: &std::fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    f.read_at(buf, off)
}
#[cfg(windows)]
pub fn pread(f: &std::fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    f.seek_read(buf, off)
}

/// Best-effort eviction of a file's pages from the OS cache.
#[cfg(target_os = "linux")]
pub fn drop_cache(f: &std::fs::File) {
    use std::os::fd::AsRawFd;
    // SAFETY: valid fd; advisory call with no memory effects.
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}
#[cfg(not(target_os = "linux"))]
pub fn drop_cache(_f: &std::fs::File) {}

// ---------------------------------------------------------------------------
// Kernel-side copies (opt-in `--fast-copy`, ADR 0011).
//
// Errors that only mean "this kernel / filesystem pair cannot do it" are
// turned into `ErrorKind::Unsupported`, which the transfer engine treats as
// "fall back to the ordinary streaming copy". Everything else (EIO, ENOSPC,
// EFBIG, ...) is returned as is and fails the file like a write error.

/// Errno values after which a kernel copy is retried as an ordinary copy:
/// cross-device or cross-filesystem (EXDEV), operation not implemented by
/// the filesystem or kernel (EOPNOTSUPP/ENOTSUP, ENOSYS, ENOTTY for an
/// unknown ioctl), arguments the filesystem refuses (EINVAL: unaligned
/// range, files with different btrfs checksum flags, special files...),
/// and EPERM/EACCES from filesystems that refuse cloning (overlayfs,
/// immutable or swap files) though they still accept writes.
#[cfg(unix)]
fn fast_copy_unsupported(what: &str, e: std::io::Error) -> std::io::Error {
    let fallback = matches!(
        e.raw_os_error(),
        Some(libc::EXDEV)
            | Some(libc::EOPNOTSUPP)
            | Some(libc::ENOSYS)
            | Some(libc::ENOTTY)
            | Some(libc::EINVAL)
            | Some(libc::EPERM)
            | Some(libc::EACCES)
    ) || e.raw_os_error() == Some(libc::ENOTSUP);
    if fallback {
        std::io::Error::new(std::io::ErrorKind::Unsupported, format!("{what}: {e}"))
    } else {
        std::io::Error::new(e.kind(), format!("{what}: {e}"))
    }
}

/// One `copy_file_range(2)` call: up to `len` bytes of `src` at `off` to the
/// same offset of `dst`. Neither file cursor moves. Returns the bytes
/// copied (0 at the end of `src`). Called through `syscall` so that it does
/// not depend on the C library version (glibc < 2.27 has no wrapper).
#[cfg(target_os = "linux")]
pub fn copy_file_range(
    src: &std::fs::File,
    dst: &std::fs::File,
    off: u64,
    len: u64,
) -> std::io::Result<u64> {
    use std::os::fd::AsRawFd;
    let start = i64::try_from(off)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::Unsupported, "offset too large"))?;
    // Bounded per call so the caller can check cancellation and progress.
    let len = len.min(1 << 30) as usize;
    loop {
        let mut off_in: i64 = start;
        let mut off_out: i64 = start;
        // SAFETY: both descriptors are open for the lifetime of the borrows;
        // the offset pointers reference live, initialized i64 values that
        // the kernel only reads and updates (loff_t is 64-bit on every
        // Linux target); flags must be 0.
        let r = unsafe {
            libc::syscall(
                libc::SYS_copy_file_range,
                src.as_raw_fd(),
                &mut off_in as *mut i64,
                dst.as_raw_fd(),
                &mut off_out as *mut i64,
                len,
                0u32,
            )
        };
        if r >= 0 {
            return Ok(r as u64);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(fast_copy_unsupported("copy_file_range", e));
    }
}
#[cfg(not(target_os = "linux"))]
pub fn copy_file_range(
    _src: &std::fs::File,
    _dst: &std::fs::File,
    _off: u64,
    _len: u64,
) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "copy_file_range: not available on this platform",
    ))
}

/// Linux `ioctl(dst, FICLONE, src)`: `dst` becomes a clone of the whole of
/// `src` (shared extents, same size), replacing its previous content.
#[cfg(target_os = "linux")]
pub fn ficlone(src: &std::fs::File, dst: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: FICLONE takes the source descriptor by value as its
        // argument; both descriptors are open for the borrows' lifetime.
        let r = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(fast_copy_unsupported("FICLONE", e));
    }
}

/// macOS `fclonefileat(src, AT_FDCWD, dst, CLONE_NOFOLLOW | CLONE_NOOWNERCOPY)`.
/// `dst` must not exist. The clone also carries the source's mode, flags,
/// extended attributes and ACL (clonefile(2)); the caller strips what the
/// transfer plan does not ask for.
#[cfg(target_os = "macos")]
pub fn fclonefileat(src: &std::fs::File, dst: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    const CLONE_NOFOLLOW: u32 = 0x0001;
    const CLONE_NOOWNERCOPY: u32 = 0x0002;
    let c = cpath(dst).map_err(|e| std::io::Error::other(e.to_string()))?;
    // SAFETY: valid descriptor and NUL-terminated path; no buffers involved.
    let r = unsafe {
        libc::fclonefileat(
            src.as_raw_fd(),
            libc::AT_FDCWD,
            c.as_ptr(),
            CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(fast_copy_unsupported(
            "fclonefileat",
            std::io::Error::last_os_error(),
        ))
    }
}

/// Remove one extended attribute (macOS: strip what a clone inherited).
#[cfg(target_os = "macos")]
pub fn remove_xattr(p: &Path, name: &str) -> std::io::Result<()> {
    let c = cpath(p).map_err(|e| std::io::Error::other(e.to_string()))?;
    let n =
        std::ffi::CString::new(name).map_err(|_| std::io::Error::other("xattr name with NUL"))?;
    // SAFETY: valid NUL-terminated path and name.
    if unsafe { libc::removexattr(c.as_ptr(), n.as_ptr(), libc::XATTR_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
