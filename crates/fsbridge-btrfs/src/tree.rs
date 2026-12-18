//! B-tree blocks: header, checksums, mirrors, and range search.

use crate::chunk::ChunkMap;
use crate::csum::CsumType;
use crate::raw::{u32_at, u64_at, u8_at};
use fsbridge_block::DeviceRef;
use fsbridge_core::{FsError, Result};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const HEADER_SIZE: usize = 101;
const LEAF_ITEM_SIZE: usize = 25;
const KEY_PTR_SIZE: usize = 33;
pub const MAX_LEVEL: u8 = 8;
/// Upper bound on tree blocks visited by one range search.
const VISIT_BUDGET: usize = 4_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    pub objectid: u64,
    pub ty: u8,
    pub offset: u64,
}

impl Key {
    pub const fn new(objectid: u64, ty: u8, offset: u64) -> Self {
        Self {
            objectid,
            ty,
            offset,
        }
    }
    pub fn parse(b: &[u8], off: usize) -> Result<Self> {
        Ok(Self {
            objectid: u64_at(b, off)?,
            ty: u8_at(b, off + 8)?,
            offset: u64_at(b, off + 9)?,
        })
    }
}

/// A verified tree block.
#[derive(Debug)]
pub struct Node {
    pub level: u8,
    pub nritems: usize,
    pub generation: u64,
    pub owner: u64,
    data: Vec<u8>,
}

impl Node {
    fn parse(data: Vec<u8>) -> Result<Self> {
        let nritems = u32_at(&data, 0x60)? as usize;
        let level = u8_at(&data, 0x64)?;
        if level >= MAX_LEVEL {
            return Err(FsError::corrupt(format!("btrfs: tree block level {level}")));
        }
        let per = if level == 0 {
            LEAF_ITEM_SIZE
        } else {
            KEY_PTR_SIZE
        };
        if nritems > (data.len() - HEADER_SIZE) / per {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block claims {nritems} items"
            )));
        }
        let n = Node {
            level,
            nritems,
            generation: u64_at(&data, 0x50)?,
            owner: u64_at(&data, 0x58)?,
            data,
        };
        let mut prev: Option<Key> = None;
        for i in 0..nritems {
            let k = n.key(i)?;
            if prev.is_some_and(|p| p >= k) {
                return Err(FsError::corrupt("btrfs: tree block keys out of order"));
            }
            prev = Some(k);
            if level == 0 {
                n.item(i)?;
            } else if n.child(i)? == 0 {
                return Err(FsError::corrupt("btrfs: null child pointer"));
            }
        }
        Ok(n)
    }

    fn entry_off(&self, i: usize) -> usize {
        let per = if self.level == 0 {
            LEAF_ITEM_SIZE
        } else {
            KEY_PTR_SIZE
        };
        HEADER_SIZE + i * per
    }

    pub fn key(&self, i: usize) -> Result<Key> {
        Key::parse(&self.data, self.entry_off(i))
    }

    /// Leaf item payload.
    pub fn item(&self, i: usize) -> Result<&[u8]> {
        let e = self.entry_off(i);
        let off = u32_at(&self.data, e + 17)? as usize;
        let size = u32_at(&self.data, e + 21)? as usize;
        let start = HEADER_SIZE
            .checked_add(off)
            .ok_or_else(|| FsError::corrupt("btrfs: item offset overflow"))?;
        // Item data must not overlap the item headers.
        let headers_end = HEADER_SIZE + self.nritems * LEAF_ITEM_SIZE;
        if start < headers_end {
            return Err(FsError::corrupt("btrfs: leaf item overlaps item headers"));
        }
        start
            .checked_add(size)
            .and_then(|end| self.data.get(start..end))
            .ok_or_else(|| FsError::corrupt("btrfs: leaf item out of bounds"))
    }

    pub fn child(&self, i: usize) -> Result<u64> {
        u64_at(&self.data, self.entry_off(i) + 17)
    }

    /// Generation the parent recorded for child `i`.
    pub fn child_generation(&self, i: usize) -> Result<u64> {
        u64_at(&self.data, self.entry_off(i) + 25)
    }
}

/// Small bounded FIFO cache.
pub struct Lru<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    cap: usize,
}

impl<K: Hash + Eq + Clone, V: Clone> Lru<K, V> {
    pub fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }
    pub fn get(&self, k: &K) -> Option<V> {
        self.map.get(k).cloned()
    }
    pub fn put(&mut self, k: K, v: V) {
        if self.map.contains_key(&k) {
            return;
        }
        if self.order.len() >= self.cap {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(k.clone());
        self.map.insert(k, v);
    }
}

