//! LZFSE decoder (safe Rust).
//!
//! Written from the description of the format in Apple's reference
//! implementation (<https://github.com/lzfse/lzfse>, `lzfse_decode_base.c`,
//! `lzfse_fse.{c,h}`, `lzfse_internal.h`; Copyright (c) 2015-2016 Apple Inc.,
//! BSD-3-Clause). The block layouts, the tables of L/M/D base values and
//! extra bits, the frequency-table encoding of `bvx2` headers and the FSE
//! table construction follow that description; the code is a separate,
//! bounds-checked implementation (no `unsafe`, no wide copies).
//!
//! An LZFSE stream is a sequence of blocks, each starting with a 4-byte
//! magic: `bvx-` (stored), `bvxn` (LZVN), `bvx1` / `bvx2` (LZ with FSE
//! entropy coding; uncompressed / compressed frequency tables) and `bvx$`
//! (end of stream). Matches may reach back into the output of earlier
//! blocks.
//!
//! Hostile input: every size declared by a block header is checked against
//! the input left and against the output `limit` before anything is
//! allocated or copied; FSE states and bit-stream reads are bounds-checked;
//! a block must produce exactly the number of bytes its header declares.

use crate::lzvn;
use crate::{bad, Result};

const MAGIC_END: u32 = u32::from_le_bytes(*b"bvx$");
const MAGIC_RAW: u32 = u32::from_le_bytes(*b"bvx-");
const MAGIC_V1: u32 = u32::from_le_bytes(*b"bvx1");
const MAGIC_V2: u32 = u32::from_le_bytes(*b"bvx2");
const MAGIC_LZVN: u32 = u32::from_le_bytes(*b"bvxn");

const L_SYMBOLS: usize = 20;
const M_SYMBOLS: usize = 20;
const D_SYMBOLS: usize = 64;
const LITERAL_SYMBOLS: usize = 256;
const L_STATES: u32 = 64;
const M_STATES: u32 = 64;
const D_STATES: u32 = 256;
const LITERAL_STATES: u32 = 1024;
const MATCHES_PER_BLOCK: u32 = 10_000;
const LITERALS_PER_BLOCK: u32 = 4 * MATCHES_PER_BLOCK;
/// Size of a `bvx1` header (`lzfse_compressed_block_header_v1`, padded to
/// a multiple of 4).
const V1_HEADER_SIZE: usize = 772;
/// Fixed part of a `bvx2` header (magic, raw size, 3 packed words).
const V2_FIXED_SIZE: usize = 32;

const L_EXTRA_BITS: [u8; L_SYMBOLS] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 5, 8];
const L_BASE_VALUE: [u32; L_SYMBOLS] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 20, 28, 60,
];
const M_EXTRA_BITS: [u8; M_SYMBOLS] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 5, 8, 11];
const M_BASE_VALUE: [u32; M_SYMBOLS] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 24, 56, 312,
];
const D_EXTRA_BITS: [u8; D_SYMBOLS] = [
    0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7,
    8, 8, 8, 8, 9, 9, 9, 9, 10, 10, 10, 10, 11, 11, 11, 11, 12, 12, 12, 12, 13, 13, 13, 13, 14, 14,
    14, 14, 15, 15, 15, 15,
];
const D_BASE_VALUE: [u32; D_SYMBOLS] = [
    0, 1, 2, 3, 4, 6, 8, 10, 12, 16, 20, 24, 28, 36, 44, 52, 60, 76, 92, 108, 124, 156, 188, 220,
    252, 316, 380, 444, 508, 636, 764, 892, 1020, 1276, 1532, 1788, 2044, 2556, 3068, 3580, 4092,
    5116, 6140, 7164, 8188, 10236, 12284, 14332, 16380, 20476, 24572, 28668, 32764, 40956, 49148,
    57340, 65532, 81916, 98300, 114684, 131068, 163836, 196604, 229372,
];

fn le32(b: &[u8], o: usize) -> Result<u32> {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| bad("lzfse: truncated block header"))
}

fn le16(b: &[u8], o: usize) -> Result<u16> {
    b.get(o..o + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| bad("lzfse: truncated block header"))
}

