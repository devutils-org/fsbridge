//! Internal log state, to warn about volumes that were not cleanly
//! unmounted. The log is never replayed; this only decides whether the
//! record at the log head is an unmount record (the same test as the
//! kernel's `xlog_check_unmount_rec`, without torn-write repair).
//!
//! Layout: the log is a ring of 512-byte basic blocks (BBs). Every BB starts
//! with the cycle number of the pass that wrote it (record header BBs keep
//! it right after their magic); the head is where the cycle number drops. Each record starts with a header BB (magic
//! `0xFEEDBABE`) followed by its data BBs.

use crate::be::{u32_at, u8_at};

const BB: u64 = 512;
const HEADER_MAGIC: u32 = 0xFEED_BABE;
const VERSION_2: u32 = 2;
/// Bytes of record data described by one header BB (`XLOG_HEADER_CYCLE_SIZE`).
const HEADER_CYCLE_SIZE: u32 = 32 * 1024;
/// `oh_flags` bit of the operation in an unmount record.
const UNMOUNT_TRANS: u8 = 0x20;
/// Largest log record (256 KiB of data + its header BBs), in BBs: the last
/// record header is never further than this before the head.
const MAX_RECORD_BBS: u64 = 256 * 1024 / BB + 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogState {
    /// Zeroed log, or the head record is an unmount record.
    Clean,
    /// Something other than an unmount record at the head: changes in the
    /// log were never written back to their final place.
    Dirty(String),
    /// The state could not be determined (external log, inconsistent log).
    Unknown(String),
}

