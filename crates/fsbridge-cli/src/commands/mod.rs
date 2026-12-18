pub mod copy;
pub mod restore;

use crate::output::{human_size, CliError, Out};
use crate::{exit, Cmd};
use fsbridge_core::{FileType, FilesystemReader, Metadata, NodeId, ReaderExt, VPath};
use fsbridge_engine::{open_location_with, Location, OpenOptions};
use serde::Serialize;
use std::io::Write;

pub type R = Result<u8, CliError>;

/// `--fat-utc-offset` as given on the command line (`None` if absent),
/// set once by `main` before any command runs.
static FAT_UTC_OFFSET_ARG: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();

pub fn set_fat_utc_offset_arg(minutes: Option<i32>) {
    let _ = FAT_UTC_OFFSET_ARG.set(minutes);
}

fn fat_utc_offset_arg() -> Option<i32> {
    FAT_UTC_OFFSET_ARG.get().copied().flatten()
}

/// `--btrfs-device` / `--btrfs-subvol` as given on the command line.
#[derive(Debug, Default, Clone)]
struct BtrfsArgs {
    devices: Vec<std::path::PathBuf>,
    subvolume: Option<String>,
}

static BTRFS_ARGS: std::sync::OnceLock<BtrfsArgs> = std::sync::OnceLock::new();

pub fn set_btrfs_args(devices: Vec<std::path::PathBuf>, subvolume: Option<String>) {
    let _ = BTRFS_ARGS.set(BtrfsArgs { devices, subvolume });
}

fn btrfs_args() -> BtrfsArgs {
    BTRFS_ARGS.get().cloned().unwrap_or_default()
}

/// `--xfs-rtdev` as given on the command line, set once by `main`.
static XFS_RTDEV_ARG: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();

pub fn set_xfs_rtdev_arg(path: Option<std::path::PathBuf>) {
    let _ = XFS_RTDEV_ARG.set(path);
}

fn xfs_rtdev_arg() -> Option<std::path::PathBuf> {
    XFS_RTDEV_ARG.get().cloned().flatten()
}

/// [`OpenOptions`] from the command line.
pub fn cli_open_options() -> OpenOptions {
    let b = btrfs_args();
    OpenOptions {
        fat_utc_offset_minutes: fat_utc_offset_arg().unwrap_or(0),
        btrfs_devices: b.devices,
        btrfs_subvolume: b.subvolume,
        xfs_rtdev: xfs_rtdev_arg(),
    }
}

/// Open a location with the command-line [`OpenOptions`].
pub fn open_location(
    loc: &Location,
) -> fsbridge_core::Result<(std::sync::Arc<dyn FilesystemReader>, VPath, String)> {
    open_location_with(loc, &cli_open_options())
}

/// `+HH:MM` / `-HH:MM` rendering of an offset in minutes.
fn fmt_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

/// [`OpenOptions`] for reopening the source of a journaled transfer: the
/// FAT offset and Btrfs member devices / subvolume recorded when it
/// started. A different `--fat-utc-offset`, `--btrfs-device` list or
/// `--btrfs-subvol` is refused (`None` + error printed) rather than
/// silently mixing data read in two ways in one transfer.
pub fn journaled_open_options(
    h: &fsbridge_transfer::journal::TransferHeader,
    id: &str,
    out: &Out,
) -> Option<OpenOptions> {
    let refuse = |what: String| {
        out.error(&CliError {
            code: "usage".into(),
            message: format!("transfer {id} {what}"),
        });
        None
    };
    let recorded = h.fat_utc_offset_minutes;
    if let Some(m) = fat_utc_offset_arg() {
        if m != recorded {
            return refuse(format!(
                "was started with --fat-utc-offset {}; it cannot be resumed or verified with {} \
                 (omit the flag to use the recorded offset)",
                fmt_offset(recorded),
                fmt_offset(m)
            ));
        }
    }
    let b = btrfs_args();
    let given: Vec<String> = b.devices.iter().map(|p| p.display().to_string()).collect();
    if !given.is_empty() && given != h.btrfs_devices {
        return refuse(format!(
            "was started with --btrfs-device {:?}; it cannot be resumed or verified with {:?} \
             (omit the flag to use the recorded devices)",
            h.btrfs_devices, given
        ));
    }
    if b.subvolume.is_some() && b.subvolume != h.btrfs_subvolume {
        return refuse(format!(
            "was started with --btrfs-subvol {:?}; it cannot be resumed or verified with {:?} \
             (omit the flag to use the recorded subvolume)",
            h.btrfs_subvolume, b.subvolume
        ));
    }
    Some(OpenOptions {
        fat_utc_offset_minutes: recorded,
        btrfs_devices: h.btrfs_devices.iter().map(Into::into).collect(),
        btrfs_subvolume: h.btrfs_subvolume.clone(),
        // Not journaled: must be given again (documented).
        xfs_rtdev: xfs_rtdev_arg(),
    })
}

