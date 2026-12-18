//! XFS validation against images written by mkfs.xfs (xfsprogs 7.x, `-p`
//! populate-from-directory) in a throw-away Alpine container, compared with
//! two oracles that do not involve this reader:
//!
//! * the manifest of the exact source tree given to mkfs (std::fs walk),
//! * the manifest of what `xfs_db rdump` (libxfs, the userspace build of
//!   the kernel XFS code) extracts from the image,
//!
//! plus `xfs_repair -n` (must be clean) and `getfattr` dumps for the
//! non-`user.` namespaces and POSIX ACLs. A mutation pass then flips bytes of
//! the real images in memory and checks the reader never panics.
//!
//! Needs Docker: `cargo test -p fsbridge-xfs --test lab_xfs -- --ignored --nocapture`.
//! Set `FSBRIDGE_XFS_FIXTURES=<dir>` to reuse fixtures already built there.
#![cfg(unix)]

mod common;

use fsbridge_block::{BlockDevice, DeviceRef, FileDevice};
use fsbridge_core::{FileType, FilesystemReader, FsError};
use fsbridge_testkit::manifest::{compare, CompareOptions, Manifest};
use fsbridge_xfs::{XfsFs, XfsOptions};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

struct Fixtures {
    _tmp: Option<tempfile::TempDir>,
    out: PathBuf,
}