fn le64(b: &[u8], o: usize) -> Result<u64> {
    let s = b
        .get(o..o + 8)
        .ok_or_else(|| bad("lzfse: truncated block header"))?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

/// Decoded fields of a `bvx1` / `bvx2` block header.
#[derive(Debug, Clone)]
struct BlockHeader {
    header_size: usize,
    n_raw_bytes: u32,
    n_literals: u32,
    n_matches: u32,
    n_literal_payload_bytes: u32,
    n_lmd_payload_bytes: u32,
    literal_bits: i32,
    literal_state: [u32; 4],
    lmd_bits: i32,
    l_state: u32,
    m_state: u32,
    d_state: u32,
    /// l (20), m (20), d (64), literal (256) normalized frequencies.
    freq: Vec<u16>,
}

fn field(v: u64, offset: u32, nbits: u32) -> u32 {
    ((v >> offset) & ((1u64 << nbits) - 1)) as u32
}

/// One value of a `bvx2` frequency table: `(value, bits used)`.
fn freq_value(bits: u32) -> (u16, u32) {
    const NBITS: [u8; 32] = [
        2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3, 2, 14, 2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3,
        2, 14,
    ];
    const VALUE: [u8; 32] = [
        0, 2, 1, 4, 0, 3, 1, 0, 0, 2, 1, 5, 0, 3, 1, 0, 0, 2, 1, 6, 0, 3, 1, 0, 0, 2, 1, 7, 0, 3,
        1, 0,
    ];
    let b = (bits & 31) as usize;
    match NBITS[b] {
        8 => (8 + ((bits >> 4) & 0xF) as u16, 8),
        14 => (24 + ((bits >> 4) & 0x3FF) as u16, 14),
        n => (u16::from(VALUE[b]), u32::from(n)),
    }
}

fn parse_v2(b: &[u8]) -> Result<BlockHeader> {
    let n_raw_bytes = le32(b, 4)?;
    let v0 = le64(b, 8)?;
    let v1 = le64(b, 16)?;
    let v2 = le64(b, 24)?;
    let header_size = field(v2, 0, 32) as usize;
    if header_size < V2_FIXED_SIZE || header_size > b.len() {
        return Err(bad("lzfse: bvx2 header size out of range"));
    }
    let mut freq = vec![0u16; L_SYMBOLS + M_SYMBOLS + D_SYMBOLS + LITERAL_SYMBOLS];
    if header_size > V2_FIXED_SIZE {
        let src = &b[V2_FIXED_SIZE..header_size];
        let mut p = 0usize;
        let mut accum = 0u32;
        let mut nbits = 0u32;
        for f in freq.iter_mut() {
            while p < src.len() && nbits + 8 <= 32 {
                accum |= u32::from(src[p]) << nbits;
                nbits += 8;
                p += 1;
            }
            let (v, n) = freq_value(accum);
            if n > nbits {
                return Err(bad("lzfse: truncated frequency table"));
            }
            *f = v;
            accum >>= n;
            nbits -= n;
        }
        if nbits >= 8 || p != src.len() {
            return Err(bad("lzfse: frequency table does not end with its header"));
        }
    }
    Ok(BlockHeader {
        header_size,
        n_raw_bytes,
        n_literals: field(v0, 0, 20),
        n_literal_payload_bytes: field(v0, 20, 20),
        n_matches: field(v0, 40, 20),
        literal_bits: field(v0, 60, 3) as i32 - 7,
        literal_state: [
            field(v1, 0, 10),
            field(v1, 10, 10),
            field(v1, 20, 10),
            field(v1, 30, 10),
        ],
        n_lmd_payload_bytes: field(v1, 40, 20),
        lmd_bits: field(v1, 60, 3) as i32 - 7,
        l_state: field(v2, 32, 10),
        m_state: field(v2, 42, 10),
        d_state: field(v2, 52, 10),
        freq,
    })
}

fn parse_v1(b: &[u8]) -> Result<BlockHeader> {
    if b.len() < V1_HEADER_SIZE {
        return Err(bad("lzfse: truncated bvx1 header"));
    }
    let mut freq = vec![0u16; L_SYMBOLS + M_SYMBOLS + D_SYMBOLS + LITERAL_SYMBOLS];
    for (i, f) in freq.iter_mut().enumerate() {
        *f = le16(b, 50 + 2 * i)?;
    }
    Ok(BlockHeader {
        header_size: V1_HEADER_SIZE,
        n_raw_bytes: le32(b, 4)?,
        n_literals: le32(b, 12)?,
        n_matches: le32(b, 16)?,
        n_literal_payload_bytes: le32(b, 20)?,
        n_lmd_payload_bytes: le32(b, 24)?,
        literal_bits: le32(b, 28)? as i32,
        literal_state: [
            u32::from(le16(b, 32)?),
            u32::from(le16(b, 34)?),
            u32::from(le16(b, 36)?),
            u32::from(le16(b, 38)?),
        ],
        lmd_bits: le32(b, 40)? as i32,
        l_state: u32::from(le16(b, 44)?),
        m_state: u32::from(le16(b, 46)?),
        d_state: u32::from(le16(b, 48)?),
        freq,
    })
}

impl BlockHeader {
    fn check(&self) -> Result<()> {
        let sum =
            |r: std::ops::Range<usize>| self.freq[r].iter().map(|&f| u32::from(f)).sum::<u32>();
        let ok = self.n_literals <= LITERALS_PER_BLOCK
            && self.n_matches <= MATCHES_PER_BLOCK
            && self.literal_state.iter().all(|&s| s < LITERAL_STATES)
            && self.l_state < L_STATES
            && self.m_state < M_STATES
            && self.d_state < D_STATES
            && sum(0..20) <= L_STATES
            && sum(20..40) <= M_STATES
            && sum(40..104) <= D_STATES
            && sum(104..360) <= LITERAL_STATES;
        if ok {
            Ok(())
        } else {
            Err(bad("lzfse: invalid compressed block header"))
        }
    }
}

/// Backward bit stream over `buf` (the encoder writes it from the end).
struct BitIn<'a> {
    buf: &'a [u8],
    /// Bytes before `pos` are not yet loaded.
    pos: usize,
    accum: u64,
    nbits: u32,
}

