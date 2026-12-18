//! Btrfs validation against independent oracles, built in a throw-away
//! Alpine container by scripts/make-btrfs-fixtures.sh:
//!
//! * `btrfs restore` (btrfs-progs' userspace reader) for every mkfs image;
//! * the source tree itself (std::fs in the container), accounting for what
//!   `mkfs.btrfs --rootdir` drops (see `mkfs_expected`);
//! * the Linux kernel driver's view of a kernel-written image (compression
//!   properties, prealloc, sparse files, subvolume and snapshot), plus the
//!   kernel's SEEK_DATA/SEEK_HOLE layout for `data_ranges`;
//! * `btrfs check --readonly` must be clean on every image.
//!
//! Run with `cargo test -p fsbridge-btrfs --test lab_btrfs -- --ignored --nocapture`.
//! Set FSBRIDGE_BTRFS_NO_KERNEL=1 to skip the (privileged) kernel image
//! (required when btrfs is not already registered in the host kernel: the
//! script refuses to trigger a module auto-load),
//! FSBRIDGE_BTRFS_REGEN_FIXTURE=1 to refresh tests/fixtures/.
#![cfg(target_os = "linux")]

#[path = "common/mod.rs"]
mod common;

use fsbridge_btrfs::{BtrfsFs, BtrfsOptions};
use fsbridge_core::{FileType, FilesystemReader, ReaderExt, VPath};
use fsbridge_testkit::manifest::{compare, CompareOptions, Manifest};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn open(img: &Path, subvolume: Option<u64>) -> BtrfsFs {
    let dev = fsbridge_block::open_device(img).unwrap();
    BtrfsFs::open_with(
        dev,
        BtrfsOptions {
            subvolume,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("{}: {e}", img.display()))
}

fn load(p: &Path) -> Manifest {
    serde_json::from_slice(&std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())))
        .unwrap()
}

/// Entries of `m` under `prefix/`, re-rooted.
fn subtree(m: &Manifest, prefix: &str) -> Manifest {
    let mut out = Manifest::default();
    let p = format!("{prefix}/");
    for (k, e) in &m.entries {
        if let Some(rest) = k.strip_prefix(&p) {
            let mut e = e.clone();
            e.link_group = e
                .link_group
                .and_then(|g| g.strip_prefix(&p).map(str::to_string));
            out.entries.insert(rest.to_string(), e);
        }
    }
    out
}

/// mkfs.btrfs --rootdir (btrfs-progs 7.3) stores whole seconds only, and
/// does not descend below 32 path components (`deep/d0/.../d30` is the
/// last copied level). `btrfs restore` confirms both on the image.
const MKFS_MAX_COMPONENTS: usize = 32;
fn mkfs_expected(src: &Manifest) -> (Manifest, usize) {
    let mut m = src.clone();
    let before = m.entries.len();
    m.entries
        .retain(|k, _| k.split('/').count() <= MKFS_MAX_COMPONENTS);
    for e in m.entries.values_mut() {
        if let Some((s, _)) = e.mtime {
            e.mtime = Some((s, 0));
        }
    }
    let dropped = before - m.entries.len();
    (m, dropped)
}

const SPECIALS: [&str; 3] = ["modes/blockdev", "modes/chardev", "modes/fifo"];

fn strict() -> CompareOptions {
    CompareOptions {
        mode: true,
        owner: true,
        mtime_granularity_ns: 1,
        xattrs: true,
        hard_links: true,
        dir_mtime: true,
        ignore: vec![],
    }
}

/// `btrfs restore` neither recreates special files nor hard links, and
/// re-stamps the mtime of directories inside nested subvolumes.
fn vs_restore() -> CompareOptions {
    CompareOptions {
        hard_links: false,
        dir_mtime: false,
        ignore: SPECIALS.iter().map(|s| s.to_string()).collect(),
        ..strict()
    }
}

fn check(
    name: &str,
    what: &str,
    exp: &Manifest,
    got: &Manifest,
    o: &CompareOptions,
    n: &mut usize,
) {
    let d = compare(exp, got, o);
    assert!(d.is_empty(), "{name} vs {what}: {d:#?}");
    assert!(!exp.entries.is_empty(), "{name}: {what} oracle is empty");
    eprintln!(
        "{name:12} vs {what:16}: {} entries, 0 differences",
        exp.entries.len()
    );
    *n += exp.entries.len();
}

fn build_lab_binary(root: &Path) -> PathBuf {
    let st = std::process::Command::new(env!("CARGO"))
        .current_dir(root)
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
    root.join("target/x86_64-unknown-linux-musl/release/fsbridge-lab")
}

