//! Apple `decmpfs` (HFS+ / APFS transparent compression), read-only.
//!
//! A compressed file has the `UF_COMPRESSED` BSD flag, an empty data fork
//! and a `com.apple.decmpfs` extended attribute holding a 16-byte header
//! (`"fpmc"` magic, compression type, uncompressed size, little-endian)
//! optionally followed by the compressed data. For the "resource fork"
//! types the data is in the file's resource fork (HFS+) or in the
//! `com.apple.ResourceFork` extended attribute (APFS), cut in 64 KiB chunks
//! compressed independently.
//!
//! | type | storage | coding |
//! |---|---|---|
//! | 1 | header | uncompressed (`CMP_Type1` of xnu's `decmpfs.c`) |
//! | 3 / 4 | header / fork | zlib (resource-fork layout with a 256-byte resource header and a chunk table of `(offset, size)` pairs) |
//! | 7 / 8 | header / fork | LZVN (fork: table of `n + 1` chunk offsets) |
//! | 9 / 10 | header / fork | stored, only with the `0xCC` marker documented by libfsapfs |
//! | 11 / 12 | header / fork | LZFSE (fork: table of `n + 1` chunk offsets) |
//!
//! A compressed chunk whose first byte is a "stored" marker holds the bytes
//! uncompressed after that marker: zlib `(b & 0x0F) == 0x0F` (Apple's
//! convention; 0xFF in every known writer), LZVN `0x06` (its end-of-stream
//! opcode), LZFSE `0xFF` (libfsapfs) and `0x06` (hfsfuse) — the readers
//! disagree, and neither byte can start a valid LZFSE stream, so both are
//! accepted — and raw `0xCC`.
//!
//! Refused with [`FsError::Unsupported`]: type 5 (sparse / de-duplicated),
//! 13 / 14 (LZBITMAP), the dataless type and unknown types, and inline
//! data larger than [`MAX_INLINE_SIZE`].
//!
//! Hostile input: every chunk must decode to exactly its expected size
//! (64 KiB, the last one shorter), a compressed chunk is at most
//! [`MAX_COMPRESSED_CHUNK`] bytes, chunk tables are validated against the
//! declared size and the fork length before use (at most [`MAX_CHUNKS`]
//! chunks), and no decoder ever writes past its expected output.

#![forbid(unsafe_code)]

pub mod lzfse;
pub mod lzvn;

use fsbridge_core::{FsError, Result};
use std::sync::{Arc, Mutex};

/// Name of the extended attribute holding the decmpfs header.
pub const DECMPFS_XATTR: &str = "com.apple.decmpfs";
/// Name of the resource fork exposed as an extended attribute.
pub const RESOURCE_FORK_XATTR: &str = "com.apple.ResourceFork";
/// `UF_COMPRESSED` BSD owner flag.
pub const UF_COMPRESSED: u32 = 0x20;
/// Uncompressed chunk size of the resource-fork types.
pub const CHUNK_SIZE: usize = 65536;
/// Largest compressed chunk accepted (a stored chunk plus its marker).
pub const MAX_COMPRESSED_CHUNK: usize = CHUNK_SIZE + 1;
/// Largest file held inline (in the attribute) that is decompressed.
pub const MAX_INLINE_SIZE: u64 = 16 << 20;
/// Largest number of chunks of one resource-fork file (64 GiB).
pub const MAX_CHUNKS: u64 = 1 << 20;
/// Size of the decmpfs header.
pub const HEADER_SIZE: usize = 16;
/// Largest decompressed chunk kept in the per-file cache. Readers keep many
/// opened files at once, so an inline file (decoded as one chunk of up to
/// [`MAX_INLINE_SIZE`] bytes from a few KiB of attribute) larger than this
/// is decoded again by each `read_at` instead of staying resident.
pub const MAX_CACHED_CHUNK: usize = CHUNK_SIZE;

const MAGIC: &[u8; 4] = b"fpmc";
/// Data offset of the resource-fork data of zlib files (fixed by the
/// resource fork format used by Apple).
const ZLIB_RSRC_DATA: u64 = 0x100;

pub(crate) fn bad(m: impl Into<String>) -> FsError {
    FsError::Corrupt(format!("decmpfs: {}", m.into()))
}

/// Compression method of a decmpfs file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Type 1: the bytes after the header, as is.
    Uncompressed,
    Zlib,
    Lzvn,
    Lzfse,
    /// Types 9 / 10: stored chunks with the `0xCC` marker.
    Raw,
}

