//! ZFS vdev label inspection (detection only: no file is ever read).
//!
//! A leaf vdev carries four 256 KiB labels: two at the start of the device,
//! two at the end of its size rounded down to 256 KiB. Each label holds
//!
//! * at 16 KiB, a 112 KiB `vdev_phys_t`: the pool configuration as an
//!   XDR-encoded nvlist, followed by an embedded checksum (`zio_eck_t`);
//! * at 128 KiB, the uberblock ring: 128 KiB of slots of
//!   `2^clamp(ashift, 10, 13)` bytes, each ending with its own `zio_eck_t`
//!   (spares and cache devices: one 128 KiB block written at label init).
//!
//! Both are protected by the "label" checksum: SHA-256 of the block with the
//! stored checksum replaced by the verifier `{offset, 0, 0, 0}`, `offset`
//! being the absolute byte offset of the block on the device (OpenZFS
//! `zio_checksum_label_verifier`). Every length, count and nesting level read
//! from the image is bounded before use; nothing here can panic on hostile
//! input (see the proptest and `examples/probefuzz.rs`).

use crate::rd;
use fsbridge_block::BlockDevice;
use serde::Serialize;
use sha2::{Digest, Sha256};

const LABEL_SIZE: u64 = 256 * 1024;
const PHYS_OFF: u64 = 16 * 1024;
const PHYS_SIZE: usize = 112 * 1024;
const RING_OFF: u64 = 128 * 1024;
const RING_SIZE: usize = 128 * 1024;
const ECK_SIZE: usize = 40;
const ZEC_MAGIC: u64 = 0x0210_da7a_b10c_7a11;
const UB_MAGIC: u64 = 0x00ba_b10c;
const MMP_MAGIC: u64 = 0xa11c_ea11;
const MMP_SEQ_VALID: u64 = 0x2;

