use crate::{host_path, io_err, platform};
use fsbridge_core::{
    Capabilities, FileSink, FileType, FilesystemWriter, FsError, Metadata, Result, VPath,
    WriteOptions, Xattr,
};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Writes into a host directory. Never overwrites existing entries.
pub struct NativeWriter {
    root: PathBuf,
    caps: OnceLock<Capabilities>,
    safe_dirs: Mutex<HashSet<PathBuf>>,
}

impl NativeWriter {
    /// `root` must exist (it is created if missing, including parents).
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root).map_err(|e| io_err(&root, e))?;
        let m = std::fs::metadata(&root).map_err(|e| io_err(&root, e))?;
        if !m.is_dir() {
            return Err(FsError::NotADirectory(root.display().to_string()));
        }
        let mut safe = HashSet::new();
        safe.insert(root.clone());
        Ok(Self {
            root,
            caps: OnceLock::new(),
            safe_dirs: Mutex::new(safe),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Temporary name used while a file is being written (deterministic, so
    /// an interrupted transfer can resume it).
    pub fn temp_name(final_name: &[u8]) -> String {
        let h = blake3::hash(final_name).to_hex();
        format!(".fsbridge-{}.part", &h[..20])
    }

    /// Verify every ancestor of `p` (below root) is a real directory, not a
    /// symlink, so writes cannot escape the destination tree.
    fn check_parent(&self, p: &VPath) -> Result<PathBuf> {
        let parent = p
            .parent()
            .ok_or_else(|| FsError::InvalidPath("cannot write the root itself".into()))?;
        let mut cur = self.root.clone();
        for c in parent.components() {
            cur.push(platform::os_name(c.as_bytes())?);
            if self
                .safe_dirs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&cur)
            {
                continue;
            }
            let m = std::fs::symlink_metadata(&cur).map_err(|e| io_err(&cur, e))?;
            if m.file_type().is_symlink() {
                return Err(FsError::InvalidPath(format!(
                    "refusing to write through symlink {} in destination",
                    cur.display()
                )));
            }
            if !m.is_dir() {
                return Err(FsError::NotADirectory(cur.display().to_string()));
            }
            self.safe_dirs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(cur.clone());
        }
        Ok(cur)
    }
}

pub struct NativeSink {
    file: Option<File>,
    tmp: PathBuf,
    dest: PathBuf,
    parent: PathBuf,
    pos: u64,
    existing: u64,
    durable: bool,
}

impl Write for NativeSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self
            .file
            .as_mut()
            .expect("sink used after commit")
            .write(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().expect("sink used after commit").flush()
    }
}

