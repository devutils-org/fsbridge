//! Transfer planning: walk the source and decide what to do with every entry
//! before anything is written.
//!
//! # Memory
//!
//! The plan does not keep one Rust structure per entry. Every entry is
//! encoded into a compact binary record (relative paths, varint metadata,
//! interned issues) appended to a [`RecordLog`]; the log stays in memory up
//! to [`TransferOptions::spill_threshold`] bytes and then moves to an
//! anonymous temporary file. What stays in memory per entry is 9 bytes
//! (record offset + action kind). [`PlanEntry`] values are decoded on demand
//! by [`Plan::entry`] / [`Plan::entries`].
//!
//! The walk itself is depth-first with a compact pending stack (name +
//! node per pending entry; metadata is read when the entry is visited) and
//! keeps the collision-key maps only for the directories on the current
//! path. Other structures kept for the whole plan: the set of visited
//! directory nodes (cycle detection), the first link of every multiply
//! linked inode (hard links), and the blocking reasons.

use crate::store::{bad, put_bytes, put_ivar, put_uvar, Dec, RecordLog};
use crate::{OnCollision, TransferOptions};
use fsbridge_core::{
    FileType, FilesystemReader, FilesystemWriter, FsError, FsName, Metadata, NodeId, ReaderExt,
    Timestamp, VPath, Xattr,
};
use fsbridge_metadata::{
    analyse_entry, is_blocking, names, negotiate, ApplyContext, Issue, Policy, Severity,
};
use serde::ser::{SerializeSeq, SerializeStruct};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Action {
    CreateDir,
    CopyFile,
    Symlink {
        target_hex: String,
    },
    /// Hard link to the destination of plan entry `of`.
    HardLink {
        of: usize,
    },
    Special,
    Skip {
        reason: String,
    },
    /// Source entry could not be read during planning.
    Error {
        code: String,
        message: String,
    },
}

/// One planned entry, decoded from the plan store.
#[derive(Debug, Clone, Serialize)]
pub struct PlanEntry {
    #[serde(serialize_with = "ser_vpath")]
    pub src: VPath,
    #[serde(skip)]
    pub node: NodeId,
    #[serde(serialize_with = "ser_vpath")]
    pub dest: VPath,
    #[serde(skip)]
    pub md: Metadata,
    #[serde(skip)]
    pub xattrs: Vec<Xattr>,
    #[serde(skip)]
    pub link_target: Option<Vec<u8>>,
    pub action: Action,
    pub issues: Vec<Issue>,
    pub renamed: bool,
}

fn ser_vpath<S: serde::Serializer>(p: &VPath, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&p.to_string())
}

/// Action kinds (first byte of the action encoding, kept in memory).
pub(crate) mod kind {
    pub const CREATE_DIR: u8 = 0;
    pub const COPY_FILE: u8 = 1;
    pub const SYMLINK: u8 = 2;
    pub const HARD_LINK: u8 = 3;
    pub const SPECIAL: u8 = 4;
    pub const SKIP: u8 = 5;
    pub const ERROR: u8 = 6;
}

/// Most distinct issues interned; further distinct issues are stored inline.
const MAX_INTERNED_ISSUES: usize = 1 << 16;

/// Record storage of a plan (shared by the plan, its clones and the report).
pub(crate) struct PlanStore {
    log: RecordLog,
    offsets: Vec<u64>,
    kinds: Vec<u8>,
    src_root: VPath,
    dest_root: VPath,
    issues: Vec<Issue>,
    /// file id -> index of its first link (regular files with nlink > 1).
    first_link: HashMap<u64, u32>,
}

