//! Multi-device Btrfs (RAID1, RAID10, RAID0, RAID1C3, SINGLE over two
//! devices, RAID5) and subvolume selection against the Linux kernel driver.
//!
//! scripts/make-btrfs-multidev-fixtures.sh builds the volumes over
//! loop-attached disposable image files in a throw-away container,
//! populates them through the kernel (mkfs.btrfs --rootdir is single-device
//! only) and records the read-only kernel mount of the top level and of
//! every subvolume, plus `btrfs subvolume list`. FSBridge must match all of
//! them, also when a member is missing (degraded, while a copy remains) and
//! when copies are damaged on purpose (checksum fallback to the mirror);
//! and it must refuse with an explicit error when no complete copy is left,
//! for RAID5/6 data, and for a device of another filesystem.
//!
//! Needs Docker (`--privileged`, only to attach the image files to loop
//! devices inside the container) and btrfs already registered in the host
//! kernel: otherwise the test prints SKIPPED (fails with
//! FSBRIDGE_REQUIRE_FIXTURES=1). FSBRIDGE_BTRFS_REGEN_FIXTURE=1 also
//! rebuilds the small committed fixtures (tests/fixtures/multidev).
//!
//! `cargo test --release -p fsbridge-btrfs --test lab_btrfs_multidev -- --ignored --nocapture`
#![cfg(target_os = "linux")]

#[path = "common/mod.rs"]
mod common;

use common::multidev::{check_list, strict};
use fsbridge_block::DeviceRef;
use fsbridge_btrfs::{BtrfsFs, BtrfsOptions};
use fsbridge_core::{FilesystemReader, FsError, ReaderExt, VPath};
use fsbridge_testkit::manifest::{compare, Manifest};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

fn load(p: &Path) -> Manifest {
    serde_json::from_slice(&std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())))
        .unwrap()
}

fn members(dir: &Path, name: &str, n: usize) -> Vec<PathBuf> {
    (1..=n)
        .map(|i| dir.join(format!("{name}.{i}.img")))
        .collect()
}

fn open_paths(paths: &[PathBuf], opts: BtrfsOptions) -> fsbridge_core::Result<BtrfsFs> {
    let devs: Vec<DeviceRef> = paths
        .iter()
        .map(|p| fsbridge_block::open_device(p).unwrap())
        .collect();
    BtrfsFs::open_devices(devs, opts)
}

fn open_ok(paths: &[PathBuf]) -> BtrfsFs {
    open_paths(paths, BtrfsOptions::default()).unwrap_or_else(|e| panic!("{paths:?}: {e}"))
}

fn same(name: &str, what: &str, exp: &Manifest, fs: &BtrfsFs) -> usize {
    let mut got = common::manifest_of_reader(fs);
    // A snapshot of a subvolume holding a nested subvolume shows an empty
    // placeholder directory there (snapshots are not recursive). The
    // kernel stamps it with the current time at lookup; everything else
    // about it (empty, 0755, owner) is compared.
    let mut placeholders = 0;
    for (k, e) in &exp.entries {
        let empty = !exp.entries.keys().any(|c| c.starts_with(&format!("{k}/")));
        if e.kind == "dir" && empty && (k == "child" || k.ends_with("/child")) {
            if let Some(g) = got.entries.get_mut(k) {
                g.mtime = e.mtime;
                placeholders += 1;
            }
        }
    }
    let d = compare(exp, &got, &strict());
    assert!(d.is_empty(), "{name} vs {what}: {d:#?}");
    assert!(!exp.entries.is_empty(), "{name}: empty oracle");
    eprintln!(
        "{name:10} vs {what:28}: {} entries, 0 differences{}",
        exp.entries.len(),
        if placeholders > 0 {
            format!(" ({placeholders} snapshot placeholder dir(s), mtime not compared)")
        } else {
            String::new()
        }
    );
    exp.entries.len()
}

