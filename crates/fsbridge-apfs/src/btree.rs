//! APFS B-tree nodes (`btree_node_phys_t`) and a bounded range scan.
//!
//! APFS B-tree nodes have no sibling links: a range scan descends every
//! child whose key interval can hold the searched prefix. Levels must
//! strictly decrease (so the walk terminates on hostile trees), every node is
//! checksum-verified by the [`NodeSource`], a node referenced twice within
//! one scan is rejected (a hostile DAG of shared children would otherwise
//! multiply the work and the records returned), and the number of nodes
//! visited per scan is capped.

use crate::raw::{corrupt, le16, le32, le64, slice, ObjHeader, T_BTREE, T_BTREE_NODE};
use fsbridge_core::Result;
use std::cmp::Ordering;
use std::collections::HashSet;

const BTNODE_ROOT: u16 = 0x1;
const BTNODE_LEAF: u16 = 0x2;
const BTNODE_FIXED_KV_SIZE: u16 = 0x4;
const NODE_HDR: usize = 56;
const BTREE_INFO_SIZE: usize = 40;
/// Deepest tree accepted (real trees are a handful of levels deep).
pub const MAX_LEVEL: u16 = 16;
/// Maximum number of nodes visited by one scan.
pub const MAX_NODES_PER_SCAN: usize = 1 << 18;

/// Supplies verified node blocks (checksum, oid and xid checked).
pub trait NodeSource {
    /// Return the block of object `oid`; `physical` tells whether `oid` is a
    /// block address or a virtual id to resolve through an object map.
    fn node(&self, oid: u64, physical: bool) -> Result<Vec<u8>>;
}

#[derive(Debug, Clone, Copy)]
pub struct TreeSpec {
    /// Expected object subtype of every node (`T_OMAP`, `T_FSTREE`).
    pub subtype: u32,
    /// Child pointers are physical block addresses (else virtual oids).
    pub physical: bool,
    /// Fixed (key, value) sizes of leaf records, for fixed-size trees.
    pub fixed: Option<(usize, usize)>,
}

struct Node<'a> {
    b: &'a [u8],
    flags: u16,
    level: u16,
    nkeys: usize,
    toc: usize,
    kstart: usize,
    vend: usize,
    fixed: Option<(usize, usize)>,
}

impl<'a> Node<'a> {
    fn parse(b: &'a [u8], spec: &TreeSpec) -> Result<Self> {
        let flags = le16(b, 32)?;
        let level = le16(b, 34)?;
        let nkeys = le32(b, 36)? as usize;
        let toc_off = usize::from(le16(b, 40)?);
        let toc_len = usize::from(le16(b, 42)?);
        let toc = NODE_HDR + toc_off;
        let kstart = toc + toc_len;
        let root = flags & BTNODE_ROOT != 0;
        let vend = if root {
            b.len()
                .checked_sub(BTREE_INFO_SIZE)
                .ok_or_else(|| corrupt("B-tree root node too small"))?
        } else {
            b.len()
        };
        if kstart > vend {
            return Err(corrupt("B-tree table of contents overruns the node"));
        }
        let fixed_flag = flags & BTNODE_FIXED_KV_SIZE != 0;
        if fixed_flag != spec.fixed.is_some() {
            return Err(corrupt("B-tree node has an unexpected key/value layout"));
        }
        let esize = if fixed_flag { 4 } else { 8 };
        if nkeys.checked_mul(esize).is_none_or(|n| n > toc_len) {
            return Err(corrupt(format!(
                "B-tree node claims {nkeys} keys in a {toc_len}-byte table"
            )));
        }
        if (level == 0) != (flags & BTNODE_LEAF != 0) {
            return Err(corrupt("B-tree leaf flag disagrees with node level"));
        }
        if root {
            // btree_info_t: the fixed sizes must match what we expect.
            let info = slice(b, vend, BTREE_INFO_SIZE)?;
            if let Some((k, v)) = spec.fixed {
                if le32(info, 8)? as usize != k || le32(info, 12)? as usize != v {
                    return Err(corrupt("B-tree info has unexpected key/value sizes"));
                }
            }
            if le32(info, 4)? as usize != b.len() {
                return Err(corrupt("B-tree node size differs from the block size"));
            }
        }
        Ok(Self {
            b,
            flags,
            level,
            nkeys,
            toc,
            kstart,
            vend,
            fixed: spec.fixed,
        })
    }

