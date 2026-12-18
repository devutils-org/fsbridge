//! Transfer planning: walk the source and decide what to do with every entry
//! before anything is written.

use crate::{OnCollision, TransferOptions};
use fsbridge_core::{
    FileType, FilesystemReader, FilesystemWriter, FsError, FsName, Metadata, NodeId, ReaderExt,
    VPath, Xattr,
};
use fsbridge_metadata::{
    analyse_entry, is_blocking, names, negotiate, ApplyContext, Issue, Policy, Severity,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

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

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub entries: Vec<PlanEntry>,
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

const MAX_DEPTH: usize = 4096;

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
    let mut plan = Plan {
        entries: Vec::new(),
        negotiation,
        blocking: Vec::new(),
        bytes_total: 0,
        files: 0,
        dirs: 0,
        symlinks: 0,
        hard_links: 0,
        skipped: 0,
        errors: 0,
        available_space: writer.available_space(),
    };
    let root_node = reader.resolve(src_root, false)?;
    let root_md = reader.metadata(root_node)?;
    // Collision tracking: dest dir -> (collision key -> name).
    let mut dir_keys: HashMap<VPath, HashMap<Vec<u8>, FsName>> = HashMap::new();
    let mut inode_first: HashMap<u64, usize> = HashMap::new();
    let mut visited_dirs: HashSet<NodeId> = HashSet::new();

    // Stack of (src path, node, dest path, metadata-or-error, depth).
    let mut stack: Vec<(VPath, NodeId, VPath, Metadata, usize)> =
        vec![(src_root.clone(), root_node, dest_root.clone(), root_md, 0)];
    while let Some((src, node, dest, md, depth)) = stack.pop() {
        let idx = plan.entries.len();
        let xattrs = match reader.xattrs(node) {
            Ok(x) => x,
            Err(e) => {
                plan.entries
                    .push(err_entry(src.clone(), node, dest, md, &e));
                plan.errors += 1;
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
                        if let Some(&first) = inode_first.get(&fid) {
                            extra_link = true;
                            if dst_caps.hard_links.is_available() {
                                Action::HardLink { of: first }
                            } else {
                                Action::CopyFile
                            }
                        } else {
                            inode_first.insert(fid, idx);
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
                            target_hex: fsbridge_metadata::sidecar::hex(&t),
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
            let keys = dir_keys.entry(parent.clone()).or_default();
            let mut key = names::collision_key(&new_name, &dst_caps.names);
            if let Some(other) = keys.get(&key) {
                let msg = format!(
                    "{:?} collides with {:?} at destination",
                    new_name.to_string_lossy(),
                    other.to_string_lossy()
                );
                match opts.on_collision {
                    OnCollision::Fail => {
                        plan.blocking.push(format!("{src}: {msg}"));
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
                        OnCollision::Fail => plan.blocking.push(format!("{src}: {msg}")),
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
                    plan.blocking
                        .push(format!("{src}: [{}] {}", i.field, i.detail));
                }
            }
        }
        match &action {
            Action::CreateDir => plan.dirs += 1,
            Action::CopyFile => {
                plan.files += 1;
                plan.bytes_total += md.size;
            }
            Action::Symlink { .. } => plan.symlinks += 1,
            Action::HardLink { .. } => plan.hard_links += 1,
            Action::Skip { .. } => plan.skipped += 1,
            Action::Error { .. } => plan.errors += 1,
            Action::Special => {}
        }
        let descend = matches!(action, Action::CreateDir);
        plan.entries.push(PlanEntry {
            src: src.clone(),
            node,
            dest: entry_dest.clone(),
            md,
            xattrs,
            link_target,
            action,
            issues,
            renamed,
        });
        if descend {
            match reader.read_dir(node) {
                Ok(mut children) => {
                    children.sort_by(|a, b| b.name.cmp(&a.name)); // reversed: stack pops in order
                    for c in children {
                        let cs = src.join(&c.name);
                        let cd = entry_dest.join(&c.name);
                        match reader.metadata(c.node) {
                            Ok(cmd) => stack.push((cs, c.node, cd, cmd, depth + 1)),
                            Err(e) => {
                                plan.entries.push(err_entry(
                                    cs,
                                    c.node,
                                    cd,
                                    Metadata::new(FileType::Unknown, 0),
                                    &e,
                                ));
                                plan.errors += 1;
                            }
                        }
                    }
                }
                Err(e) => {
                    let last = plan.entries.last_mut().unwrap();
                    last.action = Action::Error {
                        code: e.code().into(),
                        message: format!("cannot list directory: {e}"),
                    };
                    plan.dirs -= 1;
                    plan.errors += 1;
                }
            }
        }
    }
    if !opts.no_space_check {
        if let Some(avail) = plan.available_space {
            let resumed: u64 = plan
                .entries
                .iter()
                .filter(|e| resume_done.contains(&crate::journal::key(&e.dest)))
                .map(|e| e.md.size)
                .sum();
            let need = plan.bytes_total.saturating_sub(resumed);
            if need > avail {
                plan.blocking.push(format!(
                    "insufficient space: need {need} bytes, {avail} available"
                ));
            }
        }
    }
    Ok(plan)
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
