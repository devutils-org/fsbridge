//! Normalized metadata model.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A single path component as stored by the filesystem.
///
/// Stored as raw bytes: ext4 names are arbitrary bytes (except `/` and NUL);
/// UTF-16 filesystems (NTFS, FAT LFN, exFAT, APFS is UTF-8) are converted to
/// UTF-8 by their backend. The invariant (no `/`, no NUL, not empty, not `.`
/// or `..`) is enforced by [`FsName::new`].
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FsName(Vec<u8>);

impl FsName {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Option<Self> {
        let b = bytes.into();
        if b.is_empty() || b == b"." || b == b".." || b.iter().any(|&c| c == b'/' || c == 0) {
            None
        } else {
            Some(Self(b))
        }
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn to_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }
    pub fn to_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
    pub fn is_utf8(&self) -> bool {
        self.to_str().is_some()
    }
}

impl fmt::Debug for FsName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_string_lossy())
    }
}
impl fmt::Display for FsName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_lossy())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
    BlockDevice,
    CharDevice,
    Fifo,
    Socket,
    Unknown,
}

impl FileType {
    pub fn as_char(self) -> char {
        match self {
            FileType::Regular => '-',
            FileType::Directory => 'd',
            FileType::Symlink => 'l',
            FileType::BlockDevice => 'b',
            FileType::CharDevice => 'c',
            FileType::Fifo => 'p',
            FileType::Socket => 's',
            FileType::Unknown => '?',
        }
    }
}

/// UTC timestamp with nanosecond field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Timestamp {
    pub secs: i64,
    pub nanos: u32,
}

impl Timestamp {
    pub fn new(secs: i64, nanos: u32) -> Self {
        Self {
            secs,
            nanos: nanos.min(999_999_999),
        }
    }
    /// Truncate to a granularity expressed in nanoseconds (e.g. 2_000_000_000 for FAT mtime).
    pub fn truncate(self, granularity_ns: u64) -> Self {
        if granularity_ns <= 1 {
            return self;
        }
        let total = self.secs as i128 * 1_000_000_000 + self.nanos as i128;
        let g = granularity_ns as i128;
        let t = total.div_euclid(g) * g;
        Self {
            secs: t.div_euclid(1_000_000_000) as i64,
            nanos: t.rem_euclid(1_000_000_000) as u32,
        }
    }
    pub fn to_system_time(self) -> Option<std::time::SystemTime> {
        use std::time::{Duration, UNIX_EPOCH};
        if self.secs >= 0 {
            UNIX_EPOCH.checked_add(Duration::new(self.secs as u64, self.nanos))
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::new(self.secs.unsigned_abs(), 0))?
                .checked_add(Duration::from_nanos(self.nanos as u64))
        }
    }
    pub fn from_system_time(t: std::time::SystemTime) -> Self {
        match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => Self::new(d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                let mut secs = -(d.as_secs() as i64);
                let mut nanos = d.subsec_nanos();
                if nanos > 0 {
                    secs -= 1;
                    nanos = 1_000_000_000 - nanos;
                }
                Self::new(secs, nanos)
            }
        }
    }
    /// RFC 3339-ish UTC rendering without external deps.
    pub fn to_rfc3339(self) -> String {
        let days = self.secs.div_euclid(86400);
        let rem = self.secs.rem_euclid(86400);
        let (y, m, d) = civil_from_days(days);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
            y,
            m,
            d,
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60,
            self.nanos
        )
    }
}

/// Howard Hinnant's days-from-civil inverse.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Days since 1970-01-01 for a civil date (used by FAT/exFAT date decoding).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Extended attribute (name includes its namespace prefix, e.g. `user.foo`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Xattr {
    pub name: String,
    #[serde(with = "hex_bytes")]
    pub value: Vec<u8>,
}

/// Normalized metadata. Every field a source cannot provide is `None` —
/// never a fabricated default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    pub file_type: FileType,
    pub size: u64,
    /// Permission bits (`0o7777` mask: rwx + setuid/setgid/sticky).
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime: Option<Timestamp>,
    pub atime: Option<Timestamp>,
    /// Inode change time (not settable on most destinations).
    pub ctime: Option<Timestamp>,
    /// Creation (birth) time.
    pub btime: Option<Timestamp>,
    pub nlink: Option<u32>,
    /// Filesystem-local identity (inode number) used for hard-link detection.
    pub file_id: Option<u64>,
    /// Device number for block/char devices.
    pub rdev: Option<u64>,
    /// DOS/Windows attribute bits (FAT, exFAT, NTFS).
    pub dos_attributes: Option<u32>,
    /// Number of bytes actually allocated on disk, if known.
    pub allocated: Option<u64>,
}