/// Where the compressed data is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// After the header, in `com.apple.decmpfs`.
    Inline,
    /// In the resource fork (`com.apple.ResourceFork` on APFS).
    ResourceFork,
}

/// Parsed `com.apple.decmpfs` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub compression_type: u32,
    /// Size of the file once decompressed.
    pub size: u64,
}

/// Human-readable name of a compression type.
pub fn type_name(t: u32) -> &'static str {
    match t {
        1 => "uncompressed (type 1)",
        3 => "zlib, inline",
        4 => "zlib, resource fork",
        5 => "sparse",
        7 => "LZVN, inline",
        8 => "LZVN, resource fork",
        9 => "raw, inline",
        10 => "raw, resource fork",
        11 => "LZFSE, inline",
        12 => "LZFSE, resource fork",
        13 => "LZBITMAP, inline",
        14 => "LZBITMAP, resource fork",
        0x8000_0001 => "dataless (faulting) file",
        _ => "unknown",
    }
}

impl Header {
    /// Parse the value of `com.apple.decmpfs`.
    pub fn parse(v: &[u8]) -> Result<Self> {
        if v.len() < HEADER_SIZE || &v[0..4] != MAGIC {
            return Err(bad("com.apple.decmpfs has no valid \"fpmc\" header"));
        }
        let mut s = [0u8; 8];
        s.copy_from_slice(&v[8..16]);
        Ok(Self {
            compression_type: u32::from_le_bytes([v[4], v[5], v[6], v[7]]),
            size: u64::from_le_bytes(s),
        })
    }

    /// Method and storage, or `Unsupported` for the types not decoded.
    pub fn scheme(&self) -> Result<(Method, Storage)> {
        use Method::*;
        use Storage::*;
        Ok(match self.compression_type {
            1 => (Uncompressed, Inline),
            3 => (Zlib, Inline),
            4 => (Zlib, ResourceFork),
            7 => (Lzvn, Inline),
            8 => (Lzvn, ResourceFork),
            9 => (Raw, Inline),
            10 => (Raw, ResourceFork),
            11 => (Lzfse, Inline),
            12 => (Lzfse, ResourceFork),
            t => {
                return Err(FsError::Unsupported(format!(
                    "decmpfs compression type {t} ({}) is not supported",
                    type_name(t)
                )))
            }
        })
    }
}

/// Random access to a resource fork.
pub trait ResourceFork {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fill `buf` from `offset`; a short fork is an error.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

/// A resource fork held in memory.
impl ResourceFork for Vec<u8> {
    fn len(&self) -> u64 {
        Vec::len(self) as u64
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let s = usize::try_from(offset)
            .ok()
            .and_then(|o| self.get(o..o.checked_add(buf.len())?))
            .ok_or_else(|| bad("read past the end of the resource fork"))?;
        buf.copy_from_slice(s);
        Ok(())
    }
}

#[derive(Debug)]
enum Body {
    /// Compressed bytes after the header.
    Inline(Vec<u8>),
    /// `(fork offset, compressed length)` of each chunk.
    Chunks(Vec<(u64, u32)>),
}

/// An opened decmpfs file: header, validated chunk table, and a one-chunk
/// cache (sequential reads in small buffers decompress each chunk once).
/// The cache holds at most [`MAX_CACHED_CHUNK`] bytes, so an opened file
/// costs memory in proportion to its on-disk metadata, not its decoded size.
#[derive(Debug)]
pub struct Decmpfs {
    header: Header,
    method: Method,
    body: Body,
    cache: Mutex<Option<(usize, Arc<Vec<u8>>)>>,
}

impl Decmpfs {
    /// Open a file from its `com.apple.decmpfs` value and, for the
    /// resource-fork types, its resource fork (`None` = no resource fork).
    pub fn open(xattr: &[u8], fork: Option<&dyn ResourceFork>) -> Result<Self> {
        let header = Header::parse(xattr)?;
        let (method, storage) = header.scheme()?;
        let body = match storage {
            Storage::Inline => {
                if header.size > MAX_INLINE_SIZE {
                    return Err(FsError::Unsupported(format!(
                        "decmpfs: inline file of {} bytes exceeds the {MAX_INLINE_SIZE}-byte limit",
                        header.size
                    )));
                }
                Body::Inline(xattr[HEADER_SIZE..].to_vec())
            }
            Storage::ResourceFork => {
                let fork = fork
                    .filter(|f| !f.is_empty())
                    .ok_or_else(|| bad("compressed file without a resource fork"))?;
                Body::Chunks(chunk_table(method, header.size, fork)?)
            }
        };
        Ok(Self {
            header,
            method,
            body,
            cache: Mutex::new(None),
        })
    }

