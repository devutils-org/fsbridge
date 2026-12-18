//! XFS realtime-device validation against the Linux kernel XFS driver.
//!
//! `scripts/make-xfs-rt-fixtures.sh` formats disposable image pairs (data +
//! realtime) with mkfs.xfs (xfsprogs 7.x) for several realtime layouts
//! (classic with realtime extent sizes of 1, 4, 5 (1 KiB blocks), 256
//! blocks, v4, realtime groups with power-of-two and non-power-of-two group
//! sizes, zoned with an external and an internal realtime section), then a
//! throw-away QEMU guest running a stock Alpine kernel writes realtime files
//! through the real kernel driver (`chattr +r`, an rtinherit directory) and
//! records the manifest of the read-only kernel mount. Oracles that do not
//! involve this reader:
//!
//! * the kernel's read-only mount (`mount -o ro,rtdev=`), via `fsbridge-lab
//!   manifest` run inside the guest,
//! * `xfs_db -R <rtdev> rdump` (libxfs),
//! * `xfs_repair -n` (must be clean) and `xfs_io stat` (which files the
//!   kernel flags as realtime).
//!
//! Needs Docker (and /dev/kvm for speed):
//! `cargo test -p fsbridge-xfs --test lab_xfs_rt -- --ignored --nocapture`.
//! Set `FSBRIDGE_XFS_RT_FIXTURES=<dir>` to reuse fixtures already built there.
#![cfg(unix)]

mod common;

use fsbridge_block::{BlockDevice, DeviceRef, FileDevice};
use fsbridge_core::{FileType, FilesystemReader, FsError, NodeId, ReaderExt, VPath};
use fsbridge_testkit::manifest::{compare, path_key, CompareOptions, Manifest};
use fsbridge_xfs::{XfsFs, XfsOptions};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

struct Fixtures {
    _tmp: Option<tempfile::TempDir>,
    out: PathBuf,
}