/// Root of a tree: block address, level, the generation recorded for the
/// root block (superblock or ROOT_ITEM) and the tree id owning it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeRoot {
    pub bytenr: u64,
    pub level: u8,
    pub generation: u64,
    pub owner: u64,
}

const TREE_RELOC_OBJECTID: u64 = u64::MAX - 7; // -8

/// Subvolume tree id (kernel `is_fstree`).
pub fn is_fstree(id: u64) -> bool {
    use crate::items::{FIRST_FREE_OBJECTID, FS_TREE_OBJECTID};
    id == FS_TREE_OBJECTID || (FIRST_FREE_OBJECTID..=i64::MAX as u64).contains(&id)
}

/// What a tree block must look like, from its parent (or root pointer).
#[derive(Debug, Clone, Copy)]
struct Expect {
    generation: u64,
    owner: u64,
}

impl Expect {
    /// Kernel `verify_parent_transid` + `btrfs_check_eb_owner`: the block
    /// must carry the generation its parent recorded (an older, internally
    /// valid copy means a lost or misdirected write), and belong to the
    /// tree (any subvolume tree for subvolumes: snapshots share blocks).
    fn check(&self, logical: u64, n: &Node) -> Result<()> {
        if n.generation != self.generation {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block {logical} has generation {} (parent expects {})",
                n.generation, self.generation
            )));
        }
        let owner_ok = if is_fstree(self.owner) {
            is_fstree(n.owner) || (n.level > 0 && n.owner == TREE_RELOC_OBJECTID)
        } else {
            n.owner == self.owner
        };
        if !owner_ok {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block {logical} has owner {} (expected tree {})",
                n.owner, self.owner
            )));
        }
        Ok(())
    }
}

/// A member device of the volume.
#[derive(Clone)]
pub struct Member {
    pub dev: DeviceRef,
    /// Device uuid from its superblock (`dev_item.uuid`).
    pub uuid: [u8; 16],
}

/// Metadata access: chunk mapping + verified, cached tree blocks.
pub struct Meta {
    /// Present member devices by devid.
    pub devs: BTreeMap<u64, Member>,
    pub chunks: ChunkMap,
    pub nodesize: u32,
    pub csum: CsumType,
    pub fsid: [u8; 16],
    pub verify: bool,
    cache: Mutex<Lru<u64, Arc<Node>>>,
    fallbacks: AtomicU64,
}

impl Meta {
    pub fn new(
        devs: BTreeMap<u64, Member>,
        chunks: ChunkMap,
        nodesize: u32,
        csum: CsumType,
        fsid: [u8; 16],
        verify: bool,
        cache_nodes: usize,
    ) -> Self {
        Self {
            devs,
            chunks,
            nodesize,
            csum,
            fsid,
            verify,
            cache: Mutex::new(Lru::new(cache_nodes)),
            fallbacks: AtomicU64::new(0),
        }
    }

    /// Count a read served by another copy than the first.
    pub fn note_fallback(&self) {
        self.fallbacks.fetch_add(1, Ordering::Relaxed);
    }

    pub fn fallbacks(&self) -> u64 {
        self.fallbacks.load(Ordering::Relaxed)
    }

    /// Number of copies of the chunk holding `[logical, logical+len)`.
    pub fn copies(&self, logical: u64, len: u64) -> Result<usize> {
        Ok(self.chunks.lookup(logical, len)?.copies())
    }

    /// Read `buf.len()` bytes at `logical` from copy `mirror` (the range must
    /// lie in one chunk). Returns the number of copies available. A copy on
    /// a missing device is an error (`NotFound`): callers try the next one.
    pub fn read_mirror(&self, logical: u64, mirror: usize, buf: &mut [u8]) -> Result<usize> {
        let c = self.chunks.lookup(logical, buf.len() as u64)?;
        let mut done = 0usize;
        for seg in c.map(logical, buf.len() as u64, mirror)? {
            let s = &c.stripes[seg.stripe];
            let m = self.devs.get(&s.devid).ok_or_else(|| {
                FsError::NotFound(format!(
                    "btrfs: copy {} of logical {} is on device {} ({}), which is missing",
                    mirror + 1,
                    logical + done as u64,
                    s.devid,
                    crate::sb::fmt_uuid(&s.dev_uuid)
                ))
            })?;
            let n = seg.len as usize;
            m.dev.read_at(seg.physical, &mut buf[done..done + n])?;
            done += n;
        }
        Ok(c.copies())
    }

