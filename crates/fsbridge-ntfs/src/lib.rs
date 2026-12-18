//! Read-only NTFS backend.
//!
//! Built on the `ntfs` crate (Colin Finck, MIT/Apache-2.0, `forbid(unsafe_code)`),
//! which parses the MFT, attribute lists, data runs and B-tree indexes. This
//! crate adds what FSBridge needs on top and closes gaps found while auditing
//! it:
//!
//! * `initialized_size` (valid data length) is not honoured by `ntfs` 0.4:
//!   bytes past it are whatever was on disk before (possibly another file's
//!   data). We read it from the raw attribute header (with MFT fixups
//!   applied) and return zeros past it; if it cannot be determined, reading
//!   fails rather than leaking stale bytes.
//! * Compressed (LZNT1) streams are decompressed here (`lznt1`, `runs`):
//!   `ntfs` 0.4 would return the raw compressed clusters. EFS-encrypted
//!   streams are refused (`unsupported`), as are reparse points other than
//!   symlinks / junctions / WSL symlinks (dedup, cloud placeholders, WOF
//!   "CompactOS" compression...) whose `$DATA` is not the file content.
//! * Sparse files: holes (sparse runs, fully sparse compression units, bytes
//!   past the valid data length) are reported through `data_ranges` so the
//!   copier can reproduce them.
//! * Name lookup is case-insensitive using the volume's own `$UpCase` table
//!   (exact matches win), like Windows; `read_dir` returns exact names.
//! * Names are UTF-16 and may contain unpaired surrogates: they are encoded
//!   as WTF-8 so distinct names never collapse into one.
//! * Named data streams (ADS) are exposed as `user.<stream>` extended
//!   attributes, the same mapping as ntfs-3g's default `streams_interface=xattr`.
//!
//! The volume journal (`$LogFile`) is never replayed; a dirty volume is
//! reported as a warning.

#![forbid(unsafe_code)]

pub mod lznt1;
pub mod runs;

use fsbridge_block::{BlockDevice, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::{NameEncoding, NameRules},
    Capabilities, CaseSensitivity, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, Timestamp, VolumeInfo, Xattr,
};
use ntfs::attribute_value::NtfsAttributeValue;
use ntfs::structured_values::NtfsAttributeList;
use ntfs::structured_values::{NtfsFileName, NtfsFileNamespace, NtfsStandardInformation};
use ntfs::{Ntfs, NtfsAttributeFlags, NtfsAttributeType, NtfsFile, NtfsReadSeek};
use runs::{Run, RunsBuilder, UnitLayout};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

const ROOT_RECORD: u64 = 5;
const FIRST_USER_RECORD: u64 = 16;
const ATTR_REPARSE: u32 = 0x400;
const TAG_SYMLINK: u32 = 0xA000_000C;
const TAG_MOUNT_POINT: u32 = 0xA000_0003;
const TAG_LX_SYMLINK: u32 = 0xA000_001D;
const MAX_XATTR: u64 = 1 << 20;
const NT_EPOCH_DELTA_100NS: i128 = 116_444_736_000_000_000;
const UPCASE_RECORD: u64 = 10;
const UPCASE_LEN: u64 = 65536 * 2;
/// Compression unit (log2 of clusters) used by Windows and ntfs-3g.
const COMPRESSION_UNIT_LOG2: u8 = 4;
/// Largest cluster size for which NTFS compression exists.
const MAX_COMPRESSED_CLUSTER: u64 = 4096;
const MAX_DIR_ENTRIES: usize = 10_000_000;

/// `Read + Seek` view of a block device, as the `ntfs` crate expects.
struct DevIo<'a> {
    dev: &'a dyn BlockDevice,
    pos: u64,
}

impl Read for DevIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let size = self.dev.size();
        if self.pos >= size {
            return Ok(0);
        }
        let n = (buf.len() as u64).min(size - self.pos) as usize;
        if let Err(e) = self.dev.read_at(self.pos, &mut buf[..n]) {
            let msg = e.to_string();
            LAST_BLOCK_ERROR.with(|c| *c.borrow_mut() = Some(e));
            return Err(std::io::Error::other(msg));
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for DevIo<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let new = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.dev.size().checked_add_signed(d),
        };
        self.pos = new.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek out of range")
        })?;
        Ok(self.pos)
    }
}

thread_local! {
    /// Device error behind the last failed `DevIo::read` on this thread, so
    /// that it surfaces as `device_error` (not `corrupt`) through `ntfs`.
    static LAST_BLOCK_ERROR: std::cell::RefCell<Option<fsbridge_block::BlockError>> = const { std::cell::RefCell::new(None) };
}

fn nterr(e: ntfs::NtfsError) -> FsError {
    if let ntfs::NtfsError::Io(io) = e {
        return match LAST_BLOCK_ERROR.with(|c| c.borrow_mut().take()) {
            Some(be) => FsError::Device(be),
            None => FsError::io("ntfs", io),
        };
    }
    FsError::corrupt(format!("ntfs: {e}"))
}

fn nt_time(t: ntfs::NtfsTime) -> Option<Timestamp> {
    let v = i128::from(t.nt_timestamp());
    if v == 0 {
        return None;
    }
    let unix = v - NT_EPOCH_DELTA_100NS;
    Some(Timestamp::new(
        unix.div_euclid(10_000_000) as i64,
        (unix.rem_euclid(10_000_000) * 100) as u32,
    ))
}

/// UTF-16 to WTF-8: unpaired surrogates are kept (as 3-byte sequences)
/// instead of being replaced, so the mapping is injective.
fn wtf8(units: impl Iterator<Item = u16>) -> Vec<u8> {
    let mut out = Vec::new();
    for r in char::decode_utf16(units) {
        match r {
            Ok(c) => {
                let mut b = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            }
            Err(e) => {
                let u = e.unpaired_surrogate();
                out.extend_from_slice(&[
                    0xE0 | (u >> 12) as u8,
                    0x80 | ((u >> 6) & 0x3F) as u8,
                    0x80 | (u & 0x3F) as u8,
                ]);
            }
        }
    }
    out
}

