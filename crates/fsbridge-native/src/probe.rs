//! Empirical capability probing of a destination directory.

use crate::platform;
use fsbridge_core::{caps::NameRules, Capabilities, CaseSensitivity, Support};
use std::path::Path;

pub fn detect_fs_type(dir: &Path) -> Option<String> {
    platform::fs_type(dir)
}

fn granularity(fs: &str) -> u64 {
    match fs {
        "vfat" | "msdos" => 2_000_000_000,
        "exfat" => 10_000_000,
        "ntfs" | "ntfs3" | "fuseblk" | "ntfs?" => 100,
        "hfs" | "hfsplus" => 1_000_000_000,
        _ => 1,
    }
}

/// Filesystems that are case-insensitive by default.
fn case_insensitive_by_type(fs: &str) -> bool {
    matches!(
        fs,
        "vfat" | "msdos" | "exfat" | "ntfs" | "ntfs3" | "fuseblk" | "hfs" | "hfsplus" | "apfs"
    ) || cfg!(windows)
}

/// Case sensitivity of `dir` without writing to it: an existing entry whose
/// name changes under ASCII case swapping is looked up under the swapped
/// name; when it resolves to the same file the directory is
/// case-insensitive. Without such an entry, the filesystem type decides.
fn case_insensitive_readonly(dir: &Path, fs: &str) -> (bool, &'static str) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten().take(256) {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let swapped: String = name
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() {
                        c.to_ascii_uppercase()
                    } else {
                        c.to_ascii_lowercase()
                    }
                })
                .collect();
            if swapped == name || dir.join(&swapped).symlink_metadata().is_err() {
                if swapped != name {
                    return (false, "checked on an existing entry");
                }
                continue;
            }
            // The swapped name exists: same file (insensitive) or a distinct
            // sibling (sensitive).
            let same = same_file(&dir.join(&name), &dir.join(&swapped));
            return (same, "checked on an existing entry");
        }
    }
    (
        case_insensitive_by_type(fs),
        "inferred from the filesystem type",
    )
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (a.symlink_metadata(), b.symlink_metadata()) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    // Without inode numbers, a case-swapped name that resolves on Windows is
    // the same entry (directories are case-insensitive by default there).
    a.symlink_metadata().is_ok() && b.symlink_metadata().is_ok()
}

/// Capabilities of a **source** directory, determined without writing
/// anything into it (the source is only ever read). Link and xattr support
/// is inferred from the filesystem type, case sensitivity from existing
/// entries when possible.
pub fn probe_capabilities_readonly(dir: &Path) -> Capabilities {
    let fs = detect_fs_type(dir).unwrap_or_else(|| "unknown".into());
    let (ci, how) = case_insensitive_readonly(dir, &fs);
    let fat_like = matches!(fs.as_str(), "vfat" | "msdos" | "exfat");
    let mut c = capabilities_from(
        &fs,
        ci,
        !fat_like,
        !fat_like,
        !fat_like && cfg!(unix),
        vec![
            format!("source filesystem type: {fs}"),
            format!("case sensitivity {how}; nothing is written to the source"),
        ],
    );
    c.backend = "native reader".into();
    c
}

/// Probe what `dir` (an existing, writable directory) really supports.
///
/// Creates and removes a few probe entries named `.fsbridge-probe-*`: use it
/// only on destinations, never on a source (see
/// [`probe_capabilities_readonly`]).
pub fn probe_capabilities(dir: &Path) -> Capabilities {
    let fs = detect_fs_type(dir).unwrap_or_else(|| "unknown".into());
    let tag = format!("{:x}", std::process::id());
    let base = dir.join(format!(".fsbridge-probe-{tag}-Aa"));
    let mut notes = vec![format!("destination filesystem type: {fs}")];
    let created = std::fs::File::create(&base).is_ok();
    let case_insensitive = created && dir.join(format!(".fsbridge-probe-{tag}-aA")).exists();
    let symlinks = created && {
        let l = dir.join(format!(".fsbridge-probe-{tag}-l"));
        let ok = platform::symlink(b"x", &l).is_ok();
        let _ = std::fs::remove_file(&l);
        ok
    };
    let hard_links = created && {
        let l = dir.join(format!(".fsbridge-probe-{tag}-h"));
        let ok = std::fs::hard_link(&base, &l).is_ok();
        let _ = std::fs::remove_file(&l);
        ok
    };
    let xattrs = created && platform::set_xattr(&base, "user.fsbridge.probe", b"1").is_ok();
    let _ = std::fs::remove_file(&base);
    if !created {
        notes.push("probe file could not be created: capabilities are guesses".into());
    }
    capabilities_from(&fs, case_insensitive, symlinks, hard_links, xattrs, notes)
}

fn capabilities_from(
    fs: &str,
    case_insensitive: bool,
    symlinks: bool,
    hard_links: bool,
    xattrs: bool,
    mut notes: Vec<String>,
) -> Capabilities {
    let fs = fs.to_string();
    let posix_mode = cfg!(unix) && !matches!(fs.as_str(), "vfat" | "msdos" | "exfat");
    #[cfg(unix)]
    let ownership = {
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if !root {
            notes.push("not running as root: ownership (uid/gid) cannot be applied".into());
        }
        root && posix_mode
    };
    #[cfg(not(unix))]
    let ownership = false;

    let mut names = if matches!(
        fs.as_str(),
        "vfat" | "msdos" | "exfat" | "ntfs" | "ntfs3" | "fuseblk"
    ) || cfg!(windows)
    {
        NameRules::windows()
    } else if cfg!(target_os = "macos") {
        NameRules::macos_apfs()
    } else {
        NameRules::posix()
    };
    if fs == "vfat" {
        notes.push("FAT: 4 GiB - 1 file size limit".into());
    }
    names.case = if case_insensitive {
        CaseSensitivity::InsensitivePreserving
    } else {
        CaseSensitivity::Sensitive
    };
    if fs == "hfsplus" || fs == "hfs" {
        names.normalization = "nfd".into();
    }
    let yn = |b: bool| if b { Support::Full } else { Support::No };
    Capabilities {
        filesystem: fs.clone(),
        backend: "native (host OS)".into(),
        detection: Support::NotApplicable,
        metadata: Support::Full,
        directory_listing: Support::Full,
        file_reading: Support::Full,
        random_access: Support::Full,
        symlinks: yn(symlinks),
        hard_links: yn(hard_links),
        extended_attributes: yn(xattrs),
        acl: if xattrs && cfg!(target_os = "linux") {
            Support::partial("POSIX ACLs via system.posix_acl_* xattrs")
        } else {
            Support::No
        },
        sparse_files: if cfg!(unix) {
            Support::Full
        } else {
            Support::partial("holes are written as zeros")
        },
        compression: Support::NotApplicable,
        encryption: Support::NotApplicable,
        write: Support::Full,
        posix_mode,
        ownership,
        mtime: true,
        atime: true,
        btime: cfg!(windows),
        timestamp_granularity_ns: granularity(&fs),
        dos_attributes: cfg!(windows),
        max_file_size: if fs == "vfat" {
            Some(u32::MAX as u64)
        } else {
            None
        },
        names,
        notes,
    }
}
