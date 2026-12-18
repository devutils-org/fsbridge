use crate::{Capabilities, DirEntry, FileType, FsError, FsName, Metadata, Result, VPath, Xattr};
use serde::Serialize;
use std::io::Write;
use std::path::Path;

/// Backend-specific node identifier (inode number for ext4, directory-entry
/// location for FAT, ...). Only meaningful to the backend that produced it.
pub type NodeId = u64;

/// Static information about an opened volume.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeInfo {
    pub filesystem: String,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub block_size: u32,
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub total_inodes: Option<u64>,
    pub free_inodes: Option<u64>,
    /// Feature flags / notes worth surfacing (`"needs_recovery"`, `"64bit"`...).
    pub features: Vec<String>,
    pub warnings: Vec<String>,
}

/// Read-only access to a filesystem.
///
/// All methods take `&self` and implementations must be `Send + Sync`, so a
/// reader can be shared by the concurrent transfer pipeline. Every value read
/// from disk is untrusted: implementations must return [`FsError::Corrupt`]
/// rather than panic on inconsistent structures.
pub trait FilesystemReader: Send + Sync {
    fn info(&self) -> VolumeInfo;
    fn capabilities(&self) -> Capabilities;
    fn root(&self) -> NodeId;
    fn metadata(&self, node: NodeId) -> Result<Metadata>;
    /// List a directory, excluding `.` and `..`.
    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>>;
    /// Read file content at `offset`; returns bytes read (0 at EOF).
    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize>;
    fn read_link(&self, node: NodeId) -> Result<Vec<u8>>;
    fn xattrs(&self, _node: NodeId) -> Result<Vec<Xattr>> {
        Ok(Vec::new())
    }
    /// Allocated data ranges `(offset, len)` of a regular file, if the backend
    /// knows them. `None` = unknown (treat as fully allocated).
    fn data_ranges(&self, _node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        Ok(None)
    }
    /// Look up a single name in a directory. Default: linear scan.
    fn lookup_in(&self, dir: NodeId, name: &FsName) -> Result<Option<DirEntry>> {
        Ok(self.read_dir(dir)?.into_iter().find(|e| &e.name == name))
    }
    /// Open host file handle of a regular file, for kernel-side copies
    /// (`copy_file_range`, reflink; see ADR 0011). Only backends whose
    /// nodes ARE host files return one; every image-backed reader keeps
    /// the default `None`, so its data always goes through `read_at`.
    fn host_file(&self, _node: NodeId) -> Option<std::sync::Arc<std::fs::File>> {
        None
    }
}

/// Maximum symlinks followed during resolution (same as Linux MAXSYMLINKS).
pub const MAX_SYMLINKS: usize = 40;

/// Path resolution helpers shared by every backend.
pub trait ReaderExt: FilesystemReader {
    /// Resolve `path`. Intermediate symlinks are always followed (inside the
    /// volume only: absolute targets are interpreted relative to the volume
    /// root and `..` is clamped at the root). The final component is
    /// followed only if `follow_final`.
    fn resolve(&self, path: &VPath, follow_final: bool) -> Result<NodeId> {
        let mut budget = MAX_SYMLINKS;
        resolve_from(
            self,
            self.root(),
            Vec::new(),
            path.components().to_vec(),
            follow_final,
            &mut budget,
            path,
        )
    }

    fn stat_path(&self, path: &VPath, follow: bool) -> Result<Metadata> {
        self.metadata(self.resolve(path, follow)?)
    }

    /// Read a whole file into memory (bounded by `limit`).
    fn read_all(&self, node: NodeId, limit: u64) -> Result<Vec<u8>> {
        let md = self.metadata(node)?;
        if md.file_type == FileType::Directory {
            return Err(FsError::IsADirectory(format!("node {node}")));
        }
        if md.size > limit {
            return Err(FsError::Unsupported(format!(
                "file of {} bytes exceeds in-memory limit {limit}",
                md.size
            )));
        }
        let mut v = vec![0u8; md.size as usize];
        let mut off = 0usize;
        while off < v.len() {
            let n = self.read_at(node, off as u64, &mut v[off..])?;
            if n == 0 {
                return Err(FsError::corrupt("file shorter than its declared size"));
            }
            off += n;
        }
        Ok(v)
    }
}

impl<T: FilesystemReader + ?Sized> ReaderExt for T {}

#[allow(clippy::too_many_arguments)]
fn resolve_from<R: FilesystemReader + ?Sized>(
    r: &R,
    root: NodeId,
    mut stack: Vec<NodeId>,
    comps: Vec<FsName>,
    follow_final: bool,
    budget: &mut usize,
    orig: &VPath,
) -> Result<NodeId> {
    // `stack` holds the directory chain from root (exclusive) to the current dir.
    let mut queue: std::collections::VecDeque<Vec<u8>> =
        comps.into_iter().map(|c| c.as_bytes().to_vec()).collect();
    let mut cur = *stack.last().unwrap_or(&root);
    while let Some(c) = queue.pop_front() {
        match c.as_slice() {
            b"" | b"." => continue,
            b".." => {
                stack.pop();
                cur = *stack.last().unwrap_or(&root);
                continue;
            }
            _ => {}
        }
        let name = FsName::new(c.clone()).ok_or_else(|| FsError::InvalidPath(orig.to_string()))?;
        let md = r.metadata(cur)?;
        if !md.is_dir() {
            return Err(FsError::NotADirectory(orig.to_string()));
        }
        let ent = r
            .lookup_in(cur, &name)?
            .ok_or_else(|| FsError::NotFound(orig.to_string()))?;
        let is_last = queue.is_empty();
        let emd = r.metadata(ent.node)?;
        if emd.is_symlink() && (!is_last || follow_final) {
            if *budget == 0 {
                return Err(FsError::SymlinkLoop(orig.to_string()));
            }
            *budget -= 1;
            let target = r.read_link(ent.node)?;
            if target.first() == Some(&b'/') {
                stack.clear();
                cur = root;
            }
            let mut new_q: std::collections::VecDeque<Vec<u8>> =
                target.split(|&b| b == b'/').map(|s| s.to_vec()).collect();
            new_q.extend(queue.drain(..));
            queue = new_q;
            continue;
        }
        stack.push(ent.node);
        cur = ent.node;
    }
    Ok(cur)
}

