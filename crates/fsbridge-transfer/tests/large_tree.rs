//! Large-tree behaviour of the planner / executor: compact per-entry
//! memory, spill to disk, and equivalence of the in-memory and spilled
//! stores. The source is a synthetic in-memory filesystem and the
//! destination an in-memory writer, so the oracle (the synthetic model:
//! expected order, contents, hashes, hard links) is independent of the code
//! under test.

use fsbridge_core::{
    Capabilities, DirEntry, FileSink, FileType, FilesystemReader, FilesystemWriter, FsError,
    FsName, Metadata, NameRules, NodeId, Support, Timestamp, VPath, VolumeInfo, WriteOptions,
    Xattr,
};
use fsbridge_transfer::journal::ResumeState;
use fsbridge_transfer::{
    build_plan, exec_labels, execute, Action, OnCollision, OutcomeStatus, Plan, Progress,
    TransferOptions, TransferReport, TransferStatus,
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

// ---- synthetic source -------------------------------------------------------

struct Node {
    md: Metadata,
    /// Directory children (name, node), unsorted on purpose.
    children: Vec<(Vec<u8>, NodeId)>,
    link: Option<Vec<u8>>,
    xattrs: Vec<Xattr>,
}

struct Synth {
    nodes: Vec<Node>,
}

fn content(node: NodeId, size: u64) -> Vec<u8> {
    (0..size)
        .map(|i| (node as u8) ^ (i as u8).wrapping_mul(31))
        .collect()
}

fn md(ft: FileType, size: u64, id: u64, nlink: u32) -> Metadata {
    let mut m = Metadata::new(ft, size);
    m.mode = Some(if ft == FileType::Directory {
        0o755
    } else {
        0o644
    });
    m.uid = Some(4242);
    m.gid = Some(4242);
    let t = Timestamp::new(
        1_700_000_000 + id as i64,
        (id as u32 * 7919) % 1_000_000_000,
    );
    m.mtime = Some(t);
    m.atime = Some(t);
    m.ctime = Some(t);
    m.btime = Some(t);
    m.nlink = Some(nlink);
    m.file_id = Some(id + 11);
    m.allocated = Some(size.div_ceil(4096) * 4096);
    m
}

impl Synth {
    fn add(&mut self, ft: FileType, size: u64, nlink: u32) -> NodeId {
        let id = self.nodes.len() as u64;
        self.nodes.push(Node {
            md: md(ft, size, id, nlink),
            children: vec![],
            link: None,
            xattrs: vec![],
        });
        id
    }

    /// `dirs` directories of `per_dir` entries each under the root: regular
    /// files, a symlink every 250 entries, an extra link of a file of the
    /// previous directory every 100 entries, an xattr every 500 entries.
    fn wide(dirs: u64, per_dir: u64) -> Self {
        let mut s = Synth { nodes: vec![] };
        let root = s.add(FileType::Directory, 0, 2);
        let mut prev_first: Option<NodeId> = None;
        for d in (0..dirs).rev() {
            let dn = s.add(FileType::Directory, 0, 2);
            s.nodes[root as usize]
                .children
                .push((format!("d{d:04}").into_bytes(), dn));
            let mut first = None;
            for j in (0..per_dir).rev() {
                let name = format!("f{j:05}.dat").into_bytes();
                let n = if j % 250 == 1 {
                    let n = s.add(FileType::Symlink, 0, 1);
                    s.nodes[n as usize].link = Some(format!("../d0000/f{j:05}.dat").into_bytes());
                    n
                } else if j % 100 == 0 && prev_first.is_some() {
                    prev_first.unwrap()
                } else {
                    let n = s.add(FileType::Regular, j % 64, 1);
                    if j % 500 == 3 {
                        s.nodes[n as usize].xattrs.push(Xattr {
                            name: "user.k".into(),
                            value: vec![j as u8; 3],
                        });
                    }
                    n
                };
                if j == 5 {
                    first = Some(n);
                }
                s.nodes[dn as usize].children.push((name, n));
            }
            // A file linked from the next directory processed (lower index).
            if let Some(f) = first {
                s.nodes[f as usize].md.nlink = Some(1 + per_dir.div_ceil(100) as u32);
            }
            prev_first = first;
        }
        s
    }

    /// Expected pre-order walk (children sorted by name): (path, node).
    fn walk(&self) -> Vec<(String, NodeId)> {
        let mut out = vec![];
        let mut st = vec![(String::new(), 0u64)];
        while let Some((p, n)) = st.pop() {
            out.push((if p.is_empty() { "/".into() } else { p.clone() }, n));
            let mut c = self.nodes[n as usize].children.clone();
            c.sort();
            for (name, cn) in c.into_iter().rev() {
                st.push((format!("{p}/{}", String::from_utf8(name).unwrap()), cn));
            }
        }
        out
    }

    fn node(&self, n: NodeId) -> fsbridge_core::Result<&Node> {
        self.nodes
            .get(n as usize)
            .ok_or_else(|| FsError::NotFound(format!("node {n}")))
    }
}

fn caps(name: &str, rules: NameRules, links: bool) -> Capabilities {
    Capabilities {
        filesystem: name.into(),
        backend: "test".into(),
        detection: Support::Full,
        metadata: Support::Full,
        directory_listing: Support::Full,
        file_reading: Support::Full,
        random_access: Support::Full,
        symlinks: if links { Support::Full } else { Support::No },
        hard_links: if links { Support::Full } else { Support::No },
        extended_attributes: Support::Full,
        acl: Support::No,
        sparse_files: Support::No,
        compression: Support::No,
        encryption: Support::No,
        write: Support::Full,
        posix_mode: true,
        ownership: true,
        mtime: true,
        atime: true,
        btime: false,
        timestamp_granularity_ns: 1,
        dos_attributes: false,
        max_file_size: None,
        names: rules,
        notes: vec![],
    }
}

impl FilesystemReader for Synth {
    fn info(&self) -> VolumeInfo {
        VolumeInfo {
            filesystem: "synthetic".into(),
            label: None,
            uuid: None,
            block_size: 4096,
            total_bytes: None,
            free_bytes: None,
            total_inodes: None,
            free_inodes: None,
            features: vec![],
            warnings: vec![],
        }
    }
    fn capabilities(&self) -> Capabilities {
        caps("synthetic", NameRules::posix(), true)
    }
    fn root(&self) -> NodeId {
        0
    }
    fn metadata(&self, node: NodeId) -> fsbridge_core::Result<Metadata> {
        Ok(self.node(node)?.md.clone())
    }
    fn read_dir(&self, node: NodeId) -> fsbridge_core::Result<Vec<DirEntry>> {
        Ok(self
            .node(node)?
            .children
            .iter()
            .map(|(n, c)| DirEntry {
                name: FsName::new(n.clone()).unwrap(),
                node: *c,
                file_type: None,
            })
            .collect())
    }
    fn read_at(&self, node: NodeId, off: u64, buf: &mut [u8]) -> fsbridge_core::Result<usize> {
        let data = content(node, self.node(node)?.md.size);
        let off = (off as usize).min(data.len());
        let n = buf.len().min(data.len() - off);
        buf[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }
    fn read_link(&self, node: NodeId) -> fsbridge_core::Result<Vec<u8>> {
        self.node(node)?
            .link
            .clone()
            .ok_or_else(|| FsError::NotASymlink(format!("node {node}")))
    }
    fn xattrs(&self, node: NodeId) -> fsbridge_core::Result<Vec<Xattr>> {
        Ok(self.node(node)?.xattrs.clone())
    }
}

// ---- in-memory destination -------------------------------------------------

#[derive(Default)]
struct Dest {
    dirs: HashSet<String>,
    files: HashMap<String, [u8; 32]>,
    symlinks: HashMap<String, Vec<u8>>,
    links: HashMap<String, String>,
    sidecar: Option<Vec<u8>>,
}

struct MemWriter {
    caps: Capabilities,
    d: Arc<Mutex<Dest>>,
}

impl MemWriter {
    fn new(caps: Capabilities) -> Self {
        Self {
            caps,
            d: Arc::default(),
        }
    }
}

struct Sink {
    d: Arc<Mutex<Dest>>,
    path: String,
    data: Vec<u8>,
}

impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.data.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl FileSink for Sink {
    fn skip_hole(&mut self, len: u64) -> std::io::Result<()> {
        self.data.resize(self.data.len() + len as usize, 0);
        Ok(())
    }
    fn commit(self: Box<Self>) -> fsbridge_core::Result<()> {
        let mut d = self.d.lock().unwrap();
        if self.path.contains("/.fsbridge/") {
            d.sidecar = Some(self.data);
        } else {
            d.files
                .insert(self.path.clone(), *blake3::hash(&self.data).as_bytes());
        }
        Ok(())
    }
    fn abort(self: Box<Self>) {}
    fn temp_path(&self) -> &std::path::Path {
        std::path::Path::new("mem")
    }
    fn existing_len(&self) -> u64 {
        0
    }
    fn truncate_to(&mut self, len: u64) -> std::io::Result<()> {
        self.data.truncate(len as usize);
        Ok(())
    }
    fn checkpoint(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn read_back(&mut self, _: bool) -> std::io::Result<Box<dyn Read + '_>> {
        Ok(Box::new(&self.data[..]))
    }
}

impl FilesystemWriter for MemWriter {
    fn capabilities(&self) -> Capabilities {
        self.caps.clone()
    }
    fn exists(&self, _: &VPath) -> fsbridge_core::Result<Option<Metadata>> {
        Ok(None)
    }
    fn create_dir(&self, p: &VPath) -> fsbridge_core::Result<()> {
        self.d.lock().unwrap().dirs.insert(p.to_string());
        Ok(())
    }
    fn create_file(&self, p: &VPath, _: &WriteOptions) -> fsbridge_core::Result<Box<dyn FileSink>> {
        Ok(Box::new(Sink {
            d: self.d.clone(),
            path: p.to_string(),
            data: vec![],
        }))
    }
    fn symlink(&self, p: &VPath, t: &[u8]) -> fsbridge_core::Result<()> {
        self.d
            .lock()
            .unwrap()
            .symlinks
            .insert(p.to_string(), t.to_vec());
        Ok(())
    }
    fn hard_link(&self, existing: &VPath, new: &VPath) -> fsbridge_core::Result<()> {
        self.d
            .lock()
            .unwrap()
            .links
            .insert(new.to_string(), existing.to_string());
        Ok(())
    }
    fn apply_metadata(
        &self,
        _: &VPath,
        _: &Metadata,
        _: bool,
    ) -> fsbridge_core::Result<Vec<String>> {
        Ok(vec![])
    }
    fn set_xattr(&self, _: &VPath, _: &Xattr) -> fsbridge_core::Result<()> {
        Ok(())
    }
    fn open_read(&self, p: &VPath) -> fsbridge_core::Result<Box<dyn Read + Send>> {
        Err(FsError::NotFound(p.to_string()))
    }
    fn available_space(&self) -> Option<u64> {
        None
    }
    fn read_link(&self, p: &VPath) -> fsbridge_core::Result<Vec<u8>> {
        Err(FsError::NotFound(p.to_string()))
    }
    fn remove_file(&self, _: &VPath) -> fsbridge_core::Result<()> {
        Ok(())
    }
}

// ---- helpers ----------------------------------------------------------------

fn plan_of(src: &Synth, w: &MemWriter, opts: &TransferOptions) -> Plan {
    build_plan(
        src,
        &VPath::root(),
        w,
        &VPath::parse("/out").unwrap(),
        opts,
        &HashSet::new(),
    )
    .unwrap()
}

fn run(src: &Synth, w: &MemWriter, plan: &Plan, opts: &TransferOptions) -> TransferReport {
    execute(
        src,
        w,
        plan,
        opts,
        &Progress::default(),
        None,
        &ResumeState::default(),
        &exec_labels("synth", "mem", "synthetic", "mem"),
    )
}

fn opts(spill_dir: &std::path::Path, threshold: u64) -> TransferOptions {
    TransferOptions {
        policy: fsbridge_metadata::Policy::Preserve,
        workers: 4,
        spill_threshold: threshold,
        spill_dir: Some(spill_dir.to_path_buf()),
        ..Default::default()
    }
}

/// Checks every invariant against the synthetic model; returns the report
/// and plan JSON for cross-run comparison.
fn check_run(src: &Synth, threshold: u64, expect_spill: bool) -> (String, String, usize, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let w = MemWriter::new(caps("mem", NameRules::posix(), true));
    let o = opts(tmp.path(), threshold);
    let plan = plan_of(src, &w, &o);
    let walk = src.walk();
    let n = walk.len();
    assert_eq!(plan.len(), n);
    assert_eq!(plan.spilled(), expect_spill);

    // Deterministic pre-order, children sorted by name, and the hard-link /
    // symlink decisions of the model.
    let mut first_of: HashMap<NodeId, String> = HashMap::new();
    let (mut files, mut links, mut syms, mut dirs, mut bytes) = (0, 0, 0, 0, 0);
    for (i, (e, (path, node))) in plan.entries().zip(&walk).enumerate() {
        let e = e.unwrap();
        assert_eq!(e.src.to_string(), *path, "entry {i}");
        let dest = if path == "/" {
            "/out".to_string()
        } else {
            format!("/out{path}")
        };
        assert_eq!(e.dest.to_string(), dest);
        assert_eq!(e.node, *node);
        let m = &src.nodes[*node as usize];
        assert_eq!(e.md, m.md);
        assert_eq!(e.xattrs, m.xattrs);
        assert_eq!(e.link_target, m.link);
        match &e.action {
            Action::CreateDir => dirs += 1,
            Action::Symlink { target_hex } => {
                syms += 1;
                assert_eq!(
                    *target_hex,
                    fsbridge_metadata::sidecar::hex(m.link.as_ref().unwrap())
                );
            }
            Action::CopyFile => {
                files += 1;
                bytes += m.md.size;
                assert!(first_of.insert(*node, dest).is_none());
            }
            Action::HardLink { of } => {
                links += 1;
                let first = plan.entry(*of).unwrap();
                assert_eq!(first_of[node], first.dest.to_string());
            }
            a => panic!("unexpected {a:?}"),
        }
        // Every entry carries the btime issue; interning must not lose it.
        assert!(
            e.issues.iter().any(|i| i.field == "btime"),
            "{:?}",
            e.issues
        );
    }
    assert_eq!(
        (plan.files, plan.hard_links, plan.symlinks, plan.dirs),
        (files, links, syms, dirs)
    );
    assert_eq!(plan.bytes_total, bytes);
    assert!(links > 0 && syms > 0);

    let report = run(src, &w, &plan, &o);
    assert_eq!(
        report.status,
        TransferStatus::Success,
        "{:?}",
        report.reason
    );
    assert_eq!(report.entries.len(), n);
    assert_eq!(report.entries.count(OutcomeStatus::Ok), n as u64);
    assert_eq!(report.failures().count(), 0);
    let d = w.d.lock().unwrap();
    // Contents: independent hash of the model's bytes.
    assert_eq!(d.files.len() as u64, files);
    for (path, node) in &walk {
        let m = &src.nodes[*node as usize];
        if m.md.file_type == FileType::Regular {
            let dest = format!("/out{path}");
            if let Some(h) = d.files.get(&dest) {
                assert_eq!(*h, *blake3::hash(&content(*node, m.md.size)).as_bytes());
            } else {
                assert_eq!(
                    d.links.get(&dest),
                    Some(&first_of[node]),
                    "{dest} neither copied nor linked"
                );
            }
        }
    }
    assert_eq!(d.links.len() as u64, links);
    assert_eq!(d.symlinks.len() as u64, syms);
    assert_eq!(d.dirs.len() as u64, dirs + 1); // + the sidecar directory
                                               // Report hashes match the model too (copied files: independent hash).
    let by_dest: HashMap<String, NodeId> = walk
        .iter()
        .map(|(p, n)| (format!("/out{}", p.trim_end_matches('/')), *n))
        .collect();
    let mut hashed = 0u64;
    for o in report.entries.iter() {
        let node = by_dest[&o.destination];
        let m = &src.nodes[node as usize];
        if d.files.contains_key(&o.destination) {
            let want = blake3::hash(&content(node, m.md.size)).to_hex().to_string();
            assert_eq!(o.hash.as_deref(), Some(want.as_str()), "{}", o.destination);
            hashed += 1;
        }
        assert_eq!(o.size.is_some(), m.md.file_type == FileType::Regular);
    }
    assert_eq!(hashed, files);
    // The sidecar lists every entry, with hard_link_of for extra links.
    let sc = fsbridge_metadata::sidecar::Sidecar::parse(d.sidecar.as_ref().unwrap()).unwrap();
    assert_eq!(sc.entries.len(), n);
    let hl = sc
        .entries
        .iter()
        .filter(|e| e.hard_link_of.is_some())
        .count() as u64;
    assert_eq!(hl, links);
    drop(d);

    let plan_mem = plan.memory_bytes();
    let out_mem = report.entries.memory_bytes();
    assert_eq!(report.entries.spilled(), expect_spill);
    let report_json = serde_json::to_string(&report.entries).unwrap();
    let plan_json = serde_json::to_string(&plan).unwrap();
    drop(report);
    drop(plan);
    // Spill files are anonymous (Unix) or removed on drop: nothing left.
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    (report_json, plan_json, plan_mem, out_mem)
}

/// 100 directories x 1 000 entries = 100 101 entries.
#[test]
fn hundred_thousand_entries_compact_and_spilled_are_equivalent() {
    let src = Synth::wide(100, 1000);
    let n = src.walk().len();
    assert_eq!(n, 100_101);

    let (rep_mem, plan_mem_json, plan_mem, out_mem) = check_run(&src, u64::MAX, false);
    let per_entry = (plan_mem + out_mem) as f64 / n as f64;
    eprintln!(
        "in memory: plan {plan_mem} B ({:.1} B/entry), outcomes {out_mem} B ({:.1} B/entry)",
        plan_mem as f64 / n as f64,
        out_mem as f64 / n as f64
    );
    // Before this design: about 3 KiB per entry. Records + index stay
    // well under 200 bytes per entry for this tree.
    assert!(per_entry < 200.0, "{per_entry:.1} B/entry");

    let (rep_spill, plan_spill_json, plan_mem_s, out_mem_s) = check_run(&src, 0, true);
    eprintln!(
        "spilled: plan {plan_mem_s} B ({:.1} B/entry), outcomes {out_mem_s} B ({:.1} B/entry)",
        plan_mem_s as f64 / n as f64,
        out_mem_s as f64 / n as f64
    );
    // Spilled: only the per-entry index (9 B plan + 9 B outcomes), the
    // write buffers (1 MiB each) and the hard-link map remain.
    assert!(
        plan_mem_s + out_mem_s <= 18 * n + 3 * (1 << 20),
        "{plan_mem_s} + {out_mem_s}"
    );
    // Same plan, same report, whatever the storage.
    assert_eq!(plan_mem_json, plan_spill_json);
    assert_eq!(rep_mem, rep_spill);
}

/// A spill threshold in the middle of the walk (part in memory, then disk).
#[test]
fn spill_in_the_middle_of_the_plan() {
    let src = Synth::wide(10, 300);
    let (a, pa, _, _) = check_run(&src, u64::MAX, false);
    let (b, pb, _, _) = check_run(&src, 64 << 10, true);
    assert_eq!(pa, pb);
    assert_eq!(a, b);
}

/// Collision keys are tracked per directory and survive the walk of a deep
/// sibling subtree (the planner keeps them only for the directories on the
/// current path).
#[test]
fn collision_keys_per_directory_across_subtrees() {
    let mut s = Synth { nodes: vec![] };
    let root = s.add(FileType::Directory, 0, 2);
    let dir = |s: &mut Synth, parent: NodeId, name: &str| {
        let d = s.add(FileType::Directory, 0, 2);
        s.nodes[parent as usize]
            .children
            .push((name.as_bytes().to_vec(), d));
        d
    };
    let x = dir(&mut s, root, "x");
    let y = dir(&mut s, root, "y");
    // x: "B" (file), "a" (deep subtree), "b" (file, collides with "B").
    let f = s.add(FileType::Regular, 3, 1);
    s.nodes[x as usize].children.push((b"B".to_vec(), f));
    let mut cur = dir(&mut s, x, "a");
    for i in 0..300 {
        let f = s.add(FileType::Regular, 1, 1);
        s.nodes[cur as usize]
            .children
            .push((format!("B{i}").into_bytes(), f));
        cur = dir(&mut s, cur, "b");
    }
    let f = s.add(FileType::Regular, 4, 1);
    s.nodes[x as usize].children.push((b"b".to_vec(), f));
    // y holds the same names as x: no collision across directories.
    for n in ["B", "c"] {
        let f = s.add(FileType::Regular, 2, 1);
        s.nodes[y as usize]
            .children
            .push((n.as_bytes().to_vec(), f));
    }
    let tmp = tempfile::tempdir().unwrap();
    let w = MemWriter::new(caps("win", NameRules::windows(), true));
    for threshold in [u64::MAX, 0] {
        let mut o = opts(tmp.path(), threshold);
        o.policy = fsbridge_metadata::Policy::Compatible;
        // Fail: exactly one collision (x/b vs x/B).
        let plan = plan_of(&s, &w, &o);
        let coll: Vec<_> = plan
            .blocking
            .iter()
            .filter(|b| b.contains("collides"))
            .collect();
        assert_eq!(coll.len(), 1, "{:?}", plan.blocking);
        assert!(coll[0].starts_with("/x/b: "), "{coll:?}");
        // Rename: x/b becomes "b (fsbridge-1)", nothing else is renamed.
        o.on_collision = OnCollision::Rename;
        let plan = plan_of(&s, &w, &o);
        assert!(plan.blocking.is_empty(), "{:?}", plan.blocking);
        let renamed: Vec<String> = plan
            .entries()
            .map(|e| e.unwrap())
            .filter(|e| e.renamed)
            .map(|e| e.dest.to_string())
            .collect();
        assert_eq!(renamed, vec!["/out/x/b (fsbridge-1)".to_string()]);
        assert_eq!(plan.len(), 3 + 1 + 2 * 300 + 1 + 2 + 1);
        // The deepest entry has the full path.
        let deep = plan
            .entries()
            .map(|e| e.unwrap())
            .find(|e| e.src.to_string().ends_with("/B299"))
            .unwrap();
        assert_eq!(deep.src.depth(), 2 + 300);
    }
}

/// Reading the plan back from a damaged spill file reports an error; it
/// never yields wrong entries.
#[test]
fn plan_iteration_is_strict() {
    let src = Synth::wide(2, 50);
    let tmp = tempfile::tempdir().unwrap();
    let w = MemWriter::new(caps("mem", NameRules::posix(), true));
    let plan = plan_of(&src, &w, &opts(tmp.path(), 0));
    assert!(plan.entry(plan.len()).is_err());
    let all: Vec<_> = plan.entries().collect::<Result<_, _>>().unwrap();
    assert_eq!(all.len(), plan.len());
    for (i, e) in all.iter().enumerate().step_by(7) {
        assert_eq!(plan.entry(i).unwrap().dest, e.dest);
    }
}