fn fixtures() -> &'static Fixtures {
    static F: OnceLock<Fixtures> = OnceLock::new();
    F.get_or_init(|| {
        if let Ok(d) = std::env::var("FSBRIDGE_XFS_RT_FIXTURES") {
            let out = PathBuf::from(d);
            if out.join("variants.txt").exists() {
                return Fixtures { _tmp: None, out };
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let p = fsbridge_testkit::dataset::Profile {
            many_files: 100,
            big_file_mib: 4,
            ..Default::default()
        };
        for n in fsbridge_testkit::dataset::generate(&src, &p).unwrap() {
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
        let out = std::env::var("FSBRIDGE_XFS_RT_FIXTURES")
            .map(PathBuf::from)
            .unwrap_or_else(|_| tmp.path().join("out"));
        let st = std::process::Command::new(root.join("scripts/make-xfs-rt-fixtures.sh"))
            .arg(&src)
            .arg(&out)
            .arg(&lab)
            .status()
            .unwrap();
        assert!(st.success(), "realtime fixture build failed");
        Fixtures {
            _tmp: Some(tmp),
            out,
        }
    })
}

/// `(name, external realtime device?)` per variant.
fn variants(out: &Path) -> Vec<(String, bool)> {
    std::fs::read_to_string(out.join("variants.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut it = l.split_whitespace();
            let name = it.next().unwrap().to_string();
            (name, it.next() == Some("ext"))
        })
        .collect()
}

fn load(p: &Path) -> Manifest {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

fn dev(p: &Path) -> DeviceRef {
    Arc::new(FileDevice::open(p).unwrap())
}

fn open(out: &Path, name: &str, with_rt: bool) -> fsbridge_core::Result<XfsFs> {
    let rt = with_rt.then(|| dev(&out.join(format!("{name}.rt.img"))));
    XfsFs::open_with_rt(
        dev(&out.join(format!("{name}.img"))),
        rt,
        XfsOptions::default(),
    )
}

/// `<0|1> <path>` lines: the kernel's realtime flag per regular file;
/// paths keyed like the manifests (non-UTF-8 bytes as `\xNN`).
fn rtflags(out: &Path, name: &str) -> Vec<(bool, String)> {
    std::fs::read(out.join(format!("{name}.rtflags")))
        .unwrap()
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| (l[0] == b'1', path_key(&l[2..])))
        .collect()
}

/// Node of every entry, keyed like the manifests.
fn nodes(fs: &XfsFs) -> HashMap<String, NodeId> {
    let mut m = HashMap::new();
    let mut stack: Vec<(Vec<u8>, NodeId)> = vec![(vec![], fs.root())];
    while let Some((rel, node)) = stack.pop() {
        for e in fs.read_dir(node).unwrap() {
            let mut p = rel.clone();
            if !p.is_empty() {
                p.push(b'/');
            }
            p.extend_from_slice(e.name.as_bytes());
            m.insert(path_key(&p), e.node);
            if fs.metadata(e.node).unwrap().is_dir() {
                stack.push((p, e.node));
            }
        }
    }
    m
}

/// Keep only `user.` xattrs (the guest sees security.* labels etc. as root).
fn user_xattrs_only(m: &mut Manifest) {
    for e in m.entries.values_mut() {
        e.xattrs.retain(|k, _| k.starts_with("user."));
    }
}

fn read_whole(
    fs: &XfsFs,
    nodes: &HashMap<String, NodeId>,
    key: &str,
) -> fsbridge_core::Result<Vec<u8>> {
    fs.read_all(nodes[key], 1 << 30)
}

fn b3(v: &[u8]) -> String {
    blake3::hash(v).to_hex().to_string()
}

#[test]
#[ignore = "needs docker + qemu (kernel-written realtime files in a throw-away guest)"]
fn xfs_realtime_matches_kernel_and_xfs_db() {
    let out = &fixtures().out;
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
    for (name, ext) in variants(out) {
        let repair = std::fs::read_to_string(out.join(format!("{name}.repair"))).unwrap();
        assert!(
            repair.starts_with("rc=0"),
            "{name}: xfs_repair -n not clean:\n{repair}"
        );
        let flags = rtflags(out, &name);
        let n_rt = flags.iter().filter(|f| f.0).count();
        assert!(n_rt > 200, "{name}: only {n_rt} realtime files");
        assert!(
            flags.iter().any(|(r, p)| *r && p == "cases/frag"),
            "{name}: cases/frag is not realtime"
        );
        let formats = std::fs::read_to_string(out.join(format!("{name}.formats"))).unwrap();
        assert!(
            formats.contains("/cases/frag core.format = 3 (btree)"),
            "{name}: cases/frag is not a BMBT: {formats}"
        );

        let fs = open(out, &name, ext).unwrap_or_else(|e| panic!("{name}: {e}"));
        let info = fs.info();
        assert!(
            info.features.iter().any(|f| f == "realtime"),
            "{name}: {:?}",
            info.features
        );
        assert!(
            info.warnings.iter().all(|w| w.starts_with("v4 volume")
                || w.starts_with("realtime device has no superblock")),
            "{name}: {:?}",
            info.warnings
        );
        let got =
            common::manifest_of_reader(&fs, &["user."]).unwrap_or_else(|e| panic!("{name}: {e}"));

        // Oracle 1: the kernel's read-only mount.
        let mut kernel = load(&out.join(format!("{name}.kernel.json")));
        user_xattrs_only(&mut kernel);
        let d = compare(&kernel, &got, &full);
        assert!(d.is_empty(), "{name} vs kernel mount: {d:#?}");

        // Oracle 2: xfs_db rdump (libxfs). It does not recreate hard links
        // and cannot restore every mode bit in the container, so compare
        // content, sizes, kinds and link targets.
        let rd = load(&out.join(format!("{name}.rdump.json")));
        let d = compare(
            &rd,
            &got,
            &CompareOptions {
                mode: false,
                owner: false,
                mtime_granularity_ns: 0,
                xattrs: false,
                hard_links: false,
                dir_mtime: false,
                ignore: vec![],
            },
        );
        assert!(d.is_empty(), "{name} vs xfs_db rdump: {d:#?}");

        // data_ranges of a realtime sparse file agree with its content.
        let n = fs
            .resolve(&VPath::parse("/cases/sparse").unwrap(), false)
            .unwrap();
        let ranges = fs.data_ranges(n).unwrap().unwrap();
        let content = fs.read_all(n, 1 << 30).unwrap();
        let mut pos = 0usize;
        for (o, l) in &ranges {
            assert!(content[pos..*o as usize].iter().all(|&b| b == 0), "{name}");
            pos = (*o + *l) as usize;
        }
        assert!(content[pos..].iter().all(|&b| b == 0), "{name}");
        assert!(content[..4096].iter().all(|&b| b == 0x64), "{name}");

        summary.push(format!(
            "{name}: {} entries ({n_rt} realtime files) == kernel mount, {} == xfs_db rdump; features {:?}",
            got.entries.len(),
            rd.entries.len(),
            info.features
        ));
    }
    eprintln!("{}", summary.join("\n"));
}

#[test]
#[ignore = "needs docker + qemu (kernel-written realtime files in a throw-away guest)"]
fn xfs_realtime_files_refused_without_rt_device() {
    let out = &fixtures().out;
    let mut summary = Vec::new();
    for (name, ext) in variants(out) {
        if !ext {
            continue;
        }
        let fs = open(out, &name, false).unwrap();
        let w = fs.info().warnings;
        assert!(
            w.iter().any(|w| w.contains("no realtime device was given")),
            "{name}: {w:?}"
        );
        let kernel = load(&out.join(format!("{name}.kernel.json")));
        let nodes = nodes(&fs);
        let (mut ok, mut refused) = (0, 0);
        for (rt, p) in rtflags(out, &name) {
            match read_whole(&fs, &nodes, &p) {
                Ok(v) => {
                    assert!(
                        !rt || v.is_empty(),
                        "{name}: {p}: realtime file read without rt device"
                    );
                    assert_eq!(Some(b3(&v)), kernel.entries[&p].blake3, "{name}: {p}");
                    ok += 1;
                }
                Err(FsError::Unsupported(m)) => {
                    assert!(rt, "{name}: {p}: data-device file refused: {m}");
                    assert!(m.contains("realtime device"), "{name}: {p}: {m}");
                    refused += 1;
                }
                Err(e) => panic!("{name}: {p}: unexpected error {e}"),
            }
        }
        // Metadata, listings and xattrs of realtime files live on the data
        // device and stay available.
        let n = fs
            .resolve(&VPath::parse("/cases/xattr").unwrap(), false)
            .unwrap();
        let x = fs.xattrs(n).unwrap();
        assert!(
            x.iter()
                .any(|x| x.name == "user.rt" && x.value == b"on-the-data-device"),
            "{name}: {x:?}"
        );
        assert_eq!(fs.metadata(n).unwrap().size, 9000);
        assert!(
            refused > 200 && ok > 0,
            "{name}: {ok} read, {refused} refused"
        );
        summary.push(format!(
            "{name} without rt device: {ok} data-device files read == kernel, {refused} realtime files refused explicitly"
        ));
    }
    eprintln!("{}", summary.join("\n"));
}

/// Device that exposes only the first `size` bytes of another one.
#[derive(Debug)]
struct Truncated {
    inner: DeviceRef,
    size: u64,
}

impl BlockDevice for Truncated {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        if offset + buf.len() as u64 > self.size {
            return Err(fsbridge_block::BlockError::OutOfBounds {
                offset,
                len: buf.len() as u64,
                size: self.size,
            });
        }
        self.inner.read_at(offset, buf)
    }
    fn describe(&self) -> String {
        "truncated".into()
    }
}

#[test]
#[ignore = "needs docker + qemu (kernel-written realtime files in a throw-away guest)"]
fn xfs_wrong_or_damaged_rt_device() {
    let out = &fixtures().out;
    let img = |n: &str| out.join(format!("{n}.img"));
    let rtimg = |n: &str| out.join(format!("{n}.rt.img"));
    let opts = XfsOptions::default;

    // rtgroups: the realtime superblock ties the device to the volume.
    for (data, rt) in [("rtg-x1", "rtg-x5"), ("rtg-x5", "rtg-x1")] {
        let e = XfsFs::open_with_rt(dev(&img(data)), Some(dev(&rtimg(rt))), opts()).unwrap_err();
        assert!(e.to_string().contains("UUID"), "{data}+{rt}: {e}");
    }
    let e =
        XfsFs::open_with_rt(dev(&img("rtg-x1")), Some(dev(&rtimg("rt-x1"))), opts()).unwrap_err();
    assert!(e.to_string().contains("no realtime superblock"), "{e}");
    // Damaged realtime superblock: CRC refused (accepted with a warning
    // when checksums are not verified).
    let base = dev(&rtimg("rtg-x1"));
    let mut b = vec![0u8; 4096];
    base.read_at(0, &mut b).unwrap();
    b[20] ^= 1; // label byte, covered by the CRC
    let patched: DeviceRef = Arc::new(Overlay {
        inner: base.clone(),
        block0: b,
    });
    let e = XfsFs::open_with_rt(dev(&img("rtg-x1")), Some(patched.clone()), opts()).unwrap_err();
    assert!(e.to_string().contains("checksum"), "{e}");
    let fs = XfsFs::open_with_rt(
        dev(&img("rtg-x1")),
        Some(patched),
        XfsOptions {
            verify_checksums: false,
            ..opts()
        },
    )
    .unwrap();
    assert!(fs.info().warnings.iter().any(|w| w.contains("checksum")));

    // Classic format: no realtime superblock, so a wrong device cannot be
    // detected; the reader says so.
    let fs = XfsFs::open_with_rt(dev(&img("rt-x1")), Some(dev(&rtimg("rt-x4"))), opts()).unwrap();
    assert!(fs
        .info()
        .warnings
        .iter()
        .any(|w| w.contains("cannot be checked")));

    // A realtime device for a volume whose realtime section is internal.
    let e = XfsFs::open_with_rt(dev(&img("zoned-int")), Some(dev(&rtimg("zoned"))), opts())
        .unwrap_err();
    assert!(e.to_string().contains("internal realtime section"), "{e}");

    // Truncated realtime image: warning at open, errors (no panic, no
    // garbage) on the files beyond the end.
    let full = dev(&rtimg("rtg-x5"));
    let t: DeviceRef = Arc::new(Truncated {
        inner: full.clone(),
        size: 8 << 20,
    });
    let fs = XfsFs::open_with_rt(dev(&img("rtg-x5")), Some(t), opts()).unwrap();
    assert!(fs.info().warnings.iter().any(|w| w.contains("smaller")));
    let kernel = load(&out.join("rtg-x5.kernel.json"));
    let nodes = nodes(&fs);
    let (mut ok, mut failed) = (0, 0);
    for (rt, p) in rtflags(out, "rtg-x5") {
        match read_whole(&fs, &nodes, &p) {
            Ok(v) => {
                assert_eq!(Some(b3(&v)), kernel.entries[&p].blake3, "{p}");
                ok += 1;
            }
            Err(e) => {
                assert!(rt, "{p}: {e}");
                failed += 1;
            }
        }
    }
    assert!(failed > 0 && ok > 0, "{ok} ok, {failed} failed");
    eprintln!(
        "wrong rt devices refused (rtgroups UUID, missing rtsb, CRC); classic pairing warned; \
         truncated rt image: {ok} files read correctly, {failed} refused"
    );
}

/// Device whose first block is replaced.
#[derive(Debug)]
struct Overlay {
    inner: DeviceRef,
    block0: Vec<u8>,
}

impl BlockDevice for Overlay {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        self.inner.read_at(offset, buf)?;
        let n = self.block0.len() as u64;
        for (i, b) in buf.iter_mut().enumerate() {
            let o = offset + i as u64;
            if o < n {
                *b = self.block0[o as usize];
            }
        }
        Ok(())
    }
    fn describe(&self) -> String {
        "overlay".into()
    }
}