impl FileSink for NativeSink {
    fn skip_hole(&mut self, len: u64) -> std::io::Result<()> {
        let f = self.file.as_mut().expect("sink used after commit");
        f.seek(SeekFrom::Current(len as i64))?;
        self.pos += len;
        Ok(())
    }
    fn commit(mut self: Box<Self>) -> Result<()> {
        let f = self.file.take().expect("double commit");
        // Make trailing holes part of the file size.
        let len = f.metadata().map_err(|e| io_err(&self.tmp, e))?.len();
        if len < self.pos {
            f.set_len(self.pos).map_err(|e| io_err(&self.tmp, e))?;
        }
        if self.durable {
            f.sync_all().map_err(|e| io_err(&self.tmp, e))?;
        }
        drop(f);
        platform::rename_noreplace(&self.tmp, &self.dest)?;
        if self.durable {
            platform::sync_dir(&self.parent).map_err(|e| io_err(&self.parent, e))?;
        }
        Ok(())
    }
    fn abort(mut self: Box<Self>) {
        self.file.take();
        let _ = std::fs::remove_file(&self.tmp);
    }
    fn temp_path(&self) -> &Path {
        &self.tmp
    }
    fn existing_len(&self) -> u64 {
        self.existing
    }
    fn truncate_to(&mut self, len: u64) -> std::io::Result<()> {
        let f = self.file.as_mut().expect("sink used after commit");
        f.set_len(len)?;
        f.seek(SeekFrom::Start(len))?;
        self.pos = len;
        Ok(())
    }
    fn checkpoint(&mut self) -> std::io::Result<()> {
        let f = self.file.as_mut().expect("sink used after commit");
        f.flush()?;
        f.sync_data()
    }
    fn read_back(&mut self, cold: bool) -> std::io::Result<Box<dyn std::io::Read + '_>> {
        let f = self.file.as_mut().expect("sink used after commit");
        f.flush()?;
        let len = f.metadata()?.len();
        if len < self.pos {
            f.set_len(self.pos)?;
        }
        if cold {
            f.sync_all()?;
            platform::drop_cache(f);
        }
        let r = f.try_clone()?;
        Ok(Box::new(PositionalReader { f: r, off: 0 }))
    }
    fn copy_range_from(&mut self, src: &File, off: u64, len: u64) -> std::io::Result<u64> {
        let f = self.file.as_mut().expect("sink used after commit");
        let n = platform::copy_file_range(src, f, off, len)?;
        self.pos = self.pos.max(off + n);
        Ok(n)
    }
    #[cfg(target_os = "linux")]
    fn clone_file_from(&mut self, src: &File, want: u64) -> std::io::Result<&'static str> {
        let f = self.file.as_mut().expect("sink used after commit");
        platform::ficlone(src, f)?;
        let mut len = f.metadata()?.len();
        if len > want {
            f.set_len(want)?;
            len = want;
        }
        f.seek(SeekFrom::Start(len))?;
        self.pos = len;
        Ok("FICLONE")
    }
    #[cfg(target_os = "macos")]
    fn clone_file_from(&mut self, src: &File, want: u64) -> std::io::Result<&'static str> {
        use std::os::unix::fs::PermissionsExt;
        // fclonefileat creates its destination: replace the (empty or
        // partial) temporary file by the clone, then reopen it.
        drop(self.file.take());
        let tmp = self.tmp.clone();
        let res = (|| -> std::io::Result<File> {
            std::fs::remove_file(&tmp)?;
            platform::fclonefileat(src, &tmp)?;
            // The clone inherits the source's mode (possibly read-only) and
            // extended attributes: the plan decides those, so start from a
            // private, attribute-free file like an ordinary copy would.
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            let names =
                platform::list_xattrs(&tmp).map_err(|e| std::io::Error::other(e.to_string()))?;
            for (name, _) in names {
                platform::remove_xattr(&tmp, &name)?;
            }
            std::fs::OpenOptions::new()
                .write(true)
                .read(true)
                .open(&tmp)
        })();
        match res {
            Ok(mut f) => {
                let mut len = f.metadata()?.len();
                if len > want {
                    f.set_len(want)?;
                    len = want;
                }
                f.seek(SeekFrom::Start(len))?;
                self.pos = len;
                self.file = Some(f);
                Ok("fclonefileat")
            }
            Err(e) => {
                // Leave an empty temporary file for the fallback copy.
                let _ = std::fs::remove_file(&tmp);
                self.file = Some(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .read(true)
                        .create_new(true)
                        .open(&tmp)?,
                );
                self.pos = 0;
                Err(e)
            }
        }
    }
}

/// Reads a file from offset 0 using positional reads (does not disturb the
/// sink's write cursor).
struct PositionalReader {
    f: File,
    off: u64,
}

impl std::io::Read for PositionalReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = platform::pread(&self.f, buf, self.off)?;
        self.off += n as u64;
        Ok(n)
    }
}

impl FilesystemWriter for NativeWriter {
    fn capabilities(&self) -> Capabilities {
        self.caps
            .get_or_init(|| crate::probe::probe_capabilities(&self.root))
            .clone()
    }

    fn exists(&self, path: &VPath) -> Result<Option<Metadata>> {
        let p = host_path(&self.root, path)?;
        match std::fs::symlink_metadata(&p) {
            Ok(m) => Ok(Some(platform::metadata_from_std(&m))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(&p, e)),
        }
    }

