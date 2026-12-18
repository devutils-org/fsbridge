//! Read-only FAT12/FAT16/FAT32 (with VFAT long names) and exFAT readers.
//!
//! Notes on metadata (see the capability matrix):
//! * FAT has no permissions, owners, links or xattrs. The read-only
//!   attribute is exposed through `dos_attributes`; `mode` is `None`.
//! * FAT timestamps are **local time without zone**: they are reported as
//!   if they were UTC (documented limitation). exFAT records a UTC offset,
//!   which is honoured when present.
//! * Node ids are interned at listing time (entry sets may span
//!   non-contiguous clusters, so on-disk offsets are not used as ids).

#![forbid(unsafe_code)]

mod common;
pub mod exfat;
pub mod fat;

pub use exfat::ExfatFs;
pub use fat::FatFs;