/// The transfer plan. Entries are stored compactly (see the module docs);
/// cloning is cheap (shared storage).
#[derive(Clone)]
pub struct Plan {
    pub(crate) store: Arc<PlanStore>,
    /// Capability-level negotiation summary.
    pub negotiation: Vec<Issue>,
    /// Reasons the plan must not be executed (strict losses, collisions, space).
    pub blocking: Vec<String>,
    pub bytes_total: u64,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub hard_links: u64,
    pub skipped: u64,
    pub errors: u64,
    pub available_space: Option<u64>,
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plan")
            .field("entries", &self.len())
            .field("spilled", &self.spilled())
            .field("negotiation", &self.negotiation)
            .field("blocking", &self.blocking)
            .field("bytes_total", &self.bytes_total)
            .field("files", &self.files)
            .field("dirs", &self.dirs)
            .field("symlinks", &self.symlinks)
            .field("hard_links", &self.hard_links)
            .field("skipped", &self.skipped)
            .field("errors", &self.errors)
            .field("available_space", &self.available_space)
            .finish()
    }
}

fn store_err(e: std::io::Error) -> FsError {
    FsError::io("transfer plan store", e)
}

impl Plan {
    /// Number of planned entries.
    pub fn len(&self) -> usize {
        self.store.offsets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Decode entry `i` (in plan order).
    pub fn entry(&self, i: usize) -> Result<PlanEntry, FsError> {
        let off = *self
            .store
            .offsets
            .get(i)
            .ok_or_else(|| FsError::NotFound(format!("plan entry {i}")))?;
        let rec = self.store.log.get(off).map_err(store_err)?;
        self.store.decode(&rec).map_err(store_err)
    }

    /// All entries in plan order (pre-order walk, children sorted by name).
    pub fn entries(&self) -> PlanEntries<'_> {
        PlanEntries {
            plan: self,
            rd: self.store.log.reader(),
            failed: false,
        }
    }

    /// Whether the plan records were moved to a temporary file.
    pub fn spilled(&self) -> bool {
        self.store.log.spilled()
    }

    /// Approximate heap memory held by the plan storage (records kept in
    /// memory, per-entry index, interned issues, hard-link map).
    pub fn memory_bytes(&self) -> usize {
        let s = &self.store;
        s.log.memory_bytes()
            + s.offsets.capacity() * 8
            + s.kinds.capacity()
            + s.first_link.capacity() * 16
            + s.issues.capacity() * std::mem::size_of::<Issue>()
    }

    pub(crate) fn kind(&self, i: usize) -> u8 {
        self.store.kinds[i]
    }

    /// Index of the first planned link of a multiply linked regular file.
    pub(crate) fn first_link(&self, file_id: u64) -> Option<usize> {
        self.store.first_link.get(&file_id).map(|&i| i as usize)
    }
}

/// Iterator over decoded plan entries.
pub struct PlanEntries<'a> {
    plan: &'a Plan,
    rd: crate::store::SeqReader<'a>,
    failed: bool,
}

impl Iterator for PlanEntries<'_> {
    type Item = Result<PlanEntry, FsError>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let r = match self.rd.next_record() {
            Ok(None) => return None,
            Ok(Some((_, rec))) => self.plan.store.decode(rec),
            Err(e) => Err(e),
        };
        if r.is_err() {
            self.failed = true;
        }
        Some(r.map_err(store_err))
    }
}

/// Serializes `entries` as a JSON array without materializing it.
struct EntriesSer<'a>(&'a Plan);

impl Serialize for EntriesSer<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.0.len()))?;
        for e in self.0.entries() {
            let e = e.map_err(serde::ser::Error::custom)?;
            seq.serialize_element(&e)?;
        }
        seq.end()
    }
}

impl Serialize for Plan {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Plan", 11)?;
        st.serialize_field("entries", &EntriesSer(self))?;
        st.serialize_field("negotiation", &self.negotiation)?;
        st.serialize_field("blocking", &self.blocking)?;
        st.serialize_field("bytes_total", &self.bytes_total)?;
        st.serialize_field("files", &self.files)?;
        st.serialize_field("dirs", &self.dirs)?;
        st.serialize_field("symlinks", &self.symlinks)?;
        st.serialize_field("hard_links", &self.hard_links)?;
        st.serialize_field("skipped", &self.skipped)?;
        st.serialize_field("errors", &self.errors)?;
        st.serialize_field("available_space", &self.available_space)?;
        st.end()
    }
}

// ---- record encoding ------------------------------------------------------