/// Options controlling how the writer creates files.
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// Call fsync on the file (and parent directory) at commit.
    pub durable: bool,
    /// Pre-allocate / set length before writing.
    pub size_hint: Option<u64>,
    /// Re-open an existing partial temporary file instead of starting over.
    pub resume: bool,
}

/// An in-progress file write. Data goes to a temporary file which is only
/// renamed to its final name by [`FileSink::commit`], so an interrupted
/// transfer never leaves a truncated file under the final name.
pub trait FileSink: Write + Send {
    /// Leave a hole of `len` bytes (sparse) at the current position.
    fn skip_hole(&mut self, len: u64) -> std::io::Result<()>;
    /// Finalize: flush, optionally fsync, and atomically rename into place.
    /// Fails with `AlreadyExists` if the final name appeared meanwhile.
    fn commit(self: Box<Self>) -> Result<()>;
    /// Remove the temporary file.
    fn abort(self: Box<Self>);
    /// Path of the temporary file (for resume journaling).
    fn temp_path(&self) -> &Path;
    /// Bytes already present in the temporary file (non-zero only when resuming).
    fn existing_len(&self) -> u64;
    /// Truncate the temporary file to `len` and position the cursor there.
    fn truncate_to(&mut self, len: u64) -> std::io::Result<()>;
    /// Flush and fsync written data (resume checkpoint).
    fn checkpoint(&mut self) -> std::io::Result<()>;
    /// Re-read the written content from the start (verification before
    /// commit). If `cold`, the implementation should fsync and try to evict
    /// the data from the OS page cache first so the read hits the device.
    fn read_back(&mut self, cold: bool) -> std::io::Result<Box<dyn std::io::Read + '_>>;
    /// Kernel-side copy (`copy_file_range` on Linux) of `len` bytes of
    /// `src` at offset `off` to the same offset of this file; returns the
    /// bytes copied (0 = `src` ended early). The data never passes through
    /// user space, so the caller must still hash it separately if it needs
    /// a verified copy (ADR 0011). An error of kind
    /// [`std::io::ErrorKind::Unsupported`] means "not possible here"
    /// (cross-device, filesystem without support, unknown platform): the
    /// caller falls back to an ordinary copy. Default: always unsupported.
    fn copy_range_from(
        &mut self,
        _src: &std::fs::File,
        _off: u64,
        _len: u64,
    ) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "kernel copy not supported by this destination",
        ))
    }
    /// Replace the whole content of this (temporary) file with a clone of
    /// `src` sharing its data extents (Linux `FICLONE`, macOS
    /// `fclonefileat`). If the source has grown past `len` (the size the
    /// plan saw), the clone is cut back to `len`, like a streaming copy of
    /// `len` bytes; a shorter source is left short for verification to
    /// catch. Returns the mechanism used. Same error convention as
    /// [`FileSink::copy_range_from`]. Default: always unsupported.
    fn clone_file_from(
        &mut self,
        _src: &std::fs::File,
        _len: u64,
    ) -> std::io::Result<&'static str> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "reflink not supported by this destination",
        ))
    }
}

/// Destination side of a transfer.
pub trait FilesystemWriter: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    /// Metadata of an existing entry (without following symlinks), or `None`.
    fn exists(&self, path: &VPath) -> Result<Option<Metadata>>;
    fn create_dir(&self, path: &VPath) -> Result<()>;
    /// Start writing a new file. Never overwrites: returns `AlreadyExists`.
    fn create_file(&self, path: &VPath, opts: &WriteOptions) -> Result<Box<dyn FileSink>>;
    fn symlink(&self, path: &VPath, target: &[u8]) -> Result<()>;
    fn hard_link(&self, existing: &VPath, new: &VPath) -> Result<()>;
    /// Apply metadata; returns human-readable notes for anything not applied.
    fn apply_metadata(&self, path: &VPath, md: &Metadata, apply_owner: bool)
        -> Result<Vec<String>>;
    fn set_xattr(&self, path: &VPath, x: &Xattr) -> Result<()>;
    /// Read an existing file's content back (verification).
    fn open_read(&self, path: &VPath) -> Result<Box<dyn std::io::Read + Send>>;
    fn available_space(&self) -> Option<u64>;
    /// Re-read metadata as the destination stores it (strict verification).
    fn read_metadata(&self, path: &VPath) -> Result<Metadata> {
        self.exists(path)?
            .ok_or_else(|| FsError::NotFound(path.to_string()))
    }
    fn read_xattrs(&self, _path: &VPath) -> Result<Vec<Xattr>> {
        Ok(Vec::new())
    }
    fn read_link(&self, path: &VPath) -> Result<Vec<u8>>;
    /// Remove a file created by this writer (used only for retry of failed files).
    fn remove_file(&self, path: &VPath) -> Result<()>;
    /// Create a FIFO / device node. Default: unsupported.
    fn create_special(&self, path: &VPath, _md: &Metadata) -> Result<()> {
        Err(FsError::Unsupported(format!("special file {path}")))
    }
}