fn u16_units(s: &ntfs::types::NtfsPosition) -> u64 {
    s.value().map(|v| v.get()).unwrap_or(0)
}

/// Interix (SFU) special files, as created by ntfs-3g for symlinks, FIFOs,
/// sockets and device nodes: a file with the SYSTEM attribute whose content
/// starts with a magic (`IntxLNK\x01` + UTF-16LE target, `IntxCHR\0` /
/// `IntxBLK\0` + 64-bit major/minor), or is empty (FIFO) / 1 byte (socket).
#[derive(Debug, Clone)]
enum Interix {
    Link(Vec<u8>),
    Special(FileType, Option<u64>),
}

const ATTR_SYSTEM: u32 = 0x4;
const INTERIX_MAX: u64 = 8 + 2 * 4096;

#[derive(Debug, Clone)]
enum Reparse {
    None,
    Link(Vec<u8>),
    Other(u32),
}

pub struct NtfsFs {
    dev: DeviceRef,
    ntfs: Ntfs,
    label: Option<String>,
    serial: u64,
    record_size: u64,
    warnings: Vec<String>,
    version: String,
    /// `$UpCase`: uppercase of every UTF-16 code unit (case-insensitive names).
    upcase: Vec<u16>,
    /// Number of run lists decoded so far (see [`NtfsFs::runs_decoded`]).
    runs_decoded: std::sync::atomic::AtomicU64,
    /// Recently decoded run lists, keyed by (record, stream name): the
    /// copier reads a file in many chunks and each compressed read needs
    /// the whole list (the volume is read-only, so entries never go stale).
    runs_cache: std::sync::Mutex<RunsCache>,
}

/// Small most-recently-used cache of decoded run lists. Bounded both in
/// entries and in total runs held, so a hostile image cannot make it grow
/// past one maximal list.
#[derive(Default)]
struct RunsCache {
    entries: Vec<(NodeId, String, Arc<Vec<Run>>)>,
}

impl RunsCache {
    const MAX_ENTRIES: usize = 8;

    fn get(&mut self, node: NodeId, stream: &str) -> Option<Arc<Vec<Run>>> {
        let i = self
            .entries
            .iter()
            .position(|(n, s, _)| *n == node && s == stream)?;
        let e = self.entries.remove(i);
        let runs = e.2.clone();
        self.entries.push(e);
        Some(runs)
    }

    fn insert(&mut self, node: NodeId, stream: &str, runs: Arc<Vec<Run>>) {
        self.entries
            .retain(|(n, s, _)| !(*n == node && s == stream));
        let held =
            |e: &[(NodeId, String, Arc<Vec<Run>>)]| e.iter().map(|x| x.2.len()).sum::<usize>();
        while !self.entries.is_empty()
            && (self.entries.len() >= Self::MAX_ENTRIES
                || held(&self.entries).saturating_add(runs.len()) > runs::MAX_RUNS)
        {
            self.entries.remove(0);
        }
        self.entries.push((node, stream.to_owned(), runs));
    }
}

/// Raw fields of a non-resident attribute header (not exposed by `ntfs`).
#[derive(Debug, Clone, Copy)]
struct NonResHeader {
    /// Valid data length, clamped to the data size.
    init: u64,
    /// log2 of the compression unit in clusters (0 = not compressed).
    compression_unit: u8,
}