/// What the labels of one ZFS leaf vdev say. Fields absent from the label
/// (or from every valid label) are `None`, never invented.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ZfsInfo {
    pub pool_name: Option<String>,
    pub pool_guid: Option<u64>,
    /// SPA version (5000 = feature flags).
    pub version: Option<u64>,
    /// Transaction group of the label's configuration (not the uberblock).
    pub config_txg: Option<u64>,
    pub state: Option<String>,
    pub hostname: Option<String>,
    pub hostid: Option<u64>,
    /// GUID of this leaf vdev and of its top-level vdev.
    pub vdev_guid: Option<u64>,
    pub top_guid: Option<u64>,
    pub vdev_children: Option<u64>,
    /// The top-level vdev this device belongs to, as recorded in its label.
    pub vdev_tree: Option<VdevNode>,
    /// Features a reader must support to open the pool (`features_for_read`).
    pub features_for_read: Vec<String>,
    /// Labels (0..=3) whose configuration nvlist passed its checksum.
    pub valid_labels: Vec<u8>,
    /// Labels whose configuration is present but failed its checksum or
    /// could not be decoded.
    pub damaged_labels: Vec<u8>,
    /// Number of uberblock slots (all labels) with a valid magic and checksum.
    pub valid_uberblocks: u32,
    /// The newest valid uberblock of this device (txg, then timestamp, then
    /// MMP sequence: OpenZFS `vdev_uberblock_compare`).
    pub uberblock: Option<Uberblock>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VdevNode {
    #[serde(rename = "type")]
    pub vdev_type: Option<String>,
    pub id: Option<u64>,
    pub guid: Option<u64>,
    pub path: Option<String>,
    pub ashift: Option<u64>,
    pub asize: Option<u64>,
    pub nparity: Option<u64>,
    pub children: Vec<VdevNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Uberblock {
    pub txg: u64,
    pub timestamp: u64,
    pub version: u64,
    pub guid_sum: u64,
    pub checkpoint_txg: u64,
    pub mmp_seq: Option<u64>,
    /// Label (0..=3) and slot the uberblock was read from.
    pub label: u8,
    pub slot: u32,
    /// Written by a big-endian host.
    pub big_endian: bool,
}

/// Inspect the four labels of `dev`. Returns `None` when no label carries a
/// valid configuration and no slot carries a valid uberblock.
pub fn inspect(dev: &dyn BlockDevice) -> Option<ZfsInfo> {
    inspect_opts(dev, true)
}

/// [`inspect`] with checksum verification optionally disabled, so that
/// mutation fuzzing reaches the nvlist and uberblock decoders instead of
/// being stopped by SHA-256. Never use `verify = false` for real probing.
#[doc(hidden)]
pub fn inspect_opts(dev: &dyn BlockDevice, verify: bool) -> Option<ZfsInfo> {
    let size = dev.size();
    let aligned = size - size % LABEL_SIZE;
    let mut offs = vec![0, LABEL_SIZE];
    if let Some(l2) = aligned.checked_sub(2 * LABEL_SIZE) {
        if l2 >= 2 * LABEL_SIZE {
            offs.push(l2);
            offs.push(l2 + LABEL_SIZE);
        }
    }
    // Cheap pre-check so that probing a non-ZFS device costs a few bytes,
    // not 1 MiB: some label must start with an XDR nvlist header, or slot 0
    // of some ring must carry the uberblock magic.
    let candidate = offs.iter().any(|&base| {
        rd(dev, base + PHYS_OFF, 8).is_some_and(|h| h[0] == 1 && h[1] <= 1 && h[2..8] == [0; 6])
            || rd(dev, base + RING_OFF, 8).is_some_and(|m| {
                let m = u64::from_le_bytes(m.try_into().unwrap());
                m == UB_MAGIC || m == UB_MAGIC.swap_bytes()
            })
    });
    if !candidate {
        return None;
    }
    let mut info = ZfsInfo::default();
    let mut config: Option<(u8, NvList)> = None;
    let mut best: Option<Uberblock> = None;
    for (l, &base) in offs.iter().enumerate() {
        let l = l as u8;
        if let Some(phys) = rd(dev, base + PHYS_OFF, PHYS_SIZE) {
            if phys.iter().any(|&b| b != 0) {
                let ok = !verify || label_checksum_ok(&phys, base + PHYS_OFF);
                match ok
                    .then(|| decode_packed(&phys[..PHYS_SIZE - ECK_SIZE]))
                    .flatten()
                {
                    Some(nv) => {
                        info.valid_labels.push(l);
                        if config.is_none() {
                            config = Some((l, nv));
                        }
                    }
                    None => info.damaged_labels.push(l),
                }
            }
        }
        if let Some(ring) = rd(dev, base + RING_OFF, RING_SIZE) {
            let mut seen = std::collections::BTreeSet::new();
            // Slots are 2^clamp(ashift, 10, 13) bytes; the ring of a freshly
            // initialised auxiliary device (spare, l2cache) is one 128 KiB
            // block holding a txg-0 template (`vdev_label_init`).
            for shift in [10u32, 11, 12, 13, 17] {
                let slot_size = 1usize << shift;
                for (i, s) in ring.chunks_exact(slot_size).enumerate() {
                    let off = base + RING_OFF + (i * slot_size) as u64;
                    if seen.contains(&off) {
                        continue;
                    }
                    if let Some(ub) = parse_uberblock(s, off, l, i as u32, verify) {
                        seen.insert(off);
                        info.valid_uberblocks += 1;
                        if best.as_ref().is_none_or(|b| newer(&ub, b)) {
                            best = Some(ub);
                        }
                    }
                }
            }
        }
    }
    info.uberblock = best;
    if let Some((_, nv)) = &config {
        fill_config(&mut info, nv);
    }
    (config.is_some() || info.uberblock.is_some()).then_some(info)
}

fn newer(a: &Uberblock, b: &Uberblock) -> bool {
    (a.txg, a.timestamp, a.mmp_seq.unwrap_or(0)) > (b.txg, b.timestamp, b.mmp_seq.unwrap_or(0))
}

fn word(b: &[u8], o: usize, be: bool) -> u64 {
    let a: [u8; 8] = b[o..o + 8].try_into().unwrap();
    if be {
        u64::from_be_bytes(a)
    } else {
        u64::from_le_bytes(a)
    }
}

/// Verify the embedded label checksum of `block` read at device `offset`.
fn label_checksum_ok(block: &[u8], offset: u64) -> bool {
    if block.len() < ECK_SIZE {
        return false;
    }
    let e = block.len() - ECK_SIZE;
    let be = match (word(block, e, false), word(block, e, true)) {
        (ZEC_MAGIC, _) => false,
        (_, ZEC_MAGIC) => true,
        _ => return false,
    };
    let mut h = Sha256::new();
    h.update(&block[..e + 8]);
    let verifier = [offset, 0, 0, 0];
    for v in verifier {
        h.update(if be { v.to_be_bytes() } else { v.to_le_bytes() });
    }
    let d = h.finalize();
    (0..4).all(|i| {
        let actual = u64::from_be_bytes(d[i * 8..i * 8 + 8].try_into().unwrap());
        word(block, e + 8 + i * 8, be) == actual
    })
}

fn parse_uberblock(s: &[u8], off: u64, label: u8, slot: u32, verify: bool) -> Option<Uberblock> {
    let be = match (word(s, 0, false), word(s, 0, true)) {
        (UB_MAGIC, _) => false,
        (_, UB_MAGIC) => true,
        _ => return None,
    };
    if verify && !label_checksum_ok(s, off) {
        return None;
    }
    let w = |o| word(s, o, be);
    let mmp_seq =
        (w(176) == MMP_MAGIC && w(192) & MMP_SEQ_VALID != 0).then(|| (w(192) >> 32) & 0xFFFF);
    Some(Uberblock {
        version: w(8),
        txg: w(16),
        guid_sum: w(24),
        timestamp: w(32),
        checkpoint_txg: w(200),
        mmp_seq,
        label,
        slot,
        big_endian: be,
    })
}

fn fill_config(info: &mut ZfsInfo, nv: &NvList) {
    info.pool_name = nv.str("name");
    info.pool_guid = nv.u64("pool_guid");
    info.version = nv.u64("version");
    info.config_txg = nv.u64("txg");
    info.state = nv.u64("state").map(|s| {
        match s {
            0 => "active",
            1 => "exported",
            2 => "destroyed",
            3 => "spare",
            4 => "l2cache",
            5 => "uninitialized",
            6 => "unavail",
            7 => "potentially_active",
            _ => return format!("unknown ({s})"),
        }
        .to_string()
    });
    info.hostname = nv.str("hostname");
    info.hostid = nv.u64("hostid");
    info.vdev_guid = nv.u64("guid");
    info.top_guid = nv.u64("top_guid");
    info.vdev_children = nv.u64("vdev_children");
    info.vdev_tree = nv.list("vdev_tree").map(|t| vdev_node(t, 0));
    if let Some(f) = nv.list("features_for_read") {
        info.features_for_read = f.0.iter().map(|(k, _)| k.clone()).collect();
    }
}

fn vdev_node(nv: &NvList, depth: u32) -> VdevNode {
    let children = match nv.get("children") {
        Some(Nv::ListArray(c)) if depth < MAX_DEPTH => {
            c.iter().map(|c| vdev_node(c, depth + 1)).collect()
        }
        _ => vec![],
    };
    VdevNode {
        vdev_type: nv.str("type"),
        id: nv.u64("id"),
        guid: nv.u64("guid"),
        path: nv.str("path"),
        ashift: nv.u64("ashift"),
        asize: nv.u64("asize"),
        nparity: nv.u64("nparity"),
        children,
    }
}

impl ZfsInfo {
    /// One-line human summaries for `ProbeResult::notes`.
    pub fn notes(&self) -> Vec<String> {
        let mut n = vec![];
        let mut head = vec![];
        if let Some(v) = self.version {
            head.push(format!("pool version {v}"));
        }
        if let Some(s) = &self.state {
            head.push(format!("state {s}"));
        }
        if let Some(t) = self.config_txg {
            head.push(format!("config txg {t}"));
        }
        if let Some(c) = self.vdev_children {
            head.push(format!("{c} top-level vdev(s)"));
        }
        if !head.is_empty() {
            n.push(head.join(", "));
        }
        if let Some(t) = &self.vdev_tree {
            n.push(format!("vdev tree: {}", t.describe()));
        }
        if !self.features_for_read.is_empty() {
            n.push(format!(
                "features for read: {}",
                self.features_for_read.join(", ")
            ));
        }
        match &self.uberblock {
            Some(u) => n.push(format!(
                "newest uberblock: txg {} (label {}, slot {}, timestamp {}), {} valid uberblock(s)",
                u.txg, u.label, u.slot, u.timestamp, self.valid_uberblocks
            )),
            None => n.push("no valid uberblock on this device".into()),
        }
        if self.valid_labels.is_empty() {
            n.push("no label with a valid configuration checksum".into());
        }
        if !self.damaged_labels.is_empty() {
            n.push(format!(
                "label(s) {:?} damaged (bad checksum or undecodable)",
                self.damaged_labels
            ));
        }
        n.push("detection only: FSBridge cannot read files from ZFS".into());
        n
    }
}

impl VdevNode {
    pub fn describe(&self) -> String {
        let mut s = self.vdev_type.clone().unwrap_or_else(|| "?".into());
        if let Some(p) = self.nparity {
            s.push_str(&format!("{p}"));
        }
        if let Some(a) = self.ashift {
            s.push_str(&format!(" ashift={a}"));
        }
        if let Some(p) = &self.path {
            s.push_str(&format!(" {p}"));
        }
        if !self.children.is_empty() {
            let c: Vec<String> = self.children.iter().map(|c| c.describe()).collect();
            s.push_str(&format!(" [{}]", c.join(", ")));
        }
        s
    }
}

// ---------------------------------------------------------------------------
// XDR nvlist decoder (libnvpair `nvs_xdr_*`). Only the value types used by
// vdev labels are decoded; any other pair is kept as `Nv::Other` and skipped
// using its encoded size.

const MAX_DEPTH: u32 = 16;
const MAX_PAIRS: usize = 4096;
const MAX_ARRAY: u32 = 4096;
/// Total decoded entries per label: bounds work on adversarial input.
const MAX_NODES: usize = 1 << 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Nv {
    Boolean,
    U64(u64),
    Str(String),
    List(NvList),
    ListArray(Vec<NvList>),
    Other(u32),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NvList(pub Vec<(String, Nv)>);

impl NvList {
    fn get(&self, k: &str) -> Option<&Nv> {
        self.0.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }
    fn u64(&self, k: &str) -> Option<u64> {
        match self.get(k) {
            Some(Nv::U64(v)) => Some(*v),
            _ => None,
        }
    }
    fn str(&self, k: &str) -> Option<String> {
        match self.get(k) {
            Some(Nv::Str(v)) => Some(v.clone()),
            _ => None,
        }
    }
    fn list(&self, k: &str) -> Option<&NvList> {
        match self.get(k) {
            Some(Nv::List(v)) => Some(v),
            _ => None,
        }
    }
}

/// Decode a packed nvlist: 4-byte header (encoding 1 = XDR) + XDR stream.
pub(crate) fn decode_packed(b: &[u8]) -> Option<NvList> {
    if b.len() < 4 || b[0] != 1 {
        return None;
    }
    let mut x = Xdr {
        b,
        pos: 4,
        nodes: 0,
    };
    x.nvlist(0)
}

struct Xdr<'a> {
    b: &'a [u8],
    pos: usize,
    nodes: usize,
}

impl Xdr<'_> {
    fn u32(&mut self) -> Option<u32> {
        let e = self.pos.checked_add(4)?;
        let v = u32::from_be_bytes(self.b.get(self.pos..e)?.try_into().ok()?);
        self.pos = e;
        Some(v)
    }
    fn u64(&mut self) -> Option<u64> {
        Some((u64::from(self.u32()?) << 32) | u64::from(self.u32()?))
    }
    fn string(&mut self, limit: usize) -> Option<String> {
        let n = self.u32()? as usize;
        let padded = n.checked_add(3)? & !3;
        let e = self.pos.checked_add(padded)?;
        if e > limit {
            return None;
        }
        let s = String::from_utf8_lossy(self.b.get(self.pos..self.pos + n)?).into_owned();
        self.pos = e;
        Some(s)
    }

    /// version, flags, pairs, then the (0, 0) end marker.
    fn nvlist(&mut self, depth: u32) -> Option<NvList> {
        if depth > MAX_DEPTH {
            return None;
        }
        let _version = self.u32()?;
        let _flags = self.u32()?;
        let mut out = NvList::default();
        loop {
            let start = self.pos;
            let enc = self.u32()? as usize;
            let dec = self.u32()?;
            if enc == 0 && dec == 0 {
                return Some(out);
            }
            if out.0.len() >= MAX_PAIRS {
                return None;
            }
            self.nodes += 1;
            if self.nodes > MAX_NODES {
                return None;
            }
            let end = start.checked_add(enc)?;
            if enc < 24 || end > self.b.len() {
                return None;
            }
            let name = self.string(end)?;
            let ty = self.u32()?;
            let nelem = self.u32()?;
            let v = match ty {
                1 if nelem == 0 => Nv::Boolean,
                8 | 7 | 18 if nelem == 1 => Nv::U64(self.u64()?),
                9 if nelem == 1 => Nv::Str(self.string(end)?),
                19 if nelem == 1 => Nv::List(self.nvlist(depth + 1)?),
                20 if nelem <= MAX_ARRAY => {
                    let mut v = Vec::new();
                    for _ in 0..nelem {
                        v.push(self.nvlist(depth + 1)?);
                    }
                    Nv::ListArray(v)
                }
                t => Nv::Other(t),
            };
            if !matches!(v, Nv::Other(_)) && self.pos != end {
                return None; // decoded value disagrees with its encoded size
            }
            self.pos = end;
            out.0.push((name, v));
        }
    }
}

