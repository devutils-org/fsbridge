use fsbridge_core::{FileType, FilesystemReader, FsError, FsName, Metadata, NodeId};
use fuser::{
    Config, Errno, FileAttr, FileHandle, Filesystem, FopenFlags, INodeNo, LockOwner, MountOption,
    OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyXattr, Request,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

/// The tree never changes under us (read-only source), so attributes can be
/// cached by the kernel for a while.
const TTL: Duration = Duration::from_secs(60);
const MAX_READ: u32 = 1 << 20;

#[derive(Debug, Clone, Default)]
pub struct MountOptions {
    /// Allow executing files from the mount (default: `noexec`).
    pub allow_exec: bool,
    /// Name shown as the mount source (e.g. the image path).
    pub fs_name: String,
}

struct Inodes {
    by_node: HashMap<NodeId, u64>,
    nodes: Vec<NodeId>, // ino - 1 -> node
}

struct BridgeFs {
    r: Arc<dyn FilesystemReader>,
    inodes: Mutex<Inodes>,
    dirs: Mutex<HashMap<u64, Arc<Vec<(u64, FileType, FsName)>>>>,
    uid: u32,
    gid: u32,
}

fn errno(e: &FsError) -> Errno {
    match e {
        FsError::NotFound(_) => Errno::ENOENT,
        FsError::NotADirectory(_) => Errno::ENOTDIR,
        FsError::IsADirectory(_) => Errno::EISDIR,
        FsError::NotASymlink(_) => Errno::EINVAL,
        FsError::Unsupported(_) => Errno::EOPNOTSUPP,
        FsError::SymlinkLoop(_) => Errno::ELOOP,
        FsError::ReadOnly(_) => Errno::EROFS,
        _ => Errno::EIO,
    }
}

fn kind(t: FileType) -> fuser::FileType {
    match t {
        FileType::Directory => fuser::FileType::Directory,
        FileType::Symlink => fuser::FileType::Symlink,
        FileType::BlockDevice => fuser::FileType::BlockDevice,
        FileType::CharDevice => fuser::FileType::CharDevice,
        FileType::Fifo => fuser::FileType::NamedPipe,
        FileType::Socket => fuser::FileType::Socket,
        FileType::Regular | FileType::Unknown => fuser::FileType::RegularFile,
    }
}

impl BridgeFs {
    fn ino_of(&self, node: NodeId) -> u64 {
        let mut t = self.inodes.lock().expect("inode table");
        if let Some(&i) = t.by_node.get(&node) {
            return i;
        }
        t.nodes.push(node);
        let ino = t.nodes.len() as u64;
        t.by_node.insert(node, ino);
        ino
    }

    fn node_of(&self, ino: INodeNo) -> Result<NodeId, Errno> {
        let t = self.inodes.lock().expect("inode table");
        let i = u64::from(ino);
        t.nodes
            .get((i as usize).wrapping_sub(1))
            .copied()
            .ok_or(Errno::ENOENT)
    }

    fn attr(&self, ino: u64, md: &Metadata) -> FileAttr {
        let t = |x: Option<fsbridge_core::Timestamp>| {
            x.and_then(|t| t.to_system_time()).unwrap_or(UNIX_EPOCH)
        };
        let mtime = t(md.mtime);
        let default_perm = match md.file_type {
            FileType::Directory => 0o555,
            FileType::Symlink => 0o777,
            _ if md.dos_attributes.is_some_and(|a| a & 1 != 0) => 0o444,
            _ => 0o644,
        };
        FileAttr {
            ino: INodeNo(ino),
            size: md.size,
            blocks: md.allocated.unwrap_or(md.size).div_ceil(512),
            atime: md.atime.map(|_| t(md.atime)).unwrap_or(mtime),
            mtime,
            ctime: md.ctime.map(|_| t(md.ctime)).unwrap_or(mtime),
            crtime: md.btime.map(|_| t(md.btime)).unwrap_or(mtime),
            kind: kind(md.file_type),
            perm: md.mode.map(|m| (m & 0o7777) as u16).unwrap_or(default_perm),
            nlink: md.nlink.unwrap_or(1),
            uid: md.uid.unwrap_or(self.uid),
            gid: md.gid.unwrap_or(self.gid),
            rdev: md.rdev.unwrap_or(0) as u32,
            flags: 0,
            blksize: 4096,
        }
    }

    fn dir(&self, ino: INodeNo) -> Result<Arc<Vec<(u64, FileType, FsName)>>, Errno> {
        let i = u64::from(ino);
        if let Some(d) = self.dirs.lock().expect("dir cache").get(&i) {
            return Ok(d.clone());
        }
        let node = self.node_of(ino)?;
        let entries = self.r.read_dir(node).map_err(|e| errno(&e))?;
        let mut v = Vec::with_capacity(entries.len());
        for e in entries {
            let ft = match e.file_type {
                Some(t) => t,
                None => self
                    .r
                    .metadata(e.node)
                    .map(|m| m.file_type)
                    .unwrap_or(FileType::Unknown),
            };
            v.push((self.ino_of(e.node), ft, e.name));
        }
        let v = Arc::new(v);
        let mut cache = self.dirs.lock().expect("dir cache");
        if cache.len() > 4096 {
            cache.clear(); // bounded memory; listings are cheap to rebuild
        }
        cache.insert(i, v.clone());
        Ok(v)
    }
}

impl Filesystem for BridgeFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let r = (|| {
            let dir = self.node_of(parent)?;
            let name = FsName::new(name.as_bytes().to_vec()).ok_or(Errno::ENOENT)?;
            let e = self
                .r
                .lookup_in(dir, &name)
                .map_err(|e| errno(&e))?
                .ok_or(Errno::ENOENT)?;
            let md = self.r.metadata(e.node).map_err(|e| errno(&e))?;
            Ok::<_, Errno>(self.attr(self.ino_of(e.node), &md))
        })();
        match r {
            Ok(a) => reply.entry(&TTL, &a, fuser::Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self
            .node_of(ino)
            .and_then(|n| self.r.metadata(n).map_err(|e| errno(&e)))
        {
            Ok(md) => reply.attr(&TTL, &self.attr(u64::from(ino), &md)),
            Err(e) => reply.error(e),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self
            .node_of(ino)
            .and_then(|n| self.r.read_link(n).map_err(|e| errno(&e)))
        {
            Ok(t) => reply.data(&t),
            Err(e) => reply.error(e),
        }
    }

    fn open(&self, _req: &Request, _ino: INodeNo, flags: OpenFlags, _k: bool, reply: ReplyOpen) {
        if flags.0 & libc_acc_mode() != 0 {
            return reply.error(Errno::EROFS);
        }
        reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let node = match self.node_of(ino) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let mut buf = vec![0u8; size.min(MAX_READ) as usize];
        let mut done = 0;
        while done < buf.len() {
            match self.r.read_at(node, offset + done as u64, &mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) => return reply.error(errno(&e)),
            }
        }
        reply.data(&buf[..done]);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let entries = match self.dir(ino) {
            Ok(d) => d,
            Err(e) => return reply.error(e),
        };
        let dots = [
            (u64::from(ino), FileType::Directory, b".".as_slice()),
            (u64::from(ino), FileType::Directory, b"..".as_slice()),
        ];
        let all = dots
            .iter()
            .map(|(i, t, n)| (*i, *t, *n))
            .chain(entries.iter().map(|(i, t, n)| (*i, *t, n.as_bytes())));
        for (k, (i, t, n)) in all.enumerate().skip(offset as usize) {
            if reply.add(INodeNo(i), (k + 1) as u64, kind(t), OsStr::from_bytes(n)) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let info = self.r.info();
        let bs = u64::from(info.block_size.max(512));
        let total = info.total_bytes.unwrap_or(0) / bs;
        reply.statfs(
            total,
            0,
            0,
            info.total_inodes.unwrap_or(0),
            0,
            bs as u32,
            255,
            bs as u32,
        );
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let xs = match self
            .node_of(ino)
            .and_then(|n| self.r.xattrs(n).map_err(|e| errno(&e)))
        {
            Ok(x) => x,
            Err(e) => return reply.error(e),
        };
        match xs.iter().find(|x| x.name.as_bytes() == name.as_bytes()) {
            None => reply.error(Errno::NO_XATTR),
            Some(x) if size == 0 => reply.size(x.value.len() as u32),
            Some(x) if x.value.len() > size as usize => reply.error(Errno::ERANGE),
            Some(x) => reply.data(&x.value),
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let xs = match self
            .node_of(ino)
            .and_then(|n| self.r.xattrs(n).map_err(|e| errno(&e)))
        {
            Ok(x) => x,
            Err(e) => return reply.error(e),
        };
        let mut list = Vec::new();
        for x in xs {
            list.extend_from_slice(x.name.as_bytes());
            list.push(0);
        }
        if size == 0 {
            reply.size(list.len() as u32)
        } else if list.len() > size as usize {
            reply.error(Errno::ERANGE)
        } else {
            reply.data(&list)
        }
    }
}

/// O_ACCMODE bits asking for write access (O_WRONLY | O_RDWR).
fn libc_acc_mode() -> i32 {
    0b11
}

fn current_ids(mountpoint: &Path) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;
    // The mounting user owns (or at least can enter) the mountpoint; use its
    // owner for files whose source has no ownership (FAT, NTFS...).
    std::fs::metadata(mountpoint)
        .map(|m| (m.uid(), m.gid()))
        .unwrap_or((0, 0))
}

/// Mount `reader` read-only at `mountpoint` and serve requests until the
/// filesystem is unmounted (`fsbridge unmount`, `fusermount3 -u`, or
/// [`unmount`]).
pub fn mount_blocking(
    reader: Arc<dyn FilesystemReader>,
    root: NodeId,
    mountpoint: &Path,
    o: &MountOptions,
) -> std::io::Result<()> {
    let (uid, gid) = current_ids(mountpoint);
    let fs = BridgeFs {
        r: reader,
        inodes: Mutex::new(Inodes {
            by_node: HashMap::from([(root, 1)]),
            nodes: vec![root],
        }),
        dirs: Mutex::new(HashMap::new()),
        uid,
        gid,
    };
    let mut cfg = Config::default();
    cfg.mount_options.extend([
        MountOption::RO,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::FSName(if o.fs_name.is_empty() {
            "fsbridge".into()
        } else {
            o.fs_name.clone()
        }),
        MountOption::Subtype("fsbridge".into()),
    ]);
    if !o.allow_exec {
        cfg.mount_options.push(MountOption::NoExec);
    }
    fuser::mount(fs, mountpoint, &cfg)
}

/// Unmount a FUSE mountpoint without privileges.
pub fn unmount(mountpoint: &Path, lazy: bool) -> std::io::Result<()> {
    let mut cmd = if cfg!(target_os = "linux") {
        let mut c = std::process::Command::new("fusermount3");
        c.arg("-u");
        if lazy {
            c.arg("-z");
        }
        c
    } else {
        std::process::Command::new("umount")
    };
    let st = cmd.arg(mountpoint).status()?;
    if st.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "unmount of {} failed ({st})",
            mountpoint.display()
        )))
    }
}