impl NtfsFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        guard("open", 0, || Self::open_inner(dev))
    }

    /// How many times a data run list was decoded from the MFT (a
    /// diagnostic for tests: chunked reads of one stream must reuse it).
    #[doc(hidden)]
    pub fn runs_decoded(&self) -> u64 {
        self.runs_decoded.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn open_inner(dev: DeviceRef) -> Result<Self> {
        let dev: DeviceRef = Arc::new(CachedDevice::new(dev, 4096, 8192));
        let mut io = DevIo {
            dev: dev.as_ref(),
            pos: 0,
        };
        let mut ntfs = Ntfs::new(&mut io).map_err(nterr)?;
        ntfs.read_upcase_table(&mut io).map_err(nterr)?;
        let upcase = read_upcase(&ntfs, &mut io)?;
        let mut warnings = Vec::new();
        let mut version = String::new();
        match ntfs.volume_info(&mut io) {
            Ok(vi) => {
                version = format!("{}.{}", vi.major_version(), vi.minor_version());
                if vi
                    .flags()
                    .contains(ntfs::structured_values::NtfsVolumeFlags::IS_DIRTY)
                {
                    warnings.push(
                        "volume is marked dirty: $LogFile is NOT replayed (read-only); recent changes may be missing or inconsistent"
                            .into(),
                    );
                }
            }
            Err(e) => warnings.push(format!("cannot read $Volume information: {e}")),
        }
        let label = match ntfs.volume_name(&mut io) {
            Some(Ok(n)) => Some(String::from_utf8_lossy(&wtf8(n.name().u16_iter())).into_owned()),
            _ => None,
        };
        if dev.size() < ntfs.size() {
            warnings.push(format!(
                "device smaller than the volume ({} < {}): truncated image?",
                dev.size(),
                ntfs.size()
            ));
        }
        Ok(Self {
            serial: ntfs.serial_number(),
            record_size: u64::from(ntfs.file_record_size()),
            label: label.filter(|l| !l.is_empty()),
            ntfs,
            dev,
            warnings,
            version,
            upcase,
            runs_decoded: Default::default(),
            runs_cache: Default::default(),
        })
    }

    fn io(&self) -> DevIo<'_> {
        DevIo {
            dev: self.dev.as_ref(),
            pos: 0,
        }
    }

    fn file<'n>(&'n self, io: &mut DevIo<'_>, node: NodeId) -> Result<NtfsFile<'n>> {
        let f = self.ntfs.file(io, node).map_err(nterr)?;
        if !f.flags().contains(ntfs::NtfsFileFlags::IN_USE) {
            return Err(FsError::NotFound(format!(
                "ntfs: file record {node} is not in use"
            )));
        }
        Ok(f)
    }

    fn reparse(&self, io: &mut DevIo<'_>, f: &NtfsFile<'_>) -> Result<Reparse> {
        let mut it = f.attributes();
        while let Some(item) = it.next(io) {
            let item = item.map_err(nterr)?;
            let a = item.to_attribute().map_err(nterr)?;
            if a.ty().ok() != Some(NtfsAttributeType::ReparsePoint) {
                continue;
            }
            let len = a.value_length();
            if !(8..=16 * 1024).contains(&len) {
                return Err(FsError::corrupt("ntfs: invalid reparse point size"));
            }
            let mut v = a.value(io).map_err(nterr)?;
            let mut buf = vec![0u8; len as usize];
            read_full(&mut v, io, &mut buf)?;
            return Ok(parse_reparse(&buf));
        }
        Ok(Reparse::None)
    }

    fn interix(&self, node: NodeId, attrs: u32, data_len: u64) -> Result<Option<Interix>> {
        if attrs & ATTR_SYSTEM == 0 || attrs & ATTR_REPARSE != 0 {
            return Ok(None);
        }
        match data_len {
            0 => return Ok(Some(Interix::Special(FileType::Fifo, None))),
            1 => return Ok(Some(Interix::Special(FileType::Socket, None))),
            n if !(8..=INTERIX_MAX).contains(&n) => return Ok(None),
            _ => {}
        }
        let mut b = vec![0u8; data_len as usize];
        let n = self.stream_read(node, "", 0, &mut b)?;
        b.truncate(n);
        Ok(match &b[..8] {
            b"IntxLNK\x01" if b.len().is_multiple_of(2) && b.len() > 8 => {
                Some(Interix::Link(wtf8(
                    b[8..]
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]])),
                )))
            }
            m @ (b"IntxCHR\0" | b"IntxBLK\0") if b.len() == 24 => {
                let major = u64::from_le_bytes(b[8..16].try_into().expect("8"));
                let minor = u64::from_le_bytes(b[16..24].try_into().expect("8"));
                let ft = if m == b"IntxCHR\0" {
                    FileType::CharDevice
                } else {
                    FileType::BlockDevice
                };
                // Linux dev_t encoding (glibc makedev).
                let rdev = (minor & 0xff)
                    | ((major & 0xfff) << 8)
                    | ((minor & !0xff) << 12)
                    | ((major & !0xfff) << 32);
                Some(Interix::Special(ft, Some(rdev)))
            }
            _ => None,
        })
    }

    /// Raw header fields of a non-resident attribute (valid data length,
    /// compression unit), read from the MFT record with fixups applied.
    /// Fails closed: if they cannot be determined, nothing is read.
    fn nonres_header(
        &self,
        f: &NtfsFile<'_>,
        a: &ntfs::NtfsAttribute<'_, '_>,
        len: u64,
    ) -> Result<NonResHeader> {
        let pos = u16_units(&a.position());
        let fpos = u16_units(&f.position());
        let rs = self.record_size;
        let start = if pos >= fpos && pos < fpos.saturating_add(rs) {
            fpos
        } else {
            pos - pos % rs.max(1)
        };
        let fail = || {
            FsError::Unsupported(format!("ntfs: cannot determine the valid data length of the attribute at {pos:#x}; refusing to read possibly stale bytes"))
        };
        if start == 0 || !(512..=65536).contains(&rs) {
            return Err(fail());
        }
        let mut rec = vec![0u8; rs as usize];
        self.dev.read_at(start, &mut rec)?;
        if &rec[0..4] != b"FILE" {
            return Err(fail());
        }
        let usa_off = usize::from(u16::from_le_bytes([rec[4], rec[5]]));
        let usa_cnt = usize::from(u16::from_le_bytes([rec[6], rec[7]]));
        if usa_cnt == 0 || usa_off + 2 * usa_cnt > rec.len() || (usa_cnt - 1) * 512 > rec.len() {
            return Err(FsError::corrupt("ntfs: bad update sequence array"));
        }
        let usn = [rec[usa_off], rec[usa_off + 1]];
        for i in 1..usa_cnt {
            let end = i * 512 - 2;
            if rec[end..end + 2] != usn {
                return Err(FsError::corrupt(
                    "ntfs: MFT record fixup mismatch (torn write?)",
                ));
            }
            rec[end] = rec[usa_off + 2 * i];
            rec[end + 1] = rec[usa_off + 2 * i + 1];
        }
        let off = (pos - start) as usize;
        if off + 0x40 > rec.len() || rec[off + 8] != 1 {
            return Err(fail());
        }
        let le64 = |o: usize| u64::from_le_bytes(rec[o..o + 8].try_into().expect("8 bytes"));
        let data_size = le64(off + 0x30);
        let init = le64(off + 0x38);
        if data_size != len {
            return Err(fail());
        }
        let flags = u16::from_le_bytes([rec[off + 0x0C], rec[off + 0x0D]]);
        if flags & 0x00FE != 0 {
            return Err(FsError::Unsupported(format!(
                "ntfs: unknown compression method (attribute flags {flags:#06x})"
            )));
        }
        Ok(NonResHeader {
            init: init.min(data_size),
            compression_unit: rec[off + 0x22],
        })
    }

    /// Decoded data runs of a non-resident attribute, following attribute
    /// list extents. Empty for a resident attribute.
    fn collect_runs(
        &self,
        io: &mut DevIo<'_>,
        f: &NtfsFile<'_>,
        a: &ntfs::NtfsAttribute<'_, '_>,
    ) -> Result<Vec<Run>> {
        self.runs_decoded
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cs = u64::from(self.ntfs.cluster_size());
        let mut b = RunsBuilder::default();
        let push_all = |b: &mut RunsBuilder,
                        v: &ntfs::attribute_value::NtfsNonResidentAttributeValue<'_, '_>|
         -> Result<()> {
            for r in v.data_runs() {
                let r = r.map_err(nterr)?;
                let lcn = r.data_position().value().map(|p| p.get() / cs);
                b.push(r.allocated_size() / cs, lcn)
                    .map_err(|e| FsError::corrupt(format!("ntfs: {e}")))?;
            }
            Ok(())
        };
        match a.value(io).map_err(nterr)? {
            NtfsAttributeValue::Resident(_) => return Ok(Vec::new()),
            NtfsAttributeValue::NonResident(v) => push_all(&mut b, &v)?,
            NtfsAttributeValue::AttributeListNonResident(_) => {
                let name: Vec<u16> = a.name().map_err(nterr)?.u16_iter().collect();
                let mut list = None;
                for x in f.attributes_raw() {
                    let x = x.map_err(nterr)?;
                    if x.ty().ok() == Some(NtfsAttributeType::AttributeList) {
                        list = Some(
                            x.structured_value::<_, NtfsAttributeList>(io)
                                .map_err(nterr)?,
                        );
                        break;
                    }
                }
                let list =
                    list.ok_or_else(|| FsError::corrupt("ntfs: attribute list not found"))?;
                let mut entries = list.entries();
                let mut n = 0usize;
                while let Some(e) = entries.next(io) {
                    n += 1;
                    if n > 1_000_000 {
                        return Err(FsError::corrupt("ntfs: attribute list too long"));
                    }
                    let e = e.map_err(nterr)?;
                    if e.ty().ok() != Some(NtfsAttributeType::Data)
                        || !e.name().u16_iter().eq(name.iter().copied())
                    {
                        continue;
                    }
                    let ef = e.to_file(&self.ntfs, io).map_err(nterr)?;
                    let ea = e.to_attribute(&ef).map_err(nterr)?;
                    if ea.is_resident() {
                        return Err(FsError::corrupt(
                            "ntfs: resident extent of a non-resident attribute",
                        ));
                    }
                    b.start_extent(e.lowest_vcn().value())
                        .map_err(|e| FsError::corrupt(format!("ntfs: {e}")))?;
                    match ea.value(io).map_err(nterr)? {
                        NtfsAttributeValue::NonResident(v) => push_all(&mut b, &v)?,
                        _ => return Err(FsError::corrupt("ntfs: unexpected attribute extent")),
                    }
                }
            }
        }
        Ok(b.finish())
    }

    /// [`Self::collect_runs`] through the per-(record, stream) cache.
    fn cached_runs(
        &self,
        io: &mut DevIo<'_>,
        node: NodeId,
        stream: &str,
        f: &NtfsFile<'_>,
        a: &ntfs::NtfsAttribute<'_, '_>,
    ) -> Result<Arc<Vec<Run>>> {
        let lock = || self.runs_cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = lock().get(node, stream) {
            return Ok(r);
        }
        let runs = Arc::new(self.collect_runs(io, f, a)?);
        lock().insert(node, stream, runs.clone());
        Ok(runs)
    }

    /// Compression unit size in clusters for a compressed attribute, or an
    /// `unsupported` error for layouts Windows / ntfs-3g never produce.
    fn unit_clusters(&self, hdr: &NonResHeader) -> Result<u64> {
        let cs = u64::from(self.ntfs.cluster_size());
        if hdr.compression_unit != COMPRESSION_UNIT_LOG2 || cs > MAX_COMPRESSED_CLUSTER {
            return Err(FsError::Unsupported(format!(
                "ntfs: compressed stream with compression unit 2^{} clusters of {cs} bytes (only 16 clusters of at most 4 KiB exist)",
                hdr.compression_unit
            )));
        }
        Ok(1 << COMPRESSION_UNIT_LOG2)
    }

    /// Read `buf.len()` bytes at `offset` of a compressed (LZNT1) stream.
    /// The range must lie below the valid data length.
    fn read_compressed(&self, runs: &[Run], unit: u64, offset: u64, buf: &mut [u8]) -> Result<()> {
        let cs = u64::from(self.ntfs.cluster_size());
        let ub = unit * cs;
        let mut out = vec![0u8; ub as usize];
        let mut raw: Vec<u8> = Vec::new();
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let u = pos / ub;
            let pieces = runs::map_range(runs, u * unit, unit).ok_or_else(|| {
                FsError::corrupt(format!(
                    "ntfs: compression unit {u} is not covered by the data runs"
                ))
            })?;
            let layout =
                runs::unit_layout(&pieces).map_err(|e| FsError::corrupt(format!("ntfs: {e}")))?;
            match layout {
                UnitLayout::Sparse => out.fill(0),
                UnitLayout::Stored(alloc) => self.read_clusters(&alloc, &mut out)?,
                UnitLayout::Compressed(alloc) => {
                    let n: u64 = alloc.iter().map(|p| p.1).sum();
                    raw.resize((n * cs) as usize, 0);
                    self.read_clusters(&alloc, &mut raw)?;
                    lznt1::decompress(&raw, &mut out).map_err(|e| {
                        FsError::corrupt(format!("ntfs: compression unit {u}: {e}"))
                    })?;
                }
            }
            let within = (pos - u * ub) as usize;
            let k = (out.len() - within).min(buf.len() - done);
            buf[done..done + k].copy_from_slice(&out[within..within + k]);
            done += k;
        }
        Ok(())
    }

    /// Read the clusters `(lcn, count)` back to back into `out`.
    fn read_clusters(&self, pieces: &[(u64, u64)], out: &mut [u8]) -> Result<()> {
        let cs = u64::from(self.ntfs.cluster_size());
        let mut at = 0usize;
        for &(lcn, n) in pieces {
            let len = (n * cs) as usize;
            let dst = out
                .get_mut(at..at + len)
                .ok_or_else(|| FsError::corrupt("ntfs: compression unit layout overflow"))?;
            let off = lcn
                .checked_mul(cs)
                .ok_or_else(|| FsError::corrupt("ntfs: cluster number out of range"))?;
            self.dev.read_at(off, dst)?;
            at += len;
        }
        Ok(())
    }

    fn stream_read(
        &self,
        node: NodeId,
        stream: &str,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize> {
        let mut io = self.io();
        let f = self.file(&mut io, node)?;
        if f.is_directory() && stream.is_empty() {
            return Err(FsError::IsADirectory(format!("ntfs record {node}")));
        }
        if stream.is_empty() {
            if let Reparse::Other(tag) = self.reparse(&mut io, &f)? {
                return Err(FsError::Unsupported(format!(
                    "ntfs: reparse point tag {tag:#010x} (e.g. dedup / cloud placeholder): $DATA is not the file content"
                )));
            }
        }
        let Some(item) = f.data(&mut io, stream) else {
            return Ok(0);
        };
        let item = item.map_err(nterr)?;
        let a = item.to_attribute().map_err(nterr)?;
        check_stream_flags(a.flags())?;
        let len = a.value_length();
        if offset >= len || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(len - offset) as usize;
        // Resident values are never compressed (the flag may still be set).
        let hdr = if a.is_resident() {
            None
        } else {
            Some(self.nonres_header(&f, &a, len)?)
        };
        let valid = hdr.map(|h| h.init).unwrap_or(len);
        let from_disk = if offset >= valid {
            0
        } else {
            (valid - offset).min(want as u64) as usize
        };
        if from_disk > 0 {
            match hdr {
                Some(h) if a.flags().contains(NtfsAttributeFlags::COMPRESSED) => {
                    let unit = self.unit_clusters(&h)?;
                    let runs = self.cached_runs(&mut io, node, stream, &f, &a)?;
                    self.read_compressed(&runs, unit, offset, &mut buf[..from_disk])?;
                }
                _ => {
                    let mut v = a.value(&mut io).map_err(nterr)?;
                    v.seek(&mut io, SeekFrom::Start(offset)).map_err(nterr)?;
                    read_full(&mut v, &mut io, &mut buf[..from_disk])?;
                }
            }
        }
        buf[from_disk..want].fill(0);
        Ok(want)
    }
}

