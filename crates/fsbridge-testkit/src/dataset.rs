//! Deterministic test dataset.

use crate::Rng;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub seed: u64,
    /// Number of files in `many/`.
    pub many_files: u32,
    /// Size of `binary/big.bin` in MiB.
    pub big_file_mib: u32,
    /// Depth of `deep/`.
    pub depth: u32,
    /// Include names that are invalid/colliding on Windows/macOS.
    pub hostile_names: bool,
    /// Create xattrs (needs host FS support).
    pub xattrs: bool,
    /// Create a git repository (needs `git`).
    pub git: bool,
    /// Only content representable on FAT/exFAT/NTFS (no links, special
    /// files, modes, xattrs, hostile names, dates outside 1980-2107).
    pub fat_safe: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            seed: 42,
            many_files: 200,
            big_file_mib: 8,
            depth: 40,
            hostile_names: true,
            xattrs: true,
            git: true,
            fat_safe: false,
        }
    }
}

fn write(p: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(p, data)
}

fn rand_bytes(rng: &mut Rng, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    rng.fill(&mut v);
    v
}

#[cfg(unix)]
fn set_mtime(p: &Path, secs: i64, nanos: i64) {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let t = libc::timespec {
        tv_sec: secs as libc::time_t,
        tv_nsec: nanos as _,
    };
    let times = [t, t];
    // SAFETY: valid C path and two timespecs.
    unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
}

