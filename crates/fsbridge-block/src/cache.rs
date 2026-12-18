//! Bounded page cache.
//!
//! Filesystem parsers re-read the same metadata blocks (superblock, group
//! descriptors, inode tables, directory blocks) many times. `CachedDevice`
//! keeps up to `capacity` pages of `page_size` bytes with a CLOCK-ish LRU
//! approximation. Large reads (>= 4 pages) bypass the cache so that streaming
//! file data does not evict metadata.

use crate::{check_bounds, BlockDevice, DeviceRef, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Default, Clone, Copy)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub bypass: u64,
}

#[derive(Debug)]
struct Inner {
    pages: HashMap<u64, (Arc<Vec<u8>>, u64)>,
    tick: u64,
}

#[derive(Debug)]
pub struct CachedDevice {
    inner: DeviceRef,
    page_size: u64,
    capacity: usize,
    state: Mutex<Inner>,
    hits: AtomicU64,
    misses: AtomicU64,
    bypass: AtomicU64,
}

impl CachedDevice {
    /// `page_size` is rounded up to a power of two (minimum 512); `capacity`
    /// is the maximum number of pages kept (0 disables caching).
    pub fn new(inner: DeviceRef, page_size: u32, capacity: usize) -> Self {
        let page_size = u64::from(page_size.max(1).next_power_of_two());
        Self {
            inner,
            page_size,
            capacity,
            state: Mutex::new(Inner {
                pages: HashMap::new(),
                tick: 0,
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bypass: AtomicU64::new(0),
        }
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bypass: self.bypass.load(Ordering::Relaxed),
        }
    }

    fn page(&self, idx: u64) -> Result<Arc<Vec<u8>>> {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.tick += 1;
            let tick = st.tick;
            if let Some(entry) = st.pages.get_mut(&idx) {
                entry.1 = tick;
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(entry.0.clone());
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let start = idx * self.page_size;
        let len = self.page_size.min(self.inner.size() - start);
        let mut v = vec![0u8; len as usize];
        self.inner.read_at(start, &mut v)?;
        let v = Arc::new(v);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.pages.len() >= self.capacity {
            // Evict the least recently used page. O(n) but n is small and
            // eviction only happens on misses.
            if let Some((&victim, _)) = st.pages.iter().min_by_key(|(_, (_, t))| *t) {
                st.pages.remove(&victim);
            }
        }
        let tick = st.tick;
        st.pages.insert(idx, (v.clone(), tick));
        Ok(v)
    }
}

impl BlockDevice for CachedDevice {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_bounds(offset, buf.len() as u64, self.size())?;
        if self.capacity == 0 || buf.len() as u64 >= self.page_size * 4 {
            self.bypass.fetch_add(1, Ordering::Relaxed);
            return self.inner.read_at(offset, buf);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let idx = pos / self.page_size;
            let in_page = (pos % self.page_size) as usize;
            let page = self.page(idx)?;
            let n = (page.len() - in_page).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&page[in_page..in_page + n]);
            done += n;
        }
        Ok(())
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
}