fn f_is_dir_guard(attrs: u32) -> bool {
    attrs & 0x10 != 0 || attrs & 0x1000_0000 != 0
}

fn check_stream_flags(fl: NtfsAttributeFlags) -> Result<()> {
    if fl.contains(NtfsAttributeFlags::ENCRYPTED) {
        return Err(FsError::Unsupported("ntfs: EFS-encrypted stream".into()));
    }
    Ok(())
}

fn read_full(
    v: &mut ntfs::attribute_value::NtfsAttributeValue<'_, '_>,
    io: &mut DevIo<'_>,
    buf: &mut [u8],
) -> Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = v.read(io, &mut buf[done..]).map_err(nterr)?;
        if n == 0 {
            return Err(FsError::corrupt(
                "ntfs: attribute value shorter than its declared length",
            ));
        }
        done += n;
    }
    Ok(())
}

fn parse_reparse(b: &[u8]) -> Reparse {
    let le16 = |o: usize| {
        b.get(o..o + 2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
    };
    let tag = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let utf16_at = |base: usize, off: usize, len: usize| -> Option<Vec<u8>> {
        let s = b.get(base + off..base + off + len)?;
        Some(wtf8(
            s.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])),
        ))
    };
    let link = match tag {
        TAG_SYMLINK | TAG_MOUNT_POINT => (|| {
            let (so, sl, po, pl) = (le16(8)?, le16(10)?, le16(12)?, le16(14)?);
            let (base, relative) = if tag == TAG_SYMLINK {
                (20, b.get(16..20).map(|f| f[0] & 1 == 1).unwrap_or(false))
            } else {
                (16, false)
            };
            let mut t = if pl > 0 {
                utf16_at(base, po, pl)?
            } else {
                utf16_at(base, so, sl)?
            };
            if relative {
                for c in &mut t {
                    if *c == b'\\' {
                        *c = b'/';
                    }
                }
            }
            Some(t)
        })(),
        TAG_LX_SYMLINK => b.get(12..).map(|s| s.to_vec()),
        _ => return Reparse::Other(tag),
    };
    match link {
        Some(t) if !t.is_empty() => Reparse::Link(t),
        _ => Reparse::Other(tag),
    }
}

