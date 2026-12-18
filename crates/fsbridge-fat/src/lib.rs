//! Read-only FAT12/FAT16/FAT32 (with VFAT long names) and exFAT readers.
//!
//! Notes on metadata (see the capability matrix):
//! * FAT has no permissions, owners, links or xattrs. The read-only
//!   attribute is exposed through `dos_attributes`; `mode` is `None`.
//! * FAT timestamps are **local time without zone**: they are read as UTC
//!   unless [`FatOptions::utc_offset_minutes`] gives the offset of the local
//!   time they were recorded in. exFAT records a UTC offset per timestamp,
//!   which is honoured when present (the option applies only to exFAT stamps
//!   without a valid offset).
//! * Lookups are case-insensitive: exFAT through the volume's own up-case
//!   table (validated; see [`upcase`]), FAT long names through the exFAT
//!   recommended up-case table, FAT 8.3 aliases included. `read_dir` keeps
//!   the exact names.
//! * Node ids are interned at listing time (entry sets may span
//!   non-contiguous clusters, so on-disk offsets are not used as ids).

#![forbid(unsafe_code)]

mod common;
pub mod exfat;
pub mod fat;
pub mod upcase;

pub use common::{format_utc_offset, FatOptions, MAX_UTC_OFFSET_MINUTES};
pub use exfat::ExfatFs;
pub use fat::FatFs;