#[test]
#[ignore = "needs docker + qemu (kernel-written realtime files in a throw-away guest)"]
fn mutation_fuzz_rt_images_never_panics() {
    let out = &fixtures().out;
    let iterations: usize = std::env::var("XFS_MUTFUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    for name in ["rt-x5-1k", "rtg-x5", "zoned-int"] {
        let ext = name != "zoned-int";
        let base = dev(&out.join(format!("{name}.img")));
        let rt = ext.then(|| dev(&out.join(format!("{name}.rt.img"))));
        let fs = XfsFs::open_with_rt(base.clone(), rt.clone(), XfsOptions::default()).unwrap();
        // Mutate the inodes of the realtime test files (their data forks
        // hold realtime block numbers) and the first BMBT block of the
        // fragmented one.
        let mut targets = Vec::new();
        for p in [
            "cases/frag",
            "cases/big_40m",
            "cases/sparse",
            "cases/unwritten",
        ] {
            let n = fs
                .resolve(&VPath::parse(&format!("/{p}")).unwrap(), false)
                .unwrap();
            let off = fs.superblock().inode_offset(n).unwrap();
            targets.push((off, u64::from(fs.superblock().inodesize)));
        }
        let mut seed = 0x2545_F491_4F6C_DD1Du64 ^ name.len() as u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut errs, mut clean) = (0, 0);
        for _ in 0..iterations {
            let mut patches = HashMap::new();
            for _ in 0..1 + rnd() % 4 {
                let (o, l) = targets[(rnd() % targets.len() as u64) as usize];
                // Skip the core (CRC-protected anyway on v5): hit the fork.
                let off = o + 100 + rnd() % (l - 100);
                patches.insert(off, rnd() as u8);
            }
            let d: DeviceRef = Arc::new(Patches {
                inner: base.clone(),
                patches,
            });
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let fs = XfsFs::open_with_rt(
                    d,
                    rt.clone(),
                    XfsOptions {
                        verify_checksums: false,
                        cache_pages: 0,
                    },
                )?;
                for p in [
                    "cases/frag",
                    "cases/big_40m",
                    "cases/sparse",
                    "cases/unwritten",
                ] {
                    let n = fs.resolve(&VPath::parse(&format!("/{p}")).unwrap(), false)?;
                    if fs.metadata(n)?.file_type == FileType::Regular {
                        fs.read_all(n, 1 << 28)?;
                        fs.data_ranges(n)?;
                    }
                }
                Ok::<_, FsError>(())
            }));
            match r {
                Ok(Ok(())) => clean += 1,
                Ok(Err(_)) => errs += 1,
                Err(_) => panic!("{name}: reader panicked on a mutated realtime inode"),
            }
        }
        eprintln!("{name}: {iterations} mutations of realtime inodes: {errs} errors, {clean} clean, 0 panics");
    }
}

