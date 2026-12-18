//! Re-apply metadata recorded in a `preserve` sidecar to a host directory.
//!
//! Safe by default: sensitive data from the (untrusted) manifest is NOT
//! applied unless `--trust` is given: setuid/setgid/sticky bits, ownership,
//! and xattrs outside `user.*` (security.*, trusted.*, ACLs).

use super::R;
use crate::exit;
use crate::output::{CliError, Out};
use fsbridge_core::{FileType, FilesystemWriter, VPath};
use fsbridge_metadata::names;
use fsbridge_metadata::sidecar::{unhex, Sidecar, SIDECAR_DIR};
use fsbridge_native::NativeWriter;
use std::path::{Path, PathBuf};

#[derive(clap::Args)]
pub struct RestoreArgs {
    /// Directory containing a `.fsbridge/metadata-v1*.json` sidecar.
    pub directory: String,
    /// Explicit sidecar file (default: newest in DIRECTORY/.fsbridge).
    #[arg(long)]
    pub sidecar: Option<String>,
    /// Also apply security-sensitive metadata (setuid/setgid, owner, non-user xattrs, ACLs).
    #[arg(long)]
    pub trust: bool,
    /// Rename entries back to their original names when the filesystem allows it.
    #[arg(long)]
    pub names: bool,
    /// Show what would be done.
    #[arg(long)]
    pub dry_run: bool,
}

fn find_sidecar(dir: &Path) -> Result<PathBuf, CliError> {
    let d = dir.join(SIDECAR_DIR);
    let mut c: Vec<PathBuf> = std::fs::read_dir(&d)
        .map_err(|e| format!("{}: {e}", d.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("metadata-v1") && n.ends_with(".json"))
        })
        .collect();
    c.sort();
    c.pop()
        .ok_or_else(|| format!("no sidecar in {}", d.display()).into())
}

pub fn restore(a: &RestoreArgs, out: &Out) -> R {
    let dir = PathBuf::from(&a.directory);
    let sc_path = a
        .sidecar
        .as_ref()
        .map(PathBuf::from)
        .map(Ok)
        .unwrap_or_else(|| find_sidecar(&dir))?;
    let data = std::fs::read(&sc_path)?;
    let sc = Sidecar::parse(&data)?;
    let writer = NativeWriter::new(&dir)?;
    let caps = writer.capabilities();
    let mut actions = Vec::new();
    let mut failures = 0;
    // Source root = shortest source path in the sidecar.
    let root_src = sc
        .entries
        .iter()
        .filter_map(|e| unhex(&e.source_path_hex))
        .min_by_key(|p| p.len())
        .unwrap_or_default();
    let rel_original = |hexp: &str| -> Option<VPath> {
        let full = unhex(hexp)?;
        let r = VPath::parse_bytes(&full).ok()?;
        let root = VPath::parse_bytes(&root_src).ok()?;
        r.strip_prefix(&root)
    };
    // Phase 1: renames, deepest first (children before parents).
    let mut current: Vec<(VPath, Option<VPath>)> = sc
        .entries
        .iter()
        .map(|e| {
            (
                VPath::parse(&e.dest_path).unwrap_or_default(),
                rel_original(&e.source_path_hex),
            )
        })
        .collect();
    if a.names {
        let mut order: Vec<usize> = (0..current.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(current[i].0.depth()));
        for i in order {
            let (cur, orig) = current[i].clone();
            let (Some(orig), Some(cn)) = (orig, cur.file_name().cloned()) else {
                continue;
            };
            let Some(on) = orig.file_name().cloned() else {
                continue;
            };
            if on == cn || sc.entries[i].not_created {
                continue;
            }
            if !names::validate(&on, &caps.names).is_empty() {
                actions.push(format!(
                    "keep {cur}: original name {:?} still not representable here",
                    on.to_string_lossy()
                ));
                continue;
            }
            let parent = cur.parent().unwrap_or_default();
            let from = fsbridge_native::host_path(&dir, &cur)?;
            let to = fsbridge_native::host_path(&dir, &parent.join(&on))?;
            actions.push(format!("rename {cur} -> {}", parent.join(&on)));
            if !a.dry_run {
                if to.symlink_metadata().is_ok() {
                    actions.push(format!("  skipped: {} exists", to.display()));
                    failures += 1;
                    continue;
                }
                if let Err(e) = std::fs::rename(&from, &to) {
                    actions.push(format!("  failed: {e}"));
                    failures += 1;
                    continue;
                }
            }
            // Update descendants' current paths.
            let new = parent.join(&on);
            for c in current.iter_mut() {
                if let Some(rest) = c.0.strip_prefix(&cur) {
                    let mut comps = new.components().to_vec();
                    comps.extend(rest.components().iter().cloned());
                    c.0 = VPath::from_components(comps);
                }
            }
        }
    }
    // Phase 2: missing symlinks, then metadata bottom-up.
    let mut idx: Vec<usize> = (0..sc.entries.len()).collect();
    idx.sort_by_key(|&i| std::cmp::Reverse(current[i].0.depth()));
    for i in idx {
        let e = &sc.entries[i];
        let path = current[i].0.clone();
        if e.not_created {
            if e.file_type == FileType::Symlink && caps.symlinks.is_available() {
                if let Some(t) = e.symlink_target_hex.as_deref().and_then(unhex) {
                    actions.push(format!("symlink {path} -> {}", String::from_utf8_lossy(&t)));
                    if !a.dry_run {
                        if let Err(err) = writer.symlink(&path, &t) {
                            actions.push(format!("  failed: {err}"));
                            failures += 1;
                        }
                    }
                }
            }
            continue;
        }
        if writer.exists(&path)?.is_none() {
            continue;
        }
        let mut md = e.metadata.clone();
        if !a.trust {
            md.mode = md.mode.map(|m| m & 0o777);
        }
        actions.push(format!("metadata {path}"));
        if !a.dry_run {
            match writer.apply_metadata(&path, &md, a.trust) {
                Ok(notes) => actions.extend(notes.into_iter().map(|n| format!("  note: {n}"))),
                Err(err) => {
                    actions.push(format!("  failed: {err}"));
                    failures += 1;
                }
            }
            if caps.extended_attributes.is_available() && e.file_type != FileType::Symlink {
                for x in &e.xattrs {
                    if !a.trust && !x.name.starts_with("user.") {
                        actions.push(format!("  xattr {} not applied (use --trust)", x.name));
                        continue;
                    }
                    if let Err(err) = writer.set_xattr(&path, x) {
                        actions.push(format!("  xattr {} failed: {err}", x.name));
                        failures += 1;
                    }
                }
                // xattrs do not change mtime, but re-apply times to be safe.
                let _ = writer.apply_metadata(&path, &md, false);
            } else if !e.xattrs.is_empty() {
                // Never drop metadata silently.
                actions.push(format!(
                    "  {} xattr(s) not restored: destination does not support extended attributes",
                    e.xattrs.len()
                ));
                failures += 1;
            }
        }
    }
    if out.json {
        out.emit(&serde_json::json!({"sidecar": sc_path.display().to_string(), "actions": actions, "failures": failures, "dry_run": a.dry_run}));
    } else {
        for l in &actions {
            out.line(l);
        }
        out.line(format!(
            "{} action(s), {failures} failure(s){}",
            actions.len(),
            if a.dry_run { " (dry-run)" } else { "" }
        ));
    }
    Ok(if failures == 0 {
        exit::OK
    } else {
        exit::PARTIAL
    })
}