/// Inspect an internal log of `nbb` basic blocks. `read_bb(n)` returns
/// basic block `n` of the log (512 bytes), `None` on I/O error.
pub fn state(nbb: u64, read_bb: &dyn Fn(u64) -> Option<Vec<u8>>) -> LogState {
    use LogState::*;
    if nbb < 2 {
        return Unknown("log too small".into());
    }
    // xlog_get_cycle: a record header BB keeps its cycle after the magic.
    let cycle = |bb: u64| {
        read_bb(bb).map(|b| match u32_at(&b, 0) {
            HEADER_MAGIC => u32_at(&b, 4),
            c => c,
        })
    };
    let (Some(first), Some(last)) = (cycle(0), cycle(nbb - 1)) else {
        return Unknown("log unreadable".into());
    };
    if first == 0 {
        return if last == 0 {
            Clean // never written
        } else {
            Unknown(format!("log cycles inconsistent ({first}, {last})"))
        };
    }
    // Head: first BB whose cycle differs from BB 0's. Cycles only ever go
    // [c, ..., c, c-1, ..., c-1] (or a zeroed tail), so a binary search
    // finds it. A log entirely in cycle c has its head at the wrap point.
    let head = if last == first {
        nbb
    } else if last == 0 || last.wrapping_add(1) == first {
        let (mut lo, mut hi) = (0u64, nbb - 1); // cycle(lo) == first, cycle(hi) == last
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            match cycle(mid) {
                Some(c) if c == first => lo = mid,
                Some(_) => hi = mid,
                None => return Unknown("log unreadable".into()),
            }
        }
        hi
    } else {
        return Unknown(format!("log cycles inconsistent ({first}, {last})"));
    };
    // Last record header before the head (wrapping at the start of the log).
    let mut found = None;
    for back in 1..=MAX_RECORD_BBS.min(nbb) {
        let bb = (head + nbb - back) % nbb;
        let Some(b) = read_bb(bb) else {
            return Unknown("log unreadable".into());
        };
        if u32_at(&b, 0) == HEADER_MAGIC {
            found = Some((bb, b));
            break;
        }
    }
    let Some((rhead, h)) = found else {
        return Unknown("no log record header before the head".into());
    };
    let len = u64::from(u32_at(&h, 12));
    let num_logops = u32_at(&h, 40);
    let h_size = u32_at(&h, 320);
    let hblks = if u32_at(&h, 8) & VERSION_2 != 0 && h_size > HEADER_CYCLE_SIZE {
        u64::from(h_size.div_ceil(HEADER_CYCLE_SIZE))
    } else {
        1
    };
    let after = (rhead + hblks + len.div_ceil(BB)) % nbb;
    if after != head % nbb {
        return Dirty(format!(
            "the last log record (block {rhead}) does not end at the head (block {head})"
        ));
    }
    if num_logops == 1 {
        let Some(op) = read_bb((rhead + hblks) % nbb) else {
            return Unknown("log unreadable".into());
        };
        // xlog_op_header: tid (4), len (4), clientid (1), flags (1).
        if u8_at(&op, 9) & UNMOUNT_TRANS != 0 {
            return Clean;
        }
    }
    Dirty(format!(
        "the last log record (block {rhead}, {num_logops} operations) is not an unmount record"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: u64 = 64;

    /// A log of N BBs in cycle `c` up to `head`, `c - 1` after it (or zeros
    /// when `c == 1`), ending with one record (header + 1 data BB) whose
    /// single operation has flags `flags`.
    fn log(c: u32, head: u64, flags: u8) -> Vec<Vec<u8>> {
        let mut v = vec![vec![0u8; 512]; N as usize];
        for (i, b) in v.iter_mut().enumerate() {
            let cyc = if (i as u64) < head { c } else { c - 1 };
            b[..4].copy_from_slice(&cyc.to_be_bytes());
        }
        let r = (head - 2) as usize;
        v[r][..4].copy_from_slice(&HEADER_MAGIC.to_be_bytes());
        v[r][4..8].copy_from_slice(&c.to_be_bytes());
        v[r][8..12].copy_from_slice(&2u32.to_be_bytes());
        v[r][12..16].copy_from_slice(&512u32.to_be_bytes());
        v[r][40..44].copy_from_slice(&1u32.to_be_bytes());
        v[r][320..324].copy_from_slice(&32768u32.to_be_bytes());
        v[r + 1][9] = flags;
        v
    }

    fn st(v: &[Vec<u8>]) -> LogState {
        state(v.len() as u64, &|bb| v.get(bb as usize).cloned())
    }

    #[test]
    fn clean_and_dirty_logs() {
        // mkfs layout: cycle 1 then zeros, head at BB 2.
        assert_eq!(st(&log(1, 2, UNMOUNT_TRANS)), LogState::Clean);
        // Wrapped log (cycle 3 then 2), head in the middle: binary search.
        for head in [2, 3, 17, 40, N - 1] {
            assert_eq!(st(&log(3, head, UNMOUNT_TRANS)), LogState::Clean, "{head}");
            assert!(matches!(st(&log(3, head, 0)), LogState::Dirty(_)), "{head}");
        }
        assert!(matches!(st(&log(1, 2, 0)), LogState::Dirty(_)));
        // Whole log in one cycle: head at the wrap point.
        let mut v = log(4, N, UNMOUNT_TRANS);
        assert_eq!(st(&v), LogState::Clean);
        v[N as usize - 1][9] = 0;
        assert!(matches!(st(&v), LogState::Dirty(_)));
        // Two operations in the head record: not an unmount record.
        let mut v = log(1, 2, UNMOUNT_TRANS);
        v[0][40..44].copy_from_slice(&2u32.to_be_bytes());
        assert!(matches!(st(&v), LogState::Dirty(_)));
        // Never written / unreadable / inconsistent.
        assert_eq!(st(&vec![vec![0u8; 512]; 8]), LogState::Clean);
        assert!(matches!(state(8, &|_| None), LogState::Unknown(_)));
        let mut v = log(3, 10, UNMOUNT_TRANS);
        v[N as usize - 1][..4].copy_from_slice(&7u32.to_be_bytes());
        assert!(matches!(st(&v), LogState::Unknown(_)));
    }
}
