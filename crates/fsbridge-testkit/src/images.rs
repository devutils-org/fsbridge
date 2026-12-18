//! Disposable disk image builders (wrapping e2fsprogs / util-linux).
//! Only regular files are ever created or modified.

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct Ext4Variant {
    pub name: &'static str,
    pub mkfs_args: &'static [&'static str],
    /// Run `e2fsck -fyD` afterwards to build htree directory indexes.
    pub build_htree: bool,
    /// Inodes are 128 bytes: no nanoseconds, no birth time.
    pub small_inodes: bool,
}

pub const EXT4_VARIANTS: &[Ext4Variant] = &[
    Ext4Variant {
        name: "ext4-default",
        mkfs_args: &["-t", "ext4", "-b", "4096"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-1k-blocks",
        mkfs_args: &["-t", "ext4", "-b", "1024"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-htree",
        mkfs_args: &["-t", "ext4", "-b", "1024"],
        build_htree: true,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-inline-data",
        mkfs_args: &["-t", "ext4", "-O", "inline_data"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-no-csum-32bit",
        mkfs_args: &["-t", "ext4", "-O", "^metadata_csum,^64bit"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-meta-bg",
        mkfs_args: &["-t", "ext4", "-O", "meta_bg,^resize_inode"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-bigalloc",
        mkfs_args: &["-t", "ext4", "-O", "bigalloc", "-C", "16384"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-casefold",
        mkfs_args: &["-t", "ext4", "-O", "casefold"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext4-128-inodes",
        mkfs_args: &["-t", "ext4", "-I", "128"],
        build_htree: false,
        small_inodes: true,
    },
    Ext4Variant {
        name: "ext3",
        mkfs_args: &["-t", "ext3"],
        build_htree: false,
        small_inodes: false,
    },
    Ext4Variant {
        name: "ext2",
        mkfs_args: &["-t", "ext2"],
        build_htree: false,
        small_inodes: false,
    },
];

fn run(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn tool_available(name: &str) -> bool {
    Command::new(name).arg("-V").output().is_ok()
}

/// Create an ext2/3/4 image populated from `src` (mkfs.ext4 -d).
pub fn mkfs_ext(src: &Path, img: &Path, size_mib: u64, v: &Ext4Variant) -> Result<(), String> {
    if img.exists() {
        std::fs::remove_file(img).map_err(|e| e.to_string())?;
    }
    let f = std::fs::File::create(img).map_err(|e| e.to_string())?;
    f.set_len(size_mib << 20).map_err(|e| e.to_string())?;
    drop(f);
    run(Command::new("mke2fs")
        .args([
            "-q",
            "-F",
            "-L",
            "fsbridge-lab",
            "-U",
            "6a1f0c5e-7b1d-4e44-9c4a-2f6d3b9e8a01",
            "-E",
            "hash_seed=1b4f0c5e-7b1d-4e44-9c4a-2f6d3b9e8a01",
        ])
        .args(v.mkfs_args)
        .arg("-d")
        .arg(src)
        .arg(img)
        .env("E2FSPROGS_FAKE_TIME", "1700000000"))?;
    if v.build_htree {
        // e2fsck exits 1 when it modified the fs, which is expected here.
        let st = Command::new("e2fsck")
            .args(["-fyD"])
            .arg(img)
            .output()
            .map_err(|e| e.to_string())?;
        if st.status.code().unwrap_or(8) > 1 {
            return Err(format!(
                "e2fsck -fyD failed: {}",
                String::from_utf8_lossy(&st.stdout)
            ));
        }
    }
    Ok(())
}

/// Change ownership of an inode inside an image (debugfs -w, image only).
pub fn debugfs_set_owner(img: &Path, path: &str, uid: u32, gid: u32) -> Result<(), String> {
    run(Command::new("debugfs")
        .arg("-w")
        .arg("-R")
        .arg(format!("sif {path} uid {uid}"))
        .arg(img))?;
    run(Command::new("debugfs")
        .arg("-w")
        .arg("-R")
        .arg(format!("sif {path} gid {gid}"))
        .arg(img))?;
    Ok(())
}

pub fn debugfs(img: &Path, cmd: &str) -> Result<String, String> {
    run(Command::new("debugfs").arg("-R").arg(cmd).arg(img))
}

#[derive(Debug, Clone, Copy)]
pub enum Table {
    Gpt,
    Mbr,
}

/// Wrap filesystem images into a partitioned disk image. Each fs image is
/// placed in its own partition (1 MiB aligned). Returns the disk path.
pub fn partitioned(fs_images: &[&Path], table: Table, out: &Path) -> Result<PathBuf, String> {
    let mut layout = Vec::new();
    let mut lba = 2048u64;
    for img in fs_images {
        let size = std::fs::metadata(img).map_err(|e| e.to_string())?.len();
        let sectors = size.div_ceil(512);
        layout.push((lba, sectors, img));
        lba += sectors.div_ceil(2048) * 2048;
    }
    let total = (lba + 2048) * 512;
    let f = std::fs::File::create(out).map_err(|e| e.to_string())?;
    f.set_len(total).map_err(|e| e.to_string())?;
    drop(f);
    let mut script = match table {
        Table::Gpt => "label: gpt\n".to_string(),
        Table::Mbr => "label: dos\n".to_string(),
    };
    for (start, sectors, _) in &layout {
        let ty = match table {
            Table::Gpt => "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            Table::Mbr => "83",
        };
        script.push_str(&format!("start={start}, size={sectors}, type={ty}\n"));
    }
    let mut child = Command::new("sfdisk")
        .arg("--no-reread")
        .arg("--no-tell-kernel")
        .arg("-q")
        .arg(out)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("sfdisk: {e}"))?;
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .map_err(|e| e.to_string())?;
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(format!(
            "sfdisk failed: {}",
            String::from_utf8_lossy(&o.stderr)
        ));
    }
    let disk = std::fs::OpenOptions::new()
        .write(true)
        .open(out)
        .map_err(|e| e.to_string())?;
    for (start, _, img) in layout {
        let data = std::fs::read(img).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            disk.write_all_at(&data, start * 512)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(out.to_path_buf())
}