pub fn ntfs_capabilities() -> Capabilities {
    Capabilities {
        filesystem: "ntfs".into(),
        backend: "fsbridge-ntfs (pure Rust, `ntfs` crate)".into(),
        detection: Support::Full,
        metadata: Support::partial("timestamps (100 ns) and Windows attributes; no POSIX mode/owner, no ACL (security descriptors not translated)"),
        directory_listing: Support::Full,
        file_reading: Support::partial("EFS-encrypted files and reparse points whose $DATA is not the content (dedup, cloud placeholders, WOF/CompactOS compression) are refused"),
        random_access: Support::Full,
        symlinks: Support::partial("symlink, junction and WSL reparse points; absolute Windows targets are returned verbatim"),
        hard_links: Support::Full,
        extended_attributes: Support::partial("named data streams exposed as user.* (ntfs-3g mapping); $EA not read"),
        acl: Support::No,
        sparse_files: Support::Full,
        compression: Support::partial("LZNT1 (compressed attribute, 16-cluster units, clusters up to 4 KiB) is decompressed; WOF/CompactOS (XPRESS/LZX) files are refused"),
        encryption: Support::No,
        write: Support::No,
        posix_mode: false,
        ownership: false,
        mtime: true,
        atime: true,
        btime: true,
        timestamp_granularity_ns: 100,
        dos_attributes: true,
        max_file_size: None,
        names: NameRules { case: CaseSensitivity::InsensitivePreserving, encoding: NameEncoding::Utf16, ..NameRules::windows() },
        notes: vec![
            "$LogFile is never replayed; a dirty volume is reported".into(),
            "valid data length is honoured (bytes past it read as zeros)".into(),
            "MFT metafiles ($MFT, $Extend, ...) are hidden".into(),
            "path lookup is case-insensitive ($UpCase of the volume, exact match preferred); DOS 8.3 aliases are not resolved".into(),
        ],
    }
}

