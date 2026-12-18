//! `fsbridge` command-line interface.

mod commands;
mod output;

use clap::{Parser, Subcommand};
use std::process::ExitCode;

/// Exit codes (documented in docs/cli.md).
pub mod exit {
    pub const OK: u8 = 0;
    /// Partial failure, or differences found (`compare`, `verify`).
    pub const PARTIAL: u8 = 1;
    /// Transfer refused before writing (strict policy, collisions, space).
    pub const REFUSED: u8 = 2;
    /// Integrity failure (content mismatch).
    pub const INTEGRITY: u8 = 3;
    /// Cancelled (Ctrl-C) — resumable.
    pub const CANCELLED: u8 = 4;
    /// Runtime error (cannot open, unsupported filesystem, corrupt structure...).
    pub const ERROR: u8 = 10;
    /// Command-line usage error.
    pub const USAGE: u8 = 64;
}

#[derive(Parser)]
#[command(
    name = "fsbridge",
    version,
    about = "Read any supported filesystem. Transfer anywhere. Preserve what matters.",
    long_about = "FSBridge reads foreign filesystems (ext2/3/4, FAT12/16/32, exFAT, NTFS: read-only; \
see `fsbridge capabilities` for what is really supported) from disk images and devices, \
without mounting them, and transfers their content to the host filesystem with integrity \
verification and explicit metadata translation.\n\nLocations: `disk.img:/path`, `disk.img@2:/path` \
(partition 2), `/dev/sdb1:/path`, or a plain host path."
)]
pub struct Cli {
    /// Machine-readable JSON output on stdout.
    #[arg(long, global = true)]
    json: bool,
    /// Do not print progress.
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Log format for diagnostics on stderr.
    #[arg(long, global = true, value_parser = ["text", "json"], default_value = "text")]
    log_format: String,
    /// UTC offset of the local time FAT timestamps were recorded in
    /// (`+02:00`, `-05:30`, `0`). FAT stores local time without a zone;
    /// by default it is read as UTC. Also applies to exFAT timestamps that
    /// carry no UTC offset (exFAT stamps with an offset keep their own).
    /// Recorded in the transfer journal: `resume` and `verify` reuse it and
    /// refuse a different value.
    #[arg(long, global = true, value_name = "±HH:MM", value_parser = parse_utc_offset, allow_hyphen_values = true)]
    fat_utc_offset: Option<i32>,
    /// Another member device (image file or block device, opened read-only)
    /// of a multi-device Btrfs volume; repeat for each member. The
    /// location's own image is one member; order does not matter (members
    /// are matched by filesystem uuid and devid). Recorded in the transfer
    /// journal like --fat-utc-offset.
    #[arg(long = "btrfs-device", global = true, value_name = "PATH")]
    btrfs_device: Vec<std::path::PathBuf>,
    /// Btrfs subvolume or snapshot to read instead of the default one: its
    /// numeric id, or its path from the top level as `fsbridge subvolumes`
    /// (or `btrfs subvolume list`) prints it; `/` = the top level (id 5).
    /// Recorded in the transfer journal like --fat-utc-offset.
    #[arg(long = "btrfs-subvol", global = true, value_name = "ID|PATH")]
    btrfs_subvol: Option<String>,
    /// Image or device holding the external realtime section of an XFS
    /// volume (what `mount -o rtdev=` would be given). Without it, files
    /// stored on the realtime device are refused; every other file reads.
    /// Refused for a volume that is not XFS. Not recorded in the transfer
    /// journal: give it again to `resume` / `verify`.
    #[arg(long, global = true, value_name = "PATH")]
    xfs_rtdev: Option<std::path::PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// List host block devices (Linux; read-only, nothing is opened).
    Scan,
    /// Show the partition table and filesystem signatures of an image or device.
    Probe { device: String },
    /// Show volume information of a location.
    Info { location: String },
    /// List the subvolumes and snapshots (and member devices) of a Btrfs volume.
    Subvolumes { location: String },
    /// List a directory.
    Ls {
        location: String,
        /// Long format.
        #[arg(short, long)]
        long: bool,
        /// Recursive.
        #[arg(short = 'R', long)]
        recursive: bool,
    },
    /// Show full metadata of an entry (does not follow a final symlink).
    Stat {
        location: String,
        /// Follow a final symlink.
        #[arg(short = 'L', long)]
        follow: bool,
    },
    /// Write a file's content to stdout.
    Cat { location: String },
    /// Hash a file (blake3 or sha256).
    Hash {
        location: String,
        #[arg(long, default_value = "blake3")]
        algo: String,
    },
    /// Copy files/directories from any readable location to a host directory.
    Copy(commands::copy::CopyArgs),
    /// Resume an interrupted transfer.
    Resume {
        id: String,
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Re-verify a finished transfer (re-hash source and destination).
    Verify { id: String },
    /// List recorded transfers.
    Transfers,
    /// Show the capability matrix (optionally probe a destination directory).
    Capabilities {
        /// Probe what this host directory supports as a transfer destination.
        #[arg(long)]
        destination: Option<String>,
    },
    /// Compare two locations (content, type, size, symlinks, mode, mtime).
    Compare {
        a: String,
        b: String,
        /// Do not compare permission bits.
        #[arg(long)]
        no_mode: bool,
        /// mtime comparison granularity in ns (0 disables).
        #[arg(long, default_value_t = 1_000_000_000)]
        mtime_granularity: u64,
    },
    /// Re-apply metadata recorded by `--metadata preserve` (sidecar manifest).
    RestoreMetadata(commands::restore::RestoreArgs),
    /// Mount an image (or a directory inside it) read-only through FUSE.
    ///
    /// Always ro,nosuid,nodev; noexec unless --allow-exec. Runs in the
    /// foreground until unmounted (Ctrl-C or `fsbridge unmount`).
    Mount {
        location: String,
        mountpoint: std::path::PathBuf,
        /// Allow executing programs from the mount.
        #[arg(long)]
        allow_exec: bool,
    },
    /// Unmount a mount made by `fsbridge mount`.
    Unmount {
        mountpoint: std::path::PathBuf,
        /// Lazy unmount (detach now, finish when no longer busy).
        #[arg(long)]
        lazy: bool,
    },
    /// Check the environment (privileges, FUSE, state directory, tools).
    Doctor,
    /// Print shell completions.
    Completions { shell: clap_complete::Shell },
}

/// Parse `+HH:MM`, `-HH:MM`, `+HHMM`, `+HH`, `0`, `Z` or `UTC` into minutes
/// east of UTC (at most 24 hours, the Linux `time_offset=` bound).
fn parse_utc_offset(s: &str) -> Result<i32, String> {
    let bad = || format!("invalid UTC offset `{s}` (expected ±HH:MM, e.g. +02:00 or -05:30)");
    let t = s.trim();
    if matches!(t, "0" | "Z" | "z" | "UTC" | "utc") {
        return Ok(0);
    }
    let (sign, rest) = match t.as_bytes().first() {
        Some(b'+') => (1, &t[1..]),
        Some(b'-') => (-1, &t[1..]),
        _ => return Err(bad()),
    };
    // Only ASCII is valid below; checking it first also keeps the byte
    // indexing of `split_at` on char boundaries.
    if !rest.is_ascii() {
        return Err(bad());
    }
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h, m),
        None if rest.len() == 4 => rest.split_at(2),
        None => (rest, "0"),
    };
    let digits = |x: &str| !x.is_empty() && x.len() <= 2 && x.bytes().all(|b| b.is_ascii_digit());
    if !digits(h) || !digits(m) {
        return Err(bad());
    }
    let (h, m): (i32, i32) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    let total = h * 60 + m;
    if m > 59 || total > fsbridge_engine::MAX_FAT_UTC_OFFSET_MINUTES {
        return Err(format!("UTC offset `{s}` out of range (at most ±24:00)"));
    }
    Ok(sign * total)
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let code = if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                0
            } else {
                exit::USAGE
            };
            let _ = e.print();
            return ExitCode::from(code);
        }
    };
    let out = output::Out::new(cli.json, cli.quiet, cli.log_format == "json");
    commands::set_fat_utc_offset_arg(cli.fat_utc_offset);
    commands::set_btrfs_args(cli.btrfs_device, cli.btrfs_subvol);
    commands::set_xfs_rtdev_arg(cli.xfs_rtdev.clone());
    let code = match commands::run(&cli.cmd, &out) {
        Ok(c) => c,
        Err(e) => {
            out.error(&e);
            exit::ERROR
        }
    };
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::parse_utc_offset as p;

    #[test]
    fn utc_offset_syntax() {
        assert_eq!(p("+02:00"), Ok(120));
        assert_eq!(p("-05:30"), Ok(-330));
        assert_eq!(p("+0545"), Ok(345));
        assert_eq!(p("+14"), Ok(840));
        assert_eq!(p("-0"), Ok(0));
        assert_eq!(p("0"), Ok(0));
        assert_eq!(p("Z"), Ok(0));
        assert_eq!(p("UTC"), Ok(0));
        assert_eq!(p("+24:00"), Ok(1440));
        for bad in [
            "", "2", "02:00", "+", "+2:60", "+24:01", "+123", "+1:2:3", "+a:00", "+02:5x", "--1",
            "+ 2", "+1é1", "-é", "+é:00", "+0é0",
        ] {
            assert!(p(bad).is_err(), "{bad:?} accepted");
        }
    }
}