/// Parse `xfs_io -c "seek -a -r 0"` output into data ranges per file.
fn seek_ranges(txt: &str, size_of: impl Fn(&str) -> u64) -> Vec<(String, Vec<(u64, u64)>)> {
    let mut out = Vec::new();
    for block in txt.split("== ").filter(|b| !b.trim().is_empty()) {
        let mut lines = block.lines();
        let name = lines.next().unwrap().trim().to_string();
        let marks: Vec<(String, u64)> = lines
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                let w = it.next()?;
                let v = it.next()?.parse().ok()?;
                (w == "DATA" || w == "HOLE").then(|| (w.to_string(), v))
            })
            .collect();
        let size = size_of(&name);
        let mut ranges = Vec::new();
        for (i, (w, v)) in marks.iter().enumerate() {
            if w == "DATA" {
                let end = marks.get(i + 1).map(|m| m.1).unwrap_or(size);
                ranges.push((*v, end - v));
            }
        }
        out.push((name, ranges));
    }
    out
}

/// Device numbers vs stat(2) on the mounted volume (kernel layout on disk:
/// major << 20 | minor; FSBridge's normalized form: major << 32 | minor).
fn check_devnodes(fs: &dyn FilesystemReader, list: &Path) {
    let devs = std::fs::read_to_string(list).unwrap();
    for line in devs.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let name = f[0].rsplit('/').next().unwrap();
        let (ma, mi) = (
            u64::from_str_radix(f[1], 16).unwrap(),
            u64::from_str_radix(f[2], 16).unwrap(),
        );
        let n = fs
            .resolve(&VPath::parse(&format!("/modes/{name}")).unwrap(), false)
            .unwrap();
        let md = fs.metadata(n).unwrap();
        assert!(matches!(
            md.file_type,
            FileType::CharDevice | FileType::BlockDevice
        ));
        assert_eq!(md.rdev, Some((ma << 32) | mi), "{name}");
    }
    eprintln!(
        "device numbers: {} nodes match stat(2)",
        devs.lines().count()
    );
}

