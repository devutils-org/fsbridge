//! Generic HFS+ B-tree reader (catalog, extents overflow, attributes).
//!
//! Every node is validated before use (descriptor, record offset table,
//! node kind and height along a descent) and every walk is bounded by the
//! number of nodes in the tree, so a hostile tree cannot loop.

use crate::be::{be16, be32};
use crate::fork::{Mapped, Vol};
use fsbridge_core::{FsError, Result};
use std::cmp::Ordering;

const MAX_DEPTH: u16 = 16;
const KIND_INDEX: i8 = 0;
const KIND_HEADER: i8 = 1;
const KIND_LEAF: i8 = -1;

fn corrupt(tree: &str, m: impl std::fmt::Display) -> FsError {
    FsError::Corrupt(format!("hfsplus: {tree} B-tree: {m}"))
}

#[derive(Debug, Clone)]
pub struct BTree {
    pub name: &'static str,
    pub fork: Mapped,
    pub node_size: u32,
    pub root: u32,
    pub depth: u16,
    pub total_nodes: u32,
    pub max_key_len: u16,
    pub big_keys: bool,
    pub var_index_keys: bool,
    pub compare_type: u8,
}

#[derive(Debug)]
pub struct Node {
    pub data: Vec<u8>,
    pub kind: i8,
    pub height: u8,
    pub flink: u32,
    /// `(start, end)` of each record.
    pub recs: Vec<(usize, usize)>,
}

impl Node {
    pub fn record(&self, i: usize) -> &[u8] {
        let (s, e) = self.recs[i];
        &self.data[s..e]
    }
}

impl BTree {
    pub fn open(vol: &Vol, name: &'static str, fork: Mapped) -> Result<Self> {
        if fork.logical_size < 512 {
            return Err(corrupt(name, "file too small for a header node"));
        }
        let h = vol.read_exact(&fork, 0, 512)?;
        if h[8] as i8 != KIND_HEADER {
            return Err(corrupt(name, "node 0 is not a header node"));
        }
        let depth = be16(&h, 14);
        let root = be32(&h, 16);
        let node_size = u32::from(be16(&h, 32));
        let max_key_len = be16(&h, 34);
        let total_nodes = be32(&h, 36);
        let compare_type = h[51];
        let attrs = be32(&h, 52);
        if !node_size.is_power_of_two() || !(512..=32768).contains(&node_size) {
            return Err(corrupt(name, format!("invalid node size {node_size}")));
        }
        if depth > MAX_DEPTH {
            return Err(corrupt(name, format!("depth {depth} too large")));
        }
        if u64::from(total_nodes) * u64::from(node_size) > fork.logical_size {
            return Err(corrupt(name, "more nodes than the file can hold"));
        }
        if (depth == 0) != (root == 0) || (root != 0 && root >= total_nodes) {
            return Err(corrupt(name, "inconsistent root node / depth"));
        }
        Ok(Self {
            name,
            fork,
            node_size,
            root,
            depth,
            total_nodes,
            max_key_len,
            big_keys: attrs & 2 != 0,
            var_index_keys: attrs & 4 != 0,
            compare_type,
        })
    }

    pub fn node(&self, vol: &Vol, n: u32) -> Result<Node> {
        if n == 0 || n >= self.total_nodes {
            return Err(corrupt(self.name, format!("node number {n} out of range")));
        }
        let ns = self.node_size as usize;
        let data = vol.read_exact(&self.fork, u64::from(n) * u64::from(self.node_size), ns)?;
        let kind = data[8] as i8;
        let height = data[9];
        let num = usize::from(be16(&data, 10));
        if 14 + 2 * (num + 1) > ns {
            return Err(corrupt(self.name, format!("node {n}: too many records")));
        }
        let table_start = ns - 2 * (num + 1);
        let off = |i: usize| usize::from(be16(&data, ns - 2 * (i + 1)));
        let mut recs = Vec::with_capacity(num);
        for i in 0..num {
            let (s, e) = (off(i), off(i + 1));
            if s < 14 || e <= s || e > table_start {
                return Err(corrupt(
                    self.name,
                    format!("node {n}: bad record offsets {s}..{e}"),
                ));
            }
            recs.push((s, e));
        }
        Ok(Node {
            flink: be32(&data, 0),
            kind,
            height,
            recs,
            data,
        })
    }