impl NtfsFs {
    fn metadata_impl(&self, node: NodeId) -> Result<Metadata> {
        let mut io = self.io();
        let f = self.file(&mut io, node)?;
        let mut si: Option<NtfsStandardInformation> = None;
        let mut names = 0u32;
        let mut data_len = 0u64;
        let mut it = f.attributes();
        while let Some(item) = it.next(&mut io) {
            let item = item.map_err(nterr)?;
            let a = item.to_attribute().map_err(nterr)?;
            match a.ty() {
                Ok(NtfsAttributeType::StandardInformation) => {
                    si = Some(a.resident_structured_value().map_err(nterr)?)
                }
                Ok(NtfsAttributeType::FileName) => {
                    let n: NtfsFileName = a.structured_value(&mut io).map_err(nterr)?;
                    if n.namespace() != NtfsFileNamespace::Dos {
                        names += 1;
                    }
                }
                Ok(NtfsAttributeType::Data) if a.name_length() == 0 && !f.is_directory() => {
                    data_len = a.value_length();
                }
                _ => {}
            }
        }
        let attrs = si.as_ref().map(|s| s.file_attributes().bits()).unwrap_or(0);
        let reparse = if attrs & ATTR_REPARSE != 0 {
            self.reparse(&mut io, &f)?
        } else {
            Reparse::None
        };
        let is_dir = f.is_directory();
        drop(f);
        let interix = if is_dir {
            None
        } else {
            self.interix(node, attrs, data_len)?
        };
        let mut rdev = None;
        let (ft, size) = match (&reparse, &interix) {
            (Reparse::Link(t), _) | (_, Some(Interix::Link(t))) => {
                (FileType::Symlink, t.len() as u64)
            }
            _ if is_dir => (FileType::Directory, 0),
            (_, Some(Interix::Special(ft, r))) => {
                rdev = *r;
                (*ft, 0)
            }
            _ => (FileType::Regular, data_len),
        };
        let mut md = Metadata::new(ft, size);
        md.rdev = rdev;
        if let Some(s) = &si {
            md.mtime = nt_time(s.modification_time());
            md.atime = nt_time(s.access_time());
            md.ctime = nt_time(s.mft_record_modification_time());
            md.btime = nt_time(s.creation_time());
        }
        md.dos_attributes = Some(attrs);
        md.nlink = Some(names.max(1));
        md.file_id = Some(node);
        Ok(md)
    }
    fn read_dir_impl(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        self.scan_dir(node, |e, _| {
            out.push(e);
            false
        })?;
        Ok(out)
    }
    /// Allocated ranges of the unnamed `$DATA` stream: sparse runs, fully
    /// sparse compression units and bytes past the valid data length are
    /// holes. `None` (treat as fully allocated) when there is nothing to
    /// skip or the stream is read some other way (resident, encrypted,
    /// reparse point: reading reports the real problem).
    fn data_ranges_impl(&self, node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        let mut io = self.io();
        let f = self.file(&mut io, node)?;
        if f.is_directory() || matches!(self.reparse(&mut io, &f)?, Reparse::Other(_)) {
            return Ok(None);
        }
        let Some(item) = f.data(&mut io, "") else {
            return Ok(None);
        };
        let item = item.map_err(nterr)?;
        let a = item.to_attribute().map_err(nterr)?;
        if a.is_resident() || check_stream_flags(a.flags()).is_err() {
            return Ok(None);
        }
        let len = a.value_length();
        let hdr = self.nonres_header(&f, &a, len)?;
        let runs = self.cached_runs(&mut io, node, "", &f, &a)?;
        let cs = u64::from(self.ntfs.cluster_size());
        let compressed = a.flags().contains(NtfsAttributeFlags::COMPRESSED);
        let unit = if compressed {
            self.unit_clusters(&hdr)?
        } else {
            1
        };
        // Every byte outside the returned ranges is written as a hole
        // without being read, so the runs must map all the valid data.
        runs::check_coverage(&runs, cs, unit, hdr.init)
            .map_err(|e| FsError::corrupt(format!("ntfs: record {node}: {e}")))?;
        Ok(Some(if compressed {
            runs::compressed_ranges(&runs, cs, unit, hdr.init)
        } else {
            runs::allocated_ranges(&runs, cs, hdr.init)
        }))
    }

    /// Calls `visit(entry, name units)` for every listed entry of a
    /// directory (the same set as `read_dir`) until it returns `true`.
    fn scan_dir(
        &self,
        node: NodeId,
        mut visit: impl FnMut(DirEntry, &[u16]) -> bool,
    ) -> Result<()> {
        let mut io = self.io();
        let f = self.file(&mut io, node)?;
        if !f.is_directory() {
            return Err(FsError::NotADirectory(format!("ntfs record {node}")));
        }
        let index = f.directory_index(&mut io).map_err(nterr)?;
        let mut it = index.entries();
        let mut guard = 0usize;
        let mut units = Vec::new();
        while let Some(e) = it.next(&mut io) {
            guard += 1;
            if guard > MAX_DIR_ENTRIES {
                return Err(FsError::corrupt(
                    "ntfs: directory index too large or looping",
                ));
            }
            let e = e.map_err(nterr)?;
            let Some(key) = e.key() else { continue };
            let key = key.map_err(nterr)?;
            if key.namespace() == NtfsFileNamespace::Dos {
                continue;
            }
            let rec = e.file_reference().file_record_number();
            if rec == node || rec < FIRST_USER_RECORD {
                continue; // "." and MFT metafiles
            }
            units.clear();
            units.extend(key.name().u16_iter());
            let Some(name) = FsName::new(wtf8(units.iter().copied())) else {
                continue;
            };
            let attrs = key.file_attributes().bits();
            let file_type = if attrs & ATTR_REPARSE != 0 {
                None
            } else if key.is_directory() {
                Some(FileType::Directory)
            } else {
                Some(FileType::Regular)
            };
            let ent = DirEntry {
                name,
                node: rec,
                file_type,
            };
            if visit(ent, &units) {
                break;
            }
        }
        Ok(())
    }

