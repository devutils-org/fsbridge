//! Read-only FUSE exposure of an FSBridge reader.
//!
//! Kept out of the core on purpose: the copy engine never needs a mount, and
//! this crate is the only one that depends on a kernel interface (`/dev/fuse`
//! through the `fuser` crate, which contains the FFI and `unsafe` code; this
//! crate itself has none).
//!
//! Safety properties of a mount:
//! * always `ro`; every write-type FUSE operation is left unimplemented
//!   (the kernel never even sends them because of `ro`);
//! * `nosuid` and `nodev` always: an image may contain setuid-root binaries
//!   or device nodes pointing at host disks;
//! * `noexec` unless the caller explicitly allows execution;
//! * no `allow_other`: only the mounting user can access the tree.
//!
//! Windows (WinFsp / Dokan) is not implemented.

#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fuse;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use fuse::{mount_blocking, unmount, MountOptions};

/// Whether this build can mount at all.
pub const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));