    fn load_node(&self, logical: u64, expect: Expect) -> Result<Node> {
        let ns = self.nodesize as usize;
        // Mapping errors are final; device errors, a missing device or a
        // bad block try the next copy.
        let copies = self.copies(logical, ns as u64)?;
        let mut errs = Vec::new();
        for mirror in 0..copies {
            let mut buf = vec![0u8; ns];
            match self.read_mirror(logical, mirror, &mut buf) {
                Ok(_) => {}
                Err(e @ FsError::Unsupported(_)) => return Err(e),
                Err(e) => {
                    errs.push(e);
                    continue;
                }
            }
            match self
                .check_block(logical, buf)
                .and_then(|n| expect.check(logical, &n).map(|()| n))
            {
                Ok(n) => {
                    if mirror > 0 {
                        self.note_fallback();
                    }
                    return Ok(n);
                }
                Err(e) => errs.push(e),
            }
        }
        Err(crate::all_copies_failed(logical, errs))
    }

    fn check_block(&self, logical: u64, buf: Vec<u8>) -> Result<Node> {
        if self.verify && !self.csum.matches(&buf[0x20..], &buf[..32]) {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block {logical} checksum mismatch ({})",
                self.csum.name()
            )));
        }
        if u64_at(&buf, 0x30)? != logical {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block {logical} has a wrong bytenr"
            )));
        }
        if buf[0x20..0x30] != self.fsid {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block {logical} belongs to another filesystem"
            )));
        }
        Node::parse(buf)
    }

    fn node(&self, logical: u64, expect: Expect) -> Result<Arc<Node>> {
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&logical);
        if let Some(n) = cached {
            if expect.check(logical, &n).is_ok() {
                return Ok(n);
            }
            // The cached copy does not match this parent: try every copy
            // against it (not cached, the cached copy may suit others).
            return self.load_node(logical, expect).map(Arc::new);
        }
        let n = Arc::new(self.load_node(logical, expect)?);
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(logical, n.clone());
        Ok(n)
    }

    /// All leaf items with `lo <= key <= hi`, in key order.
    pub fn range(&self, root: TreeRoot, lo: Key, hi: Key) -> Result<Vec<(Key, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut budget = VISIT_BUDGET;
        self.walk(
            root.bytenr,
            root.level,
            Expect {
                generation: root.generation,
                owner: root.owner,
            },
            true,
            lo,
            hi,
            None,
            None,
            &mut out,
            &mut budget,
        )?;
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        &self,
        logical: u64,
        level: u8,
        expect: Expect,
        is_root: bool,
        lo: Key,
        hi: Key,
        lower: Option<Key>,
        upper: Option<Key>,
        out: &mut Vec<(Key, Vec<u8>)>,
        budget: &mut usize,
    ) -> Result<()> {
        if *budget == 0 {
            return Err(FsError::corrupt(
                "btrfs: tree search visits too many blocks",
            ));
        }
        *budget -= 1;
        let n = self.node(logical, expect)?;
        if n.level != level {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block {logical} has level {} (expected {level})",
                n.level
            )));
        }
        if n.nritems == 0 {
            if is_root && level == 0 {
                return Ok(());
            }
            return Err(FsError::corrupt(format!(
                "btrfs: empty non-root tree block {logical}"
            )));
        }
        // Every key must lie in the range the parent assigned to this block.
        let first = n.key(0)?;
        let last = n.key(n.nritems - 1)?;
        if lower.is_some_and(|l| first != l) || upper.is_some_and(|u| last >= u) {
            return Err(FsError::corrupt(format!(
                "btrfs: tree block {logical} keys do not match its parent"
            )));
        }
        if level == 0 {
            let start = (0..n.nritems)
                .find(|&i| n.key(i).is_ok_and(|k| k >= lo))
                .unwrap_or(n.nritems);
            for i in start..n.nritems {
                let k = n.key(i)?;
                if k > hi {
                    break;
                }
                out.push((k, n.item(i)?.to_vec()));
            }
            return Ok(());
        }
        for i in 0..n.nritems {
            let k = n.key(i)?;
            if k > hi {
                break;
            }
            let next = if i + 1 < n.nritems {
                Some(n.key(i + 1)?)
            } else {
                upper
            };
            if next.is_some_and(|nx| nx <= lo) {
                continue;
            }
            self.walk(
                n.child(i)?,
                level - 1,
                Expect {
                    generation: n.child_generation(i)?,
                    owner: expect.owner,
                },
                false,
                lo,
                hi,
                Some(k),
                next,
                out,
                budget,
            )?;
        }
        Ok(())
    }
}