impl<'a> BitIn<'a> {
    /// `buf[..end]` is readable by refills; the initial load must stay at or
    /// after `floor`.
    fn new(buf: &'a [u8], end: usize, floor: usize, n: i32) -> Result<Self> {
        let err = || bad("lzfse: invalid bit stream start");
        if !(-7..=0).contains(&n) {
            return Err(err());
        }
        let take = if n != 0 { 8 } else { 7 };
        let pos = end
            .checked_sub(take)
            .filter(|&p| p >= floor && end <= buf.len())
            .ok_or_else(err)?;
        let mut a = [0u8; 8];
        a[..take].copy_from_slice(&buf[pos..end]);
        let accum = u64::from_le_bytes(a);
        let nbits = if n != 0 { (64 + n) as u32 } else { 56 };
        if accum >> nbits != 0 {
            return Err(err());
        }
        Ok(Self {
            buf,
            pos,
            accum,
            nbits,
        })
    }

    /// Refill to at least 56 bits.
    fn flush(&mut self) -> Result<()> {
        let nbits = (63 - self.nbits) & !7;
        if nbits == 0 {
            return Ok(());
        }
        let nbytes = (nbits / 8) as usize;
        if self.pos < nbytes {
            return Err(bad("lzfse: bit stream overrun"));
        }
        self.pos -= nbytes;
        let mut a = [0u8; 8];
        a[..nbytes].copy_from_slice(&self.buf[self.pos..self.pos + nbytes]);
        self.accum = (self.accum << nbits) | u64::from_le_bytes(a);
        self.nbits += nbits;
        Ok(())
    }

    fn pull(&mut self, n: u32) -> Result<u64> {
        if n > self.nbits {
            return Err(bad("lzfse: bit stream overrun"));
        }
        self.nbits -= n;
        let r = self.accum >> self.nbits;
        self.accum &= (1u64 << self.nbits) - 1;
        Ok(r)
    }
}

/// Literal decoder entry: bits to read, symbol, next-state base.
#[derive(Clone, Copy)]
struct LitEntry {
    k: u8,
    symbol: u8,
    delta: u32,
}

/// L/M/D value decoder entry.
#[derive(Clone, Copy)]
struct ValEntry {
    total_bits: u8,
    value_bits: u8,
    delta: u32,
    vbase: u32,
}

/// FSE table construction shared by both decoder kinds: for each state,
/// `(symbol, k, delta)`. States beyond the sum of the frequencies (only in
/// hostile streams) stay `None`.
fn fse_states(nstates: u32, freq: &[u16]) -> Result<Vec<Option<(usize, u32, u32)>>> {
    let mut t = Vec::with_capacity(nstates as usize);
    let n_clz = nstates.leading_zeros();
    for (sym, &f) in freq.iter().enumerate() {
        let f = u32::from(f);
        if f == 0 {
            continue;
        }
        if t.len() as u32 + f > nstates {
            return Err(bad("lzfse: frequency table too large"));
        }
        let k = f.leading_zeros() - n_clz;
        let j0 = ((2 * nstates) >> k) - f;
        for j in 0..f {
            t.push(Some(if j < j0 {
                (sym, k, ((f + j) << k) - nstates)
            } else {
                (sym, k - 1, (j - j0) << (k - 1))
            }));
        }
    }
    t.resize(nstates as usize, None);
    Ok(t)
}