/// Generate the dataset under `root` (must not exist or be empty).
/// Returns notes about parts that could not be created on this host.
pub fn generate(root: &Path, p: &Profile) -> std::io::Result<Vec<String>> {
    let mut notes = Vec::new();
    let mut rng = Rng::new(p.seed);
    fs::create_dir_all(root)?;
    write(&root.join("empty.txt"), b"")?;
    write(&root.join("text/hello.txt"), b"Hello FSBridge\n")?;
    write(
        &root.join("text/lorem.txt"),
        "Lorem ipsum dolor sit amet. ".repeat(2000).as_bytes(),
    )?;
    // Small files of varying size (inline-data candidates included).
    for i in 0..32 {
        let n = rng.below(9000) as usize;
        write(
            &root.join(format!("small/file_{i:03}.dat")),
            &rand_bytes(&mut rng, n),
        )?;
    }
    write(
        &root.join("binary/random_1m.bin"),
        &rand_bytes(&mut rng, 1 << 20),
    )?;
    {
        fs::create_dir_all(root.join("binary"))?;
        let mut f = fs::File::create(root.join("binary/big.bin"))?;
        let mut chunk = vec![0u8; 1 << 20];
        for _ in 0..p.big_file_mib {
            rng.fill(&mut chunk);
            f.write_all(&chunk)?;
        }
    }
    // Sparse file: 32 MiB logical, data at 0, 10 MiB and the last 4 KiB.
    {
        fs::create_dir_all(root.join("sparse"))?;
        let mut f = fs::File::create(root.join("sparse/sparse.bin"))?;
        f.write_all(&rand_bytes(&mut rng, 8192))?;
        f.seek(SeekFrom::Start(10 << 20))?;
        f.write_all(&rand_bytes(&mut rng, 70_000))?;
        f.seek(SeekFrom::Start((32 << 20) - 4096))?;
        f.write_all(&rand_bytes(&mut rng, 4096))?;
        let mut g = fs::File::create(root.join("sparse/all_hole.bin"))?;
        g.set_len(5 << 20)?;
        g.flush()?;
    }
    // File formats (synthetic but with real magic numbers).
    let formats: &[(&str, &[u8])] = &[
        ("formats/photo.jpg", b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00"),
        ("formats/program.elf", b"\x7FELF\x02\x01\x01\x00"),
        ("formats/program.exe", b"MZ\x90\x00\x03\x00"),
        ("formats/program.macho", b"\xCF\xFA\xED\xFE\x0C\x00\x00\x01"),
        ("formats/archive.zip", b"PK\x03\x04\x14\x00"),
        ("formats/video.mp4", b"\x00\x00\x00\x18ftypmp42"),
    ];
    for (name, magic) in formats {
        let mut d = magic.to_vec();
        let n = 4096 + rng.below(60_000) as usize;
        d.extend(rand_bytes(&mut rng, n));
        write(&root.join(name), &d)?;
    }
    // Unicode names.
    for name in [
        "café_nfc.txt",
        "cafe\u{301}_nfd.txt",
        "日本語.txt",
        "emoji_🚀.txt",
        "Ελληνικά.md",
        "Ñandú",
    ] {
        write(&root.join("unicode").join(name), name.as_bytes())?;
    }
    // Long name (255 bytes).
    write(
        &root.join("long").join("n".repeat(251) + ".txt"),
        b"long name",
    )?;
    // Deep nesting.
    let mut d = root.join("deep");
    for i in 0..p.depth {
        d = d.join(format!("d{i}"));
    }
    write(&d.join("bottom.txt"), b"bottom")?;
    // Many small files.
    for i in 0..p.many_files {
        let n = rng.below(512) as usize;
        write(
            &root.join(format!("many/f{:06}", i)),
            &rand_bytes(&mut rng, n),
        )?;
    }
    // Links.
    write(&root.join("links/target.txt"), b"link target\n")?;
    #[cfg(unix)]
    if !p.fat_safe {
        use std::os::unix::fs::symlink;
        let l = root.join("links");
        symlink("target.txt", l.join("rel_link"))?;
        symlink("/text/hello.txt", l.join("abs_link"))?;
        symlink("does/not/exist", l.join("dangling"))?;
        symlink("../text", l.join("dir_link"))?;
        symlink("loop_b", l.join("loop_a"))?;
        symlink("loop_a", l.join("loop_b"))?;
        symlink(
            "../".repeat(30) + "text/hello.txt",
            l.join("slow_symlink_over_60_bytes"),
        )?;
        fs::hard_link(l.join("target.txt"), l.join("hard_a"))?;
        write(&l.join("multi.txt"), b"three links")?;
        fs::hard_link(l.join("multi.txt"), l.join("multi_2"))?;
        fs::create_dir_all(root.join("links/sub"))?;
        fs::hard_link(l.join("multi.txt"), l.join("sub/multi_3"))?;
    }
    // Modes.
    #[cfg(unix)]
    if !p.fat_safe {
        use std::os::unix::fs::PermissionsExt;
        let m = root.join("modes");
        for (name, mode) in [
            ("exec.sh", 0o755),
            ("private", 0o600),
            ("setuid", 0o4755),
            ("readonly", 0o444),
            ("group_w", 0o664),
        ] {
            write(&m.join(name), b"#!/bin/sh\necho hi\n")?;
            fs::set_permissions(m.join(name), fs::Permissions::from_mode(mode))?;
        }
        fs::create_dir_all(m.join("sticky"))?;
        fs::set_permissions(m.join("sticky"), fs::Permissions::from_mode(0o1777))?;
        let fifo = std::ffi::CString::new(m.join("fifo").to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid path.
        unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) };
    }
    // Hostile names.
    if p.hostile_names && !p.fat_safe {
        let h = root.join("hostile");
        for name in [
            "README",
            "readme",
            "con.txt",
            "AUX",
            "a:b.txt",
            "what?.txt",
            "star*",
            "trailing.",
            "trailing ",
            "pipe|",
            "back\\slash",
        ] {
            write(&h.join(name), name.as_bytes())?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = std::ffi::OsStr::from_bytes(b"latin1_\xE9t\xE9.txt");
            write(&h.join(bad), b"not utf-8 name")?;
        }
    }
    // Timestamps (set after content; directories last).
    #[cfg(unix)]
    if p.fat_safe {
        write(&root.join("times/even.txt"), b"even")?;
        set_mtime(&root.join("times/even.txt"), 1_600_000_000, 0);
        write(&root.join("times/y2100.txt"), b"y2100")?;
        set_mtime(&root.join("times/y2100.txt"), 4_102_444_800, 0);
    } else {
        write(&root.join("times/ns.txt"), b"ns")?;
        set_mtime(&root.join("times/ns.txt"), 1_700_000_000, 123_456_789);
        write(&root.join("times/pre1970.txt"), b"old")?;
        set_mtime(&root.join("times/pre1970.txt"), -86_400 * 365, 5);
        write(&root.join("times/y2040.txt"), b"future")?;
        set_mtime(&root.join("times/y2040.txt"), 2_208_988_800, 999_999_999);
        write(&root.join("times/odd_seconds.txt"), b"odd")?;
        set_mtime(&root.join("times/odd_seconds.txt"), 1_600_000_001, 0);
    }
    // Extended attributes.
    if p.xattrs && !p.fat_safe {
        write(&root.join("xattr/tagged.txt"), b"tagged")?;
        write(&root.join("xattr/big_value.txt"), b"big xattr")?;
        let big = "v".repeat(900); // > in-inode space, < 1 KiB block: forces an external xattr block
        let ok = set_xattr(
            &root.join("xattr/tagged.txt"),
            "user.comment",
            b"hello xattr",
        ) && set_xattr(
            &root.join("xattr/tagged.txt"),
            "user.mime_type",
            b"text/plain",
        ) && set_xattr(
            &root.join("xattr/big_value.txt"),
            "user.big",
            big.as_bytes(),
        );
        if !ok {
            notes.push("host filesystem rejected user.* xattrs; xattr cases skipped".into());
        }
    }
    // Git project.
    if p.git && !p.fat_safe {
        let g = root.join("git-project");
        write(&g.join("src/main.rs"), b"fn main() { println!(\"hi\"); }\n")?;
        write(&g.join("README.md"), b"# demo\n")?;
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&g)
                .env("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z")
                .env("GIT_AUTHOR_NAME", "lab")
                .env("GIT_AUTHOR_EMAIL", "lab@example.invalid")
                .env("GIT_COMMITTER_NAME", "lab")
                .env("GIT_COMMITTER_EMAIL", "lab@example.invalid")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &g)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !(git(&["init", "-q", "-b", "main"])
            && git(&["add", "."])
            && git(&["commit", "-q", "-m", "init"]))
        {
            notes.push("git unavailable: git-project is a plain directory".into());
        }
    }
    Ok(notes)
}

#[cfg(target_os = "linux")]
fn set_xattr(p: &Path, name: &str, v: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let n = std::ffi::CString::new(name).unwrap();
    // SAFETY: valid strings, buffer with given length.
    unsafe { libc::setxattr(c.as_ptr(), n.as_ptr(), v.as_ptr().cast(), v.len(), 0) == 0 }
}
#[cfg(not(target_os = "linux"))]
fn set_xattr(_p: &Path, _name: &str, _v: &[u8]) -> bool {
    false
}