pub fn run(cmd: &Cmd, out: &Out) -> R {
    match cmd {
        Cmd::Scan => scan(out),
        Cmd::Probe { device } => probe(device, out),
        Cmd::Info { location } => info(location, out),
        Cmd::Subvolumes { location } => subvolumes(location, out),
        Cmd::Ls {
            location,
            long,
            recursive,
        } => ls(location, *long, *recursive, out),
        Cmd::Stat { location, follow } => stat(location, *follow, out),
        Cmd::Cat { location } => cat(location),
        Cmd::Hash { location, algo } => hash(location, algo, out),
        Cmd::Copy(a) => copy::copy(a, out),
        Cmd::Resume { id, jobs } => copy::resume(id, *jobs, out),
        Cmd::Verify { id } => copy::verify(id, out),
        Cmd::Transfers => copy::list(out),
        Cmd::Capabilities { destination } => capabilities(destination.as_deref(), out),
        Cmd::Compare {
            a,
            b,
            no_mode,
            mtime_granularity,
        } => compare(a, b, !*no_mode, *mtime_granularity, out),
        Cmd::RestoreMetadata(a) => restore::restore(a, out),
        Cmd::Mount {
            location,
            mountpoint,
            allow_exec,
        } => mount(location, mountpoint, *allow_exec, out),
        Cmd::Unmount { mountpoint, lazy } => unmount(mountpoint, *lazy, out),
        Cmd::Doctor => doctor(out),
        Cmd::Completions { shell } => {
            use clap::CommandFactory;
            clap_complete::generate(
                *shell,
                &mut crate::Cli::command(),
                "fsbridge",
                &mut std::io::stdout(),
            );
            Ok(exit::OK)
        }
    }
}

fn scan(out: &Out) -> R {
    let devs = fsbridge_engine::scan::scan()?;
    if out.json {
        out.emit(&devs);
    } else {
        out.line(format!(
            "{:<16} {:>10} {:<6} {:<4} {:<24} PARTITIONS",
            "DEVICE", "SIZE", "BUS", "RM", "MODEL"
        ));
        for d in devs {
            out.line(format!(
                "{:<16} {:>10} {:<6} {:<4} {:<24} {}",
                d.path,
                human_size(d.size),
                d.transport.unwrap_or_default(),
                if d.removable { "yes" } else { "no" },
                d.model.unwrap_or_default(),
                d.partitions.join(" ")
            ));
        }
        out.line("(nothing was opened; use `fsbridge probe <device>` to inspect one, read-only)");
    }
    Ok(exit::OK)
}

