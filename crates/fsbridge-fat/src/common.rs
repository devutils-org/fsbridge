use fsbridge_core::{days_from_civil_pub, Metadata, NodeId, Timestamp};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
pub fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Decode a DOS date/time pair recorded as local time `utc_offset_minutes`
/// ahead of UTC (UTC = local - offset). Returns None for zero/invalid values.
pub fn dos_time(date: u16, time: u16, centis: u32, utc_offset_minutes: i32) -> Option<Timestamp> {
    if date == 0 {
        return None;
    }
    let year = 1980 + i64::from(date >> 9);
    let month = u32::from((date >> 5) & 0xF);
    let day = u32::from(date & 0x1F);
    if !(1..=12).contains(&month) || day == 0 || day > 31 {
        return None;
    }
    let hour = i64::from(time >> 11);
    let min = i64::from((time >> 5) & 0x3F);
    let sec = i64::from(time & 0x1F) * 2;
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil_pub(year, month, day);
    let mut secs = days * 86400 + hour * 3600 + min * 60 + sec + i64::from(centis / 100);
    secs -= i64::from(utc_offset_minutes) * 60;
    Some(Timestamp::new(secs, (centis % 100) * 10_000_000))
}

/// Options of the FAT and exFAT readers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FatOptions {
    /// UTC offset, in minutes east of UTC, of the local time in which the
    /// timestamps were recorded: every FAT timestamp, and exFAT timestamps
    /// whose `OffsetValid` bit is clear (exFAT spec 7.4.10.2: such stamps are
    /// local time). `0` (the default) reads them as UTC. exFAT timestamps
    /// that carry a valid UTC offset always use their own offset. Same
    /// meaning as the Linux vfat/exfat `time_offset=` mount option.
    pub utc_offset_minutes: i32,
}

/// Largest accepted |offset| (the Linux `time_offset=` bound is 24 h).
pub const MAX_UTC_OFFSET_MINUTES: i32 = 24 * 60;

impl FatOptions {
    pub fn validate(&self) -> fsbridge_core::Result<()> {
        if self.utc_offset_minutes.unsigned_abs() > MAX_UTC_OFFSET_MINUTES.unsigned_abs() {
            return Err(fsbridge_core::FsError::Unsupported(format!(
                "fat: UTC offset of {} minutes is out of range (at most 24 hours)",
                self.utc_offset_minutes
            )));
        }
        Ok(())
    }
}

/// `+HH:MM` / `-HH:MM` rendering of an offset in minutes.
pub fn format_utc_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

/// The forms of a looked-up name (UTF-16 code units) tried in order by the
/// case-insensitive lookup of both readers, after the exact name failed:
///
/// 1. the name without its trailing dots, if it has any: the Linux vfat and
///    exfat drivers (`vfat_striptail_len`, `exfat_striptail_len`) and Win32
///    drop trailing dots before comparing, so `FOO.` names `foo`. Trailing
///    spaces are kept, as Linux does (verified in the Docker lab);
/// 2. the name as given, so that an on-disk name that itself ends with dots
///    (written by another tool) stays reachable case-insensitively, where
///    Linux cannot reach it at all.
///
/// A name made only of dots is never stripped to nothing.
pub fn lookup_forms(target: &[u16]) -> Vec<&[u16]> {
    let dot = u16::from(b'.');
    let end = target.iter().rposition(|&u| u != dot).map_or(0, |i| i + 1);
    if end != 0 && end < target.len() {
        vec![&target[..end], target]
    } else {
        vec![target]
    }
}

/// Interned node table shared by FAT and exFAT readers.
pub struct NodeTable<T: Clone> {
    inner: Mutex<(Vec<Arc<T>>, HashMap<u64, NodeId>)>,
}

impl<T: Clone> NodeTable<T> {
    pub fn new(root: T) -> Self {
        Self {
            inner: Mutex::new((vec![Arc::new(root)], HashMap::new())),
        }
    }
    /// Intern `v`, deduplicating by a stable on-disk `key` (entry location).
    pub fn intern(&self, key: u64, v: T) -> NodeId {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&n) = g.1.get(&key) {
            return n;
        }
        let n = g.0.len() as NodeId;
        g.0.push(Arc::new(v));
        g.1.insert(key, n);
        n
    }
    pub fn get(&self, n: NodeId) -> Option<Arc<T>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .get(n as usize)
            .cloned()
    }
}

/// Information kept per node.
#[derive(Debug, Clone)]
pub struct Node {
    pub md: Metadata,
    pub first_cluster: u32,
    /// Bytes that contain real data (exFAT ValidDataLength); rest reads as zeros.
    pub valid: u64,
    /// exFAT NoFatChain: clusters are contiguous.
    pub contiguous: bool,
    /// FAT12/16 fixed root directory.
    pub fixed_root: bool,
}

/// Small LRU of cluster chains.
pub struct ChainCache {
    inner: Mutex<(HashMap<u32, Arc<Vec<u32>>>, std::collections::VecDeque<u32>)>,
}

impl ChainCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new((HashMap::new(), Default::default())),
        }
    }
    pub fn get_or<E>(
        &self,
        first: u32,
        f: impl FnOnce() -> Result<Vec<u32>, E>,
    ) -> Result<Arc<Vec<u32>>, E> {
        if let Some(v) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .get(&first)
        {
            return Ok(v.clone());
        }
        let v = Arc::new(f()?);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.1.len() >= 128 {
            if let Some(old) = g.1.pop_front() {
                g.0.remove(&old);
            }
        }
        g.1.push_back(first);
        g.0.insert(first, v.clone());
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_forms_strip_trailing_dots_only() {
        let u = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let f = |s: &str| {
            lookup_forms(&u(s))
                .into_iter()
                .map(String::from_utf16_lossy)
                .collect::<Vec<_>>()
        };
        assert_eq!(f("foo"), ["foo"]);
        assert_eq!(f("foo."), ["foo", "foo."]);
        assert_eq!(f("foo..."), ["foo", "foo..."]);
        assert_eq!(f("a.b."), ["a.b", "a.b."]);
        // Spaces are not stripped (Linux keeps them), nor dots before them.
        assert_eq!(f("foo "), ["foo "]);
        assert_eq!(f("foo. "), ["foo. "]);
        assert_eq!(f("foo ."), ["foo ", "foo ."]);
        assert_eq!(f("..."), ["..."]);
        assert_eq!(f(""), [""]);
    }

    #[test]
    fn utc_offset_bounds() {
        let v = |m| {
            FatOptions {
                utc_offset_minutes: m,
            }
            .validate()
            .is_ok()
        };
        assert!(v(0) && v(1440) && v(-1440));
        // i32::MIN has no positive counterpart: `abs()` would panic (debug)
        // or stay negative and pass the bound (release).
        for m in [1441, -1441, i32::MAX, i32::MIN, i32::MIN + 1] {
            assert!(!v(m), "{m} accepted");
        }
    }
}