impl Metadata {
    pub fn new(file_type: FileType, size: u64) -> Self {
        Self {
            file_type,
            size,
            mode: None,
            uid: None,
            gid: None,
            mtime: None,
            atime: None,
            ctime: None,
            btime: None,
            nlink: None,
            file_id: None,
            rdev: None,
            dos_attributes: None,
            allocated: None,
        }
    }
    pub fn is_dir(&self) -> bool {
        self.file_type == FileType::Directory
    }
    pub fn is_file(&self) -> bool {
        self.file_type == FileType::Regular
    }
    pub fn is_symlink(&self) -> bool {
        self.file_type == FileType::Symlink
    }
    /// `ls -l` style mode string.
    pub fn mode_string(&self) -> String {
        let mut s = String::with_capacity(10);
        s.push(self.file_type.as_char());
        match self.mode {
            None => s.push_str("?????????"),
            Some(m) => {
                let bits = [
                    (0o400, 'r'),
                    (0o200, 'w'),
                    (0o100, 'x'),
                    (0o040, 'r'),
                    (0o020, 'w'),
                    (0o010, 'x'),
                    (0o004, 'r'),
                    (0o002, 'w'),
                    (0o001, 'x'),
                ];
                for (i, (b, c)) in bits.iter().enumerate() {
                    let set = m & b != 0;
                    let special = match i {
                        2 if m & 0o4000 != 0 => Some(if set { 's' } else { 'S' }),
                        5 if m & 0o2000 != 0 => Some(if set { 's' } else { 'S' }),
                        8 if m & 0o1000 != 0 => Some(if set { 't' } else { 'T' }),
                        _ => None,
                    };
                    s.push(special.unwrap_or(if set { *c } else { '-' }));
                }
            }
        }
        s
    }
}

/// A directory entry as returned by `read_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: FsName,
    pub node: u64,
    /// Type hint from the directory entry, if the format stores one.
    pub file_type: Option<FileType>,
}

pub(crate) mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(v.len() * 2);
        for b in v {
            out.push_str(&format!("{b:02x}"));
        }
        s.serialize_str(&out)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        if s.len() % 2 != 0 {
            return Err(serde::de::Error::custom("odd hex length"));
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(serde::de::Error::custom))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn names_reject_separators() {
        assert!(FsName::new("a/b").is_none());
        assert!(FsName::new("..").is_none());
        assert!(FsName::new("").is_none());
        assert!(FsName::new(vec![b'a', 0]).is_none());
        assert!(FsName::new(vec![0xff, 0xfe]).is_some());
    }

    #[test]
    fn rfc3339() {
        assert_eq!(
            Timestamp::new(0, 0).to_rfc3339(),
            "1970-01-01T00:00:00.000000000Z"
        );
        assert_eq!(
            Timestamp::new(1_700_000_000, 5).to_rfc3339(),
            "2023-11-14T22:13:20.000000005Z"
        );
        assert_eq!(
            Timestamp::new(-1, 0).to_rfc3339(),
            "1969-12-31T23:59:59.000000000Z"
        );
    }

    #[test]
    fn mode_string() {
        let mut m = Metadata::new(FileType::Regular, 0);
        m.mode = Some(0o4755);
        assert_eq!(m.mode_string(), "-rwsr-xr-x");
    }

    proptest! {
        #[test]
        fn civil_roundtrip(days in -1_000_000i64..1_000_000) {
            let (y, m, d) = civil_from_days(days);
            prop_assert_eq!(days_from_civil(y, m, d), days);
        }
        #[test]
        fn systime_roundtrip(secs in -10_000_000_000i64..10_000_000_000, nanos in 0u32..1_000_000_000) {
            // SystemTime resolution is platform-defined: 1 ns on Unix,
            // 100 ns on Windows (found by CI on windows-2022).
            let res = if cfg!(windows) { 100 } else { 1 };
            let t = Timestamp::new(secs, nanos - nanos % res);
            prop_assert_eq!(Timestamp::from_system_time(t.to_system_time().unwrap()), t);
        }
        #[test]
        fn truncate_le(secs in -1_000_000i64..1_000_000, nanos in 0u32..1_000_000_000, g in 1u64..3_000_000_000) {
            let t = Timestamp::new(secs, nanos);
            prop_assert!(t.truncate(g) <= t);
        }
    }
}
