use crate::{io_err, platform};
use fsbridge_core::{
    caps::NameRules, Capabilities, DirEntry, FilesystemReader, FsError, FsName, Metadata, NodeId,
    Result, Support, VolumeInfo, Xattr,
};
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A host directory exposed as a read-only volume. Symlinks are never
/// followed (they are reported as symlinks).
pub struct NativeReader {
    root: PathBuf,
    nodes: Mutex<Nodes>,
    files: Mutex<HashMap<NodeId, Arc<File>>>,
}

/// Node table: every node handed out is (parent node, name), the names
/// packed in one arena; host paths are rebuilt on demand. About 24 bytes,
/// the name and ~20 bytes of index per node, instead of two full host
/// paths (a million-entry tree used to cost hundreds of MiB here).
struct Nodes {
    /// `recs[n]` = (parent, name offset in `names`, name length); the root
    /// (node 0) has an empty name. A parent always has a smaller id.
    recs: Vec<(NodeId, u64, u32)>,
    names: Vec<u8>,
    /// Fingerprint of (parent, name) -> node, so that listing a directory
    /// twice hands out the same ids. A fingerprint hit is confirmed against
    /// the stored name; on a (harmless) mismatch a fresh id is used.
    index: HashMap<u64, NodeId>,
    hasher: RandomState,
}

/// Encoding of a host name in the arena (lossless on every platform).
#[cfg(unix)]
fn enc_name(n: &OsStr, out: &mut Vec<u8>) {
    use std::os::unix::ffi::OsStrExt;
    out.extend_from_slice(n.as_bytes());
}
#[cfg(unix)]
fn dec_name(b: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStrExt;
    OsStr::from_bytes(b).to_os_string()
}
#[cfg(windows)]
fn enc_name(n: &OsStr, out: &mut Vec<u8>) {
    use std::os::windows::ffi::OsStrExt;
    for u in n.encode_wide() {
        out.extend_from_slice(&u.to_le_bytes());
    }
}
#[cfg(windows)]
fn dec_name(b: &[u8]) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    let w: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    OsString::from_wide(&w)
}
#[cfg(not(any(unix, windows)))]
fn enc_name(n: &OsStr, out: &mut Vec<u8>) {
    out.extend_from_slice(n.to_string_lossy().as_bytes());
}
#[cfg(not(any(unix, windows)))]
fn dec_name(b: &[u8]) -> OsString {
    OsString::from(String::from_utf8_lossy(b).into_owned())
}

impl Nodes {
    fn new() -> Self {
        Self {
            recs: vec![(0, 0, 0)],
            names: Vec::new(),
            index: HashMap::new(),
            hasher: RandomState::new(),
        }
    }

    fn name(&self, n: NodeId) -> Option<&[u8]> {
        let &(_, off, len) = self.recs.get(usize::try_from(n).ok()?)?;
        let off = usize::try_from(off).ok()?;
        self.names.get(off..off.checked_add(len as usize)?)
    }

    fn path(&self, root: &Path, mut n: NodeId) -> Option<PathBuf> {
        let mut chain = Vec::new();
        while n != 0 {
            let &(parent, _, _) = self.recs.get(usize::try_from(n).ok()?)?;
            chain.push(self.name(n)?);
            if parent >= n {
                return None;
            }
            n = parent;
        }
        let mut p = root.to_path_buf();
        for c in chain.iter().rev() {
            p.push(dec_name(c));
        }
        Some(p)
    }

    fn intern(&mut self, parent: NodeId, name: &OsStr) -> NodeId {
        let start = self.names.len();
        enc_name(name, &mut self.names);
        let fp = self.hasher.hash_one((parent, &self.names[start..]));
        if let Some(&n) = self.index.get(&fp) {
            if self.recs.get(n as usize).is_some_and(|r| r.0 == parent)
                && self.name(n) == Some(&self.names[start..])
            {
                self.names.truncate(start);
                return n;
            }
        }
        let n = self.recs.len() as NodeId;
        let len = (self.names.len() - start) as u32;
        self.recs.push((parent, start as u64, len));
        self.index.entry(fp).or_insert(n);
        n
    }
}

