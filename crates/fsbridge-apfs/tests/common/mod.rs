//! Shared helpers for the APFS fixture tests.
#![allow(dead_code)]

pub mod synth;

use fsbridge_block::{DeviceRef, MemDevice};
use fsbridge_core::{FileType, FilesystemReader, NodeId};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

pub fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/generated/apfs")
}

/// Pinned libfsapfs version the recorded oracle must come from.
pub const LIBFSAPFS_VERSION: &str = "20261030";

/// With `FSBRIDGE_REQUIRE_FIXTURES=1` a missing fixture fails the test
/// instead of skipping it (for CI jobs that fetch the fixtures).
pub fn require_fixtures() -> bool {
    std::env::var("FSBRIDGE_REQUIRE_FIXTURES").is_ok_and(|v| v == "1")
}

/// Load a fixture into memory, or print why the test is skipped.
pub fn fixture(name: &str) -> Option<Vec<u8>> {
    let p = fixture_dir().join(name);
    match std::fs::read(&p) {
        Ok(b) => Some(b),
        Err(e) if require_fixtures() => {
            panic!(
                "{} absent ({e}) and FSBRIDGE_REQUIRE_FIXTURES=1",
                p.display()
            )
        }
        Err(_) => {
            eprintln!(
                "SKIP: {} absent; run scripts/fetch-apfs-fixtures.sh",
                p.display()
            );
            None
        }
    }
}

pub fn mem(b: Vec<u8>) -> DeviceRef {
    Arc::new(MemDevice::new(b))
}

/// One entry as seen by our reader, in the oracle's vocabulary.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub identifier: u64,
    pub kind: &'static str,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: Option<u32>,
    pub times_ns: [i128; 4], // mtime, atime, ctime, btime
    pub sha256: Option<String>,
    pub link_target: Option<String>,
    pub xattrs: BTreeMap<String, String>,
}

fn ns(t: Option<fsbridge_core::Timestamp>) -> i128 {
    t.map_or(-1, |t| {
        i128::from(t.secs) * 1_000_000_000 + i128::from(t.nanos)
    })
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Walk the whole tree through the `FilesystemReader` API.
pub fn walk(r: &dyn FilesystemReader) -> BTreeMap<String, Seen> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<(String, NodeId)> = vec![(String::new(), r.root())];
    while let Some((rel, node)) = stack.pop() {
        for e in r.read_dir(node).expect("read_dir") {
            let p = if rel.is_empty() {
                e.name.to_string_lossy()
            } else {
                format!("{rel}/{}", e.name)
            };
            let md = r.metadata(e.node).expect("metadata");
            let kind = match md.file_type {
                FileType::Regular => "file",
                FileType::Directory => "dir",
                FileType::Symlink => "symlink",
                _ => "special",
            };
            let sha256 = (kind == "file").then(|| {
                let mut h = Sha256::new();
                let mut buf = vec![0u8; 7919]; // odd size: exercises partial reads
                let mut off = 0;
                while off < md.size {
                    let n = r.read_at(e.node, off, &mut buf).expect("read");
                    assert!(n > 0, "short read on {p}");
                    h.update(&buf[..n]);
                    off += n as u64;
                }
                hex(&h.finalize())
            });
            let link_target = (kind == "symlink")
                .then(|| String::from_utf8(r.read_link(e.node).unwrap()).unwrap());
            let xattrs = r
                .xattrs(e.node)
                .unwrap()
                .into_iter()
                .map(|x| (x.name, hex(&x.value)))
                .collect();
            out.insert(
                p.clone(),
                Seen {
                    identifier: md.file_id.unwrap(),
                    kind,
                    size: md.size,
                    mode: md.mode.unwrap(),
                    uid: md.uid.unwrap(),
                    gid: md.gid.unwrap(),
                    nlink: md.nlink,
                    times_ns: [ns(md.mtime), ns(md.atime), ns(md.ctime), ns(md.btime)],
                    sha256,
                    link_target,
                    xattrs,
                },
            );
            if kind == "dir" {
                stack.push((p, e.node));
            }
        }
    }
    out
}

/// Compare our walk with a libfsapfs oracle manifest. Returns
/// (entries compared, field comparisons, differences).
pub fn compare_with_oracle(
    seen: &BTreeMap<String, Seen>,
    oracle: &serde_json::Value,
) -> (usize, usize, Vec<String>) {
    let mut diffs = Vec::new();
    let mut fields = 0usize;
    let ents = oracle["entries"].as_object().expect("oracle entries");
    for (p, o) in ents {
        let Some(s) = seen.get(p) else {
            diffs.push(format!("{p}: missing from our reader"));
            continue;
        };
        let mut chk = |what: &str, ours: String, theirs: String| {
            fields += 1;
            if ours != theirs {
                diffs.push(format!("{p}: {what}: ours {ours} != oracle {theirs}"));
            }
        };
        let u = |k: &str| o[k].as_u64().map(|v| v.to_string()).unwrap_or_default();
        let i = |k: &str| o[k].as_i64().map(|v| v.to_string()).unwrap_or_default();
        chk("identifier", s.identifier.to_string(), u("identifier"));
        chk(
            "kind",
            s.kind.to_string(),
            o["kind"].as_str().unwrap().into(),
        );
        chk("mode", s.mode.to_string(), u("mode"));
        chk("uid", s.uid.to_string(), u("uid"));
        chk("gid", s.gid.to_string(), u("gid"));
        chk("mtime", s.times_ns[0].to_string(), i("mtime_ns"));
        chk("atime", s.times_ns[1].to_string(), i("atime_ns"));
        chk("ctime", s.times_ns[2].to_string(), i("ctime_ns"));
        chk("btime", s.times_ns[3].to_string(), i("btime_ns"));
        match s.kind {
            "file" => {
                chk("size", s.size.to_string(), u("size"));
                chk(
                    "nlink",
                    format!("{:?}", s.nlink),
                    format!("Some({})", u("nlink")),
                );
                chk(
                    "sha256",
                    s.sha256.clone().unwrap_or_default(),
                    o["sha256"].as_str().unwrap_or("").into(),
                );
            }
            "symlink" => {
                // libfsapfs reports size 0; POSIX size is the target length.
                let t = o["link_target"].as_str().unwrap_or("").to_string();
                chk("size", s.size.to_string(), t.len().to_string());
                chk("link_target", s.link_target.clone().unwrap_or_default(), t);
            }
            _ => {}
        }
        // Oracle xattr names are raw; ours are user.<name> minus com.apple.fs.*.
        let want: BTreeMap<String, String> = o["xattrs"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| !k.starts_with("com.apple.fs."))
            .map(|(k, v)| (format!("user.{k}"), v.as_str().unwrap().to_string()))
            .collect();
        chk("xattrs", format!("{:?}", s.xattrs), format!("{want:?}"));
    }
    for p in seen.keys() {
        if !ents.contains_key(p) {
            diffs.push(format!("{p}: not in the oracle"));
        }
    }
    (ents.len(), fields, diffs)
}