fn probe(device: &str, out: &Out) -> R {
    let r = fsbridge_engine::probe_device(std::path::Path::new(device))?;
    if out.json {
        out.emit(&r);
        return Ok(exit::OK);
    }
    out.line(format!("device:      {}", r.device));
    out.line(format!(
        "size:        {} ({} bytes), sector {}",
        human_size(r.size),
        r.size,
        r.sector_size
    ));
    out.line(format!(
        "table:       {:?}{}",
        r.table.kind,
        r.table
            .disk_uuid
            .as_ref()
            .map(|u| format!(" (disk id {u})"))
            .unwrap_or_default()
    ));
    for w in &r.table.warnings {
        out.line(format!("warning:     {w}"));
    }
    let fsdesc = |fss: &[fsbridge_probe::ProbeResult]| {
        if fss.is_empty() {
            "unknown".to_string()
        } else {
            fss.iter()
                .map(|f| {
                    let mut s = f.kind.name().to_string();
                    if let Some(l) = &f.label {
                        s.push_str(&format!(" label={l:?}"));
                    }
                    if let Some(u) = &f.uuid {
                        s.push_str(&format!(" uuid={u}"));
                    }
                    for n in &f.notes {
                        s.push_str(&format!(" [{n}]"));
                    }
                    s
                })
                .collect::<Vec<_>>()
                .join("; ")
        }
    };
    if !r.whole_device.is_empty() || r.partitions.is_empty() {
        out.line(format!("filesystem:  {}", fsdesc(&r.whole_device)));
    }
    for p in &r.partitions {
        out.line(format!(
            "  @{:<3} start {:>12} size {:>10}  {:<22} {}{}",
            p.index,
            p.start,
            human_size(p.size),
            p.type_name,
            fsdesc(&p.filesystems),
            if p.readable { "  (readable)" } else { "" }
        ));
    }
    Ok(exit::OK)
}

fn open(loc: &str) -> Result<(std::sync::Arc<dyn FilesystemReader>, VPath, Location), CliError> {
    let l = Location::parse(loc)?;
    let (r, p, _) = open_location(&l)?;
    Ok((r, p, l))
}

fn info(location: &str, out: &Out) -> R {
    let (r, _, _) = open(location)?;
    let i = r.info();
    if out.json {
        out.emit(&i);
        return Ok(exit::OK);
    }
    out.line(format!("filesystem:  {}", i.filesystem));
    out.line(format!("label:       {}", i.label.unwrap_or_default()));
    out.line(format!("uuid:        {}", i.uuid.unwrap_or_default()));
    out.line(format!("block size:  {}", i.block_size));
    if let (Some(t), Some(f)) = (i.total_bytes, i.free_bytes) {
        out.line(format!(
            "size:        {} ({} free)",
            human_size(t),
            human_size(f)
        ));
    }
    if let (Some(t), Some(f)) = (i.total_inodes, i.free_inodes) {
        out.line(format!("inodes:      {t} ({f} free)"));
    }
    out.line(format!("features:    {}", i.features.join(" ")));
    for w in i.warnings {
        out.line(format!("warning:     {w}"));
    }
    Ok(exit::OK)
}

#[derive(Serialize)]
struct SubvolRow {
    id: u64,
    parent_id: Option<u64>,
    /// Path from the top level (lossy UTF-8; `null` if unreachable).
    path: Option<String>,
    generation: u64,
    read_only: bool,
    uuid: Option<String>,
    parent_uuid: Option<String>,
    default: bool,
    selected: bool,
}

#[derive(Serialize)]
struct DeviceRow {
    devid: u64,
    uuid: String,
    /// Device providing it, `null` if missing.
    source: Option<String>,
}

#[derive(Serialize)]
struct SubvolReport {
    devices: Vec<DeviceRow>,
    subvolumes: Vec<SubvolRow>,
}

