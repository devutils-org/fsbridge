//! Print, as JSON, every entry of volume 0 of an APFS container (image or
//! device, opened read-only) with its kind, size, mode, mtime (ns) and the
//! SHA-256 of regular files, in the shape `scripts/apfs-oracle.py` prints,
//! so that a whole real volume can be compared with libfsapfs. Read errors
//! are recorded per entry instead of stopping the walk.
//!
//! `cargo run --release -p fsbridge-apfs --example apfs-manifest -- DEV > ours.json`
use fsbridge_apfs::ApfsFs;
use fsbridge_core::{FileType, FilesystemReader, NodeId};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn main() {
    let path = std::env::args().nth(1).expect("usage: apfs-manifest DEV");
    let dev = fsbridge_block::open_device(&path).expect("open device");
    let fs = ApfsFs::open(dev).expect("open apfs");
    let mut out = BTreeMap::new();
    let mut stack: Vec<(String, NodeId)> = vec![(String::new(), fs.root())];
    let mut buf = vec![0u8; 1 << 20];
    let (mut files, mut bytes, mut errors) = (0u64, 0u64, 0u64);
    while let Some((prefix, dir)) = stack.pop() {
        let entries = match fs.read_dir(dir) {
            Ok(e) => e,
            Err(e) => {
                errors += 1;
                out.insert(prefix.clone(), serde_json::json!({"error": e.to_string()}));
                continue;
            }
        };
        for e in entries {
            let name = String::from_utf8_lossy(e.name.as_bytes()).into_owned();
            let p = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let md = match fs.metadata(e.node) {
                Ok(m) => m,
                Err(err) => {
                    errors += 1;
                    out.insert(p, serde_json::json!({"error": err.to_string()}));
                    continue;
                }
            };
            let kind = match md.file_type {
                FileType::Regular => "file",
                FileType::Directory => "dir",
                FileType::Symlink => "symlink",
                _ => "special",
            };
            let mut ent = serde_json::json!({
                "kind": kind,
                "size": md.size,
                "mode": md.mode.map(|m| m & 0o7777),
                "mtime_ns": md.mtime.map(|t| t.secs as i128 * 1_000_000_000 + t.nanos as i128),
            });
            if md.file_type == FileType::Regular {
                let mut h = Sha256::new();
                let mut off = 0u64;
                let res: Result<(), String> = loop {
                    if off >= md.size {
                        break Ok(());
                    }
                    let n = buf.len().min((md.size - off) as usize);
                    match fs.read_at(e.node, off, &mut buf[..n]) {
                        Ok(0) => break Err(format!("short read at {off}")),
                        Ok(k) => {
                            h.update(&buf[..k]);
                            off += k as u64;
                        }
                        Err(err) => break Err(err.to_string()),
                    }
                };
                match res {
                    Ok(()) => ent["sha256"] = format!("{:x}", h.finalize()).into(),
                    Err(m) => {
                        errors += 1;
                        ent["error"] = m.into();
                    }
                }
                files += 1;
                bytes += md.size;
                if files % 20_000 == 0 {
                    eprintln!("{files} files, {} MiB", bytes >> 20);
                }
            }
            if md.file_type == FileType::Symlink {
                if let Ok(t) = fs.read_link(e.node) {
                    ent["link_target"] = String::from_utf8_lossy(&t).into_owned().into();
                }
            }
            if md.file_type == FileType::Directory {
                stack.push((p.clone(), e.node));
            }
            out.insert(p, ent);
        }
    }
    eprintln!("done: {files} files, {} MiB, {errors} errors", bytes >> 20);
    println!("{}", serde_json::to_string(&out).unwrap());
}