    pub fn header(&self) -> Header {
        self.header
    }

    pub fn method(&self) -> Method {
        self.method
    }

    /// Uncompressed size.
    pub fn size(&self) -> u64 {
        self.header.size
    }

    /// Number of chunks (1 for an inline file).
    pub fn chunks(&self) -> usize {
        match &self.body {
            Body::Inline(_) => 1,
            Body::Chunks(c) => c.len(),
        }
    }

    /// Decompressed chunk `i` (the whole file for an inline file).
    pub fn chunk(&self, i: usize, fork: Option<&dyn ResourceFork>) -> Result<Arc<Vec<u8>>> {
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((j, c)) = g.as_ref() {
            if *j == i {
                return Ok(c.clone());
            }
        }
        let data = match &self.body {
            Body::Inline(b) => {
                if i != 0 {
                    return Err(bad("chunk index out of range"));
                }
                decode_chunk(self.method, b, self.header.size as usize, true)?
            }
            Body::Chunks(c) => {
                let &(off, len) = c.get(i).ok_or_else(|| bad("chunk index out of range"))?;
                let fork = fork.ok_or_else(|| bad("compressed file without a resource fork"))?;
                let mut buf = vec![0u8; len as usize];
                fork.read_exact_at(off, &mut buf)?;
                let start = i as u64 * CHUNK_SIZE as u64;
                let expected = (self.header.size - start).min(CHUNK_SIZE as u64) as usize;
                decode_chunk(self.method, &buf, expected, false)?
            }
        };
        let data = Arc::new(data);
        if data.len() <= MAX_CACHED_CHUNK {
            *g = Some((i, data.clone()));
        }
        Ok(data)
    }

    /// Read decompressed bytes at `offset`; returns the count (0 at EOF).
    pub fn read_at(
        &self,
        fork: Option<&dyn ResourceFork>,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize> {
        let size = self.header.size;
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(size - offset) as usize;
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let (idx, within) = match self.body {
                Body::Inline(_) => (0usize, pos as usize),
                Body::Chunks(_) => (
                    (pos / CHUNK_SIZE as u64) as usize,
                    (pos % CHUNK_SIZE as u64) as usize,
                ),
            };
            let c = self.chunk(idx, fork)?;
            let n = (c.len() - within).min(want - done);
            buf[done..done + n].copy_from_slice(&c[within..within + n]);
            done += n;
        }
        Ok(want)
    }