    /// Split a record into `(key without its length field, data)`.
    pub fn split<'a>(&self, node: &Node, rec: &'a [u8]) -> Result<(&'a [u8], &'a [u8])> {
        let (len_field, kl) = if self.big_keys {
            if rec.len() < 2 {
                return Err(corrupt(self.name, "record too short"));
            }
            (2, usize::from(be16(rec, 0)))
        } else {
            if rec.is_empty() {
                return Err(corrupt(self.name, "record too short"));
            }
            (1, usize::from(rec[0]))
        };
        let key_space = if node.kind == KIND_INDEX && !self.var_index_keys {
            usize::from(self.max_key_len)
        } else {
            kl
        };
        // Keys are padded to an even length when the length field is 1 byte.
        let mut data_start = len_field + key_space;
        if !self.big_keys && data_start % 2 == 1 {
            data_start += 1;
        }
        if kl > key_space || data_start > rec.len() {
            return Err(corrupt(self.name, "key longer than its record"));
        }
        Ok((&rec[len_field..len_field + kl], &rec[data_start..]))
    }

    /// Descend to the first leaf record whose key is `>=` the target
    /// (`cmp(key)` returns the ordering of `key` relative to the target).
    /// Returns the leaf and the record index (may be one past the last
    /// record: the caller continues with the next leaf).
    fn seek(&self, vol: &Vol, cmp: &dyn Fn(&[u8]) -> Ordering) -> Result<Option<(Node, usize)>> {
        if self.root == 0 {
            return Ok(None);
        }
        let mut n = self.root;
        let mut level = self.depth;
        loop {
            let node = self.node(vol, n)?;
            if u16::from(node.height) != level {
                return Err(corrupt(
                    self.name,
                    format!("node {n} has height {} (expected {level})", node.height),
                ));
            }
            match node.kind {
                KIND_INDEX => {
                    if level <= 1 || node.recs.is_empty() {
                        return Err(corrupt(self.name, format!("bad index node {n}")));
                    }
                    let mut pick = 0;
                    for i in 0..node.recs.len() {
                        let (k, _) = self.split(&node, node.record(i))?;
                        if cmp(k) == Ordering::Greater {
                            break;
                        }
                        pick = i;
                    }
                    let (_, d) = self.split(&node, node.record(pick))?;
                    if d.len() < 4 {
                        return Err(corrupt(self.name, "index record without child pointer"));
                    }
                    n = be32(d, 0);
                    level -= 1;
                }
                KIND_LEAF => {
                    if level != 1 {
                        return Err(corrupt(self.name, format!("leaf node {n} above level 1")));
                    }
                    let mut idx = node.recs.len();
                    for i in 0..node.recs.len() {
                        let (k, _) = self.split(&node, node.record(i))?;
                        if cmp(k) != Ordering::Less {
                            idx = i;
                            break;
                        }
                    }
                    return Ok(Some((node, idx)));
                }
                k => {
                    return Err(corrupt(
                        self.name,
                        format!("node {n} has kind {k} in a descent"),
                    ))
                }
            }
        }
    }

    /// Visit leaf records in key order, starting at the first record whose
    /// key is `>=` the target, until `f` returns `false`.
    pub fn scan(
        &self,
        vol: &Vol,
        cmp: &dyn Fn(&[u8]) -> Ordering,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let Some((mut node, mut idx)) = self.seek(vol, cmp)? else {
            return Ok(());
        };
        let mut visited = 0u32;
        loop {
            for i in idx..node.recs.len() {
                let (k, d) = self.split(&node, node.record(i))?;
                if cmp(k) == Ordering::Less {
                    continue;
                }
                if !f(k, d)? {
                    return Ok(());
                }
            }
            if node.flink == 0 {
                return Ok(());
            }
            visited += 1;
            if visited > self.total_nodes {
                return Err(corrupt(self.name, "leaf chain loops"));
            }
            let next = self.node(vol, node.flink)?;
            if next.kind != KIND_LEAF {
                return Err(corrupt(self.name, "leaf chain reaches a non-leaf node"));
            }
            node = next;
            idx = 0;
        }
    }
}