fn subvolumes(location: &str, out: &Out) -> R {
    let (image, partition) = match Location::parse(location)? {
        Location::Image {
            image, partition, ..
        } => (image, partition),
        Location::Native { path } => {
            return Err(fsbridge_core::FsError::InvalidPath(format!(
                "{}: not an image or device",
                path.display()
            ))
            .into())
        }
    };
    let (svs, devs) = fsbridge_engine::btrfs_subvolumes(&image, partition, &cli_open_options())?;
    let report = SubvolReport {
        devices: devs
            .into_iter()
            .map(|d| DeviceRow {
                devid: d.devid,
                uuid: d.uuid,
                source: d.source,
            })
            .collect(),
        subvolumes: svs
            .into_iter()
            .map(|s| SubvolRow {
                id: s.id,
                parent_id: s.parent_id,
                path: s.path.map(|p| String::from_utf8_lossy(&p).into_owned()),
                generation: s.generation,
                read_only: s.read_only,
                uuid: s.uuid,
                parent_uuid: s.parent_uuid,
                default: s.is_default,
                selected: s.is_root,
            })
            .collect(),
    };
    if out.json {
        out.emit(&report);
        return Ok(exit::OK);
    }
    for d in &report.devices {
        out.line(format!(
            "device devid {:<3} uuid {}  {}",
            d.devid,
            d.uuid,
            d.source.as_deref().unwrap_or("MISSING")
        ));
    }
    out.line(format!(
        "{:>6} {:>6} {:>8}  {:<16} PATH",
        "ID", "PARENT", "GEN", "FLAGS"
    ));
    for s in &report.subvolumes {
        let mut flags = Vec::new();
        if s.read_only {
            flags.push("ro");
        }
        if s.parent_uuid.is_some() {
            flags.push("snapshot");
        }
        if s.default {
            flags.push("default");
        }
        if s.selected {
            flags.push("selected");
        }
        out.line(format!(
            "{:>6} {:>6} {:>8}  {:<16} {}",
            s.id,
            s.parent_id
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".into()),
            s.generation,
            flags.join(","),
            match (&s.path, s.id) {
                (_, 5) => "/ (top level)".to_string(),
                (Some(p), _) => p.clone(),
                (None, _) => "(unreachable)".into(),
            }
        ));
    }
    Ok(exit::OK)
}

#[derive(Serialize)]
struct LsEntry {
    path: String,
    name: String,
    #[serde(flatten)]
    md: Metadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_target: Option<String>,
}

fn fmt_time(t: Option<fsbridge_core::Timestamp>) -> String {
    t.map(|t| t.to_rfc3339()[..19].replace('T', " "))
        .unwrap_or_else(|| "-".into())
}

fn ls(location: &str, long: bool, recursive: bool, out: &Out) -> R {
    let (r, p, _) = open(location)?;
    let node = r.resolve(&p, true)?;
    let md = r.metadata(node)?;
    let mut json = Vec::new();
    let mut errors = 0;
    if !md.is_dir() {
        print_entry(r.as_ref(), &p, node, &md, long, out, &mut json);
    } else {
        let mut stack = vec![(p.clone(), node)];
        let mut first = true;
        while let Some((dir, dn)) = stack.pop() {
            let mut entries = match r.read_dir(dn) {
                Ok(e) => e,
                Err(e) => {
                    out.log("error", format!("{dir}: {e}"));
                    errors += 1;
                    continue;
                }
            };
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            if recursive && !out.json {
                if !first {
                    out.line("");
                }
                out.line(format!("{dir}:"));
            }
            first = false;
            let mut subdirs = Vec::new();
            for e in entries {
                let path = dir.join(&e.name);
                match r.metadata(e.node) {
                    Ok(m) => {
                        if recursive && m.is_dir() {
                            subdirs.push((path.clone(), e.node));
                        }
                        print_entry(r.as_ref(), &path, e.node, &m, long, out, &mut json);
                    }
                    Err(err) => {
                        out.log("error", format!("{path}: {err}"));
                        errors += 1;
                    }
                }
            }
            subdirs.reverse();
            stack.extend(subdirs);
        }
    }
    if out.json {
        out.emit(&json);
    }
    Ok(if errors > 0 { exit::PARTIAL } else { exit::OK })
}