fn kernel_ready() -> bool {
    let ok = std::fs::read_to_string("/proc/filesystems")
        .map(|s| s.split_whitespace().any(|w| w == "btrfs"))
        .unwrap_or(false)
        && Command::new("docker")
            .arg("info")
            .output()
            .is_ok_and(|o| o.status.success());
    if !ok {
        let msg = "btrfs not registered in the host kernel or Docker unavailable";
        if std::env::var_os("FSBRIDGE_REQUIRE_FIXTURES").is_some() {
            panic!("{msg}");
        }
        eprintln!("SKIPPED: {msg}");
    }
    ok
}

fn build_lab_binary(root: &Path) -> PathBuf {
    let st = Command::new(env!("CARGO"))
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

/// A member image with some bytes changed in memory (the image file on
/// disk is never modified, nothing is copied).
#[derive(Debug)]
struct Overlay {
    inner: DeviceRef,
    patch: BTreeMap<u64, u8>,
}

impl fsbridge_block::BlockDevice for Overlay {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        self.inner.read_at(offset, buf)?;
        for (&o, &v) in self.patch.range(offset..offset + buf.len() as u64) {
            buf[(o - offset) as usize] = v;
        }
        Ok(())
    }
    fn describe(&self) -> String {
        format!("{} (damaged in memory)", self.inner.describe())
    }
}

/// Member images and the bytes damaged in each.
struct Damaged {
    paths: Vec<PathBuf>,
    patch: Vec<BTreeMap<u64, u8>>,
}

impl Damaged {
    fn new(paths: &[PathBuf]) -> Self {
        Self {
            paths: paths.to_vec(),
            patch: vec![BTreeMap::new(); paths.len()],
        }
    }

    fn open(&self, opts: BtrfsOptions) -> fsbridge_core::Result<BtrfsFs> {
        let devs: Vec<DeviceRef> = self
            .paths
            .iter()
            .zip(&self.patch)
            .map(|(p, patch)| -> DeviceRef {
                Arc::new(Overlay {
                    inner: fsbridge_block::open_device(p).unwrap(),
                    patch: patch.clone(),
                })
            })
            .collect();
        BtrfsFs::open_devices(devs, opts)
    }

    /// Scan member `m` in `step`-byte blocks; flip byte `at` of each block
    /// `pick` selects. Returns the number of blocks damaged.
    fn damage_where(
        &mut self,
        m: usize,
        step: usize,
        at: usize,
        pick: impl Fn(u64, &[u8]) -> bool,
    ) -> usize {
        use std::io::Read;
        let mut f = std::fs::File::open(&self.paths[m]).unwrap();
        let mut buf = vec![0u8; 1 << 20];
        let mut base = 0u64;
        let mut n = 0;
        loop {
            let mut got = 0;
            while got < buf.len() {
                let k = f.read(&mut buf[got..]).unwrap();
                if k == 0 {
                    break;
                }
                got += k;
            }
            for (i, blk) in buf[..got].chunks(step).enumerate() {
                let off = base + (i * step) as u64;
                if blk.len() == step && pick(off, blk) {
                    self.patch[m].insert(off + at as u64, blk[at] ^ 0x5A);
                    n += 1;
                }
            }
            if got < buf.len() {
                return n;
            }
            base += got as u64;
        }
    }

    /// Damage every 4 KiB block of member `m` holding one of `secs`.
    fn damage(&mut self, m: usize, secs: &[&[u8]]) -> usize {
        let set: HashSet<&[u8]> = secs.iter().copied().filter(|s| s.len() == 4096).collect();
        self.damage_where(m, 4096, 100, |_, b| set.contains(b))
    }
}

fn file_data(fs: &BtrfsFs, p: &str) -> Vec<u8> {
    let n = fs.resolve(&VPath::parse(p).unwrap(), false).unwrap();
    fs.read_all(n, 64 << 20).unwrap()
}

const RANDOM: &str = "/binary/random_1m.bin";