const F_RENAMED: u8 = 1;
const F_DEST_SAME: u8 = 2;
const F_LINK: u8 = 4;
const F_XATTRS: u8 = 8;

fn ft_code(t: FileType) -> u8 {
    match t {
        FileType::Regular => 0,
        FileType::Directory => 1,
        FileType::Symlink => 2,
        FileType::BlockDevice => 3,
        FileType::CharDevice => 4,
        FileType::Fifo => 5,
        FileType::Socket => 6,
        FileType::Unknown => 7,
    }
}

fn ft_decode(c: u8) -> std::io::Result<FileType> {
    Ok(match c {
        0 => FileType::Regular,
        1 => FileType::Directory,
        2 => FileType::Symlink,
        3 => FileType::BlockDevice,
        4 => FileType::CharDevice,
        5 => FileType::Fifo,
        6 => FileType::Socket,
        7 => FileType::Unknown,
        _ => return Err(bad("invalid file type")),
    })
}

fn sev_code(s: Severity) -> u8 {
    match s {
        Severity::Info => 0,
        Severity::Transformed => 1,
        Severity::Loss => 2,
    }
}

fn sev_decode(c: u8) -> std::io::Result<Severity> {
    Ok(match c {
        0 => Severity::Info,
        1 => Severity::Transformed,
        2 => Severity::Loss,
        _ => return Err(bad("invalid severity")),
    })
}

fn put_rel(out: &mut Vec<u8>, comps: &[FsName]) {
    let len: usize = comps.iter().map(|c| c.as_bytes().len() + 1).sum();
    put_uvar(out, len.saturating_sub(1) as u64);
    for (i, c) in comps.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(c.as_bytes());
    }
}

fn rel_path(root: &VPath, rel: &[u8]) -> std::io::Result<VPath> {
    let mut comps = root.components().to_vec();
    if !rel.is_empty() {
        for c in rel.split(|&b| b == b'/') {
            comps.push(FsName::new(c).ok_or_else(|| bad("invalid path component"))?);
        }
    }
    Ok(VPath::from_components(comps))
}

fn put_ts(out: &mut Vec<u8>, t: Timestamp) {
    put_ivar(out, t.secs);
    put_uvar(out, u64::from(t.nanos));
}

fn get_ts(d: &mut Dec) -> std::io::Result<Timestamp> {
    let secs = d.ivar()?;
    let nanos = d.u32var()?;
    if nanos > 999_999_999 {
        return Err(bad("invalid nanoseconds"));
    }
    Ok(Timestamp { secs, nanos })
}

pub(crate) fn put_md(out: &mut Vec<u8>, md: &Metadata) {
    out.push(ft_code(md.file_type));
    let flags: u16 = [
        md.mode.is_some(),
        md.uid.is_some(),
        md.gid.is_some(),
        md.mtime.is_some(),
        md.atime.is_some(),
        md.ctime.is_some(),
        md.btime.is_some(),
        md.nlink.is_some(),
        md.file_id.is_some(),
        md.rdev.is_some(),
        md.dos_attributes.is_some(),
        md.allocated.is_some(),
    ]
    .iter()
    .enumerate()
    .fold(0, |a, (i, &p)| a | (u16::from(p) << i));
    put_uvar(out, u64::from(flags));
    put_uvar(out, md.size);
    for v in [md.mode, md.uid, md.gid].into_iter().flatten() {
        put_uvar(out, u64::from(v));
    }
    for t in [md.mtime, md.atime, md.ctime, md.btime]
        .into_iter()
        .flatten()
    {
        put_ts(out, t);
    }
    if let Some(v) = md.nlink {
        put_uvar(out, u64::from(v));
    }
    for v in [md.file_id, md.rdev].into_iter().flatten() {
        put_uvar(out, v);
    }
    if let Some(v) = md.dos_attributes {
        put_uvar(out, u64::from(v));
    }
    if let Some(v) = md.allocated {
        put_uvar(out, v);
    }
}