    fn is_root(&self) -> bool {
        self.flags & BTNODE_ROOT != 0
    }

    fn key(&self, i: usize) -> Result<&'a [u8]> {
        let (koff, klen) = match self.fixed {
            Some((k, _)) => (usize::from(le16(self.b, self.toc + 4 * i)?), k),
            None => (
                usize::from(le16(self.b, self.toc + 8 * i)?),
                usize::from(le16(self.b, self.toc + 8 * i + 2)?),
            ),
        };
        let start = self.kstart + koff;
        if start + klen > self.vend {
            return Err(corrupt("B-tree key outside the key area"));
        }
        slice(self.b, start, klen)
    }

    fn val(&self, i: usize) -> Result<&'a [u8]> {
        let (voff, vlen) = match self.fixed {
            Some((_, v)) => (
                usize::from(le16(self.b, self.toc + 4 * i + 2)?),
                if self.level == 0 { v } else { 8 },
            ),
            None => (
                usize::from(le16(self.b, self.toc + 8 * i + 4)?),
                usize::from(le16(self.b, self.toc + 8 * i + 6)?),
            ),
        };
        if voff == 0xFFFF {
            return Ok(&[]);
        }
        let start = self
            .vend
            .checked_sub(voff)
            .filter(|s| *s >= self.kstart)
            .ok_or_else(|| corrupt("B-tree value offset outside the value area"))?;
        if start + vlen > self.vend {
            return Err(corrupt("B-tree value overruns the value area"));
        }
        slice(self.b, start, vlen)
    }
}

/// Visit every leaf record whose key compares `Equal` according to `cmp`
/// (which orders a raw key against the searched prefix), in key order.
pub fn scan(
    src: &dyn NodeSource,
    spec: &TreeSpec,
    root: u64,
    cmp: &dyn Fn(&[u8]) -> Result<Ordering>,
    f: &mut dyn FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let mut st = ScanState {
        budget: MAX_NODES_PER_SCAN,
        seen: HashSet::new(),
    };
    walk(src, spec, root, None, cmp, f, &mut st)
}

struct ScanState {
    budget: usize,
    /// Node oids already visited by this scan: a tree never shares a node.
    seen: HashSet<u64>,
}