    /// Case-insensitive lookup with the volume's `$UpCase` table, as Windows
    /// does for Win32 names: an exact match wins, otherwise the first entry
    /// equal after upcasing. DOS 8.3 aliases are not matched (they are not
    /// listed by `read_dir` either).
    fn lookup_impl(&self, dir: NodeId, name: &FsName) -> Result<Option<DirEntry>> {
        let Some(target) = wtf8_to_utf16(name.as_bytes()) else {
            return Ok(None);
        };
        let up = |u: u16| self.upcase[usize::from(u)];
        let target_up: Vec<u16> = target.iter().map(|&u| up(u)).collect();
        let mut exact = None;
        let mut folded = None;
        self.scan_dir(dir, |ent, units| {
            if units == target.as_slice() {
                exact = Some(ent);
                return true;
            }
            if folded.is_none()
                && units.len() == target_up.len()
                && units.iter().map(|&u| up(u)).eq(target_up.iter().copied())
            {
                folded = Some(ent);
            }
            false
        })?;
        Ok(exact.or(folded))
    }

    fn read_at_impl(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.stream_read(node, "", offset, buf)
    }
    fn read_link_impl(&self, node: NodeId) -> Result<Vec<u8>> {
        let mut io = self.io();
        let f = self.file(&mut io, node)?;
        if let Reparse::Link(t) = self.reparse(&mut io, &f)? {
            return Ok(t);
        }
        let attrs = f.info().map_err(nterr)?.file_attributes().bits();
        let data_len = match f.data(&mut io, "") {
            Some(item) => item
                .map_err(nterr)?
                .to_attribute()
                .map_err(nterr)?
                .value_length(),
            None => 0,
        };
        drop(f);
        if !f_is_dir_guard(attrs) {
            if let Some(Interix::Link(t)) = self.interix(node, attrs, data_len)? {
                return Ok(t);
            }
        }
        Err(FsError::NotASymlink(format!("ntfs record {node}")))
    }
    fn xattrs_impl(&self, node: NodeId) -> Result<Vec<Xattr>> {
        let mut io = self.io();
        let f = self.file(&mut io, node)?;
        let mut streams = Vec::new();
        let mut it = f.attributes();
        while let Some(item) = it.next(&mut io) {
            let item = item.map_err(nterr)?;
            let a = item.to_attribute().map_err(nterr)?;
            if a.ty().ok() == Some(NtfsAttributeType::Data) && a.name_length() > 0 {
                let name = a.name().map_err(nterr)?;
                let name = String::from_utf8_lossy(&wtf8(name.u16_iter())).into_owned();
                if a.value_length() > MAX_XATTR {
                    return Err(FsError::Unsupported(format!(
                        "ntfs: named stream {name:?} is {} bytes, too large to map to an xattr",
                        a.value_length()
                    )));
                }
                streams.push((name, a.value_length()));
            }
        }
        drop(f);
        let mut out = Vec::new();
        for (name, len) in streams {
            let mut v = vec![0u8; len as usize];
            let n = self.stream_read(node, &name, 0, &mut v)?;
            v.truncate(n);
            out.push(Xattr {
                name: format!("user.{name}"),
                value: v,
            });
        }
        Ok(out)
    }
}

/// Runs `f`, turning a panic inside the third-party `ntfs` parser into a
/// `corrupt` error. `ntfs` 0.4 indexes slices with on-disk values in a few
/// places (found by scripts/fuzz: index_entry.rs:205, record.rs:104), so a
/// hostile image could otherwise abort a whole transfer. Requires
/// `panic = "unwind"` (the default; FSBridge never sets abort).
fn guard<T>(what: &str, node: NodeId, f: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            Err(FsError::corrupt(format!("ntfs: parser panic during {what} of record {node} (hostile or corrupt structure): {msg}")))
        }
    }
}

impl FilesystemReader for NtfsFs {
    fn info(&self) -> VolumeInfo {
        VolumeInfo {
            filesystem: "ntfs".into(),
            label: self.label.clone(),
            uuid: Some(format!("{:016X}", self.serial)),
            block_size: self.ntfs.cluster_size(),
            total_bytes: Some(self.ntfs.size()),
            free_bytes: None,
            total_inodes: None,
            free_inodes: None,
            features: vec![
                format!("version={}", self.version),
                format!("record_size={}", self.record_size),
            ],
            warnings: self.warnings.clone(),
        }
    }
    fn capabilities(&self) -> Capabilities {
        ntfs_capabilities()
    }
    fn root(&self) -> NodeId {
        ROOT_RECORD
    }
    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        guard("metadata", node, || self.metadata_impl(node))
    }
    fn read_dir(&self, node: NodeId) -> Result<Vec<DirEntry>> {
        guard("read_dir", node, || self.read_dir_impl(node))
    }
    fn read_at(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize> {
        guard("read", node, || self.read_at_impl(node, offset, buf))
    }
    fn read_link(&self, node: NodeId) -> Result<Vec<u8>> {
        guard("read_link", node, || self.read_link_impl(node))
    }
    fn xattrs(&self, node: NodeId) -> Result<Vec<Xattr>> {
        guard("xattrs", node, || self.xattrs_impl(node))
    }
    fn data_ranges(&self, node: NodeId) -> Result<Option<Vec<(u64, u64)>>> {
        guard("data_ranges", node, || self.data_ranges_impl(node))
    }
    fn lookup_in(&self, dir: NodeId, name: &FsName) -> Result<Option<DirEntry>> {
        guard("lookup", dir, || self.lookup_impl(dir, name))
    }
}

/// Reads `$UpCase` (65536 UTF-16 code units). The `ntfs` crate keeps its
/// copy private, so we read our own.
fn read_upcase(ntfs: &Ntfs, io: &mut DevIo<'_>) -> Result<Vec<u16>> {
    let f = ntfs.file(io, UPCASE_RECORD).map_err(nterr)?;
    let item = f
        .data(io, "")
        .ok_or_else(|| FsError::corrupt("ntfs: $UpCase has no data"))?
        .map_err(nterr)?;
    let a = item.to_attribute().map_err(nterr)?;
    if a.value_length() != UPCASE_LEN {
        return Err(FsError::corrupt("ntfs: $UpCase has the wrong size"));
    }
    let mut v = a.value(io).map_err(nterr)?;
    let mut raw = vec![0u8; UPCASE_LEN as usize];
    read_full(&mut v, io, &mut raw)?;
    Ok(raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect())
}