pub(crate) fn get_md(d: &mut Dec) -> std::io::Result<Metadata> {
    let ft = ft_decode(d.u8()?)?;
    let flags = d.uvar()?;
    if flags >> 12 != 0 {
        return Err(bad("invalid metadata flags"));
    }
    let has = |i: u32| flags & (1 << i) != 0;
    let mut md = Metadata::new(ft, d.uvar()?);
    md.mode = if has(0) { Some(d.u32var()?) } else { None };
    md.uid = if has(1) { Some(d.u32var()?) } else { None };
    md.gid = if has(2) { Some(d.u32var()?) } else { None };
    md.mtime = if has(3) { Some(get_ts(d)?) } else { None };
    md.atime = if has(4) { Some(get_ts(d)?) } else { None };
    md.ctime = if has(5) { Some(get_ts(d)?) } else { None };
    md.btime = if has(6) { Some(get_ts(d)?) } else { None };
    md.nlink = if has(7) { Some(d.u32var()?) } else { None };
    md.file_id = if has(8) { Some(d.uvar()?) } else { None };
    md.rdev = if has(9) { Some(d.uvar()?) } else { None };
    md.dos_attributes = if has(10) { Some(d.u32var()?) } else { None };
    md.allocated = if has(11) { Some(d.uvar()?) } else { None };
    Ok(md)
}

/// Planning-time state of the store (issue interning).
struct Builder {
    store: PlanStore,
    intern: HashMap<(String, u8, String), u32>,
    buf: Vec<u8>,
}

impl Builder {
    fn push(&mut self, e: &PlanEntry) -> Result<usize, FsError> {
        let idx = self.store.offsets.len();
        if idx >= u32::MAX as usize {
            return Err(FsError::Unsupported(
                "transfers of more than 4294967294 entries are not supported".into(),
            ));
        }
        let b = &mut self.buf;
        b.clear();
        let src_rel = e
            .src
            .components()
            .get(self.store.src_root.depth()..)
            .ok_or_else(|| FsError::corrupt("plan: source path outside the source root"))?;
        let dest_rel = e
            .dest
            .components()
            .get(self.store.dest_root.depth()..)
            .ok_or_else(|| FsError::corrupt("plan: destination path outside the root"))?;
        let mut flags = 0u8;
        if e.renamed {
            flags |= F_RENAMED;
        }
        if src_rel == dest_rel {
            flags |= F_DEST_SAME;
        }
        if e.link_target.is_some() {
            flags |= F_LINK;
        }
        if !e.xattrs.is_empty() {
            flags |= F_XATTRS;
        }
        b.push(flags);
        put_rel(b, src_rel);
        if src_rel != dest_rel {
            put_rel(b, dest_rel);
        }
        put_uvar(b, e.node);
        put_md(b, &e.md);
        if !e.xattrs.is_empty() {
            put_uvar(b, e.xattrs.len() as u64);
            for x in &e.xattrs {
                put_bytes(b, x.name.as_bytes());
                put_bytes(b, &x.value);
            }
        }
        if let Some(t) = &e.link_target {
            put_bytes(b, t);
        }
        let k = match &e.action {
            Action::CreateDir => kind::CREATE_DIR,
            Action::CopyFile => kind::COPY_FILE,
            Action::Symlink { .. } => kind::SYMLINK,
            Action::HardLink { .. } => kind::HARD_LINK,
            Action::Special => kind::SPECIAL,
            Action::Skip { .. } => kind::SKIP,
            Action::Error { .. } => kind::ERROR,
        };
        b.push(k);
        match &e.action {
            Action::HardLink { of } => put_uvar(b, *of as u64),
            Action::Skip { reason } => put_bytes(b, reason.as_bytes()),
            Action::Error { code, message } => {
                put_bytes(b, code.as_bytes());
                put_bytes(b, message.as_bytes());
            }
            Action::Symlink { .. } if e.link_target.is_none() => {
                return Err(FsError::corrupt("plan: symlink without target"))
            }
            _ => {}
        }
        put_uvar(b, e.issues.len() as u64);
        for i in &e.issues {
            let key = (i.field.clone(), sev_code(i.severity), i.detail.clone());
            let id = match self.intern.get(&key) {
                Some(&id) => Some(id),
                None if self.store.issues.len() < MAX_INTERNED_ISSUES => {
                    let id = self.store.issues.len() as u32;
                    self.store.issues.push(i.clone());
                    self.intern.insert(key, id);
                    Some(id)
                }
                None => None,
            };
            match id {
                Some(id) => put_uvar(b, u64::from(id) + 1),
                None => {
                    put_uvar(b, 0);
                    put_bytes(b, i.field.as_bytes());
                    b.push(sev_code(i.severity));
                    put_bytes(b, i.detail.as_bytes());
                }
            }
        }
        let off = self.store.log.append(b).map_err(store_err)?;
        self.store.offsets.push(off);
        self.store.kinds.push(k);
        Ok(idx)
    }
}