fn literal_table(freq: &[u16]) -> Result<Vec<Option<LitEntry>>> {
    Ok(fse_states(LITERAL_STATES, freq)?
        .into_iter()
        .map(|e| {
            e.map(|(sym, k, delta)| LitEntry {
                k: k as u8,
                symbol: sym as u8,
                delta,
            })
        })
        .collect())
}

fn value_table(
    nstates: u32,
    freq: &[u16],
    vbits: &[u8],
    vbase: &[u32],
) -> Result<Vec<Option<ValEntry>>> {
    Ok(fse_states(nstates, freq)?
        .into_iter()
        .map(|e| {
            e.map(|(sym, k, delta)| ValEntry {
                total_bits: k as u8 + vbits[sym],
                value_bits: vbits[sym],
                delta,
                vbase: vbase[sym],
            })
        })
        .collect())
}

fn decode_literal(state: &mut u32, t: &[Option<LitEntry>], bits: &mut BitIn) -> Result<u8> {
    let e = t
        .get(*state as usize)
        .copied()
        .flatten()
        .ok_or_else(|| bad("lzfse: invalid literal state"))?;
    *state = e.delta + bits.pull(u32::from(e.k))? as u32;
    Ok(e.symbol)
}

fn decode_value(state: &mut u32, t: &[Option<ValEntry>], bits: &mut BitIn) -> Result<u32> {
    let e = t
        .get(*state as usize)
        .copied()
        .flatten()
        .ok_or_else(|| bad("lzfse: invalid L/M/D state"))?;
    let v = bits.pull(u32::from(e.total_bits))? as u32;
    *state = e.delta + (v >> e.value_bits);
    Ok(e.vbase + (v & ((1u32 << e.value_bits) - 1)))
}

/// Decode one `bvx1`/`bvx2` block whose header starts at `src[at..]`;
/// returns the offset just past the block.
fn lz_block(
    src: &[u8],
    at: usize,
    h: &BlockHeader,
    out: &mut Vec<u8>,
    limit: usize,
) -> Result<usize> {
    h.check()?;
    let lit_start = at + h.header_size;
    let lit_end = lit_start
        .checked_add(h.n_literal_payload_bytes as usize)
        .filter(|&e| e <= src.len())
        .ok_or_else(|| bad("lzfse: truncated literal payload"))?;
    let lmd_end = lit_end
        .checked_add(h.n_lmd_payload_bytes as usize)
        .filter(|&e| e <= src.len())
        .ok_or_else(|| bad("lzfse: truncated L/M/D payload"))?;
    let block_start = out.len();
    let block_end = block_start
        .checked_add(h.n_raw_bytes as usize)
        .filter(|&e| e <= limit)
        .ok_or_else(|| bad("lzfse: output larger than expected"))?;

    let lit_t = literal_table(&h.freq[104..360])?;
    let l_t = value_table(L_STATES, &h.freq[0..20], &L_EXTRA_BITS, &L_BASE_VALUE)?;
    let m_t = value_table(M_STATES, &h.freq[20..40], &M_EXTRA_BITS, &M_BASE_VALUE)?;
    let d_t = value_table(D_STATES, &h.freq[40..104], &D_EXTRA_BITS, &D_BASE_VALUE)?;

    // Literals: 4 interleaved FSE states, read backwards from the end of the
    // literal payload (refills may reach back to the start of the input, as
    // in the reference decoder).
    let n_lit = (h.n_literals as usize).div_ceil(4) * 4;
    let mut literals = vec![0u8; n_lit];
    let mut bits = BitIn::new(src, lit_end, 0, h.literal_bits)?;
    let mut st = h.literal_state;
    for group in literals.chunks_exact_mut(4) {
        bits.flush()?;
        for (b, s) in group.iter_mut().zip(st.iter_mut()) {
            *b = decode_literal(s, &lit_t, &mut bits)?;
        }
    }

    // L, M, D triplets: read backwards from the end of the L/M/D payload.
    let mut bits = BitIn::new(src, lmd_end, lit_end, h.lmd_bits)?;
    let (mut ls, mut ms, mut ds) = (h.l_state, h.m_state, h.d_state);
    let mut d: i64 = -1;
    let mut lit = 0usize;
    for _ in 0..h.n_matches {
        bits.flush()?;
        let l = decode_value(&mut ls, &l_t, &mut bits)? as usize;
        let m = decode_value(&mut ms, &m_t, &mut bits)? as usize;
        let nd = decode_value(&mut ds, &d_t, &mut bits)?;
        if nd != 0 {
            d = i64::from(nd);
        }
        let lit_to = lit
            .checked_add(l)
            .filter(|&e| e <= literals.len())
            .ok_or_else(|| bad("lzfse: literal run beyond the decoded literals"))?;
        if out.len() + l + m > block_end {
            return Err(bad("lzfse: block larger than its declared size"));
        }
        // As in the reference decoder, the distance is checked even for an
        // empty match.
        if d < 0 || d as usize > out.len() + l {
            return Err(bad("lzfse: invalid match distance"));
        }
        out.extend_from_slice(&literals[lit..lit_to]);
        lit = lit_to;
        if m > 0 {
            lzvn::copy_match(out, d as usize, m)
                .map_err(|_| bad("lzfse: invalid match distance"))?;
        }
    }
    if out.len() != block_end {
        return Err(bad("lzfse: block shorter than its declared size"));
    }
    Ok(lmd_end)
}