#[test]
#[ignore = "needs docker and btrfs in the host kernel"]
fn btrfs_multidev_matches_kernel() {
    if !kernel_ready() {
        return;
    }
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
    let st = Command::new(root.join("scripts/make-btrfs-multidev-fixtures.sh"))
        .arg(&src)
        .arg(&out)
        .arg(&lab)
        .status()
        .unwrap();
    assert!(st.success(), "fixture build failed");
    let mut total = 0usize;

    let sets = [
        ("raid1", 2, "raid1"),
        ("raid10", 4, "raid10"),
        ("raid0", 2, "raid0"),
        ("raid1c3", 3, "raid1c3"),
        ("single2", 2, "single"),
    ];
    for (name, n, profile) in sets {
        let imgs = members(&out, name, n);
        // Members in reverse order: matched by devid, not by position.
        let mut rev = imgs.clone();
        rev.reverse();
        let fs = open_ok(&rev);
        let info = fs.info();
        assert!(info.warnings.is_empty(), "{name}: {:?}", info.warnings);
        assert!(
            info.features.contains(&format!("profile_{profile}")),
            "{name}: {:?}",
            info.features
        );
        assert!(info.features.contains(&format!("devices_{n}")));
        assert_eq!(fs.devices().len(), n);
        assert!(fs.devices().iter().all(|d| d.source.is_some()));
        total += same(
            name,
            "kernel mount (top level)",
            &load(&out.join(format!("{name}.top.json"))),
            &fs,
        );
        // Subvolume list vs `btrfs subvolume list`, then each subvolume
        // alone (by path and by id) vs the kernel's `-o subvol=` mount.
        let all = std::fs::read_to_string(out.join(format!("{name}.subvols.txt"))).unwrap();
        let ro = std::fs::read_to_string(out.join(format!("{name}.subvols-ro.txt"))).unwrap();
        let k = check_list(&fs, &all, &ro);
        eprintln!("{name:10} vs btrfs subvolume list       : {k} subvolumes, 0 differences");
        for sv in common::multidev::parse_list(&all) {
            let exp = load(&out.join(format!("{name}.sv-{}.json", sv.id)));
            let by_path = open_paths(
                &imgs,
                BtrfsOptions {
                    subvolume_path: Some(format!("/{}", sv.path)),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(by_path.root_subvolume_id(), sv.id);
            assert!(by_path.info().warnings.is_empty());
            total += same(name, &format!("kernel subvol={}", sv.path), &exp, &by_path);
            let by_id = open_paths(
                &imgs,
                BtrfsOptions {
                    subvolume: Some(sv.id),
                    ..Default::default()
                },
            )
            .unwrap();
            total += same(name, &format!("kernel subvolid={}", sv.id), &exp, &by_id);
        }
        let e = open_paths(
            &imgs,
            BtrfsOptions {
                subvolume_path: Some("no/such/subvolume".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(e, FsError::NotFound(_)), "{e}");
    }

    // Missing members: tolerated while every chunk keeps a complete copy.
    let top = |name: &str| load(&out.join(format!("{name}.top.json")));
    for (name, n, keep) in [
        ("raid1", 2, vec![1]),
        ("raid1", 2, vec![2]),
        ("raid10", 4, vec![1, 2, 3]),
        ("raid10", 4, vec![2, 3, 4]),
        ("raid1c3", 3, vec![3]),
    ] {
        let imgs = members(&out, name, n);
        let some: Vec<PathBuf> = keep.iter().map(|&i| imgs[i - 1].clone()).collect();
        let fs = open_ok(&some);
        let w = fs.info().warnings;
        assert!(w.iter().any(|w| w.contains("degraded")), "{name}: {w:?}");
        assert_eq!(
            fs.devices().iter().filter(|d| d.source.is_none()).count(),
            n - keep.len()
        );
        total += same(
            name,
            &format!("kernel, only devids {keep:?}"),
            &top(name),
            &fs,
        );
    }
    // ...and refused, explicitly, when no complete copy is left.
    let refused = |name: &str, n: usize, keep: &[usize]| -> String {
        let imgs = members(&out, name, n);
        let some: Vec<PathBuf> = keep.iter().map(|&i| imgs[i - 1].clone()).collect();
        match open_paths(&some, BtrfsOptions::default()) {
            Err(FsError::NotFound(m)) => m,
            Err(e) => panic!("{name} {keep:?}: unexpected error {e}"),
            Ok(_) => String::new(),
        }
    };
    let m = refused("raid0", 2, &[1]);
    assert!(m.contains("missing") && m.contains("RAID0"), "{m}");
    eprintln!("raid0 without devid 2: refused: {m}");
    // RAID10: some pair of missing devices must leave a stripe without copy.
    let pairs: Vec<String> = [[3, 4], [2, 4], [2, 3]]
        .iter()
        .map(|k| refused("raid10", 4, k))
        .filter(|m| !m.is_empty())
        .collect();
    assert!(
        !pairs.is_empty(),
        "raid10 with two members missing was accepted every time"
    );
    assert!(pairs
        .iter()
        .all(|m| m.contains("RAID10") || m.contains("RAID1")));
    eprintln!(
        "raid10 with two members missing: {} of 3 pairs refused: {}",
        pairs.len(),
        pairs[0]
    );
    let m = refused("single2", 2, &[1]);
    eprintln!(
        "single2 without devid 2: {}",
        if m.is_empty() {
            "accepted (no data chunk on devid 2)".into()
        } else {
            format!("refused: {m}")
        }
    );

    // Damaged copies: RAID1 file data.
    let raid1 = members(&out, "raid1", 2);
    let good = file_data(&open_ok(&raid1), RANDOM);
    let secs: Vec<&[u8]> = good.chunks(4096).collect();
    let mut fell_back = 0;
    for (bad_member, what) in [(0usize, "devid 1"), (1, "devid 2")] {
        let mut d = Damaged::new(&raid1);
        let hits = d.damage(bad_member, &secs);
        assert!(hits >= secs.len(), "{what}: only {hits} blocks found");
        let fs = d.open(BtrfsOptions::default()).unwrap();
        assert_eq!(file_data(&fs, RANDOM), good, "{what} damaged");
        total += same(
            "raid1",
            &format!("kernel, data of {what} damaged"),
            &top("raid1"),
            &fs,
        );
        let w = fs.info().warnings;
        if w.iter().any(|w| w.contains("another copy")) {
            fell_back += 1;
        }
        eprintln!("raid1 data damaged on {what} ({hits} blocks): correct data; {w:?}");
    }
    assert!(
        fell_back > 0,
        "the damaged copy was never the first one read"
    );
    // Both copies damaged: without data checksums the damage shows (it
    // really is what gets read); with them, an explicit error.
    {
        let mut d = Damaged::new(&raid1);
        d.damage(0, &secs);
        d.damage(1, &secs);
        let fs = d
            .open(BtrfsOptions {
                verify_data_checksums: false,
                ..Default::default()
            })
            .unwrap();
        assert_ne!(file_data(&fs, RANDOM), good);
        let fs = d.open(BtrfsOptions::default()).unwrap();
        let n = fs.resolve(&VPath::parse(RANDOM).unwrap(), false).unwrap();
        let e = fs.read_all(n, 64 << 20).unwrap_err();
        assert!(
            matches!(&e, FsError::Corrupt(m) if m.contains("all 2 copies failed") && m.contains("checksum")),
            "{e}"
        );
        eprintln!("raid1 data damaged on both copies: refused: {e}");
    }
    // Both copies damaged, but in different sectors: sector-wise repair.
    {
        let mut d = Damaged::new(&raid1);
        let even: Vec<&[u8]> = secs.iter().step_by(2).copied().collect();
        let odd: Vec<&[u8]> = secs.iter().skip(1).step_by(2).copied().collect();
        d.damage(0, &even);
        d.damage(1, &odd);
        let fs = d.open(BtrfsOptions::default()).unwrap();
        assert_eq!(file_data(&fs, RANDOM), good);
        eprintln!("raid1 data damaged on both copies in alternate sectors: correct data");
    }
    // Metadata: every tree block on one member damaged -> the mirror is used.
    let mut meta_fell_back = 0;
    for m in 0..2 {
        let mut d = Damaged::new(&raid1);
        let mut sbuf = vec![0u8; 16];
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = std::fs::File::open(&raid1[m]).unwrap();
            f.seek(SeekFrom::Start(0x10020)).unwrap();
            f.read_exact(&mut sbuf).unwrap();
        }
        let hit = d.damage_where(m, 16384, 200, |off, b| {
            off != 0x10000 && off != 0x400_0000 && b[0x20..0x30] == sbuf[..]
        });
        assert!(hit > 3, "only {hit} tree blocks found");
        let fs = d.open(BtrfsOptions::default()).unwrap();
        total += same(
            "raid1",
            &format!("kernel, {hit} tree blocks of devid {} damaged", m + 1),
            &top("raid1"),
            &fs,
        );
        if fs
            .info()
            .warnings
            .iter()
            .any(|w| w.contains("another copy"))
        {
            meta_fell_back += 1;
        }
    }
    assert!(
        meta_fell_back > 0,
        "the damaged tree blocks were never read first"
    );
    // RAID10: damage the data in each member in turn.
    let raid10 = members(&out, "raid10", 4);
    let good10 = file_data(&open_ok(&raid10), RANDOM);
    let secs10: Vec<&[u8]> = good10.chunks(4096).collect();
    for m in 0..4 {
        let mut d = Damaged::new(&raid10);
        let hits = d.damage(m, &secs10);
        assert!(hits > 0);
        let fs = d.open(BtrfsOptions::default()).unwrap();
        assert_eq!(file_data(&fs, RANDOM), good10);
        eprintln!(
            "raid10 data damaged on devid {} ({hits} blocks): correct data",
            m + 1
        );
    }
    // RAID10 with one member missing and the other copy of its stripes
    // damaged: no good copy is left -> explicit error, never wrong data.
    for drop in 0..4 {
        let keep: Vec<PathBuf> = (0..4)
            .filter(|&i| i != drop)
            .map(|i| raid10[i].clone())
            .collect();
        let mut d = Damaged::new(&keep);
        for m in 0..3 {
            d.damage(m, &secs10);
        }
        let fs = d.open(BtrfsOptions::default()).unwrap();
        let n = fs.resolve(&VPath::parse(RANDOM).unwrap(), false).unwrap();
        let e = fs.read_all(n, 64 << 20).unwrap_err();
        assert!(
            matches!(&e, FsError::Corrupt(m) if m.contains("checksum")),
            "{e}"
        );
        if drop == 0 {
            eprintln!("raid10 without devid 1, partner copies damaged: refused: {e}");
        }
    }

    // RAID5: metadata (RAID1) readable, data refused explicitly.
    {
        let fs = open_ok(&members(&out, "raid5", 3));
        let w = fs.info().warnings;
        assert!(w.iter().any(|w| w.contains("RAID5/RAID6")), "{w:?}");
        let n = fs.resolve(&VPath::parse(RANDOM).unwrap(), false).unwrap();
        let e = fs.read_all(n, 64 << 20).unwrap_err();
        assert!(
            matches!(&e, FsError::Unsupported(m) if m.contains("RAID5")),
            "{e}"
        );
        eprintln!("raid5: listing works, data refused: {e}");
    }
    // Wrong or repeated devices.
    {
        let a = members(&out, "raid1", 2);
        let b = members(&out, "raid10", 4);
        let e = open_paths(&[a[0].clone(), b[1].clone()], BtrfsOptions::default()).unwrap_err();
        assert!(
            matches!(&e, FsError::InvalidPath(m) if m.contains("another filesystem")),
            "{e}"
        );
        let e = open_paths(&[a[0].clone(), a[0].clone()], BtrfsOptions::default()).unwrap_err();
        assert!(
            matches!(&e, FsError::InvalidPath(m) if m.contains("given twice")),
            "{e}"
        );
        let e = open_paths(
            &a,
            BtrfsOptions {
                subvolume: Some(256),
                subvolume_path: Some("sv".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(e, FsError::InvalidPath(_)));
    }

    // The CLI: --btrfs-device / --btrfs-subvol and `subvolumes`.
    {
        let st = Command::new(env!("CARGO"))
            .current_dir(&root)
            .args(["build", "-q", "--release", "-p", "fsbridge-cli"])
            .status()
            .unwrap();
        assert!(st.success());
        let bin = root.join("target/release/fsbridge");
        let i = members(&out, "raid10", 4);
        let devs: Vec<String> = i[1..]
            .iter()
            .flat_map(|p| ["--btrfs-device".to_string(), p.display().to_string()])
            .collect();
        let run = |args: &[String]| Command::new(&bin).args(args).output().unwrap();
        let mut a = vec![
            "--json".to_string(),
            "subvolumes".into(),
            i[0].display().to_string(),
        ];
        a.extend(devs.clone());
        a.extend(["--btrfs-subvol".into(), "snaps/sv-ro".into()]);
        let o = run(&a);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["devices"].as_array().unwrap().len(), 4);
        let sel: Vec<&serde_json::Value> = v["subvolumes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["selected"] == true)
            .collect();
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0]["path"], "snaps/sv-ro");
        assert_eq!(sel[0]["read_only"], true);
        let id = sel[0]["id"].as_u64().unwrap();
        // hash of a file of the snapshot vs the kernel's manifest.
        let exp = load(&out.join(format!("raid10.sv-{id}.json")));
        let mut a = devs.clone();
        a.extend([
            "--btrfs-subvol".into(),
            id.to_string(),
            "--json".into(),
            "hash".into(),
            format!("{}:{RANDOM}", i[0].display()),
        ]);
        let o = run(&a);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        let want = exp.entries["binary/random_1m.bin"].blake3.clone().unwrap();
        assert_eq!(v["hash"].as_str(), Some(want.as_str()), "{v}");
        // RAID0 without its second member: exit 10, explicit message.
        let o = run(&[
            "ls".into(),
            members(&out, "raid0", 2)[0].display().to_string(),
        ]);
        assert_eq!(o.status.code(), Some(10));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("missing"), "{err}");
        eprintln!(
            "cli: subvolumes/hash with --btrfs-device/--btrfs-subvol OK; raid0 alone refused: {}",
            err.trim()
        );
    }
    eprintln!("TOTAL: {total} entries compared, 0 differences");

    if std::env::var_os("FSBRIDGE_BTRFS_REGEN_FIXTURE").is_some() {
        let small = dir.path().join("small");
        let st = Command::new(root.join("scripts/make-btrfs-multidev-fixtures.sh"))
            .arg(&src)
            .arg(&small)
            .arg(&lab)
            .arg("--small")
            .status()
            .unwrap();
        assert!(st.success());
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/multidev");
        std::fs::create_dir_all(&fx).unwrap();
        for (name, n) in [("tiny-raid1", 2), ("tiny-raid10", 4)] {
            for (i, p) in members(&small, name, n).iter().enumerate() {
                let sd = common::SparseDevice::from_image(&std::fs::read(p).unwrap());
                std::fs::write(fx.join(format!("{name}.{}.zz", i + 1)), sd.pack()).unwrap();
            }
            for e in std::fs::read_dir(&small).unwrap() {
                let e = e.unwrap();
                let f = e.file_name().to_string_lossy().into_owned();
                if f.starts_with(&format!("{name}."))
                    && (f.ends_with(".json") || f.contains(".subvols"))
                {
                    std::fs::copy(e.path(), fx.join(&f)).unwrap();
                }
            }
        }
        eprintln!("multidev fixtures regenerated in {}", fx.display());
    }
}