    fn create_dir(&self, path: &VPath) -> Result<()> {
        if path.is_root() {
            return Ok(());
        }
        let parent = self.check_parent(path)?;
        let p = parent.join(platform::os_name(path.file_name().unwrap().as_bytes())?);
        match std::fs::create_dir(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let m = std::fs::symlink_metadata(&p).map_err(|e| io_err(&p, e))?;
                if !m.is_dir() || m.file_type().is_symlink() {
                    return Err(FsError::AlreadyExists(p.display().to_string()));
                }
            }
            Err(e) => return Err(io_err(&p, e)),
        }
        self.safe_dirs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(p);
        Ok(())
    }

    fn create_file(&self, path: &VPath, opts: &WriteOptions) -> Result<Box<dyn FileSink>> {
        let parent = self.check_parent(path)?;
        let name = path
            .file_name()
            .ok_or_else(|| FsError::InvalidPath(path.to_string()))?;
        let dest = parent.join(platform::os_name(name.as_bytes())?);
        if std::fs::symlink_metadata(&dest).is_ok() {
            return Err(FsError::AlreadyExists(dest.display().to_string()));
        }
        let tmp = parent.join(Self::temp_name(name.as_bytes()));
        let mut existing = 0;
        let file = if opts.resume && tmp.exists() {
            let m = std::fs::symlink_metadata(&tmp).map_err(|e| io_err(&tmp, e))?;
            if !m.is_file() {
                return Err(FsError::AlreadyExists(tmp.display().to_string()));
            }
            existing = m.len();
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .read(true)
                .open(&tmp)
                .map_err(|e| io_err(&tmp, e))?;
            f.seek(SeekFrom::Start(existing))
                .map_err(|e| io_err(&tmp, e))?;
            f
        } else {
            let _ = std::fs::remove_file(&tmp);
            let f = std::fs::OpenOptions::new()
                .write(true)
                .read(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| io_err(&tmp, e))?;
            if let Some(h) = opts.size_hint {
                // Reserve nothing but validate the size is representable (FAT 4 GiB).
                if let Some(max) = self.capabilities().max_file_size {
                    if h > max {
                        drop(f);
                        let _ = std::fs::remove_file(&tmp);
                        return Err(FsError::Unsupported(format!(
                            "file of {h} bytes exceeds destination maximum {max}"
                        )));
                    }
                }
            }
            f
        };
        Ok(Box::new(NativeSink {
            file: Some(file),
            tmp,
            dest,
            parent,
            pos: existing,
            existing,
            durable: opts.durable,
        }))
    }

    fn symlink(&self, path: &VPath, target: &[u8]) -> Result<()> {
        let parent = self.check_parent(path)?;
        let p = parent.join(platform::os_name(path.file_name().unwrap().as_bytes())?);
        platform::symlink(target, &p)
    }

    fn hard_link(&self, existing: &VPath, new: &VPath) -> Result<()> {
        self.check_parent(existing)?;
        let parent = self.check_parent(new)?;
        let src = host_path(&self.root, existing)?;
        let dst = parent.join(platform::os_name(new.file_name().unwrap().as_bytes())?);
        std::fs::hard_link(&src, &dst).map_err(|e| io_err(&dst, e))
    }

    fn apply_metadata(
        &self,
        path: &VPath,
        md: &Metadata,
        apply_owner: bool,
    ) -> Result<Vec<String>> {
        let p = host_path(&self.root, path)?;
        let caps = self.capabilities();
        let mut notes = Vec::new();
        let is_link = md.file_type == FileType::Symlink;
        let mut owner_applied = false;
        if apply_owner && caps.ownership {
            if let (Some(u), Some(g)) = (md.uid, md.gid) {
                match platform::lchown(&p, u, g) {
                    Ok(()) => owner_applied = true,
                    Err(e) => notes.push(format!("ownership not applied: {e}")),
                }
            }
        }
        if let (Some(mode), false) = (md.mode, is_link) {
            let mut m = mode;
            if !owner_applied && m & 0o6000 != 0 {
                m &= !0o6000;
                notes.push("setuid/setgid bits dropped (ownership not preserved)".into());
            }
            if caps.posix_mode || cfg!(windows) {
                if let Err(e) = platform::chmod(&p, m) {
                    notes.push(format!("mode not applied: {e}"));
                }
            }
        }
        // Sources without POSIX modes (FAT, exFAT): honour the DOS read-only bit.
        if let (None, Some(attrs), false) = (md.mode, md.dos_attributes, is_link) {
            if attrs & 0x01 != 0 && md.file_type == FileType::Regular {
                let cur = std::fs::symlink_metadata(&p).map_err(|e| crate::io_err(&p, e))?;
                #[cfg(unix)]
                let m = {
                    use std::os::unix::fs::PermissionsExt;
                    cur.permissions().mode() & 0o7777 & !0o222
                };
                #[cfg(not(unix))]
                let m = {
                    let _ = cur;
                    0o444
                };
                if let Err(e) = platform::chmod(&p, m) {
                    notes.push(format!("read-only attribute not applied: {e}"));
                }
            }
        }
        if md.mtime.is_some() || md.atime.is_some() {
            if let Err(e) = platform::set_times(&p, md.atime, md.mtime) {
                notes.push(format!("timestamps not applied: {e}"));
            }
        }
        // Birth time: only attempted where settable; its absence is reported
        // once at negotiation level, not per entry.
        if let (Some(b), false, true) = (md.btime, is_link, caps.btime) {
            if let Err(e) = platform::set_btime(&p, b) {
                notes.push(format!("birth time not applied: {e}"));
            }
        }
        Ok(notes)
    }

    fn set_xattr(&self, path: &VPath, x: &Xattr) -> Result<()> {
        let p = host_path(&self.root, path)?;
        platform::set_xattr(&p, &x.name, &x.value)
    }

    fn open_read(&self, path: &VPath) -> Result<Box<dyn std::io::Read + Send>> {
        let p = host_path(&self.root, path)?;
        Ok(Box::new(File::open(&p).map_err(|e| io_err(&p, e))?))
    }

    fn available_space(&self) -> Option<u64> {
        platform::available_space(&self.root)
    }

    fn read_xattrs(&self, path: &VPath) -> Result<Vec<Xattr>> {
        let p = host_path(&self.root, path)?;
        Ok(platform::list_xattrs(&p)?
            .into_iter()
            .map(|(name, value)| Xattr { name, value })
            .collect())
    }

    fn read_link(&self, path: &VPath) -> Result<Vec<u8>> {
        let p = host_path(&self.root, path)?;
        platform::link_target_bytes(&p).map_err(|e| io_err(&p, e))
    }

    fn remove_file(&self, path: &VPath) -> Result<()> {
        let p = host_path(&self.root, path)?;
        std::fs::remove_file(&p).map_err(|e| io_err(&p, e))
    }

    fn create_special(&self, path: &VPath, md: &Metadata) -> Result<()> {
        let parent = self.check_parent(path)?;
        let p = parent.join(platform::os_name(path.file_name().unwrap().as_bytes())?);
        match md.file_type {
            FileType::Fifo => platform::mkfifo(&p, md.mode.unwrap_or(0o644) & 0o777),
            _ => Err(FsError::Unsupported(format!(
                "{:?} nodes are not created (requires privileges, security-sensitive)",
                md.file_type
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast_src(d: &Path) -> (Vec<u8>, File) {
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let p = d.join("src.bin");
        std::fs::write(&p, &data).unwrap();
        (data, File::open(&p).unwrap())
    }

    /// Kernel copy into a sink, in two ranges, then commit. On Linux
    /// copy_file_range works within any local filesystem (the temporary
    /// directory); elsewhere it must report `Unsupported` (fallback).
    #[test]
    fn copy_range_from_copies_or_reports_unsupported() {
        let d = tempfile::tempdir().unwrap();
        let (data, src) = fast_src(d.path());
        let w = NativeWriter::new(d.path().join("out")).unwrap();
        let p = VPath::parse("/c.bin").unwrap();
        let mut s = w.create_file(&p, &WriteOptions::default()).unwrap();
        match s.copy_range_from(&src, 0, 1_000_000) {
            Ok(n) => {
                assert_eq!(n, 1_000_000);
                let mut off = n;
                while off < data.len() as u64 {
                    let k = s.copy_range_from(&src, off, 1 << 20).unwrap();
                    assert!(k > 0);
                    off += k;
                }
                // At the end of the source: 0.
                assert_eq!(s.copy_range_from(&src, off, 10).unwrap(), 0);
                let mut back = Vec::new();
                s.read_back(false).unwrap().read_to_end(&mut back).unwrap();
                assert!(back == data, "read-back differs from source");
                s.commit().unwrap();
                assert!(std::fs::read(d.path().join("out/c.bin")).unwrap() == data);
            }
            Err(e) => {
                if cfg!(target_os = "linux") {
                    panic!("copy_file_range failed: {e}");
                }
                assert_eq!(e.kind(), std::io::ErrorKind::Unsupported, "{e}");
            }
        }
    }

    /// A clone either reproduces the source exactly (Btrfs, XFS, APFS) or
    /// is refused with `Unsupported`, leaving a usable, empty sink.
    #[test]
    fn clone_from_clones_or_reports_unsupported() {
        let d = tempfile::tempdir().unwrap();
        let (data, src) = fast_src(d.path());
        let w = NativeWriter::new(d.path().join("out")).unwrap();
        let p = VPath::parse("/r.bin").unwrap();
        let mut s = w.create_file(&p, &WriteOptions::default()).unwrap();
        s.write_all(b"stale prefix").unwrap();
        // The plan saw a shorter file: the clone is cut back to that size.
        let want = data.len() - 1000;
        match s.clone_file_from(&src, want as u64) {
            Ok(how) => {
                eprintln!("cloned with {how}");
                s.commit().unwrap();
                assert!(std::fs::read(d.path().join("out/r.bin")).unwrap() == data[..want]);
            }
            Err(e) => {
                eprintln!("clone refused: {e}");
                assert_eq!(e.kind(), std::io::ErrorKind::Unsupported, "{e}");
                // The sink still works for the fallback copy.
                s.truncate_to(0).unwrap();
                s.write_all(b"fallback").unwrap();
                s.commit().unwrap();
                assert_eq!(
                    std::fs::read(d.path().join("out/r.bin")).unwrap(),
                    b"fallback"
                );
            }
        }
    }

    #[test]
    fn never_overwrites_and_commits_atomically() {
        let d = tempfile::tempdir().unwrap();
        let w = NativeWriter::new(d.path()).unwrap();
        let p = VPath::parse("/a.txt").unwrap();
        let mut s = w.create_file(&p, &WriteOptions::default()).unwrap();
        s.write_all(b"hello").unwrap();
        s.skip_hole(10).unwrap();
        assert!(
            !d.path().join("a.txt").exists(),
            "final name must not exist before commit"
        );
        s.commit().unwrap();
        assert_eq!(std::fs::metadata(d.path().join("a.txt")).unwrap().len(), 15);
        assert!(matches!(
            w.create_file(&p, &WriteOptions::default()),
            Err(FsError::AlreadyExists(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_parent() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("evil")).unwrap();
        let w = NativeWriter::new(d.path()).unwrap();
        let r = w.create_file(&VPath::parse("/evil/x").unwrap(), &WriteOptions::default());
        assert!(matches!(r, Err(FsError::InvalidPath(_))));
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn resume_reopens_part() {
        let d = tempfile::tempdir().unwrap();
        let w = NativeWriter::new(d.path()).unwrap();
        let p = VPath::parse("/big").unwrap();
        let mut s = w.create_file(&p, &WriteOptions::default()).unwrap();
        s.write_all(&[1u8; 100]).unwrap();
        s.checkpoint().unwrap();
        drop(s); // simulated crash: no commit, no abort
        let opts = WriteOptions {
            resume: true,
            ..Default::default()
        };
        let mut s = w.create_file(&p, &opts).unwrap();
        assert_eq!(s.existing_len(), 100);
        s.write_all(&[2u8; 5]).unwrap();
        s.commit().unwrap();
        let v = std::fs::read(d.path().join("big")).unwrap();
        assert_eq!(v.len(), 105);
        assert_eq!(v[104], 2);
    }
}
