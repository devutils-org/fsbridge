//! ZFS label / uberblock detection against OpenZFS itself.
//!
//! Pools are written by `ztest` (the OpenZFS userspace test tool: libzpool,
//! the kernel ZFS code built for userspace) on plain files in a throw-away
//! Alpine container; no kernel module is loaded and nothing is mounted.
//! Oracles, also from OpenZFS and independent of this parser:
//!
//! * `zdb -l -u <vdev file>`: every label's configuration nvlist and every
//!   uberblock of the ring, with "Bad label cksum" flags;
//! * `zdb -e -p <dir> -u <pool>`: the uberblock the pool import selects.
//!
//! A damage pass then corrupts the newest uberblock (all four labels) and the
//! label-0 configuration of a copy, and asks zdb again. A mutation pass
//! checks the probe never panics on the real vdev files.
//!
//! Needs Docker: `cargo test -p fsbridge-probe --test lab_zfs -- --ignored --nocapture`.
//! Set `FSBRIDGE_ZFS_FIXTURES=<dir>` to reuse fixtures already built there.
#![cfg(unix)]

#[path = "../examples/probefuzz.rs"]
#[allow(dead_code)]
mod probefuzz;

use fsbridge_block::{open_device, DeviceRef};
use fsbridge_probe::zfs::{self, ZfsInfo};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures() -> (Option<tempfile::TempDir>, PathBuf) {
    if let Ok(d) = std::env::var("FSBRIDGE_ZFS_FIXTURES") {
        let out = PathBuf::from(d);
        if out.join("variants.txt").exists() {
            return (None, out);
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let out = std::env::var("FSBRIDGE_ZFS_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|_| tmp.path().join("out"));
    let st = std::process::Command::new(root().join("scripts/make-zfs-fixtures.sh"))
        .arg(&out)
        .status()
        .unwrap();
    assert!(st.success(), "fixture build failed");
    (Some(tmp), out)
}

#[derive(Debug, Default)]
struct ZdbLabel {
    bad_cksum: bool,
    labels: Vec<u8>,
    flat: BTreeMap<String, String>,
    features: Vec<String>,
}

#[derive(Debug, Default)]
struct ZdbUb {
    txg: u64,
    timestamp: u64,
    guid_sum: u64,
    labels: Vec<u8>,
}

#[derive(Debug, Default)]
struct Zdb {
    configs: Vec<ZdbLabel>,
    ubs: Vec<ZdbUb>,
}

fn label_list(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .filter_map(|x| x.parse().ok())
        .collect()
}

/// Parse `zdb -l -u` output.
fn parse_zdb(text: &str) -> Zdb {
    let mut z = Zdb::default();
    let mut stack: Vec<(usize, String)> = vec![];
    let mut in_ub = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("LABEL ") {
            z.configs.push(ZdbLabel {
                bad_cksum: rest.contains("Bad label cksum"),
                ..Default::default()
            });
            stack.clear();
            in_ub = false;
            continue;
        }
        if line.starts_with("---") || line.trim().is_empty() {
            continue;
        }
        let t = line.trim();
        if t.starts_with("Uberblock[") {
            z.ubs.push(ZdbUb::default());
            in_ub = true;
            continue;
        }
        if let Some(l) = t.strip_prefix("labels = ") {
            if in_ub {
                z.ubs.last_mut().unwrap().labels = label_list(l);
            } else if let Some(c) = z.configs.last_mut() {
                c.labels = label_list(l);
            }
            continue;
        }
        if in_ub {
            if let Some((k, v)) = t.split_once(" = ") {
                let ub = z.ubs.last_mut().unwrap();
                let n = || v.split_whitespace().next().unwrap().parse::<u64>().unwrap();
                match k {
                    "txg" => ub.txg = n(),
                    "timestamp" => ub.timestamp = n(),
                    "guid_sum" => ub.guid_sum = n(),
                    _ => {}
                }
            }
            continue;
        }
        let Some(c) = z.configs.last_mut() else {
            continue;
        };
        let indent = line.len() - line.trim_start().len();
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        if stack.last().is_some_and(|(_, k)| k == "features_for_read") {
            c.features.push(t.to_string());
            continue;
        }
        let path = |k: &str| {
            let mut p: Vec<&str> = stack.iter().map(|(_, s)| s.as_str()).collect();
            p.push(k);
            p.join(".")
        };
        if let Some(k) = t.strip_suffix(':') {
            stack.push((indent, k.to_string()));
        } else if let Some((k, v)) = t.split_once(": ") {
            c.flat.insert(path(k), v.trim_matches('\'').to_string());
        }
    }
    z
}

/// Our vdev tree, flattened with zdb's key names.
fn flatten(n: &zfs::VdevNode, prefix: &str, out: &mut BTreeMap<String, String>) {
    let mut put = |k: &str, v: Option<String>| {
        if let Some(v) = v {
            out.insert(format!("{prefix}.{k}"), v);
        }
    };
    put("type", n.vdev_type.clone());
    put("id", n.id.map(|v| v.to_string()));
    put("guid", n.guid.map(|v| v.to_string()));
    put("path", n.path.clone());
    put("ashift", n.ashift.map(|v| v.to_string()));
    put("asize", n.asize.map(|v| v.to_string()));
    put("nparity", n.nparity.map(|v| v.to_string()));
    for (i, c) in n.children.iter().enumerate() {
        flatten(c, &format!("{prefix}.children[{i}]"), out);
    }
}

const TREE_KEYS: [&str; 7] = ["type", "id", "guid", "path", "ashift", "asize", "nparity"];

fn state_num(s: &str) -> &'static str {
    match s {
        "active" => "0",
        "exported" => "1",
        "destroyed" => "2",
        "spare" => "3",
        "l2cache" => "4",
        "uninitialized" => "5",
        "unavail" => "6",
        "potentially_active" => "7",
        _ => "?",
    }
}

/// Compare one vdev file with its zdb dump; returns the number of fields
/// compared.
fn compare_file(name: &str, ours: &ZfsInfo, magic_only: u32, z: &Zdb, clean: bool) -> usize {
    let mut n = 0;
    let zdb_valid: BTreeSet<u8> = z
        .configs
        .iter()
        .filter(|c| !c.bad_cksum)
        .flat_map(|c| c.labels.iter().copied())
        .collect();
    let ours_valid: BTreeSet<u8> = ours.valid_labels.iter().copied().collect();
    assert_eq!(ours_valid, zdb_valid, "{name}: valid labels");
    let zdb_bad: BTreeSet<u8> = z
        .configs
        .iter()
        .filter(|c| c.bad_cksum)
        .flat_map(|c| c.labels.iter().copied())
        .collect();
    let ours_bad: BTreeSet<u8> = ours.damaged_labels.iter().copied().collect();
    assert_eq!(ours_bad, zdb_bad, "{name}: damaged labels");
    n += 2;
    // Configuration: the first valid label (ours) vs zdb's first valid section.
    let cfg = z
        .configs
        .iter()
        .find(|c| !c.bad_cksum)
        .unwrap_or_else(|| panic!("{name}: zdb shows no valid label"));
    let f = &cfg.flat;
    let mut eq = |k: &str, v: Option<String>| {
        assert_eq!(v.as_deref(), f.get(k).map(|s| s.as_str()), "{name}: {k}");
        n += 1;
    };
    eq("name", ours.pool_name.clone());
    eq("version", ours.version.map(|v| v.to_string()));
    eq("txg", ours.config_txg.map(|v| v.to_string()));
    eq("pool_guid", ours.pool_guid.map(|v| v.to_string()));
    eq("hostname", ours.hostname.clone());
    eq("hostid", ours.hostid.map(|v| v.to_string()));
    eq("guid", ours.vdev_guid.map(|v| v.to_string()));
    eq("top_guid", ours.top_guid.map(|v| v.to_string()));
    eq("vdev_children", ours.vdev_children.map(|v| v.to_string()));
    eq(
        "state",
        ours.state.as_deref().map(|s| state_num(s).to_string()),
    );
    let mut tree = BTreeMap::new();
    if let Some(t) = &ours.vdev_tree {
        flatten(t, "vdev_tree", &mut tree);
    }
    let zdb_tree: BTreeMap<String, String> = f
        .iter()
        .filter(|(k, _)| {
            k.starts_with("vdev_tree.") && TREE_KEYS.contains(&k.rsplit('.').next().unwrap())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(tree, zdb_tree, "{name}: vdev tree");
    n += tree.len();
    assert_eq!(
        ours.features_for_read, cfg.features,
        "{name}: features_for_read"
    );
    n += 1;
    // Uberblocks: newest = highest txg (then timestamp). zdb -l -u checks
    // only the magic of each slot, not its checksum: after deliberate damage
    // the reference is the import's choice (`active.txt`), not this list.
    if !clean {
        return n;
    }
    let best = z
        .ubs
        .iter()
        .filter(|u| !u.labels.is_empty())
        .max_by_key(|u| (u.txg, u.timestamp));
    match (&ours.uberblock, best) {
        (None, None) => {}
        (Some(o), Some(b)) => {
            assert_eq!(
                (o.txg, o.timestamp, o.guid_sum),
                (b.txg, b.timestamp, b.guid_sum),
                "{name}: newest uberblock"
            );
            n += 3;
        }
        (o, b) => panic!("{name}: uberblock ours {o:?} zdb {b:?}"),
    }
    // zdb -l -u lists every slot whose magic is right; FSBridge, like the
    // import, also requires the checksum. The two differ on the txg-0
    // template that `vdev_label_init` writes as one 128 KiB block: once real
    // uberblocks land inside that block its checksum no longer matches, but
    // zdb still lists it. So: same magic-valid count as zdb, and every slot
    // we reject is such a txg-0 template.
    let count: usize = z.ubs.iter().map(|u| u.labels.len()).sum();
    assert_eq!(
        magic_only as usize, count,
        "{name}: magic-valid uberblock slots"
    );
    let templates: usize = z
        .ubs
        .iter()
        .filter(|u| u.txg == 0)
        .map(|u| u.labels.len())
        .sum();
    let ours_n = ours.valid_uberblocks as usize;
    assert!(
        ours_n <= count && count - ours_n <= templates,
        "{name}: {ours_n} checksum-valid uberblocks, zdb lists {count} ({templates} txg-0 templates): \
         a rejected slot is not a template"
    );
    n + 2
}

fn active_txg(dir: &Path) -> u64 {
    let t = std::fs::read_to_string(dir.join("active.txt")).unwrap();
    t.lines()
        .find_map(|l| l.trim().strip_prefix("txg = "))
        .unwrap_or_else(|| panic!("no active uberblock in {}:\n{t}", dir.display()))
        .parse()
        .unwrap()
}

fn vdev_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let e = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            !matches!(e, "zdb" | "txt" | "log")
        })
        .collect();
    v.sort();
    v
}

