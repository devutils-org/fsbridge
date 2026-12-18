//! FSBridge core abstractions.
//!
//! * [`Metadata`] — the normalized, filesystem-independent metadata model.
//! * [`FilesystemReader`] — read-only access to a mounted-in-userspace volume.
//! * [`FilesystemWriter`] / [`FileSink`] — destination side of transfers.
//! * [`Capabilities`] — what a backend can *actually* do, used both for the
//!   capability matrix and for metadata negotiation between source and
//!   destination.
//! * [`VPath`] — a validated, `..`-free virtual path inside a volume.

#![forbid(unsafe_code)]

pub mod caps;
pub mod error;
pub mod meta;
pub mod path;
pub mod traits;

pub use caps::{Capabilities, CaseSensitivity, NameRules, Support};
pub use error::{FsError, Result};
pub use meta::{
    days_from_civil as days_from_civil_pub, DirEntry, FileType, FsName, Metadata, Timestamp, Xattr,
};
pub use path::VPath;
pub use traits::{
    FileSink, FilesystemReader, FilesystemWriter, NodeId, ReaderExt, VolumeInfo, WriteOptions,
};