    /// The whole file (bounded by `cap` bytes).
    pub fn read_all(&self, fork: Option<&dyn ResourceFork>, cap: u64) -> Result<Vec<u8>> {
        if self.size() > cap {
            return Err(FsError::Unsupported(format!(
                "decmpfs: file of {} bytes exceeds the {cap}-byte limit",
                self.size()
            )));
        }
        let mut v = vec![0u8; self.size() as usize];
        let n = self.read_at(fork, 0, &mut v)?;
        if n != v.len() {
            return Err(bad("short read"));
        }
        Ok(v)
    }
}

fn read_u32(fork: &dyn ResourceFork, off: u64, big_endian: bool) -> Result<u32> {
    let mut b = [0u8; 4];
    fork.read_exact_at(off, &mut b)?;
    Ok(if big_endian {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    })
}

/// Read a table of `n` little-endian `u32` at `off`.
fn read_table(fork: &dyn ResourceFork, off: u64, n: u64) -> Result<Vec<u32>> {
    let len = n
        .checked_mul(4)
        .filter(|&l| off.checked_add(l).is_some_and(|e| e <= fork.len()))
        .ok_or_else(|| bad("chunk table extends past the resource fork"))?;
    let mut raw = vec![0u8; len as usize];
    fork.read_exact_at(off, &mut raw)?;
    Ok(raw
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

/// Validated `(fork offset, compressed length)` of every chunk.
fn chunk_table(method: Method, size: u64, fork: &dyn ResourceFork) -> Result<Vec<(u64, u32)>> {
    let n = size.div_ceil(CHUNK_SIZE as u64);
    if n > MAX_CHUNKS {
        return Err(FsError::Unsupported(format!(
            "decmpfs: file of {size} bytes has more than {MAX_CHUNKS} chunks"
        )));
    }
    let flen = fork.len();
    // Allocated once the table has been read, i.e. checked against the fork
    // length: a 16-byte header declaring a huge size over a tiny fork must
    // not cost an allocation sized by `n`.
    let mut out;
    let check = |off: u64, len: u64, end: u64| -> Result<(u64, u32)> {
        if len == 0 || len > MAX_COMPRESSED_CHUNK as u64 {
            return Err(bad(format!("compressed chunk of {len} bytes")));
        }
        if off.checked_add(len).is_none_or(|e| e > end) {
            return Err(bad("compressed chunk extends past its data"));
        }
        Ok((off, len as u32))
    };
    if method == Method::Zlib {
        // Resource fork header (big-endian): data offset, map offset, data
        // length, map length; the data starts with the u32 BE length of
        // the resource, then the chunk count and (offset, size) pairs, all
        // little-endian, offsets relative to the chunk count.
        let data_off = u64::from(read_u32(fork, 0, true)?);
        let data_len = u64::from(read_u32(fork, 8, true)?);
        if data_off != ZLIB_RSRC_DATA {
            return Err(bad(format!(
                "resource fork data offset {data_off:#x} (expected 0x100)"
            )));
        }
        let data_end = data_off
            .checked_add(data_len)
            .filter(|&e| e <= flen)
            .ok_or_else(|| bad("resource fork data extends past the fork"))?;
        let res_len = u64::from(read_u32(fork, data_off, true)?);
        let base = data_off + 4;
        let res_end = base
            .checked_add(res_len)
            .filter(|&e| e <= data_end)
            .ok_or_else(|| bad("compressed resource extends past the resource data"))?;
        let count = u64::from(read_u32(fork, base, false)?);
        if count != n {
            return Err(bad(format!(
                "chunk table lists {count} chunks, {n} expected for {size} bytes"
            )));
        }
        let t = read_table(fork, base + 4, 2 * n)?;
        if base + 4 + 8 * n > res_end {
            return Err(bad("chunk table extends past the compressed resource"));
        }
        out = Vec::with_capacity(t.len() / 2);
        for p in t.chunks_exact(2) {
            out.push(check(base + u64::from(p[0]), u64::from(p[1]), res_end)?);
        }
    } else {
        // `n + 1` little-endian offsets from the start of the fork; the
        // first is the size of the table itself.
        let first = u64::from(read_u32(fork, 0, false)?);
        if first != 4 * (n + 1) {
            return Err(bad(format!(
                "chunk table of {first} bytes, {} expected for {size} bytes",
                4 * (n + 1)
            )));
        }
        let t = read_table(fork, 0, n + 1)?;
        out = Vec::with_capacity(t.len().saturating_sub(1));
        for w in t.windows(2) {
            let (a, b) = (u64::from(w[0]), u64::from(w[1]));
            if b < a {
                return Err(bad("chunk offsets are not increasing"));
            }
            out.push(check(a, b - a, flen)?);
        }
    }
    Ok(out)
}

/// Decode one chunk (or an inline payload) that must produce exactly
/// `expected` bytes.
fn decode_chunk(method: Method, src: &[u8], expected: usize, inline: bool) -> Result<Vec<u8>> {
    let stored = |data: &[u8]| -> Result<Vec<u8>> {
        if data.len() != expected {
            return Err(bad(format!(
                "stored chunk of {} bytes, {expected} expected",
                data.len()
            )));
        }
        Ok(data.to_vec())
    };
    let first = match src.first() {
        _ if method == Method::Uncompressed => return stored(src),
        Some(&b) => b,
        None if inline && expected == 0 => return Ok(Vec::new()),
        None => return Err(bad("empty compressed chunk")),
    };
    match method {
        Method::Uncompressed => stored(src),
        Method::Raw => {
            if first != 0xCC {
                return Err(FsError::Unsupported(format!(
                    "decmpfs raw chunk with marker {first:#04x} (only 0xcc is documented)"
                )));
            }
            stored(&src[1..])
        }
        Method::Zlib if first & 0x0F == 0x0F => stored(&src[1..]),
        Method::Lzvn if first == lzvn::EOS => stored(&src[1..]),
        Method::Lzfse if first == 0xFF || first == 0x06 => stored(&src[1..]),
        Method::Zlib => {
            let v = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, expected)
                .map_err(|e| bad(format!("zlib: {:?}", e.status)))?;
            if v.len() != expected {
                return Err(bad(format!(
                    "zlib: chunk decodes to {} bytes, {expected} expected",
                    v.len()
                )));
            }
            Ok(v)
        }
        Method::Lzvn => lzvn::decode(src, expected),
        Method::Lzfse => lzfse::decode(src, expected),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(t: u32, size: u64) -> Vec<u8> {
        let mut v = b"fpmc".to_vec();
        v.extend_from_slice(&t.to_le_bytes());
        v.extend_from_slice(&size.to_le_bytes());
        v
    }

    #[test]
    fn header_and_types() {
        assert!(Header::parse(b"fpmc").is_err());
        assert!(Header::parse(&[0u8; 16]).is_err());
        let h = Header::parse(&header(4, 70_000)).unwrap();
        assert_eq!(h.size, 70_000);
        assert_eq!(h.scheme().unwrap(), (Method::Zlib, Storage::ResourceFork));
        for t in [0, 2, 5, 6, 13, 14, 15, 0x8000_0001] {
            assert!(
                matches!(
                    Header {
                        compression_type: t,
                        size: 1
                    }
                    .scheme(),
                    Err(FsError::Unsupported(_))
                ),
                "{t}"
            );
        }
    }

    #[test]
    fn type1_and_stored_markers() {
        let mut x = header(1, 5);
        x.extend_from_slice(b"hello");
        let f = Decmpfs::open(&x, None).unwrap();
        assert_eq!(f.read_all(None, 100).unwrap(), b"hello");
        // Type 1 with a payload of the wrong size.
        let mut x = header(1, 6);
        x.extend_from_slice(b"hello");
        assert!(Decmpfs::open(&x, None)
            .unwrap()
            .read_all(None, 100)
            .is_err());
        for (t, m) in [
            (3u32, 0xFFu8),
            (3, 0x0F),
            (7, 0x06),
            (9, 0xCC),
            (11, 0xFF),
            (11, 0x06),
        ] {
            let mut x = header(t, 3);
            x.push(m);
            x.extend_from_slice(b"abc");
            let f = Decmpfs::open(&x, None).unwrap();
            assert_eq!(
                f.read_all(None, 100).unwrap(),
                b"abc",
                "type {t} marker {m:#x}"
            );
        }
        let mut x = header(9, 3);
        x.extend_from_slice(b"\x00abc");
        assert!(matches!(
            Decmpfs::open(&x, None).unwrap().read_all(None, 100),
            Err(FsError::Unsupported(_))
        ));
    }

    #[test]
    fn inline_size_cap() {
        let x = header(3, MAX_INLINE_SIZE + 1);
        assert!(matches!(
            Decmpfs::open(&x, None),
            Err(FsError::Unsupported(_))
        ));
    }

    fn cached_bytes(f: &Decmpfs) -> usize {
        f.cache.lock().unwrap().as_ref().map_or(0, |(_, c)| c.len())
    }

    /// An inline file decodes to one chunk of up to `MAX_INLINE_SIZE`
    /// bytes; only chunks up to `MAX_CACHED_CHUNK` stay cached, so readers
    /// holding hundreds of opened files cannot be made to retain GiBs.
    #[test]
    fn large_inline_chunk_not_cached() {
        let size = 4 * CHUNK_SIZE + 3;
        let data: Vec<u8> = (0..size).map(|i| (i % 253) as u8).collect();
        let mut x = header(1, size as u64);
        x.extend_from_slice(&data);
        let f = Decmpfs::open(&x, None).unwrap();
        let mut b = [0u8; 7];
        assert_eq!(f.read_at(None, 3 * CHUNK_SIZE as u64, &mut b).unwrap(), 7);
        assert_eq!(&b[..], &data[3 * CHUNK_SIZE..3 * CHUNK_SIZE + 7]);
        assert_eq!(cached_bytes(&f), 0);
        // Still correct across repeated reads (decoded again each time).
        assert_eq!(f.read_all(None, 1 << 20).unwrap(), data);
        assert_eq!(cached_bytes(&f), 0);
        // A chunk of exactly MAX_CACHED_CHUNK bytes is still cached.
        let mut x = header(1, MAX_CACHED_CHUNK as u64);
        x.extend_from_slice(&data[..MAX_CACHED_CHUNK]);
        let f = Decmpfs::open(&x, None).unwrap();
        assert_eq!(f.read_at(None, 0, &mut b).unwrap(), 7);
        assert_eq!(cached_bytes(&f), MAX_CACHED_CHUNK);
    }

    /// LZVN resource fork built by hand: two stored chunks.
    #[test]
    fn offset_table_fork() {
        let size = CHUNK_SIZE + 10;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let mut fork = Vec::new();
        let table = 12u32; // 3 offsets
        let c0 = [&[0x06u8][..], &data[..CHUNK_SIZE]].concat();
        let c1 = [&[0x06u8][..], &data[CHUNK_SIZE..]].concat();
        fork.extend_from_slice(&table.to_le_bytes());
        fork.extend_from_slice(&(table + c0.len() as u32).to_le_bytes());
        fork.extend_from_slice(&(table + (c0.len() + c1.len()) as u32).to_le_bytes());
        fork.extend_from_slice(&c0);
        fork.extend_from_slice(&c1);
        let x = header(8, size as u64);
        let f = Decmpfs::open(&x, Some(&fork)).unwrap();
        assert_eq!(f.chunks(), 2);
        assert_eq!(f.read_all(Some(&fork), 1 << 20).unwrap(), data);
        let mut b = [0u8; 20];
        assert_eq!(
            f.read_at(Some(&fork), CHUNK_SIZE as u64 - 10, &mut b)
                .unwrap(),
            20
        );
        assert_eq!(&b[..], &data[CHUNK_SIZE - 10..]);
        // Declared size disagreeing with the table, no fork, truncated fork.
        assert!(Decmpfs::open(&header(8, 3 * CHUNK_SIZE as u64), Some(&fork)).is_err());
        assert!(Decmpfs::open(&x, None).is_err());
        assert!(Decmpfs::open(&x, Some(&fork[..fork.len() - 1].to_vec())).is_err());
        // A chunk longer than 64 KiB + 1 is refused up front; one byte off
        // in a stored chunk fails when read.
        let mut f2 = fork.clone();
        f2[4..8].copy_from_slice(&(table + c0.len() as u32 + 1).to_le_bytes());
        assert!(Decmpfs::open(&x, Some(&f2)).is_err());
        f2[4..8].copy_from_slice(&(table + c0.len() as u32 - 1).to_le_bytes());
        let f = Decmpfs::open(&x, Some(&f2)).unwrap();
        assert!(f.read_all(Some(&f2), 1 << 20).is_err());
    }

    /// zlib resource fork layout built by hand around stored chunks.
    #[test]
    fn zlib_fork_layout() {
        let data = b"0123456789".repeat(7000); // 70 000 bytes: 2 chunks
        let chunks = [
            [&[0xFFu8][..], &data[..CHUNK_SIZE]].concat(),
            [&[0xFFu8][..], &data[CHUNK_SIZE..]].concat(),
        ];
        let mut res = Vec::new();
        res.extend_from_slice(&2u32.to_le_bytes());
        let mut off = 4 + 16u32;
        for c in &chunks {
            res.extend_from_slice(&off.to_le_bytes());
            res.extend_from_slice(&(c.len() as u32).to_le_bytes());
            off += c.len() as u32;
        }
        for c in &chunks {
            res.extend_from_slice(c);
        }
        let mut fork = vec![0u8; 0x100];
        fork[0..4].copy_from_slice(&0x100u32.to_be_bytes());
        let data_len = 4 + res.len() as u32;
        fork[4..8].copy_from_slice(&(0x100 + data_len).to_be_bytes());
        fork[8..12].copy_from_slice(&data_len.to_be_bytes());
        fork[12..16].copy_from_slice(&50u32.to_be_bytes());
        fork.extend_from_slice(&(res.len() as u32).to_be_bytes());
        fork.extend_from_slice(&res);
        fork.extend_from_slice(&[0u8; 50]);
        let x = header(4, data.len() as u64);
        let f = Decmpfs::open(&x, Some(&fork)).unwrap();
        assert_eq!(f.read_all(Some(&fork), 1 << 20).unwrap(), data);
        // Wrong data offset, wrong chunk count.
        let mut f2 = fork.clone();
        f2[0..4].copy_from_slice(&0x200u32.to_be_bytes());
        assert!(Decmpfs::open(&x, Some(&f2)).is_err());
        let mut f3 = fork.clone();
        f3[0x104..0x108].copy_from_slice(&3u32.to_le_bytes());
        assert!(Decmpfs::open(&x, Some(&f3)).is_err());
    }
}