/// Check every vdev file of `dir` against zdb; returns (files, fields).
fn check_pool(pool: &str, dir: &Path, clean: bool) -> (usize, usize) {
    let (mut files, mut fields, mut newest) = (0, 0, 0u64);
    for f in vdev_files(dir) {
        let name = format!("{pool}/{}", f.file_name().unwrap().to_string_lossy());
        let dev = open_device(&f).unwrap();
        let ours = zfs::inspect(dev.as_ref()).unwrap_or_else(|| panic!("{name}: not detected"));
        let r = fsbridge_probe::probe(dev.as_ref()).unwrap();
        assert_eq!(r.kind, fsbridge_probe::FsKind::Zfs, "{name}");
        assert_eq!(r.label, ours.pool_name, "{name}");
        let mut zp = f.clone().into_os_string();
        zp.push(".zdb");
        let z = parse_zdb(&std::fs::read_to_string(&zp).unwrap());
        // Slots with the uberblock magic, checksums not checked: what
        // `zdb -l -u` lists.
        let magic_only = zfs::inspect_opts(dev.as_ref(), false)
            .map(|i| i.valid_uberblocks)
            .unwrap_or(0);
        fields += compare_file(&name, &ours, magic_only, &z, clean);
        files += 1;
        if ours.pool_name.as_deref() == Some(pool) {
            newest = newest.max(ours.uberblock.map(|u| u.txg).unwrap_or(0));
        }
    }
    assert_eq!(
        newest,
        active_txg(dir),
        "{pool}: uberblock selected by the import"
    );
    (files, fields + 1)
}