impl PlanStore {
    fn decode(&self, rec: &[u8]) -> std::io::Result<PlanEntry> {
        let mut d = Dec::new(rec);
        let flags = d.u8()?;
        if flags & !(F_RENAMED | F_DEST_SAME | F_LINK | F_XATTRS) != 0 {
            return Err(bad("invalid entry flags"));
        }
        let src_rel = d.bytes()?;
        let src = rel_path(&self.src_root, src_rel)?;
        let dest = if flags & F_DEST_SAME != 0 {
            rel_path(&self.dest_root, src_rel)?
        } else {
            rel_path(&self.dest_root, d.bytes()?)?
        };
        let node = d.uvar()?;
        let md = get_md(&mut d)?;
        let mut xattrs = Vec::new();
        if flags & F_XATTRS != 0 {
            let n = d.uvar()?;
            for _ in 0..n {
                let name = String::from_utf8(d.bytes()?.to_vec())
                    .map_err(|_| bad("invalid xattr name"))?;
                let value = d.bytes()?.to_vec();
                xattrs.push(Xattr { name, value });
            }
        }
        let link_target = if flags & F_LINK != 0 {
            Some(d.bytes()?.to_vec())
        } else {
            None
        };
        let action = match d.u8()? {
            kind::CREATE_DIR => Action::CreateDir,
            kind::COPY_FILE => Action::CopyFile,
            kind::SYMLINK => Action::Symlink {
                target_hex: fsbridge_metadata::sidecar::hex(
                    link_target
                        .as_deref()
                        .ok_or_else(|| bad("symlink without target"))?,
                ),
            },
            kind::HARD_LINK => {
                let of = usize::try_from(d.uvar()?).map_err(|_| bad("invalid link index"))?;
                if of >= self.offsets.len() {
                    return Err(bad("invalid link index"));
                }
                Action::HardLink { of }
            }
            kind::SPECIAL => Action::Special,
            kind::SKIP => Action::Skip {
                reason: d.string()?,
            },
            kind::ERROR => Action::Error {
                code: d.string()?,
                message: d.string()?,
            },
            _ => return Err(bad("invalid action")),
        };
        let n = d.uvar()?;
        let mut issues = Vec::new();
        for _ in 0..n {
            match d.uvar()? {
                0 => {
                    let field = d.string()?;
                    let severity = sev_decode(d.u8()?)?;
                    let detail = d.string()?;
                    issues.push(Issue {
                        field,
                        severity,
                        detail,
                    });
                }
                id => issues.push(
                    usize::try_from(id - 1)
                        .ok()
                        .and_then(|i| self.issues.get(i))
                        .ok_or_else(|| bad("invalid issue id"))?
                        .clone(),
                ),
            }
        }
        d.done()?;
        Ok(PlanEntry {
            src,
            node,
            dest,
            md,
            xattrs,
            link_target,
            action,
            issues,
            renamed: flags & F_RENAMED != 0,
        })
    }
}

/// Default directory for spill files: `<state dir>/spill`.
pub(crate) fn spill_dir(opts: &TransferOptions) -> std::path::PathBuf {
    opts.spill_dir
        .clone()
        .unwrap_or_else(|| crate::journal::state_dir().join("spill"))
}

// ---- planning ---------------------------------------------------------------

const MAX_DEPTH: usize = 4096;