impl NativeReader {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let md = std::fs::metadata(&root).map_err(|e| io_err(&root, e))?;
        if !md.is_dir() {
            return Err(FsError::NotADirectory(root.display().to_string()));
        }
        Ok(Self {
            nodes: Mutex::new(Nodes::new()),
            root,
            files: Mutex::new(HashMap::new()),
        })
    }

    fn path(&self, n: NodeId) -> Result<PathBuf> {
        let g = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        g.path(&self.root, n)
            .ok_or_else(|| FsError::NotFound(format!("node {n}")))
    }

    /// Number of nodes handed out so far (diagnostics, tests).
    pub fn node_count(&self) -> usize {
        self.nodes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recs
            .len()
    }

    /// Approximate heap memory of the node table, in bytes.
    pub fn node_memory_bytes(&self) -> usize {
        let g = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        g.recs.capacity() * std::mem::size_of::<(NodeId, u64, u32)>()
            + g.names.capacity()
            // hashbrown: key + value + one control byte per bucket.
            + g.index.capacity() * (std::mem::size_of::<(u64, NodeId)>() + 1)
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
        // Never write into a source: read-only probe.
        let mut c = crate::probe::probe_capabilities_readonly(&self.root);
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
        let mut names = Vec::new();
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
            names.push(e.file_name());
            out.push(DirEntry {
                name,
                node: 0,
                file_type: ft,
            });
        }
        {
            // One lock for the whole listing.
            let mut g = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
            for (d, host) in out.iter_mut().zip(&names) {
                d.node = g.intern(node, host);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let f = self.file(node)?;
        read_at_file(&f, offset, buf).map_err(|e| FsError::io(format!("read node {node}"), e))
    }

    fn host_file(&self, node: NodeId) -> Option<Arc<File>> {
        self.file(node).ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_table_is_compact_and_stable() {
        // A long root path: the old table stored it twice per node.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp
            .path()
            .join("a-rather-long-directory-name-for-the-root-of-the-tree");
        let n_dirs = 20;
        let per_dir = 500;
        for d in 0..n_dirs {
            let dp = root.join(format!("dir-{d:03}"));
            std::fs::create_dir_all(&dp).unwrap();
            for f in 0..per_dir {
                std::fs::write(dp.join(format!("f{f:04}")), [d as u8, (f % 256) as u8]).unwrap();
            }
        }
        let r = NativeReader::new(&root).unwrap();
        let top = r.read_dir(r.root()).unwrap();
        assert_eq!(top.len(), n_dirs);
        let mut ids = Vec::new();
        for d in &top {
            for c in r.read_dir(d.node).unwrap() {
                let mut b = [0u8; 2];
                assert_eq!(r.read_at(c.node, 0, &mut b).unwrap(), 2);
                let want = format!("{}/{}", d.name.to_string_lossy(), c.name.to_string_lossy());
                assert_eq!(r.path(c.node).unwrap(), root.join(want), "node {}", c.node);
                ids.push(c.node);
            }
        }
        let nodes = r.node_count();
        assert_eq!(nodes, 1 + n_dirs + n_dirs * per_dir);
        // Listing again hands out the same ids and no new nodes.
        let again: Vec<NodeId> = top
            .iter()
            .flat_map(|d| r.read_dir(d.node).unwrap())
            .map(|c| c.node)
            .collect();
        assert_eq!(again, ids);
        assert_eq!(r.node_count(), nodes);
        let per_node = r.node_memory_bytes() / nodes;
        assert!(per_node < 100, "{per_node} bytes per node");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_round_trip() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let name = OsStr::from_bytes(b"caf\xe9-\xff");
        let sub = tmp.path().join(name);
        if let Err(e) = std::fs::create_dir(&sub) {
            // APFS (macOS) and other UTF-8-only file systems refuse such
            // names (EILSEQ): nothing to read back there.
            println!("SKIPPED: host file system refuses non-UTF-8 names: {e}");
            return;
        }
        std::fs::write(sub.join(name), b"x").unwrap();
        let r = NativeReader::new(tmp.path()).unwrap();
        let d = r.read_dir(r.root()).unwrap();
        assert_eq!(d[0].name.as_bytes(), name.as_bytes());
        let f = r.read_dir(d[0].node).unwrap();
        assert_eq!(r.metadata(f[0].node).unwrap().size, 1);
        assert_eq!(r.path(f[0].node).unwrap(), sub.join(name));
    }

    #[test]
    fn unknown_node_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let r = NativeReader::new(tmp.path()).unwrap();
        assert!(r.metadata(12345).is_err());
        assert!(r.metadata(u64::MAX).is_err());
    }
}