fn walk(
    src: &dyn NodeSource,
    spec: &TreeSpec,
    oid: u64,
    expect_level: Option<u16>,
    cmp: &dyn Fn(&[u8]) -> Result<Ordering>,
    f: &mut dyn FnMut(&[u8], &[u8]) -> Result<()>,
    st: &mut ScanState,
) -> Result<()> {
    if st.budget == 0 {
        return Err(corrupt("B-tree scan visits too many nodes"));
    }
    st.budget -= 1;
    if !st.seen.insert(oid) {
        return Err(corrupt(format!(
            "B-tree node {oid:#x} is referenced more than once"
        )));
    }
    let blk = src.node(oid, spec.physical)?;
    let hdr = ObjHeader::parse(&blk)?;
    let is_root = expect_level.is_none();
    let want_type = if is_root { T_BTREE } else { T_BTREE_NODE };
    if hdr.kind() != want_type || hdr.subtype != spec.subtype {
        return Err(corrupt(format!(
            "object {oid:#x} has type {:#x}/{:#x}, expected {want_type:#x}/{:#x}",
            hdr.ty, hdr.subtype, spec.subtype
        )));
    }
    let node = Node::parse(&blk, spec)?;
    if node.is_root() != is_root {
        return Err(corrupt("B-tree root flag misplaced"));
    }
    match expect_level {
        None if node.level > MAX_LEVEL => return Err(corrupt("B-tree too deep")),
        Some(l) if node.level != l => return Err(corrupt("B-tree child level mismatch")),
        _ => {}
    }
    if node.level == 0 {
        for i in 0..node.nkeys {
            let k = node.key(i)?;
            match cmp(k)? {
                Ordering::Less => continue,
                Ordering::Equal => f(k, node.val(i)?)?,
                Ordering::Greater => break,
            }
        }
        return Ok(());
    }
    for i in 0..node.nkeys {
        if cmp(node.key(i)?)? == Ordering::Greater {
            break;
        }
        if i + 1 < node.nkeys && cmp(node.key(i + 1)?)? == Ordering::Less {
            continue;
        }
        let child = le64(node.val(i)?, 0)?;
        walk(src, spec, child, Some(node.level - 1), cmp, f, st)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Multi-level range scans over synthetic nodes. This checks the scan
    //! logic against our reading of the spec (not an independent oracle):
    //! the real fixture only has single-node trees.
    use super::*;
    use crate::raw::T_FSTREE;
    use std::collections::HashMap;

    const BS: usize = 4096;

    fn node(level: u16, root: bool, oid: u64, entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![0u8; BS];
        b[8..16].copy_from_slice(&oid.to_le_bytes());
        let ty = if root { T_BTREE } else { T_BTREE_NODE };
        b[24..28].copy_from_slice(&ty.to_le_bytes());
        b[28..32].copy_from_slice(&T_FSTREE.to_le_bytes());
        let flags = u16::from(root) * BTNODE_ROOT + u16::from(level == 0) * BTNODE_LEAF;
        b[32..34].copy_from_slice(&flags.to_le_bytes());
        b[34..36].copy_from_slice(&level.to_le_bytes());
        b[36..40].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        let toc_len = 8 * entries.len();
        b[42..44].copy_from_slice(&(toc_len as u16).to_le_bytes());
        let kstart = NODE_HDR + toc_len;
        let vend = if root { BS - BTREE_INFO_SIZE } else { BS };
        if root {
            b[vend + 4..vend + 8].copy_from_slice(&(BS as u32).to_le_bytes());
        }
        let (mut kpos, mut vpos) = (0usize, 0usize);
        for (i, (k, v)) in entries.iter().enumerate() {
            vpos += v.len();
            let t = NODE_HDR + 8 * i;
            for (j, x) in [kpos, k.len(), vpos, v.len()].iter().enumerate() {
                b[t + 2 * j..t + 2 * j + 2].copy_from_slice(&(*x as u16).to_le_bytes());
            }
            b[kstart + kpos..kstart + kpos + k.len()].copy_from_slice(k);
            b[vend - vpos..vend - vpos + v.len()].copy_from_slice(v);
            kpos += k.len();
        }
        b
    }

    fn key(oid: u64, ty: u64, sub: u64) -> Vec<u8> {
        let mut k = ((ty << 60) | oid).to_le_bytes().to_vec();
        k.extend_from_slice(&sub.to_be_bytes());
        k
    }

    struct Mem(HashMap<u64, Vec<u8>>);
    impl NodeSource for Mem {
        fn node(&self, oid: u64, _physical: bool) -> Result<Vec<u8>> {
            self.0
                .get(&oid)
                .cloned()
                .ok_or_else(|| corrupt("no such node"))
        }
    }

    /// Three-level tree: 6 leaves of 4 records; object 7 type 9 spans 3 leaves.
    fn tree() -> (Mem, Vec<Vec<u8>>) {
        let mut all = Vec::new();
        for oid in 1..=12u64 {
            for sub in 0..2u64 {
                all.push(key(oid, if oid == 7 { 9 } else { 3 }, sub));
            }
        }
        // make object 7 span leaves 2..=4 by giving it 10 records
        all.retain(|k| u64::from_le_bytes(k[..8].try_into().unwrap()) & OBJ_MASK != 7);
        for sub in 0..10u64 {
            all.push(key(7, 9, sub));
        }
        all.sort_by_key(|k| {
            let h = u64::from_le_bytes(k[..8].try_into().unwrap());
            (h & OBJ_MASK, h >> 60, k[8..].to_vec())
        });
        let mut m = HashMap::new();
        let mut leaves = Vec::new();
        for (i, chunk) in all.chunks(4).enumerate() {
            let oid = 100 + i as u64;
            let es: Vec<_> = chunk.iter().map(|k| (k.clone(), k[8..].to_vec())).collect();
            m.insert(oid, node(0, false, oid, &es));
            leaves.push((chunk[0].clone(), oid));
        }
        let mut mids = Vec::new();
        for (i, chunk) in leaves.chunks(3).enumerate() {
            let oid = 200 + i as u64;
            let es: Vec<_> = chunk
                .iter()
                .map(|(k, c)| (k.clone(), c.to_le_bytes().to_vec()))
                .collect();
            m.insert(oid, node(1, false, oid, &es));
            mids.push((chunk[0].0.clone(), oid));
        }
        let es: Vec<_> = mids
            .iter()
            .map(|(k, c)| (k.clone(), c.to_le_bytes().to_vec()))
            .collect();
        m.insert(1, node(2, true, 1, &es));
        (Mem(m), all)
    }

    const OBJ_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;

    fn collect(src: &Mem, oid: u64, ty: u8) -> Result<Vec<Vec<u8>>> {
        let spec = TreeSpec {
            subtype: T_FSTREE,
            physical: false,
            fixed: None,
        };
        let cmp = |k: &[u8]| {
            let h = le64(k, 0)?;
            Ok((h & OBJ_MASK, (h >> 60) as u8).cmp(&(oid, ty)))
        };
        let mut out = Vec::new();
        scan(src, &spec, 1, &cmp, &mut |k, v| {
            assert_eq!(&k[8..], v);
            out.push(k.to_vec());
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn range_scan_across_levels_and_leaves() {
        let (src, all) = tree();
        for oid in 0..=13u64 {
            for ty in [3u8, 9] {
                let want: Vec<_> = all
                    .iter()
                    .filter(|k| {
                        let h = u64::from_le_bytes(k[..8].try_into().unwrap());
                        h & OBJ_MASK == oid && (h >> 60) as u8 == ty
                    })
                    .cloned()
                    .collect();
                assert_eq!(collect(&src, oid, ty).unwrap(), want, "oid {oid} ty {ty}");
            }
        }
        assert_eq!(collect(&src, 7, 9).unwrap().len(), 10);
    }

    #[test]
    fn level_and_type_violations_are_rejected() {
        let (mut src, _) = tree();
        // A child claiming the wrong level.
        let mut b = src.0[&200].clone();
        b[34] = 5;
        src.0.insert(200, b);
        assert!(collect(&src, 1, 3).is_err());
        let (mut src, _) = tree();
        // A child pointing back at the root (cycle) is caught by type/level checks.
        let mut b = src.0[&200].clone();
        let n = b.len();
        b[n - 8..].copy_from_slice(&1u64.to_le_bytes());
        src.0.insert(200, b);
        assert!(collect(&src, 1, 3).is_err());
    }

    #[test]
    fn shared_children_are_rejected() {
        // Root -> 2 x the same index node -> 2 x the same leaf: a DAG that
        // would yield every record four times.
        let rec = key(5, 9, 0);
        let mut m = HashMap::new();
        m.insert(300, node(0, false, 300, &[(rec.clone(), vec![1])]));
        let ptr = |c: u64| (rec.clone(), c.to_le_bytes().to_vec());
        m.insert(301, node(1, false, 301, &[ptr(300), ptr(300)]));
        m.insert(1, node(2, true, 1, &[ptr(301), ptr(301)]));
        let src = Mem(m);
        let spec = TreeSpec {
            subtype: T_FSTREE,
            physical: false,
            fixed: None,
        };
        let cmp = |k: &[u8]| Ok((le64(k, 0)? & OBJ_MASK).cmp(&5));
        let mut n = 0;
        let r = scan(&src, &spec, 1, &cmp, &mut |_, _| {
            n += 1;
            Ok(())
        });
        let e = r.expect_err("DAG accepted");
        assert!(e.to_string().contains("referenced more than once"), "{e}");
        assert_eq!(n, 1, "records were duplicated before the error");
    }
}