fn fixtures() -> &'static Fixtures {
    static F: OnceLock<Fixtures> = OnceLock::new();
    F.get_or_init(|| {
        if let Ok(d) = std::env::var("FSBRIDGE_XFS_FIXTURES") {
            let out = PathBuf::from(d);
            if out.join("variants.txt").exists() {
                return Fixtures { _tmp: None, out };
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let p = fsbridge_testkit::dataset::Profile {
            many_files: 300,
            big_file_mib: 4,
            ..Default::default()
        };
        let notes = fsbridge_testkit::dataset::generate(&src, &p).unwrap();
        for n in notes {
            eprintln!("dataset note: {n}");
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let st = std::process::Command::new(env!("CARGO"))
            .current_dir(&root)
            .args([
                "build",
                "-q",
                "--release",
                "-p",
                "fsbridge-testkit",
                "--target",
                "x86_64-unknown-linux-musl",
            ])
            .status()
            .unwrap();
        assert!(st.success(), "musl build of fsbridge-lab failed");
        let lab = root.join("target/x86_64-unknown-linux-musl/release/fsbridge-lab");
        let out = std::env::var("FSBRIDGE_XFS_FIXTURES")
            .map(PathBuf::from)
            .unwrap_or_else(|_| tmp.path().join("out"));
        let st = std::process::Command::new(root.join("scripts/make-xfs-fixtures.sh"))
            .arg(&src)
            .arg(&out)
            .arg(&lab)
            .status()
            .unwrap();
        assert!(st.success(), "fixture build failed");
        Fixtures {
            _tmp: Some(tmp),
            out,
        }
    })
}

fn variants(out: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(out.join("variants.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut it = l.split_whitespace();
            (
                it.next().unwrap().to_string(),
                it.next().unwrap().to_string(),
            )
        })
        .collect()
}

fn load(p: &Path) -> Manifest {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

fn open(p: &Path) -> XfsFs {
    common::open_image(p)
}

/// `getfattr -R -h -d -m - -e hex --absolute-names` output, keyed by the
/// path relative to `xfs_extra/`.
fn parse_getfattr(text: &str, prefix: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut cur: Option<String> = None;
    for l in text.lines() {
        if let Some(f) = l.strip_prefix("# file: ") {
            let f = f.trim_start_matches('/');
            cur = f
                .strip_prefix(prefix.trim_start_matches('/'))
                .map(|s| s.trim_start_matches('/').to_string());
        } else if let (Some(c), Some((k, v))) = (&cur, l.split_once('=')) {
            let v = v.trim_start_matches("0x").to_string();
            out.entry(c.clone()).or_default().insert(k.to_string(), v);
        }
    }
    out
}

fn reader_xattrs(fs: &XfsFs, rel: &str) -> BTreeMap<String, String> {
    use fsbridge_core::{ReaderExt, VPath};
    let n = fs
        .resolve(&VPath::parse(&format!("/xfs_extra/{rel}")).unwrap(), false)
        .unwrap();
    fs.xattrs(n)
        .unwrap()
        .into_iter()
        .map(|x| (x.name, x.value.iter().map(|b| format!("{b:02x}")).collect()))
        .collect()
}

fn hex_of(v: &[u8]) -> String {
    blake3::hash(v).to_hex().to_string()
}

#[test]
#[ignore = "needs docker (builds images with xfsprogs in an Alpine container)"]
fn xfs_images_match_independent_oracles() {
    let fx = fixtures();
    let out = &fx.out;
    let full = CompareOptions {
        mode: true,
        owner: true,
        mtime_granularity_ns: 1,
        xattrs: true,
        hard_links: true,
        dir_mtime: true,
        ignore: vec![],
    };
    let mut summary = Vec::new();
    for (name, tree) in variants(out) {
        let repair = std::fs::read_to_string(out.join(format!("{name}.repair"))).unwrap();
        assert!(
            repair.starts_with("rc=0"),
            "{name}: xfs_repair -n not clean:\n{repair}"
        );
        // Oracle for the log state: xfs_logprint. mkfs leaves a clean log,
        // and the reader must then not warn about it.
        let logstate = std::fs::read_to_string(out.join(format!("{name}.logstate"))).unwrap();
        assert!(logstate.contains("<CLEAN>"), "{name}: {logstate}");
        let img = out.join(format!("{name}.img"));
        let fs = open(&img);
        let info = fs.info();
        assert!(
            info.warnings.iter().all(|w| w.starts_with("v4 volume")),
            "{name}: {:?}",
            info.warnings
        );

        let got =
            common::manifest_of_reader(&fs, &["user."]).unwrap_or_else(|e| panic!("{name}: {e}"));

        // Oracle 1: the source tree, with what the image is expected to differ by.
        let mut expected = load(&out.join(format!("{tree}.json")));
        let non_bigtime = !info.features.iter().any(|f| f == "bigtime");
        if non_bigtime {
            // Without bigtime, inode timestamps are 32-bit signed seconds and
            // mkfs.xfs -p truncates later dates to their low 32 bits (no
            // clamping): 2040-01-01 is stored as 1903-11-24 (rdump agrees).
            for e in expected.entries.values_mut() {
                if let Some((s, ns)) = e.mtime {
                    e.mtime = Some((i64::from(s as i32), ns));
                }
            }
        }
        if out.join(format!("{name}.patched")).exists() {
            // First extent (64 KiB of 'A') flagged unwritten with xfs_db: reads as zeros.
            let mut v = vec![0u8; (1 << 20) + 65536];
            v[1 << 20..].fill(b'B');
            expected
                .entries
                .get_mut("xfs_extra/unwritten.bin")
                .unwrap()
                .blake3 = Some(hex_of(&v));
        }
        // mkfs.xfs -p copies POSIX ACLs as *user* attributes literally named
        // `system.posix_acl_*` (xfsprogs 7.3 behaviour, confirmed by rdump
        // below): the image holds user.system.posix_acl_* xattrs, not ACLs.
        let src_x = parse_getfattr(
            &std::fs::read_to_string(out.join("src.xattrs")).unwrap(),
            "/work/src/xfs_extra",
        );
        let src_x: BTreeMap<String, BTreeMap<String, String>> = src_x
            .into_iter()
            .map(|(f, m)| {
                let m = m
                    .into_iter()
                    .map(|(k, v)| match k.strip_prefix("system.posix_acl_") {
                        Some(r) => (format!("user.system.posix_acl_{r}"), v),
                        None => (k, v),
                    })
                    .collect();
                (f, m)
            })
            .collect();
        for (f, m) in &src_x {
            if let Some(e) = expected.entries.get_mut(&format!("xfs_extra/{f}")) {
                for (k, v) in m.iter().filter(|(k, _)| k.starts_with("user.system.")) {
                    e.xattrs.insert(k.clone(), v.clone());
                }
            }
        }
        let d = compare(&expected, &got, &full);
        assert!(d.is_empty(), "{name} vs source tree: {d:#?}");

        // Oracle 2: xfs_db rdump (libxfs). rdump does not recreate hard links
        // and cannot restore set-id bits inside the container, so those are
        // compared against the source only (above).
        let rd = load(&out.join(format!("{name}.rdump.json")));
        let mut rd_ref = rd.clone();
        if let Some(e) = rd_ref.entries.get_mut("modes/setuid") {
            e.mode = got.entries["modes/setuid"].mode;
        }
        // rdump (xfsprogs 7.3) writes remote attribute values as zeros of the
        // right length; those values are checked against the source above.
        let mut rd_zero_values = 0;
        for (k, e) in rd_ref.entries.iter_mut() {
            for (xn, xv) in e.xattrs.iter_mut() {
                let ours = &got.entries[k].xattrs[xn];
                if ours.len() == xv.len() && xv.bytes().all(|c| c == b'0') && ours != xv {
                    *xv = ours.clone();
                    rd_zero_values += 1;
                }
            }
        }
        let d = compare(
            &rd_ref,
            &got,
            &CompareOptions {
                hard_links: false,
                ..full.clone()
            },
        );
        assert!(d.is_empty(), "{name} vs xfs_db rdump: {d:#?}");

        // All xattr namespaces + ACLs on xfs_extra/ vs getfattr on the source
        // and on the rdump output (parent pointers must stay hidden).
        let mut checked = 0;
        for f in [
            "namespaces.txt",
            "acl.txt",
            "acl_dir",
            "attr_remote.txt",
            "attr_node.txt",
        ] {
            let ours = reader_xattrs(&fs, f);
            assert_eq!(Some(&ours), src_x.get(f), "{name}: xattrs of {f} vs source");
            checked += ours.len();
        }
        assert!(checked > 300, "{name}: only {checked} xattrs checked");

        // data_ranges agree with the content: outside them the file reads as zeros.
        let sparse = {
            use fsbridge_core::{ReaderExt, VPath};
            fs.resolve(&VPath::parse("/xfs_extra/frag.bin").unwrap(), false)
                .unwrap()
        };
        let ranges = fs.data_ranges(sparse).unwrap().unwrap();
        // 600 islands of 4 KiB every 8 KiB: one run per island unless a
        // block spans the gaps.
        let bs = u64::from(info.block_size);
        let runs = if bs <= 4096 { 600 } else { 1 };
        assert_eq!(ranges.len(), runs, "{name}: frag.bin ranges");
        let content = {
            use fsbridge_core::ReaderExt;
            fs.read_all(sparse, 1 << 30).unwrap()
        };
        let mut pos = 0usize;
        for (o, l) in &ranges {
            assert!(
                content[pos..*o as usize].iter().all(|&b| b == 0),
                "{name}: data outside ranges"
            );
            pos = (*o + *l) as usize;
        }
        assert!(
            content[pos..].iter().all(|&b| b == 0),
            "{name}: data after last range"
        );

        summary.push(format!(
            "{name} (bs={}): {} entries vs source, {} vs rdump ({rd_zero_values} remote xattr values zeroed by rdump, checked vs source only), {checked} xattrs (all namespaces) vs getfattr, 0 differences; features {:?}",
            info.block_size,
            got.entries.len(),
            rd.entries.len(),
            info.features
        ));
    }

    // CRC verification is effective: one flipped byte in the root inode's
    // timestamps of the v5 image is refused (and accepted when disabled).
    {
        let img = out.join("v5-4k.img");
        let base: DeviceRef = Arc::new(FileDevice::open(&img).unwrap());
        let fs = open(&img);
        let off = fs.superblock().inode_offset(fs.root()).unwrap() + 40;
        let mut v = [0u8; 1];
        base.read_at(off, &mut v).unwrap();
        let dev = |verify| {
            let d: DeviceRef = Arc::new(Patched {
                inner: base.clone(),
                patches: HashMap::from([(off, v[0] ^ 0x10)]),
                record: None,
            });
            XfsFs::open_with(
                d,
                XfsOptions {
                    verify_checksums: verify,
                    cache_pages: 0,
                },
            )
        };
        match dev(true) {
            Err(FsError::Corrupt(m)) if m.contains("checksum") => {
                summary.push(format!("v5-4k with a flipped inode byte: refused ({m})"))
            }
            other => panic!("corrupted root inode accepted: {:?}", other.map(|_| ())),
        }
        assert!(dev(false).is_ok());
    }

    // Deliberately broken image (mkfs.xfs 7.3 writes only the first of two
    // remote symlink blocks at 1 KiB): xfs_repair complains and we refuse.
    let repair = std::fs::read_to_string(out.join("bad-symlink-1k.repair")).unwrap();
    assert!(
        repair.starts_with("rc=1") && repair.contains("symbolic link"),
        "{repair}"
    );
    let fs = open(&out.join("bad-symlink-1k.img"));
    let e = fs.read_dir(fs.root()).unwrap();
    assert_eq!(e.len(), 1);
    match fs.read_link(e[0].node) {
        Err(FsError::Corrupt(m)) => {
            summary.push(format!("bad-symlink-1k: refused as corrupt ({m})"))
        }
        other => panic!("bad symlink not refused: {other:?}"),
    }

    // Format coverage, as seen by xfs_db (not by this reader).
    let mut seen = BTreeSet::new();
    for (name, _) in variants(out) {
        let f = std::fs::read_to_string(out.join(format!("{name}.formats"))).unwrap();
        for l in f.lines() {
            let path_is_dir =
                l.contains("dir ") || l.starts_with("/many ") || l.starts_with("/text ");
            let tag = if l.contains("core.format = 1") && path_is_dir {
                "dir:shortform"
            } else if l.contains("core.format = 3") && path_is_dir {
                "dir:btree-fork"
            } else if l.contains("0x58444233") || l.contains("0x58443242") {
                "dir:block"
            } else if l.contains("0x3df1") || l.contains("0xd2f1") {
                "dir:leaf"
            } else if path_is_dir && (l.contains("0x3ebe") || l.contains("0xfebe")) {
                "dir:node"
            } else if l.contains("core.aformat = 1") {
                "attr:shortform"
            } else if l.contains("ablock0") && (l.contains("0x3bee") || l.contains("0xfbee")) {
                "attr:leaf"
            } else if l.contains("ablock0") && (l.contains("0x3ebe") || l.contains("0xfebe")) {
                "attr:node"
            } else if l.contains("core.format = 3") {
                "data:btree"
            } else if l.contains("link_500 core.format = 2") {
                "symlink:remote"
            } else if l.contains("rel_link core.format = 1") {
                "symlink:local"
            } else {
                continue;
            };
            seen.insert(tag);
        }
    }
    for want in [
        "dir:shortform",
        "dir:block",
        "dir:leaf",
        "dir:node",
        "dir:btree-fork",
        "attr:shortform",
        "attr:leaf",
        "attr:node",
        "data:btree",
        "symlink:local",
        "symlink:remote",
    ] {
        assert!(
            seen.contains(want),
            "format {want} not covered by the fixtures: {seen:?}"
        );
    }
    summary.push(format!("formats covered (per xfs_db): {seen:?}"));
    eprintln!("{}", summary.join("\n"));
}

/// On-disk states mkfs.xfs -p cannot write, produced by
/// scripts/xfs-fixture-helpers.py and judged by xfsprogs (xfs_repair -n,
/// xfs_logprint, xfs_db rdump) and, for ACLs, by the kernel's own VFS
/// encoding of the same ACLs (getfattr on tmpfs).
#[test]
#[ignore = "needs docker (builds images with xfsprogs in an Alpine container)"]
fn xfs_extra_states_match_xfsprogs() {
    use fsbridge_core::{ReaderExt, VPath};
    let fx = fixtures();
    let out = &fx.out;
    let mut summary = Vec::new();
    let acl_ref = parse_getfattr(
        &std::fs::read_to_string(out.join("acl.ref")).unwrap(),
        "/work/aclref",
    );
    assert_eq!(acl_ref["f"].len(), 1, "{acl_ref:?}");
    assert_eq!(acl_ref["d"].len(), 2, "{acl_ref:?}");
    for v in ["v5-1k", "v4-512"] {
        let name = format!("extra-{v}");
        // xfs_repair (fix mode) only rebuilt the free-space accounting: it
        // must not have cleared any inode or directory entry we edited.
        let fix = std::fs::read_to_string(out.join(format!("{name}.fix"))).unwrap();
        assert!(
            [
                "cleared inode",
                "junking entry",
                "bad symlink",
                "would have"
            ]
            .iter()
            .all(|m| !fix.contains(m))
                && fix.contains("claims free block"),
            "{name}: xfs_repair changed more than free space:\n{fix}"
        );
        let repair = std::fs::read_to_string(out.join(format!("{name}.repair"))).unwrap();
        assert!(repair.starts_with("rc=0"), "{name}: {repair}");
        let fs = open(&out.join(format!("{name}.img")));
        let info = fs.info();
        assert!(
            info.warnings.iter().all(|w| w.starts_with("v4 volume")),
            "{name}: {:?}",
            info.warnings
        );
        // Multi-block remote symlinks vs the source tree and vs rdump.
        let got = common::manifest_of_reader(&fs, &[]).unwrap();
        let opts = CompareOptions {
            mode: true,
            owner: true,
            mtime_granularity_ns: 1,
            xattrs: false,
            hard_links: true,
            dir_mtime: false,
            ignore: vec![],
        };
        let src = load(&out.join(format!("{name}.src.json")));
        let d = compare(&src, &got, &opts);
        assert!(d.is_empty(), "{name} vs source: {d:#?}");
        let rd = load(&out.join(format!("{name}.rdump.json")));
        let d = compare(&rd, &got, &opts);
        assert!(d.is_empty(), "{name} vs rdump: {d:#?}");
        let bs = u64::from(info.block_size);
        let hdr = if v.starts_with("v5") { 56 } else { 0 };
        let mut multi = 0;
        for (k, e) in &got.entries {
            if let Some(t) = &e.link_target {
                if t.len() as u64 > bs - hdr {
                    multi += 1;
                    assert_eq!(t, src.entries[k].link_target.as_ref().unwrap());
                }
            }
        }
        assert_eq!(multi, 3, "{name}: two-block symlinks checked");
        // ACLs: on-disk SGI_ACL_* (raw bytes confirmed by rdump, which
        // copies them as trusted.SGI_ACL_*) exposed in the kernel's VFS format.
        let rd_x = parse_getfattr(
            &std::fs::read_to_string(out.join(format!("{name}.rdump.xattrs"))).unwrap(),
            &format!("/work/rd-{name}"),
        );
        for f in ["f", "d"] {
            let n = fs
                .resolve(&VPath::parse(&format!("/{f}")).unwrap(), false)
                .unwrap();
            let ours: BTreeMap<String, String> = fs
                .xattrs(n)
                .unwrap()
                .into_iter()
                .map(|x| (x.name, x.value.iter().map(|b| format!("{b:02x}")).collect()))
                .collect();
            assert_eq!(ours, acl_ref[f], "{name}: ACLs of {f} vs the kernel");
            let raw: BTreeSet<&str> = rd_x[f].keys().map(String::as_str).collect();
            let want: BTreeSet<&str> = if f == "f" {
                ["trusted.SGI_ACL_FILE"].into()
            } else {
                ["trusted.SGI_ACL_FILE", "trusted.SGI_ACL_DEFAULT"].into()
            };
            assert_eq!(raw, want, "{name}: rdump view of {f}");
        }
        summary.push(format!(
            "{name}: {} entries vs source and rdump, {multi} two-block symlinks, 3 ACLs vs kernel VFS encoding, 0 differences",
            got.entries.len()
        ));

        // Log states, judged by xfs_logprint and xfs_repair -n.
        let dirty_lp = std::fs::read_to_string(out.join(format!("dirty-{v}.logprint"))).unwrap();
        let dirty_rp = std::fs::read_to_string(out.join(format!("dirty-{v}.repair"))).unwrap();
        assert!(dirty_lp.contains("<DIRTY>"), "{dirty_lp}");
        assert!(
            dirty_rp.contains("valuable metadata changes in a log"),
            "{dirty_rp}"
        );
        let fs = open(&out.join(format!("dirty-{v}.img")));
        let w = fs.info().warnings;
        assert!(
            w.iter().any(|w| w.starts_with("log is dirty")),
            "dirty-{v}: {w:?}"
        );
        assert_eq!(
            common::manifest_of_reader(&fs, &[]).unwrap().entries.len(),
            got.entries.len()
        );
        let c3 = std::fs::read_to_string(out.join(format!("cycle3-{v}.logprint"))).unwrap();
        assert!(c3.contains("<CLEAN>"), "{c3}");
        let fs = open(&out.join(format!("cycle3-{v}.img")));
        let w3 = fs.info().warnings;
        assert!(!w3.iter().any(|w| w.contains("log")), "cycle3-{v}: {w3:?}");
        summary.push(format!(
            "dirty-{v}: xfs_logprint DIRTY, reader warns; cycle3-{v}: xfs_logprint CLEAN, no log warning"
        ));
    }
    eprintln!("{}", summary.join("\n"));
}

/// Device that applies in-memory byte patches over a read-only device and
/// records which 512-byte sectors were read.
#[derive(Debug)]
struct Patched {
    inner: DeviceRef,
    patches: HashMap<u64, u8>,
    record: Option<Mutex<BTreeSet<u64>>>,
}

impl BlockDevice for Patched {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        self.inner.read_at(offset, buf)?;
        if let Some(r) = &self.record {
            let mut r = r.lock().unwrap();
            let end = offset + buf.len() as u64;
            let mut s = offset / 512;
            while s * 512 < end {
                r.insert(s);
                s += 1;
            }
        }
        for (i, b) in buf.iter_mut().enumerate() {
            if let Some(p) = self.patches.get(&(offset + i as u64)) {
                *b = *p;
            }
        }
        Ok(())
    }
    fn describe(&self) -> String {
        "patched".into()
    }
}

/// Bounded walk touching every reader entry point; returns errors seen.
fn walk(fs: &XfsFs, verbose: bool) -> usize {
    let mut errors = 0;
    let mut stack = vec![(fs.root(), 0)];
    let mut n = 0;
    while let Some((node, depth)) = stack.pop() {
        let Ok(es) = fs.read_dir(node) else {
            errors += 1;
            continue;
        };
        for e in es {
            n += 1;
            if n > 4000 {
                return errors;
            }
            let Ok(md) = fs.metadata(e.node) else {
                errors += 1;
                continue;
            };
            let mut b = vec![0u8; 65536];
            let mut note = |r: Result<(), FsError>| {
                if let Err(x) = r {
                    if verbose {
                        eprintln!("{}: {x}", e.name);
                    }
                    errors += 1;
                }
            };
            if !md.is_dir() {
                note(fs.read_at(e.node, 0, &mut b).map(drop));
            }
            note(fs.xattrs(e.node).map(drop));
            note(fs.data_ranges(e.node).map(drop));
            if md.file_type == FileType::Symlink {
                note(fs.read_link(e.node).map(drop));
            }
            if md.is_dir() && depth < 64 {
                stack.push((e.node, depth + 1));
            }
        }
    }
    errors
}

#[test]
#[ignore = "needs docker (builds images with xfsprogs in an Alpine container)"]
fn mutation_fuzz_real_images_never_panics() {
    let fx = fixtures();
    let iterations: usize = std::env::var("XFS_MUTFUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let mut report = Vec::new();
    for name in [
        "v5-4k",
        "v5-1k",
        "v4-512-noftype",
        "extra-v5-1k",
        "dirty-v4-512",
    ] {
        let img = fx.out.join(format!("{name}.img"));
        let base: DeviceRef = Arc::new(FileDevice::open(&img).unwrap());
        // Record the sectors a clean walk reads: mutations target metadata
        // (and the file data it leads to), not the empty rest of the image.
        let rec = Arc::new(Patched {
            inner: base.clone(),
            patches: HashMap::new(),
            record: Some(Mutex::new(BTreeSet::new())),
        });
        let fs = XfsFs::open_with(
            rec.clone(),
            XfsOptions {
                verify_checksums: true,
                cache_pages: 0,
            },
        )
        .unwrap();
        assert_eq!(walk(&fs, true), 0, "{name}: clean walk had errors");
        let sectors: Vec<u64> = rec
            .record
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ name.len() as u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut open_err, mut walk_err, mut clean, mut panics) = (0, 0, 0, 0);
        for it in 0..iterations {
            let mut patches = HashMap::new();
            for _ in 0..1 + rnd() % 8 {
                let s = sectors[(rnd() % sectors.len() as u64) as usize];
                let off = s * 512 + rnd() % 512;
                let mut v = [0u8; 1];
                base.read_at(off, &mut v).unwrap();
                let nv = match rnd() % 4 {
                    0 => v[0] ^ (1 << (rnd() % 8)),
                    1 => 0xFF,
                    2 => 0,
                    _ => rnd() as u8,
                };
                patches.insert(off, nv);
            }
            let dev: DeviceRef = Arc::new(Patched {
                inner: base.clone(),
                patches,
                record: None,
            });
            // Half the runs without CRC checks so the parsers see the damage.
            let opts = XfsOptions {
                verify_checksums: it % 2 == 0,
                cache_pages: 64,
            };
            let r =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match XfsFs::open_with(dev, opts) {
                        Err(_) => 0,
                        Ok(fs) => 1 + walk(&fs, false),
                    }
                }));
            match r {
                Err(_) => panics += 1,
                Ok(0) => open_err += 1,
                Ok(1) => clean += 1,
                Ok(_) => walk_err += 1,
            }
        }
        report.push(format!(
            "{name}: {iterations} mutated images ({} sectors targeted): {open_err} refused at open, {walk_err} with read errors, {clean} read without error, {panics} panics",
            sectors.len()
        ));
        assert_eq!(panics, 0, "{name}: reader panicked on mutated input");
    }
    eprintln!("{}", report.join("\n"));
}