/// A directory on the current walk path.
struct Frame {
    /// Collision key -> name already used in this directory.
    keys: HashMap<Vec<u8>, FsName>,
}

/// Build the plan. `src_root` is resolved in `reader`; `dest_root` is the
/// path (in the writer) that the source root maps to.
pub fn build_plan(
    reader: &dyn FilesystemReader,
    src_root: &VPath,
    writer: &dyn FilesystemWriter,
    dest_root: &VPath,
    opts: &TransferOptions,
    resume_done: &HashSet<String>,
) -> Result<Plan, FsError> {
    let src_caps = reader.capabilities();
    let dst_caps = writer.capabilities();
    let ctx = ApplyContext::current();
    let negotiation = negotiate(&src_caps, &dst_caps);
    let mut b = Builder {
        store: PlanStore {
            log: RecordLog::new(opts.spill_threshold, spill_dir(opts)),
            offsets: Vec::new(),
            kinds: Vec::new(),
            src_root: src_root.clone(),
            dest_root: dest_root.clone(),
            issues: Vec::new(),
            first_link: HashMap::new(),
        },
        intern: HashMap::new(),
        buf: Vec::new(),
    };
    let mut blocking = Vec::new();
    let (mut bytes_total, mut files, mut dirs, mut symlinks, mut hard_links) = (0, 0, 0, 0, 0);
    let (mut skipped, mut errors, mut resumed) = (0u64, 0u64, 0u64);
    let available_space = writer.available_space();
    let root_node = reader.resolve(src_root, false)?;
    let mut root_md = Some(reader.metadata(root_node)?);
    let mut visited_dirs: HashSet<NodeId> = HashSet::new();

    // Directories on the current path (frames[d] = directory at depth d) and
    // the source / destination components of the deepest one.
    let mut frames: Vec<Frame> = Vec::new();
    let mut src_comps: Vec<FsName> = src_root.components().to_vec();
    let mut dest_comps: Vec<FsName> = dest_root.components().to_vec();
    let (src_base, dest_base) = (src_root.depth(), dest_root.depth());
    // Pending entries: (name, node, depth); the root has no name.
    let mut stack: Vec<(Option<FsName>, NodeId, usize)> = vec![(None, root_node, 0)];

    let mut push = |b: &mut Builder, e: &PlanEntry| -> Result<usize, FsError> {
        if !resume_done.is_empty() && resume_done.contains(&crate::journal::key(&e.dest)) {
            resumed = resumed.saturating_add(e.md.size);
        }
        b.push(e)
    };

    while let Some((name, node, depth)) = stack.pop() {
        frames.truncate(depth);
        let (src, dest, md) = match &name {
            None => (
                src_root.clone(),
                dest_root.clone(),
                root_md
                    .take()
                    .ok_or_else(|| FsError::corrupt("plan: root visited twice"))?,
            ),
            Some(n) => {
                src_comps.truncate(src_base + depth - 1);
                dest_comps.truncate(dest_base + depth - 1);
                let mut s = src_comps.clone();
                s.push(n.clone());
                let mut d = dest_comps.clone();
                d.push(n.clone());
                let (s, d) = (VPath::from_components(s), VPath::from_components(d));
                match reader.metadata(node) {
                    Ok(md) => (s, d, md),
                    Err(e) => {
                        push(
                            &mut b,
                            &err_entry(s, node, d, Metadata::new(FileType::Unknown, 0), &e),
                        )?;
                        errors += 1;
                        continue;
                    }
                }
            }
        };
        let idx = b.store.offsets.len();
        let xattrs = match reader.xattrs(node) {
            Ok(x) => x,
            Err(e) => {
                push(&mut b, &err_entry(src, node, dest, md, &e))?;
                errors += 1;
                continue;
            }
        };
        let mut link_target = None;
        let mut extra_link = false;
        let action = match md.file_type {
            FileType::Directory => {
                if !visited_dirs.insert(node) {
                    Action::Error {
                        code: "corrupt".into(),
                        message: "directory cycle detected".into(),
                    }
                } else if depth >= MAX_DEPTH {
                    Action::Error {
                        code: "corrupt".into(),
                        message: "directory nesting too deep".into(),
                    }
                } else {
                    Action::CreateDir
                }
            }
            FileType::Regular => {
                if md.nlink.unwrap_or(1) > 1 {
                    if let Some(fid) = md.file_id {
                        if let Some(&first) = b.store.first_link.get(&fid) {
                            extra_link = true;
                            if dst_caps.hard_links.is_available() {
                                Action::HardLink { of: first as usize }
                            } else {
                                Action::CopyFile
                            }
                        } else {
                            b.store.first_link.insert(fid, idx as u32);
                            Action::CopyFile
                        }
                    } else {
                        Action::CopyFile
                    }
                } else {
                    Action::CopyFile
                }
            }
            FileType::Symlink => match reader.read_link(node) {
                Ok(t) => {
                    let a = if dst_caps.symlinks.is_available() {
                        Action::Symlink {
                            target_hex: String::new(), // derived from link_target
                        }
                    } else {
                        Action::Skip {
                            reason: "symlinks not supported by destination".into(),
                        }
                    };
                    link_target = Some(t);
                    a
                }
                Err(e) => Action::Error {
                    code: e.code().into(),
                    message: e.to_string(),
                },
            },
            FileType::Fifo => Action::Special,
            _ => Action::Skip {
                reason: format!("{:?} is not transferred", md.file_type),
            },
        };
        let mut issues = analyse_entry(
            &md,
            &xattrs,
            extra_link,
            &dst_caps,
            &ctx,
            opts.preserve_owner,
        );
        let mut entry_dest = dest.clone();
        let mut action = action;
        let mut renamed = false;
        // Name translation + collisions (not for the transfer root itself).
        if let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) {
            let mut new_name = name.clone();
            let problems = names::validate(name, &dst_caps.names);
            if !problems.is_empty() {
                match names::translate(name, &dst_caps.names) {
                    Some(t) => {
                        issues.push(Issue {
                            field: "name".into(),
                            severity: Severity::Transformed,
                            detail: format!(
                                "{:?} -> {:?} ({})",
                                name.to_string_lossy(),
                                t.to_string_lossy(),
                                problems
                                    .iter()
                                    .map(|p| p.to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        });
                        new_name = t;
                        renamed = true;
                    }
                    None => issues.push(Issue {
                        field: "name".into(),
                        severity: Severity::Loss,
                        detail: "name cannot be represented".into(),
                    }),
                }
            }
            // The root's parent is outside the transfer: a fresh key set.
            let mut root_keys = HashMap::new();
            let keys = match depth {
                0 => &mut root_keys,
                d => {
                    &mut frames
                        .get_mut(d - 1)
                        .ok_or_else(|| FsError::corrupt("plan: missing parent frame"))?
                        .keys
                }
            };
            let mut key = names::collision_key(&new_name, &dst_caps.names);
            if let Some(other) = keys.get(&key) {
                let msg = format!(
                    "{:?} collides with {:?} at destination",
                    new_name.to_string_lossy(),
                    other.to_string_lossy()
                );
                match opts.on_collision {
                    OnCollision::Fail => {
                        blocking.push(format!("{src}: {msg}"));
                        issues.push(Issue {
                            field: "name".into(),
                            severity: Severity::Loss,
                            detail: msg,
                        });
                    }
                    OnCollision::Skip => {
                        action = Action::Skip {
                            reason: msg.clone(),
                        };
                        issues.push(Issue {
                            field: "name".into(),
                            severity: Severity::Loss,
                            detail: msg,
                        });
                    }
                    OnCollision::Rename => {
                        let mut n = 1;
                        loop {
                            let cand = names::dedupe(&new_name, n);
                            let k = names::collision_key(&cand, &dst_caps.names);
                            if !keys.contains_key(&k) {
                                issues.push(Issue {
                                    field: "name".into(),
                                    severity: Severity::Transformed,
                                    detail: format!(
                                        "{msg}; renamed to {:?}",
                                        cand.to_string_lossy()
                                    ),
                                });
                                new_name = cand;
                                key = k;
                                renamed = true;
                                break;
                            }
                            n += 1;
                        }
                    }
                }
            }
            keys.insert(key, new_name.clone());
            entry_dest = parent.join(&new_name);
        }
        // Existing destination entries: never overwritten.
        if !matches!(action, Action::Skip { .. } | Action::Error { .. }) {
            if let Some(existing) = writer.exists(&entry_dest)? {
                let ok = match md.file_type {
                    FileType::Directory => existing.is_dir(),
                    _ => resume_done.contains(&crate::journal::key(&entry_dest)),
                };
                if !ok && !resume_done.contains(&crate::journal::key(&entry_dest)) {
                    let msg = format!("{entry_dest} already exists at destination");
                    match opts.on_collision {
                        OnCollision::Fail => blocking.push(format!("{src}: {msg}")),
                        OnCollision::Skip | OnCollision::Rename => {
                            action = Action::Skip {
                                reason: msg.clone(),
                            }
                        }
                    }
                    issues.push(Issue {
                        field: "name".into(),
                        severity: Severity::Loss,
                        detail: msg,
                    });
                }
            }
        }
        if opts.policy == Policy::Strict {
            for i in &issues {
                if is_blocking(Policy::Strict, i) {
                    blocking.push(format!("{src}: [{}] {}", i.field, i.detail));
                }
            }
        }
        // List the directory before recording it: a listing failure turns
        // the entry into an error.
        let mut children = Vec::new();
        if matches!(action, Action::CreateDir) {
            match reader.read_dir(node) {
                Ok(c) => children = c,
                Err(e) => {
                    action = Action::Error {
                        code: e.code().into(),
                        message: format!("cannot list directory: {e}"),
                    };
                }
            }
        }
        match &action {
            Action::CreateDir => dirs += 1,
            Action::CopyFile => {
                files += 1;
                bytes_total += md.size;
            }
            Action::Symlink { .. } => symlinks += 1,
            Action::HardLink { .. } => hard_links += 1,
            Action::Skip { .. } => skipped += 1,
            Action::Error { .. } => errors += 1,
            Action::Special => {}
        }
        let descend = matches!(action, Action::CreateDir);
        let e = PlanEntry {
            src,
            node,
            dest: entry_dest,
            md,
            xattrs,
            link_target,
            action,
            issues,
            renamed,
        };
        push(&mut b, &e)?;
        if descend {
            // This directory becomes the deepest frame.
            if depth > 0 {
                if let (Some(s), Some(d)) = (e.src.file_name(), e.dest.file_name()) {
                    src_comps.push(s.clone());
                    dest_comps.push(d.clone());
                }
            } else {
                dest_comps = e.dest.components().to_vec();
            }
            frames.push(Frame {
                keys: HashMap::new(),
            });
            children.sort_by(|a, b| b.name.cmp(&a.name)); // reversed: stack pops in order
            stack.extend(
                children
                    .into_iter()
                    .map(|c| (Some(c.name), c.node, depth + 1)),
            );
        }
    }
    drop(push);
    if !opts.no_space_check {
        if let Some(avail) = available_space {
            let need = bytes_total.saturating_sub(resumed);
            if need > avail {
                blocking.push(format!(
                    "insufficient space: need {need} bytes, {avail} available"
                ));
            }
        }
    }
    let mut store = b.store;
    store.offsets.shrink_to_fit();
    store.kinds.shrink_to_fit();
    store.first_link.shrink_to_fit();
    Ok(Plan {
        store: Arc::new(store),
        negotiation,
        blocking,
        bytes_total,
        files,
        dirs,
        symlinks,
        hard_links,
        skipped,
        errors,
        available_space,
    })
}

fn err_entry(src: VPath, node: NodeId, dest: VPath, md: Metadata, e: &FsError) -> PlanEntry {
    PlanEntry {
        src,
        node,
        dest,
        md,
        xattrs: vec![],
        link_target: None,
        action: Action::Error {
            code: e.code().into(),
            message: e.to_string(),
        },
        issues: vec![],
        renamed: false,
    }
}
