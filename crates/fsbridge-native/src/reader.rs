use crate::{io_err, platform};
use fsbridge_core::{
    caps::NameRules, Capabilities, DirEntry, FilesystemReader, FsError, FsName, Metadata, NodeId,
    Result, Support, VolumeInfo, Xattr,
};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A host directory exposed as a read-only volume. Symlinks are never
/// followed (they are reported as symlinks).
pub struct NativeReader {
    root: PathBuf,
    nodes: Mutex<(Vec<PathBuf>, HashMap<PathBuf, NodeId>)>,
    files: Mutex<HashMap<NodeId, Arc<File>>>,
}

impl NativeReader {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let md = std::fs::metadata(&root).map_err(|e| io_err(&root, e))?;
        if !md.is_dir() {
            return Err(FsError::NotADirectory(root.display().to_string()));
        }
        let mut map = HashMap::new();
        map.insert(root.clone(), 0);
        Ok(Self {
            nodes: Mutex::new((vec![root.clone()], map)),
            root,
            files: Mutex::new(HashMap::new()),
        })
    }

    fn path(&self, n: NodeId) -> Result<PathBuf> {
        let g = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        g.0.get(n as usize)
            .cloned()
            .ok_or_else(|| FsError::NotFound(format!("node {n}")))
    }

    fn intern(&self, p: PathBuf) -> NodeId {
        let mut g = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&n) = g.1.get(&p) {
            return n;
        }
        let n = g.0.len() as NodeId;
        g.0.push(p.clone());
        g.1.insert(p, n);
        n
    }

    fn file(&self, n: NodeId) -> Result<Arc<File>> {
        let mut g = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.get(&n) {
            return Ok(f.clone());
        }
        let p = self.path(n)?;
        let f = Arc::new(File::open(&p).map_err(|e| io_err(&p, e))?);
        if g.len() >= 128 {
            g.clear();
        }
        g.insert(n, f.clone());
        Ok(f)
    }

    /// Drop the cached handle for `n` (called by the transfer engine once a file is done).
    pub fn release(&self, n: NodeId) {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&n);
    }
}

impl FilesystemReader for NativeReader {
    fn info(&self) -> VolumeInfo {
        VolumeInfo {
            filesystem: platform::fs_type(&self.root).unwrap_or_else(|| "native".into()),
            label: None,
            uuid: None,
            block_size: 4096,
            total_bytes: None,
            free_bytes: platform::available_space(&self.root),
            total_inodes: None,
            free_inodes: None,
            features: vec![],
            warnings: vec![],
        }
    }

    fn capabilities(&self) -> Capabilities {
        let mut c = crate::probe::probe_capabilities(&self.root);
        c.backend = "native reader".into();
        c.write = Support::NotApplicable;
        c.names = if cfg!(windows) {
            NameRules::windows()
        } else {
            c.names
        };
        c
    }

    fn root(&self) -> NodeId {
        0
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let p = self.path(node)?;
        let m = std::fs::symlink_metadata(&p).map_err(|e| io_err(&p, e))?;
        Ok(platform::metadata_from_std(&m))
    }

    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let p = self.path(node)?;
        let mut out = Vec::new();
        for e in std::fs::read_dir(&p).map_err(|e| io_err(&p, e))? {
            let e = e.map_err(|e| io_err(&p, e))?;
            let name = FsName::new(platform::name_bytes(&e.file_name()))
                .ok_or_else(|| FsError::corrupt("invalid host file name"))?;
            let ft = e.file_type().ok().map(|t| {
                if t.is_symlink() {
                    fsbridge_core::FileType::Symlink
                } else if t.is_dir() {
                    fsbridge_core::FileType::Directory
                } else if t.is_file() {
                    fsbridge_core::FileType::Regular
                } else {
                    fsbridge_core::FileType::Unknown
                }
            });
            out.push(DirEntry {
                name,
                node: self.intern(e.path()),
                file_type: ft,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let f = self.file(node)?;
        read_at_file(&f, offset, buf).map_err(|e| FsError::io(format!("read node {node}"), e))
    }

    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        let p = self.path(node)?;
        platform::link_target_bytes(&p).map_err(|e| io_err(&p, e))
    }

    fn xattrs(&self, node: NodeId) -> Result<Vec<Xattr>> {
        let p = self.path(node)?;
        Ok(platform::list_xattrs(&p)?
            .into_iter()
            .map(|(name, value)| Xattr { name, value })
            .collect())
    }
}

#[cfg(unix)]
fn read_at_file(f: &File, off: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    loop {
        match f.read_at(buf, off) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            r => return r,
        }
    }
}
#[cfg(windows)]
fn read_at_file(f: &File, off: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    f.seek_read(buf, off)
}
