//! Reference manifests computed with plain `std::fs` (independent of
//! FSBridge's own readers) and their comparison.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub kind: String,
    pub size: u64,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime: Option<(i64, u32)>,
    pub blake3: Option<String>,
    pub link_target: Option<String>,
    pub xattrs: BTreeMap<String, String>,
    /// Hard-link group: the lexicographically first path sharing the inode.
    pub link_group: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Manifest {
    /// Key: path relative to root, `/`-joined; non-UTF-8 bytes as `\xNN`.
    pub entries: BTreeMap<String, Entry>,
}

pub fn path_key(rel: &[u8]) -> String {
    let mut s = String::new();
    for chunk in rel.utf8_chunks() {
        s.push_str(chunk.valid());
        for b in chunk.invalid() {
            s.push_str(&format!("\\x{b:02X}"));
        }
    }
    s
}

#[cfg(unix)]
fn os_bytes(p: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    p.as_bytes().to_vec()
}
#[cfg(not(unix))]
fn os_bytes(p: &std::ffi::OsStr) -> Vec<u8> {
    p.to_string_lossy().into_owned().into_bytes()
}

/// Build a manifest of a host directory, skipping FSBridge sidecar data.
pub fn of_dir(root: &Path) -> std::io::Result<Manifest> {
    let mut m = Manifest::default();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut inodes: HashMap<(u64, u64), Vec<String>> = HashMap::new();
    let mut stack = vec![(root.to_path_buf(), Vec::<u8>::new())];
    while let Some((dir, rel)) = stack.pop() {
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let name = os_bytes(&e.file_name());
            if rel.is_empty() && name == b".fsbridge" {
                continue;
            }
            let mut r = rel.clone();
            if !r.is_empty() {
                r.push(b'/');
            }
            r.extend_from_slice(&name);
            let key = path_key(&r);
            let md = std::fs::symlink_metadata(e.path())?;
            let ft = md.file_type();
            let kind = if ft.is_symlink() {
                "symlink"
            } else if ft.is_dir() {
                "dir"
            } else if ft.is_file() {
                "file"
            } else {
                "special"
            };
            let blake3 = if ft.is_file() {
                let mut h = blake3::Hasher::new();
                h.update_reader(std::fs::File::open(e.path())?)?;
                Some(h.finalize().to_hex().to_string())
            } else {
                None
            };
            let link_target = if ft.is_symlink() {
                Some(path_key(&os_bytes(
                    std::fs::read_link(e.path())?.as_os_str(),
                )))
            } else {
                None
            };
            #[allow(unused_mut)]
            let mut ent = Entry {
                kind: kind.into(),
                size: if ft.is_dir() { 0 } else { md.len() },
                mode: None,
                uid: None,
                gid: None,
                mtime: None,
                blake3,
                link_target,
                xattrs: BTreeMap::new(),
                link_group: None,
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ent.mode = Some(md.mode() & 0o7777);
                ent.uid = Some(md.uid());
                ent.gid = Some(md.gid());
                ent.mtime = Some((md.mtime(), md.mtime_nsec() as u32));
                if ft.is_file() && md.nlink() > 1 {
                    inodes
                        .entry((md.dev(), md.ino()))
                        .or_default()
                        .push(key.clone());
                }
                ent.xattrs = list_xattrs(&e.path());
            }
            m.entries.insert(key, ent);
            if ft.is_dir() {
                stack.push((e.path(), r));
            }
        }
    }
    for (_, mut paths) in inodes {
        paths.sort();
        let first = paths[0].clone();
        for p in paths {
            if let Some(e) = m.entries.get_mut(&p) {
                e.link_group = Some(first.clone());
            }
        }
    }
    Ok(m)
}