#[test]
#[ignore = "needs docker"]
fn btrfs_images_match_independent_oracles() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let p = fsbridge_testkit::dataset::Profile {
        many_files: 60,
        big_file_mib: 3,
        git: false,
        ..Default::default()
    };
    fsbridge_testkit::dataset::generate(&src, &p).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let lab = build_lab_binary(&root);
    let out = dir.path().join("img");
    let mut cmd = std::process::Command::new(root.join("scripts/make-btrfs-fixtures.sh"));
    cmd.arg(&src).arg(&out).arg(&lab);
    let kernel = std::env::var_os("FSBRIDGE_BTRFS_NO_KERNEL").is_none();
    if !kernel {
        cmd.arg("--no-kernel");
    }
    assert!(cmd.status().unwrap().success(), "fixture build failed");

    let src_m = load(&out.join("src.oracle.json"));
    let (expected, dropped) = mkfs_expected(&src_m);
    eprintln!(
        "source: {} entries ({dropped} below mkfs' depth limit)",
        src_m.entries.len()
    );
    let src_opts = CompareOptions {
        mtime_granularity_ns: 1,
        ..strict()
    };
    let mut total = 0usize;
    for name in [
        "default",
        "n4k-xxhash",
        "n64k-sha256",
        "blake2",
        "zlib",
        "lzo",
        "zstd",
        "dup",
        "mixed",
        "subvol",
    ] {
        let img = out.join(format!("{name}.img"));
        let fs = open(&img, None);
        assert!(
            fs.info().warnings.is_empty(),
            "{name}: {:?}",
            fs.info().warnings
        );
        let got = common::manifest_of_reader(&fs);
        let mut o = vs_restore();
        if name == "subvol" {
            // btrfs restore leaves directories below a nested subvolume's
            // root (links/sub) with its own uid and current time; the
            // source-tree comparison below covers them.
            o.ignore.push("links/sub".into());
        }
        check(
            name,
            "btrfs restore",
            &load(&out.join(format!("{name}.oracle.json"))),
            &got,
            &o,
            &mut total,
        );
        check(name, "source tree", &expected, &got, &src_opts, &mut total);
    }

    // mkfs.btrfs --rootdir (7.3) stores rdev 0 for device nodes (the
    // kernel image below checks real device numbers).
    let fs = open(&out.join("default.img"), None);
    for name in ["chardev", "blockdev"] {
        let n = fs
            .resolve(&VPath::parse(&format!("/modes/{name}")).unwrap(), false)
            .unwrap();
        assert_eq!(fs.metadata(n).unwrap().rdev, Some(0), "{name}");
    }

    // Default subvolume (binary/) is the root; subvolume 5 is the top level.
    let fs = open(&out.join("defsubvol.img"), None);
    assert!(fs
        .info()
        .warnings
        .iter()
        .any(|w| w.contains("default subvolume")));
    let got = common::manifest_of_reader(&fs);
    check(
        "defsubvol",
        "source binary/",
        &subtree(&expected, "binary"),
        &got,
        &src_opts,
        &mut total,
    );
    let top = common::manifest_of_reader(&open(&out.join("defsubvol.img"), Some(5)));
    check(
        "defsubvol@5",
        "source tree",
        &expected,
        &top,
        &src_opts,
        &mut total,
    );
    check(
        "defsubvol@5",
        "btrfs restore -r5",
        &load(&out.join("defsubvol-top.oracle.json")),
        &top,
        &vs_restore(),
        &mut total,
    );

    // DUP data: damage the first copy of a data block; the reader must
    // detect it via the data checksum and use the second copy.
    {
        let img = out.join("dup.img");
        let fs = open(&img, None);
        let n = fs
            .resolve(&VPath::parse("/binary/random_1m.bin").unwrap(), false)
            .unwrap();
        let good = fs.read_all(n, 2 << 20).unwrap();
        let mut raw = std::fs::read(&img).unwrap();
        let copies: Vec<usize> = (0..raw.len() / 4096)
            .map(|i| i * 4096)
            .filter(|&o| raw[o..o + 64] == good[..64])
            .collect();
        assert_eq!(copies.len(), 2, "expected two DUP copies");
        raw[copies[0] + 10] ^= 0xFF;
        let bad = out.join("dup-damaged.img");
        std::fs::write(&bad, &raw).unwrap();
        drop(raw);
        let fs = open(&bad, None);
        let n = fs
            .resolve(&VPath::parse("/binary/random_1m.bin").unwrap(), false)
            .unwrap();
        assert_eq!(fs.read_all(n, 2 << 20).unwrap(), good);
        let fs = BtrfsFs::open_with(
            fsbridge_block::open_device(&bad).unwrap(),
            BtrfsOptions {
                verify_data_checksums: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(fs.read_all(n, 2 << 20).unwrap(), good);
        eprintln!("dup data: damaged first copy detected, second copy used");
    }

    // Read-only subvolume flag.
    let fs = open(&out.join("subvol.img"), None);
    let svs = fs.subvolumes();
    assert_eq!(svs.len(), 4, "{svs:?}");
    assert_eq!(svs.iter().filter(|(s, _)| s.read_only).count(), 1);

    // Small image (also the committed fixture).
    let small = out.join("small.img");
    let got = common::manifest_of_reader(&open(&small, None));
    let small_src = load(&out.join("small.src.oracle.json"));
    check(
        "small",
        "source tree",
        &mkfs_expected(&small_src).0,
        &got,
        &src_opts,
        &mut total,
    );
    check(
        "small",
        "btrfs restore",
        &load(&out.join("small.oracle.json")),
        &got,
        &vs_restore(),
        &mut total,
    );
    if std::env::var_os("FSBRIDGE_BTRFS_REGEN_FIXTURE").is_some() {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        std::fs::create_dir_all(&fx).unwrap();
        let sd = common::SparseDevice::from_image(&std::fs::read(&small).unwrap());
        std::fs::write(fx.join("small-lzo.btrfs.zz"), sd.pack()).unwrap();
        std::fs::copy(
            out.join("small.src.oracle.json"),
            fx.join("small.source.json"),
        )
        .unwrap();
        eprintln!("fixture regenerated ({} non-zero blocks)", sd.blocks.len());
    }

    if kernel {
        let img = out.join("kernel.img");
        let fs = Arc::new(open(&img, None));
        assert_eq!(fs.info().label.as_deref(), Some("FSBK"));
        let got = common::manifest_of_reader(fs.as_ref());
        check(
            "kernel",
            "kernel driver",
            &load(&out.join("kernel.oracle.json")),
            &got,
            &strict(),
            &mut total,
        );
        check_devnodes(fs.as_ref(), &out.join("kernel.devnodes.txt"));
        // Data layout vs the kernel's SEEK_DATA/SEEK_HOLE (prealloc = hole).
        let seek = std::fs::read_to_string(out.join("kernel.seek.txt")).unwrap();
        let size_of = |p: &str| fs.stat_path(&VPath::parse(p).unwrap(), false).unwrap().size;
        let files = seek_ranges(&seek, size_of);
        for (p, expect) in &files {
            let n = fs.resolve(&VPath::parse(p).unwrap(), false).unwrap();
            let got = fs.data_ranges(n).unwrap().unwrap();
            assert_eq!(&got, expect, "data_ranges {p}");
        }
        eprintln!(
            "data_ranges: {} files match the kernel's SEEK_DATA/SEEK_HOLE",
            files.len()
        );
        // Random access across extent boundaries of a compressed file.
        let n = fs
            .resolve(&VPath::parse("/comp-zstd/repetitive.txt").unwrap(), false)
            .unwrap();
        let whole = fs.read_all(n, 64 << 20).unwrap();
        for (off, len) in [
            (0u64, 1usize),
            (131_071, 3),
            (131_072 * 5 + 17, 200_000),
            (whole.len() as u64 - 5, 5),
        ] {
            let mut b = vec![0u8; len];
            let k = fs.read_at(n, off, &mut b).unwrap();
            assert_eq!(&b[..k], &whole[off as usize..off as usize + k]);
        }
    }
    eprintln!("TOTAL: {total} entries compared, 0 differences");
}
