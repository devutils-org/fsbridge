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

/// Decode a DOS date/time pair. Returns None for zero/invalid values.
pub fn dos_time(date: u16, time: u16, centis: u32, utc_offset_15min: i32) -> Option<Timestamp> {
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
    secs -= i64::from(utc_offset_15min) * 15 * 60;
    Some(Timestamp::new(secs, (centis % 100) * 10_000_000))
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