fn fsbridge_bin() -> PathBuf {
    let st = std::process::Command::new(env!("CARGO"))
        .current_dir(root())
        .args(["build", "-q", "-p", "fsbridge-cli"])
        .status()
        .unwrap();
    assert!(st.success());
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root().join("target"))
        .join("debug/fsbridge")
}

/// First pool where no label configuration was written at the newest txg,
/// so the import can rewind one txg (OpenZFS `vdev_validate`).
fn damage_candidate(out: &Path) -> Option<String> {
    let pools = std::fs::read_to_string(out.join("variants.txt")).ok()?;
    pools.lines().map(str::to_string).find(|p| {
        let v: Vec<ZfsInfo> = vdev_files(&out.join(p))
            .into_iter()
            .map(|f| zfs::inspect(open_device(&f).unwrap().as_ref()).unwrap())
            .collect();
        let newest = v
            .iter()
            .filter_map(|i| i.uberblock.as_ref().map(|u| u.txg))
            .max();
        v.iter()
            .filter(|i| i.vdev_tree.is_some())
            .all(|i| i.config_txg < newest)
    })
}

#[test]
#[ignore = "needs docker (Alpine zfs: ztest + zdb)"]
fn zfs_labels_match_zdb() {
    // `ztest` is random: a draw may have no pool suitable for the damage
    // test below (every pool rewrote a label at its newest txg). Redraw
    // rather than skip that check; a fixed FSBRIDGE_ZFS_FIXTURES set is
    // never redrawn.
    let mut draw = 0;
    let (_tmp, out, damage_pool) = loop {
        draw += 1;
        let (tmp, out) = fixtures();
        if let Some(p) = damage_candidate(&out) {
            break (tmp, out, p);
        }
        eprintln!("draw {draw}: no pool whose labels predate its newest txg; redrawing");
        assert!(
            draw < 5 && std::env::var_os("FSBRIDGE_ZFS_FIXTURES").is_none(),
            "no pool whose labels predate its newest txg after {draw} draw(s)"
        );
    };
    eprintln!(
        "OpenZFS: {}",
        std::fs::read_to_string(out.join("zfs-version.txt"))
            .unwrap_or_default()
            .trim()
    );
    let pools: Vec<String> = std::fs::read_to_string(out.join("variants.txt"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let (mut files, mut fields) = (0, 0);
    for p in &pools {
        let (f, n) = check_pool(p, &out.join(p), true);
        eprintln!("{p}: {f} vdev files, {n} fields identical to zdb");
        files += f;
        fields += n;
    }
    eprintln!("clean pools: {files} vdev files, {fields} fields, 0 differences");

    // Damage: newest uberblock of every data vdev (all 4 labels) and the
    // label-0 configuration of the first one, on a copy. The import can only
    // rewind one txg if no label configuration was written at the newest txg
    // (OpenZFS `vdev_validate` rejects labels newer than the uberblock), so
    // the first pool satisfying that is used.
    let infos = |p: &str| -> Vec<(PathBuf, ZfsInfo)> {
        vdev_files(&out.join(p))
            .into_iter()
            .map(|f| {
                let i = zfs::inspect(open_device(&f).unwrap().as_ref()).unwrap();
                (f, i)
            })
            .collect()
    };
    let pool = damage_pool;
    let pool = pool.as_str();
    let dmg = tempfile::tempdir().unwrap();
    let mut before = 0;
    let mut first = true;
    for (f, info) in infos(pool) {
        let dst = dmg.path().join(f.file_name().unwrap());
        std::fs::copy(&f, &dst).unwrap();
        // Auxiliary devices (spare, l2cache) have no vdev tree and only a
        // txg-0 template uberblock: left intact.
        let (Some(u), Some(tree)) = (info.uberblock, info.vdev_tree) else {
            continue;
        };
        before = before.max(u.txg);
        let mut img = std::fs::read(&dst).unwrap();
        let size = img.len() as u64;
        let al = size - size % (256 << 10);
        let shift = tree.ashift.unwrap().clamp(10, 13);
        for base in [0, 256 << 10, al - (512 << 10), al - (256 << 10)] {
            let off = base + (128 << 10) + (u64::from(u.slot) << shift) + 32;
            img[off as usize] ^= 0x40; // timestamp: only the checksum can tell
        }
        if first {
            img[(16 << 10) + 300] ^= 1;
            first = false;
        }
        std::fs::write(&dst, img).unwrap();
    }
    let st = std::process::Command::new(root().join("scripts/zfs-oracle.sh"))
        .arg(dmg.path())
        .arg(pool)
        .status()
        .unwrap();
    assert!(st.success());
    let (f, n) = check_pool(pool, dmg.path(), false);
    let after = active_txg(dmg.path());
    assert!(
        after < before,
        "damage must make the import pick an older txg"
    );
    eprintln!("damaged {pool}: {f} vdev files, {n} fields identical to zdb; newest txg {before} -> {after} (zdb agrees)");

    // The CLI reports the label and refuses to read files, clearly.
    let bin = fsbridge_bin();
    let img = vdev_files(&out.join("mirror")).remove(0);
    let o = std::process::Command::new(&bin)
        .args(["--json", "probe"])
        .arg(&img)
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let w = &j["whole_device"][0];
    assert_eq!(w["kind"], "zfs");
    assert_eq!(w["label"], "mirror");
    assert!(w["details"]["zfs"]["uberblock"]["txg"].as_u64().unwrap() > 0);
    let o = std::process::Command::new(&bin)
        .arg("ls")
        .arg(format!("{}:/", img.display()))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(10), "{err}");
    assert!(
        err.contains("detected zfs but FSBridge has no read backend"),
        "{err}"
    );
    eprintln!(
        "CLI: probe JSON ok; `ls` refused with exit 10: {}",
        err.trim()
    );

    // Mutation pass over the real vdev files (with and without checksums).
    let mut mutants = 0;
    for p in &pools {
        for (i, f) in vdev_files(&out.join(p)).into_iter().take(2).enumerate() {
            let dev: DeviceRef = open_device(&f).unwrap();
            for no_csum in [false, true] {
                let r = probefuzz::fuzz(dev.clone(), 300, 7 + i as u64, no_csum);
                assert!(r.is_ok(), "{}: panic at iteration {r:?}", f.display());
                mutants += 300;
            }
        }
    }
    eprintln!("mutation: {mutants} mutants, 0 panics");
}