#[cfg(test)]
pub(crate) mod build {
    //! Minimal encoder used by the tests to craft labels.
    use super::*;

    pub enum V {
        U64(u64),
        Str(&'static str),
        Bool,
        List(Vec<(&'static str, V)>),
        Arr(Vec<Vec<(&'static str, V)>>),
    }

    fn put_str(o: &mut Vec<u8>, s: &str) {
        o.extend((s.len() as u32).to_be_bytes());
        o.extend(s.as_bytes());
        while !o.len().is_multiple_of(4) {
            o.push(0);
        }
    }

    pub fn list(o: &mut Vec<u8>, pairs: &[(&str, V)]) {
        o.extend(0u32.to_be_bytes());
        o.extend(1u32.to_be_bytes());
        for (k, v) in pairs {
            let mut p = vec![];
            put_str(&mut p, k);
            match v {
                V::U64(x) => {
                    p.extend(8u32.to_be_bytes());
                    p.extend(1u32.to_be_bytes());
                    p.extend(x.to_be_bytes());
                }
                V::Str(s) => {
                    p.extend(9u32.to_be_bytes());
                    p.extend(1u32.to_be_bytes());
                    put_str(&mut p, s);
                }
                V::Bool => {
                    p.extend(1u32.to_be_bytes());
                    p.extend(0u32.to_be_bytes());
                }
                V::List(l) => {
                    p.extend(19u32.to_be_bytes());
                    p.extend(1u32.to_be_bytes());
                    list(&mut p, l);
                }
                V::Arr(a) => {
                    p.extend(20u32.to_be_bytes());
                    p.extend((a.len() as u32).to_be_bytes());
                    for l in a {
                        list(&mut p, l);
                    }
                }
            }
            o.extend(((p.len() + 8) as u32).to_be_bytes());
            o.extend(((p.len() + 8) as u32).to_be_bytes());
            o.extend(p);
        }
        o.extend([0u8; 8]);
    }

    /// Store `body` (zero-padded) at `off` with a valid label checksum.
    pub fn seal(img: &mut [u8], off: usize, size: usize, body: &[u8], be: bool) {
        let blk = &mut img[off..off + size];
        blk.fill(0);
        blk[..body.len()].copy_from_slice(body);
        let e = size - ECK_SIZE;
        let w = |v: u64| if be { v.to_be_bytes() } else { v.to_le_bytes() };
        blk[e..e + 8].copy_from_slice(&w(ZEC_MAGIC));
        blk[e + 8..e + 16].copy_from_slice(&w(off as u64));
        blk[e + 16..e + 40].fill(0);
        let d = Sha256::digest(&blk[..]);
        for i in 0..4 {
            let v = u64::from_be_bytes(d[i * 8..i * 8 + 8].try_into().unwrap());
            blk[e + 8 + i * 8..e + 16 + i * 8].copy_from_slice(&w(v));
        }
    }

    pub fn uberblock(txg: u64, ts: u64, be: bool) -> Vec<u8> {
        let w = |v: u64| if be { v.to_be_bytes() } else { v.to_le_bytes() };
        let mut u = vec![0u8; 216];
        u[0..8].copy_from_slice(&w(UB_MAGIC));
        u[8..16].copy_from_slice(&w(5000));
        u[16..24].copy_from_slice(&w(txg));
        u[24..32].copy_from_slice(&w(0x1234));
        u[32..40].copy_from_slice(&w(ts));
        u
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;
    use fsbridge_block::MemDevice;

    fn label_body() -> Vec<u8> {
        let mut nv = vec![1, 1, 0, 0];
        list(
            &mut nv,
            &[
                ("version", V::U64(5000)),
                ("name", V::Str("tank")),
                ("state", V::U64(1)),
                ("txg", V::U64(42)),
                ("pool_guid", V::U64(0xDEAD_BEEF)),
                ("guid", V::U64(7)),
                ("top_guid", V::U64(6)),
                ("vdev_children", V::U64(1)),
                (
                    "vdev_tree",
                    V::List(vec![
                        ("type", V::Str("mirror")),
                        ("id", V::U64(0)),
                        ("guid", V::U64(6)),
                        ("ashift", V::U64(12)),
                        (
                            "children",
                            V::Arr(vec![
                                vec![("type", V::Str("file")), ("path", V::Str("/a"))],
                                vec![("type", V::Str("file")), ("path", V::Str("/b"))],
                            ]),
                        ),
                    ]),
                ),
                (
                    "features_for_read",
                    V::List(vec![("com.delphix:hole_birth", V::Bool)]),
                ),
            ],
        );
        nv
    }

    pub(crate) fn image(be: bool) -> Vec<u8> {
        let size = 4 << 20;
        let mut img = vec![0u8; size];
        let body = label_body();
        let aligned = size;
        for base in [0, 256 << 10, aligned - (512 << 10), aligned - (256 << 10)] {
            seal(&mut img, base + (16 << 10), 112 << 10, &body, be);
            // 4 KiB slots (ashift 12): txg 40, 41, and 44 in slot 0 (44 % 32 = 12
            // in reality, but placement does not matter to the reader).
            for (slot, txg) in [(8usize, 40u64), (9, 41), (12, 44)] {
                let off = base + (128 << 10) + slot * 4096;
                seal(&mut img, off, 4096, &uberblock(txg, 1000 + txg, be), be);
            }
        }
        img
    }

    #[test]
    fn parses_crafted_label() {
        for be in [false, true] {
            let i = inspect(&MemDevice::new(image(be))).unwrap();
            assert_eq!(i.pool_name.as_deref(), Some("tank"));
            assert_eq!(i.pool_guid, Some(0xDEAD_BEEF));
            assert_eq!(i.state.as_deref(), Some("exported"));
            assert_eq!(i.valid_labels, vec![0, 1, 2, 3]);
            assert_eq!(i.features_for_read, vec!["com.delphix:hole_birth"]);
            let t = i.vdev_tree.as_ref().unwrap();
            assert_eq!(t.children.len(), 2);
            assert_eq!(t.describe(), "mirror ashift=12 [file /a, file /b]");
            let u = i.uberblock.unwrap();
            assert_eq!((u.txg, u.slot, u.big_endian), (44, 12, be));
            assert_eq!(i.valid_uberblocks, 12);
        }
    }

    #[test]
    fn bad_checksum_is_not_trusted() {
        let mut img = image(false);
        // Corrupt label 0 configuration and the txg-44 uberblock of every label.
        img[(16 << 10) + 100] ^= 1;
        let n = img.len();
        for base in [0, 256 << 10, n - (512 << 10), n - (256 << 10)] {
            img[base + (128 << 10) + 12 * 4096 + 16] ^= 1;
        }
        let i = inspect(&MemDevice::new(img)).unwrap();
        assert_eq!(i.valid_labels, vec![1, 2, 3]);
        assert_eq!(i.damaged_labels, vec![0]);
        assert_eq!(i.uberblock.unwrap().txg, 41);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(2000))]
        /// Mutated real-shaped nvlists never panic the decoder.
        #[test]
        fn mutated_nvlist_never_panics(
            muts in proptest::collection::vec((0usize..1024, proptest::prelude::any::<u8>()), 1..12),
            cut in 0usize..1024,
        ) {
            let mut b = label_body();
            for (o, v) in muts {
                let n = b.len();
                b[o % n] = v;
            }
            b.truncate(cut.max(4).min(b.len()));
            let _ = decode_packed(&b);
        }
    }

    #[test]
    fn rejects_garbage_nvlists() {
        assert!(decode_packed(&[]).is_none());
        assert!(decode_packed(&[1, 1, 0, 0, 0, 0]).is_none());
        // Pair claiming more bytes than available.
        let mut b = vec![1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        b.extend(0xFFFF_FFF0u32.to_be_bytes());
        b.extend(8u32.to_be_bytes());
        assert!(decode_packed(&b).is_none());
        // Deep nesting is refused, not overflowed.
        let mut deep = vec![1, 1, 0, 0];
        fn nest(d: u32) -> Vec<(&'static str, V)> {
            if d == 0 {
                vec![("x", V::U64(1))]
            } else {
                vec![("n", V::List(nest(d - 1)))]
            }
        }
        list(&mut deep, &nest(40));
        assert!(decode_packed(&deep).is_none());
    }
}