#[cfg(target_os = "linux")]
fn list_xattrs(p: &Path) -> BTreeMap<String, String> {
    use std::os::unix::ffi::OsStrExt;
    let mut out = BTreeMap::new();
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let mut names = vec![0u8; 65536];
    // SAFETY: buffer of given size, valid path.
    let n = unsafe { libc::llistxattr(c.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    if n <= 0 {
        return out;
    }
    for name in names[..n as usize]
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
    {
        let s = String::from_utf8_lossy(name).into_owned();
        if !s.starts_with("user.") {
            continue; // security.selinux etc. are host-specific
        }
        let cn = std::ffi::CString::new(name).unwrap();
        let mut v = vec![0u8; 65536];
        // SAFETY: buffer of given size.
        let k = unsafe { libc::lgetxattr(c.as_ptr(), cn.as_ptr(), v.as_mut_ptr().cast(), v.len()) };
        if k >= 0 {
            out.insert(
                s,
                v[..k as usize].iter().map(|b| format!("{b:02x}")).collect(),
            );
        }
    }
    out
}
#[cfg(all(unix, not(target_os = "linux")))]
fn list_xattrs(_p: &Path) -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// What to compare.
#[derive(Debug, Clone)]
pub struct CompareOptions {
    pub mode: bool,
    pub owner: bool,
    /// mtime granularity in ns (0 = do not compare).
    pub mtime_granularity_ns: u64,
    pub xattrs: bool,
    pub hard_links: bool,
    /// Ignore directory mtimes (they change when the tree is populated).
    pub dir_mtime: bool,
    /// Paths (prefixes) to ignore on both sides.
    pub ignore: Vec<String>,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            mode: true,
            owner: false,
            mtime_granularity_ns: 1,
            xattrs: true,
            hard_links: true,
            dir_mtime: true,
            ignore: vec![],
        }
    }
}

fn trunc(t: (i64, u32), g: u64) -> i128 {
    let total = t.0 as i128 * 1_000_000_000 + t.1 as i128;
    total.div_euclid(g as i128) * g as i128
}

/// Differences between an expected and an actual manifest (empty = identical).
pub fn compare(expected: &Manifest, actual: &Manifest, o: &CompareOptions) -> Vec<String> {
    let ignored = |k: &str| {
        o.ignore
            .iter()
            .any(|p| k == p || k.starts_with(&format!("{p}/")))
    };
    let mut diffs = Vec::new();
    for (k, e) in &expected.entries {
        if ignored(k) {
            continue;
        }
        let Some(a) = actual.entries.get(k) else {
            diffs.push(format!("missing: {k}"));
            continue;
        };
        if e.kind != a.kind {
            diffs.push(format!("{k}: kind {} != {}", e.kind, a.kind));
            continue;
        }
        if e.kind != "dir" && e.size != a.size {
            diffs.push(format!("{k}: size {} != {}", e.size, a.size));
        }
        if e.blake3 != a.blake3 {
            diffs.push(format!("{k}: content hash differs"));
        }
        if e.link_target != a.link_target {
            diffs.push(format!(
                "{k}: link target {:?} != {:?}",
                e.link_target, a.link_target
            ));
        }
        if o.mode && e.kind != "symlink" && e.mode != a.mode {
            diffs.push(format!(
                "{k}: mode {:?} != {:?}",
                e.mode.map(|m| format!("{m:o}")),
                a.mode.map(|m| format!("{m:o}"))
            ));
        }
        if o.owner && (e.uid != a.uid || e.gid != a.gid) {
            diffs.push(format!(
                "{k}: owner {:?}:{:?} != {:?}:{:?}",
                e.uid, e.gid, a.uid, a.gid
            ));
        }
        if o.mtime_granularity_ns > 0 && (o.dir_mtime || e.kind != "dir") {
            if let (Some(x), Some(y)) = (e.mtime, a.mtime) {
                if trunc(x, o.mtime_granularity_ns) != trunc(y, o.mtime_granularity_ns) {
                    diffs.push(format!("{k}: mtime {x:?} != {y:?}"));
                }
            }
        }
        if o.xattrs && e.xattrs != a.xattrs {
            diffs.push(format!(
                "{k}: xattrs {:?} != {:?}",
                e.xattrs.keys(),
                a.xattrs.keys()
            ));
        }
        if o.hard_links && e.link_group != a.link_group {
            diffs.push(format!(
                "{k}: hard-link group {:?} != {:?}",
                e.link_group, a.link_group
            ));
        }
    }
    for k in actual.entries.keys() {
        if !ignored(k) && !expected.entries.contains_key(k) {
            diffs.push(format!("unexpected: {k}"));
        }
    }
    diffs
}