/// Decode a complete LZFSE stream that must produce exactly `expected`
/// bytes.
pub fn decode(src: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected);
    let mut at = 0usize;
    loop {
        let magic = le32(src, at).map_err(|_| bad("lzfse: stream without end-of-stream block"))?;
        let b = &src[at..];
        match magic {
            MAGIC_END => break,
            MAGIC_RAW => {
                let n = le32(b, 4)? as usize;
                let data = b
                    .get(8..8usize.saturating_add(n))
                    .ok_or_else(|| bad("lzfse: truncated stored block"))?;
                if out.len().saturating_add(n) > expected {
                    return Err(bad("lzfse: output larger than expected"));
                }
                out.extend_from_slice(data);
                at += 8 + n;
            }
            MAGIC_LZVN => {
                let n_raw = le32(b, 4)? as usize;
                let n_payload = le32(b, 8)? as usize;
                let payload = b
                    .get(12..12usize.saturating_add(n_payload))
                    .ok_or_else(|| bad("lzfse: truncated LZVN block"))?;
                let start = out.len();
                let end = start
                    .checked_add(n_raw)
                    .filter(|&e| e <= expected)
                    .ok_or_else(|| bad("lzfse: output larger than expected"))?;
                let (used, eos) = lzvn::decode_into(payload, &mut out, end)?;
                if !eos || used != n_payload || out.len() != end {
                    return Err(bad("lzfse: LZVN block does not match its header"));
                }
                at += 12 + n_payload;
            }
            MAGIC_V1 | MAGIC_V2 => {
                let h = if magic == MAGIC_V2 {
                    parse_v2(b)?
                } else {
                    parse_v1(b)?
                };
                at = lz_block(src, at, &h, &mut out, expected)?;
            }
            _ => return Err(bad(format!("lzfse: unknown block magic {magic:#010x}"))),
        }
    }
    if out.len() != expected {
        return Err(bad(format!(
            "lzfse: stream decodes to {} bytes, {expected} expected",
            out.len()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_and_lzvn_blocks() {
        let mut s = b"bvx-".to_vec();
        s.extend_from_slice(&3u32.to_le_bytes());
        s.extend_from_slice(b"abc");
        // LZVN block: match D=3 M=3 continuing the previous block's output.
        let lz = [0x00u8, 0x03, 0x06, 0, 0, 0, 0, 0, 0, 0];
        s.extend_from_slice(b"bvxn");
        s.extend_from_slice(&3u32.to_le_bytes());
        s.extend_from_slice(&(lz.len() as u32).to_le_bytes());
        s.extend_from_slice(&lz);
        s.extend_from_slice(b"bvx$");
        assert_eq!(decode(&s, 6).unwrap(), b"abcabc");
        assert!(decode(&s, 5).is_err());
        assert!(decode(&s, 7).is_err());
        assert!(
            decode(&s[..s.len() - 4], 6).is_err(),
            "no end-of-stream block"
        );
        assert!(decode(b"bvx?", 0).is_err());
        assert_eq!(decode(b"bvx$", 0).unwrap(), b"");
    }

    #[test]
    fn freq_values() {
        assert_eq!(freq_value(0), (0, 2));
        assert_eq!(freq_value(0b11), (4, 5));
        assert_eq!(freq_value(0b0111 | (5 << 4)), (13, 8));
        assert_eq!(freq_value(0b1111 | (1000 << 4)), (1024, 14));
    }

    #[test]
    fn fse_table_fills_states() {
        // Two symbols sharing 64 states.
        let mut f = [0u16; 20];
        f[0] = 40;
        f[3] = 24;
        let t = fse_states(64, &f).unwrap();
        assert!(t.iter().all(Option::is_some));
        // Every next state stays inside the table.
        for e in t.iter().flatten() {
            assert!(e.2 + (1 << e.1) - 1 < 64);
        }
        f[5] = 1;
        assert!(fse_states(64, &f).is_err());
    }
}