/// Inverse of [`wtf8`]: generalized UTF-8 (surrogate code points allowed as
/// 3-byte sequences) to UTF-16 code units. `None` for anything `wtf8` never
/// produces (invalid UTF-8, overlong forms, an encoded surrogate pair), so
/// that distinct byte names never designate the same NTFS name.
fn wtf8_to_utf16(b: &[u8]) -> Option<Vec<u16>> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let mut prev_lead = false;
    while i < b.len() {
        let c0 = u32::from(b[i]);
        let (cp, n) = if c0 < 0x80 {
            (c0, 1)
        } else {
            let n = match c0 {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => return None,
            };
            let s = b.get(i + 1..i + n)?;
            let mut cp = c0 & (0x7F >> n);
            for &c in s {
                if c & 0xC0 != 0x80 {
                    return None;
                }
                cp = (cp << 6) | u32::from(c & 0x3F);
            }
            let min = [0, 0, 0x80, 0x800, 0x1_0000][n];
            if cp < min || cp > 0x10_FFFF {
                return None;
            }
            (cp, n)
        };
        i += n;
        let is_trail = (0xDC00..=0xDFFF).contains(&cp);
        if prev_lead && is_trail {
            return None;
        }
        prev_lead = (0xD800..=0xDBFF).contains(&cp);
        if cp >= 0x1_0000 {
            let v = cp - 0x1_0000;
            out.push(0xD800 | (v >> 10) as u16);
            out.push(0xDC00 | (v & 0x3FF) as u16);
        } else {
            out.push(cp as u16);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsbridge_block::MemDevice;
    use proptest::prelude::*;

    #[test]
    fn wtf8_inverse() {
        for s in ["", "a", "Ärger", "σίσυφος", "emoji_🚀", "\u{FFFF}"] {
            let u: Vec<u16> = s.encode_utf16().collect();
            assert_eq!(wtf8(u.iter().copied()), s.as_bytes());
            assert_eq!(wtf8_to_utf16(s.as_bytes()).unwrap(), u);
        }
        // Unpaired surrogates round-trip.
        let u = vec![0x61, 0xD800, 0x62, 0xDFFF];
        assert_eq!(wtf8_to_utf16(&wtf8(u.iter().copied())).unwrap(), u);
        // Not produced by wtf8(): rejected.
        for bad in [
            &b"\xC0\x80"[..],            // overlong NUL
            b"\xE0\x80\x80",             // overlong
            b"\xED\xA0\xBD\xED\xB8\x80", // encoded surrogate pair (CESU-8)
            b"\xF8\x88\x80\x80\x80",
            b"\xE2\x82",
            b"\x80",
        ] {
            assert_eq!(wtf8_to_utf16(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn runs_cache_is_bounded() {
        let run = |n: usize| {
            Arc::new(vec![
                Run {
                    vcn: 0,
                    len: 1,
                    lcn: None
                };
                n
            ])
        };
        let mut c = RunsCache::default();
        for i in 0..20 {
            c.insert(i, "", run(1));
        }
        assert_eq!(c.entries.len(), RunsCache::MAX_ENTRIES);
        assert!(c.get(19, "").is_some() && c.get(0, "").is_none());
        assert!(c.get(19, "ads").is_none());
        // Most recently used survives; total runs never exceed MAX_RUNS.
        c.get(12, "").unwrap();
        c.insert(100, "", run(runs::MAX_RUNS));
        assert_eq!(c.entries.len(), 1);
        c.insert(101, "", run(1));
        assert_eq!(c.entries.len(), 1);
        assert!(c.get(101, "").is_some() && c.get(100, "").is_none());
        // Re-inserting a key replaces it.
        c.insert(101, "", run(3));
        assert_eq!(c.entries.len(), 1);
        assert_eq!(c.get(101, "").unwrap().len(), 3);
    }

    proptest! {
        #[test]
        fn wtf8_round_trip(u in proptest::collection::vec(any::<u16>(), 0..64)) {
            let b = wtf8(u.iter().copied());
            prop_assert_eq!(wtf8_to_utf16(&b), Some(u));
        }

        #[test]
        fn wtf8_decode_garbage(b in proptest::collection::vec(any::<u8>(), 0..64)) {
            if let Some(u) = wtf8_to_utf16(&b) {
                prop_assert_eq!(wtf8(u.iter().copied()), b);
            }
        }

        /// Garbage (with a plausible NTFS boot sector) never panics.
        #[test]
        fn open_garbage(mut img in proptest::collection::vec(any::<u8>(), 64 * 1024..=64 * 1024),
                        spc in prop_oneof![Just(1u8), Just(8u8)], mft in 1u64..16) {
            img[3..11].copy_from_slice(b"NTFS    ");
            img[11..13].copy_from_slice(&512u16.to_le_bytes());
            img[13] = spc;
            img[0x28..0x30].copy_from_slice(&127u64.to_le_bytes());
            img[0x30..0x38].copy_from_slice(&mft.to_le_bytes());
            img[0x40] = 0xF6; // 1024-byte records
            img[0x44] = 1;
            img[510] = 0x55;
            img[511] = 0xAA;
            let dev: DeviceRef = Arc::new(MemDevice::new(img));
            if let Ok(fs) = NtfsFs::open(dev) {
                let root = fs.root();
                if let Ok(ents) = fs.read_dir(root) {
                    for e in ents.into_iter().take(100) {
                        let _ = fs.metadata(e.node);
                        let _ = fs.data_ranges(e.node);
                        let mut b = [0u8; 4096];
                        let _ = fs.read_at(e.node, 0, &mut b);
                        let _ = fs.lookup_in(root, &e.name);
                    }
                }
            }
        }
    }
}