fn print_entry(
    r: &dyn FilesystemReader,
    path: &VPath,
    node: NodeId,
    m: &Metadata,
    long: bool,
    out: &Out,
    json: &mut Vec<LsEntry>,
) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| "/".into());
    let target = if m.is_symlink() {
        r.read_link(node)
            .ok()
            .map(|t| String::from_utf8_lossy(&t).into_owned())
    } else {
        None
    };
    if out.json {
        json.push(LsEntry {
            path: path.to_string(),
            name,
            md: m.clone(),
            link_target: target,
        });
        return;
    }
    let shown = match (&target, m.is_dir()) {
        (Some(t), _) => format!("{name} -> {t}"),
        (None, true) => format!("{name}/"),
        _ => name,
    };
    if long {
        out.line(format!(
            "{} {:>3} {:>6} {:>6} {:>12} {} {}",
            m.mode_string(),
            m.nlink.unwrap_or(1),
            m.uid.map(|u| u.to_string()).unwrap_or_else(|| "-".into()),
            m.gid.map(|u| u.to_string()).unwrap_or_else(|| "-".into()),
            m.size,
            fmt_time(m.mtime),
            shown
        ));
    } else {
        out.line(shown);
    }
}

fn stat(location: &str, follow: bool, out: &Out) -> R {
    let (r, p, _) = open(location)?;
    let node = r.resolve(&p, follow)?;
    let m = r.metadata(node)?;
    let xattrs = r.xattrs(node).unwrap_or_default();
    let target = if m.is_symlink() {
        r.read_link(node).ok()
    } else {
        None
    };
    let ranges = if m.is_file() {
        r.data_ranges(node).ok().flatten()
    } else {
        None
    };
    if out.json {
        out.emit(&serde_json::json!({
            "path": p.to_string(),
            "metadata": m,
            "xattrs": xattrs,
            "link_target": target.map(|t| String::from_utf8_lossy(&t).into_owned()),
            "data_ranges": ranges,
        }));
        return Ok(exit::OK);
    }
    out.line(format!("  path: {p}"));
    out.line(format!(
        "  type: {:?}{}",
        m.file_type,
        target
            .map(|t| format!(" -> {}", String::from_utf8_lossy(&t)))
            .unwrap_or_default()
    ));
    out.line(format!("  size: {} ({})", m.size, human_size(m.size)));
    if let Some(a) = m.allocated {
        out.line(format!(" alloc: {a} bytes on disk"));
    }
    out.line(format!(
        "  mode: {} ({})",
        m.mode
            .map(|x| format!("{x:04o}"))
            .unwrap_or_else(|| "-".into()),
        m.mode_string()
    ));
    out.line(format!(
        " owner: uid={} gid={}",
        m.uid.map(|x| x.to_string()).unwrap_or("-".into()),
        m.gid.map(|x| x.to_string()).unwrap_or("-".into())
    ));
    out.line(format!(
        " links: {}  id: {}",
        m.nlink.unwrap_or(1),
        m.file_id.map(|x| x.to_string()).unwrap_or("-".into())
    ));
    for (n, t) in [
        ("mtime", m.mtime),
        ("atime", m.atime),
        ("ctime", m.ctime),
        ("btime", m.btime),
    ] {
        out.line(format!(
            " {n}: {}",
            t.map(|t| t.to_rfc3339()).unwrap_or_else(|| "-".into())
        ));
    }
    if let Some(r) = ranges {
        let data: u64 = r.iter().map(|x| x.1).sum();
        out.line(format!(
            "  data: {} range(s), {} bytes allocated{}",
            r.len(),
            data,
            if data < m.size { " (sparse)" } else { "" }
        ));
    }
    for x in xattrs {
        let v = match std::str::from_utf8(&x.value) {
            Ok(s) if s.chars().all(|c| !c.is_control()) && s.len() <= 64 => format!("{s:?}"),
            _ => format!("<{} bytes>", x.value.len()),
        };
        out.line(format!(" xattr: {} = {v}", x.name));
    }
    Ok(exit::OK)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn mount(location: &str, mountpoint: &std::path::Path, allow_exec: bool, out: &Out) -> R {
    if !Location::parse(location)?.is_image() {
        return Err(CliError {
            code: "unsupported".into(),
            message: "mount exposes images and devices; a host path is already mounted".into(),
        });
    }
    if !mountpoint.is_dir() {
        return Err(format!(
            "{}: mountpoint must be an existing directory",
            mountpoint.display()
        )
        .into());
    }
    let (r, p, _) = open(location)?;
    let root = r.resolve(&p, true)?;
    if !r.metadata(root)?.is_dir() {
        return Err(format!("{p}: not a directory").into());
    }
    let mp = mountpoint.to_path_buf();
    let mp2 = mp.clone();
    let _ = ctrlc::set_handler(move || {
        let _ = fsbridge_mount::unmount(&mp2, true);
    });
    out.log("info", format!(
        "mounting {location} read-only (nosuid,nodev{}) at {}; Ctrl-C or `fsbridge unmount {}` to stop",
        if allow_exec { "" } else { ",noexec" },
        mp.display(),
        mp.display()
    ));
    let o = fsbridge_mount::MountOptions {
        allow_exec,
        fs_name: location.to_string(),
    };
    fsbridge_mount::mount_blocking(r, root, &mp, &o)
        .map_err(|e| CliError::from(format!("mount failed: {e}")))?;
    out.log("info", "unmounted");
    Ok(exit::OK)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mount(_: &str, _: &std::path::Path, _: bool, _: &Out) -> R {
    Err(CliError {
        code: "unsupported".into(),
        message:
            "mount is not implemented on this platform (WinFsp/Dokan integration is future work)"
                .into(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unmount(mountpoint: &std::path::Path, lazy: bool, out: &Out) -> R {
    fsbridge_mount::unmount(mountpoint, lazy).map_err(|e| CliError::from(e.to_string()))?;
    out.log("info", format!("unmounted {}", mountpoint.display()));
    Ok(exit::OK)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn unmount(_: &std::path::Path, _: bool, _: &Out) -> R {
    Err(CliError {
        code: "unsupported".into(),
        message: "mount is not implemented on this platform".into(),
    })
}

fn cat(location: &str) -> R {
    let (r, p, _) = open(location)?;
    let node = r.resolve(&p, true)?;
    let m = r.metadata(node)?;
    if !m.is_file() {
        return Err(format!("{p}: not a regular file").into());
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0;
    let mut so = std::io::stdout().lock();
    while off < m.size {
        let n = r.read_at(node, off, &mut buf)?;
        if n == 0 {
            return Err("unexpected end of file".into());
        }
        if let Err(e) = so.write_all(&buf[..n]) {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(exit::OK);
            }
            return Err(e.into());
        }
        off += n as u64;
    }
    Ok(exit::OK)
}

fn hash(location: &str, algo: &str, out: &Out) -> R {
    let algo: fsbridge_integrity::HashAlgo = algo.parse()?;
    let (r, p, _) = open(location)?;
    let node = r.resolve(&p, true)?;
    let m = r.metadata(node)?;
    if !m.is_file() {
        return Err(format!("{p}: not a regular file").into());
    }
    let mut h = fsbridge_integrity::Hasher::new(algo);
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0;
    while off < m.size {
        let n = r.read_at(node, off, &mut buf)?;
        if n == 0 {
            return Err("unexpected end of file".into());
        }
        h.update(&buf[..n]);
        off += n as u64;
    }
    let hx = h.finalize_hex();
    if out.json {
        out.emit(&serde_json::json!({"path": p.to_string(), "algorithm": algo.to_string(), "hash": hx, "size": m.size}));
    } else {
        out.line(format!("{hx}  {p}"));
    }
    Ok(exit::OK)
}

fn capabilities(dest: Option<&str>, out: &Out) -> R {
    let mut caps = fsbridge_engine::all_capabilities();
    if let Some(d) = dest {
        let p = std::path::Path::new(d);
        if !p.is_dir() {
            return Err(format!("{d}: not a directory").into());
        }
        caps.insert(0, fsbridge_native::probe_capabilities(p));
    }
    if out.json {
        out.emit(&caps);
        return Ok(exit::OK);
    }
    let rows = caps[0]
        .rows()
        .into_iter()
        .map(|(n, _)| n)
        .collect::<Vec<_>>();
    let mut header = format!("{:<20}", "capability");
    for c in &caps {
        header.push_str(&format!(" {:>9}", truncate(&c.filesystem, 9)));
    }
    out.line(header);
    for (i, name) in rows.iter().enumerate() {
        let mut l = format!("{name:<20}");
        for c in &caps {
            l.push_str(&format!(" {:>9}", c.rows()[i].1.symbol()));
        }
        out.line(l);
    }
    out.line("");
    for c in &caps {
        out.line(format!("{} [{}]", c.filesystem, c.backend));
        for (n, s) in c.rows() {
            if let fsbridge_core::Support::Partial(note) = s {
                out.line(format!("  {n}: partial — {note}"));
            }
        }
        for n in &c.notes {
            out.line(format!("  note: {n}"));
        }
    }
    Ok(exit::OK)
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Walk a tree into a map rel-path -> (metadata, hash, link target).
fn walk(
    r: &dyn FilesystemReader,
    root: &VPath,
) -> Result<std::collections::BTreeMap<String, (Metadata, Option<String>, Option<Vec<u8>>)>, CliError>
{
    let mut m = std::collections::BTreeMap::new();
    let rn = r.resolve(root, true)?;
    let mut stack = vec![(VPath::root(), rn)];
    while let Some((rel, node)) = stack.pop() {
        for e in r.read_dir(node)? {
            if rel.is_root() && e.name.as_bytes() == b".fsbridge" {
                continue;
            }
            let p = rel.join(&e.name);
            let md = r.metadata(e.node)?;
            let mut h = None;
            let mut t = None;
            match md.file_type {
                FileType::Regular => {
                    let mut hs =
                        fsbridge_integrity::Hasher::new(fsbridge_integrity::HashAlgo::Blake3);
                    let mut buf = vec![0u8; 1 << 20];
                    let mut off = 0;
                    while off < md.size {
                        let n = r.read_at(e.node, off, &mut buf)?;
                        if n == 0 {
                            break;
                        }
                        hs.update(&buf[..n]);
                        off += n as u64;
                    }
                    h = Some(hs.finalize_hex());
                }
                FileType::Symlink => t = Some(r.read_link(e.node)?),
                FileType::Directory => stack.push((p.clone(), e.node)),
                _ => {}
            }
            m.insert(p.to_string(), (md, h, t));
        }
    }
    Ok(m)
}

fn compare(a: &str, b: &str, mode: bool, gran: u64, out: &Out) -> R {
    let (ra, pa, _) = open(a)?;
    let (rb, pb, _) = open(b)?;
    let ma = walk(ra.as_ref(), &pa)?;
    let mb = walk(rb.as_ref(), &pb)?;
    let mut diffs = Vec::new();
    for (k, (x, hx, tx)) in &ma {
        let Some((y, hy, ty)) = mb.get(k) else {
            diffs.push(serde_json::json!({"path": k, "diff": "only in A"}));
            continue;
        };
        let mut why = Vec::new();
        if x.file_type != y.file_type {
            why.push(format!("type {:?} vs {:?}", x.file_type, y.file_type));
        } else {
            if x.is_file() && x.size != y.size {
                why.push(format!("size {} vs {}", x.size, y.size));
            }
            if hx != hy {
                why.push("content differs".into());
            }
            if tx != ty {
                why.push("symlink target differs".into());
            }
            if mode && !x.is_symlink() {
                if let (Some(p), Some(q)) = (x.mode, y.mode) {
                    if p != q {
                        why.push(format!("mode {p:04o} vs {q:04o}"));
                    }
                }
            }
            if gran > 0 && !x.is_dir() && !x.is_symlink() {
                if let (Some(p), Some(q)) = (x.mtime, y.mtime) {
                    if p.truncate(gran) != q.truncate(gran) {
                        why.push(format!("mtime {} vs {}", p.to_rfc3339(), q.to_rfc3339()));
                    }
                }
            }
        }
        if !why.is_empty() {
            diffs.push(serde_json::json!({"path": k, "diff": why.join("; ")}));
        }
    }
    for k in mb.keys() {
        if !ma.contains_key(k) {
            diffs.push(serde_json::json!({"path": k, "diff": "only in B"}));
        }
    }
    if out.json {
        out.emit(&serde_json::json!({"entries_a": ma.len(), "entries_b": mb.len(), "differences": diffs}));
    } else {
        for d in &diffs {
            out.line(format!(
                "{}: {}",
                d["path"].as_str().unwrap_or(""),
                d["diff"].as_str().unwrap_or("")
            ));
        }
        out.line(format!(
            "{} entries in A, {} in B, {} difference(s)",
            ma.len(),
            mb.len(),
            diffs.len()
        ));
    }
    Ok(if diffs.is_empty() {
        exit::OK
    } else {
        exit::PARTIAL
    })
}

fn doctor(out: &Out) -> R {
    let mut checks = Vec::new();
    let mut add = |name: &str, ok: bool, detail: String| {
        checks.push(serde_json::json!({"check": name, "ok": ok, "detail": detail}))
    };
    add("version", true, env!("CARGO_PKG_VERSION").into());
    add(
        "platform",
        true,
        format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
    );
    let sd = fsbridge_transfer::state_dir();
    let writable = std::fs::create_dir_all(&sd).is_ok() && tempfile_in(&sd);
    add("state_dir", writable, sd.display().to_string());
    #[cfg(unix)]
    {
        // SAFETY: no preconditions.
        let euid = unsafe { libc_geteuid() };
        add(
            "privileges",
            true,
            if euid == 0 {
                "root: ownership can be preserved; BE CAREFUL with devices".into()
            } else {
                format!("uid {euid}: ownership not preservable; raw devices need read permission")
            },
        );
    }
    let fuse = std::path::Path::new("/dev/fuse").exists();
    add(
        "fuse",
        fuse,
        if fuse {
            "/dev/fuse present: `fsbridge mount` available (read-only)".into()
        } else {
            "no /dev/fuse".into()
        },
    );
    match fsbridge_engine::scan::scan() {
        Ok(d) => add(
            "device_scan",
            true,
            format!("{} block device(s) visible", d.len()),
        ),
        Err(e) => add("device_scan", false, e),
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let c = fsbridge_native::probe_capabilities(&cwd);
    add(
        "cwd_destination",
        true,
        format!(
            "{} case={:?} symlinks={} xattrs={} ts_granularity={}ns",
            c.filesystem,
            c.names.case,
            c.symlinks.symbol(),
            c.extended_attributes.symbol(),
            c.timestamp_granularity_ns
        ),
    );
    if out.json {
        out.emit(&checks);
    } else {
        for c in &checks {
            out.line(format!(
                "[{}] {:<16} {}",
                if c["ok"].as_bool() == Some(true) {
                    " ok "
                } else {
                    "FAIL"
                },
                c["check"].as_str().unwrap_or(""),
                c["detail"].as_str().unwrap_or("")
            ));
        }
    }
    Ok(if checks.iter().all(|c| c["ok"].as_bool() == Some(true)) {
        exit::OK
    } else {
        exit::PARTIAL
    })
}

#[cfg(unix)]
extern "C" {
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}

fn tempfile_in(d: &std::path::Path) -> bool {
    let p = d.join(format!(".doctor-{}", std::process::id()));
    let ok = std::fs::write(&p, b"x").is_ok();
    let _ = std::fs::remove_file(&p);
    ok
}