#[derive(Debug)]
struct Patches {
    inner: DeviceRef,
    patches: HashMap<u64, u8>,
}

impl BlockDevice for Patches {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        self.inner.read_at(offset, buf)?;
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

#[test]
#[ignore = "needs docker + qemu (kernel-written realtime files in a throw-away guest)"]
fn cli_reads_realtime_files_with_xfs_rtdev() {
    let out = &fixtures().out;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let st = std::process::Command::new(env!("CARGO"))
        .current_dir(&root)
        .args(["build", "-q", "--release", "-p", "fsbridge-cli"])
        .status()
        .unwrap();
    assert!(st.success());
    let bin = root.join("target/release/fsbridge");
    for name in ["rt-x5-1k", "rtg-x5", "zoned"] {
        let img = out.join(format!("{name}.img"));
        let rt = out.join(format!("{name}.rt.img"));
        let kernel = load(&out.join(format!("{name}.kernel.json")));
        let cat = |with_rt: bool| {
            let mut c = std::process::Command::new(&bin);
            if with_rt {
                c.arg("--xfs-rtdev").arg(&rt);
            }
            c.arg("cat")
                .arg(format!("{}:/cases/big_40m", img.display()))
                .output()
                .unwrap()
        };
        let o = cat(true);
        assert!(o.status.success(), "{name}: {o:?}");
        assert_eq!(Some(b3(&o.stdout)), kernel.entries["cases/big_40m"].blake3);
        let o = cat(false);
        assert_eq!(o.status.code(), Some(10), "{name}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("realtime device"), "{name}: {err}");

        // Whole-volume copy with the realtime device: every file equals
        // the kernel's view.
        let dest = tempfile::tempdir().unwrap();
        let o = std::process::Command::new(&bin)
            .arg("-q")
            .arg("--xfs-rtdev")
            .arg(&rt)
            .arg("copy")
            .arg(format!("{}:/", img.display()))
            .arg(dest.path().join("c"))
            .env("FSBRIDGE_STATE_DIR", dest.path().join("state"))
            .output()
            .unwrap();
        assert!(o.status.success(), "{name}: copy {o:?}");
        let (mut checked, mut rt_files) = (0, 0);
        for (rt, p) in rtflags(out, name) {
            let v = std::fs::read(dest.path().join("c").join(&p));
            let Ok(v) = v else { continue }; // non-UTF-8 keys: covered above
            assert_eq!(Some(b3(&v)), kernel.entries[&p].blake3, "{name}: {p}");
            checked += 1;
            rt_files += usize::from(rt);
        }
        assert!(rt_files > 200, "{name}: {rt_files}");
        eprintln!("{name}: fsbridge --xfs-rtdev cat/copy: {checked} files ({rt_files} realtime) == kernel; without it: exit 10, explicit error");
    }
}
