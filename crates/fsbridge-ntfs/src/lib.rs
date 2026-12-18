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
//! * Compressed (LZNT1) and EFS-encrypted streams are refused (`unsupported`),
//!   as are reparse points other than symlinks / junctions / WSL symlinks
//!   (dedup, cloud placeholders...) whose `$DATA` is not the file content.
//! * Names are UTF-16 and may contain unpaired surrogates: they are encoded
//!   as WTF-8 so distinct names never collapse into one.
//! * Named data streams (ADS) are exposed as `user.<stream>` extended
//!   attributes, the same mapping as ntfs-3g's default `streams_interface=xattr`.
//!
//! The volume journal (`$LogFile`) is never replayed; a dirty volume is
//! reported as a warning.

#![forbid(unsafe_code)]

use fsbridge_block::{BlockDevice, CachedDevice, DeviceRef};
use fsbridge_core::{
    caps::{NameEncoding, NameRules},
    Capabilities, CaseSensitivity, DirEntry, FileType, FilesystemReader, FsError, FsName, Metadata,
    NodeId, Result, Support, Timestamp, VolumeInfo, Xattr,
};
use ntfs::structured_values::{NtfsFileName, NtfsFileNamespace, NtfsStandardInformation};
use ntfs::{Ntfs, NtfsAttributeFlags, NtfsAttributeType, NtfsFile, NtfsReadSeek};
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
}

impl NtfsFs {
    pub fn open(dev: DeviceRef) -> Result<Self> {
        guard("open", 0, || Self::open_inner(dev))
    }

    fn open_inner(dev: DeviceRef) -> Result<Self> {
        let dev: DeviceRef = Arc::new(CachedDevice::new(dev, 4096, 8192));
        let mut io = DevIo {
            dev: dev.as_ref(),
            pos: 0,
        };
        let mut ntfs = Ntfs::new(&mut io).map_err(nterr)?;
        ntfs.read_upcase_table(&mut io).map_err(nterr)?;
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

    /// Valid data length of a non-resident attribute, read from the raw
    /// attribute header (fixups applied). Fails closed.
    fn initialized_size(
        &self,
        f: &NtfsFile<'_>,
        a: &ntfs::NtfsAttribute<'_, '_>,
        len: u64,
    ) -> Result<u64> {
        if a.is_resident() {
            return Ok(len);
        }
        let pos = u16_units(&a.position());
        let fpos = u16_units(&f.position());
        let rs = self.record_size;
        let start = if pos >= fpos && pos < fpos + rs {
            fpos
        } else {
            pos - pos % rs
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
        Ok(init.min(data_size))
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
        let valid = self.initialized_size(&f, &a, len)?;
        let from_disk = if offset >= valid {
            0
        } else {
            (valid - offset).min(want as u64) as usize
        };
        if from_disk > 0 {
            let mut v = a.value(&mut io).map_err(nterr)?;
            v.seek(&mut io, SeekFrom::Start(offset)).map_err(nterr)?;
            read_full(&mut v, &mut io, &mut buf[..from_disk])?;
        }
        buf[from_disk..want].fill(0);
        Ok(want)
    }
}

fn f_is_dir_guard(attrs: u32) -> bool {
    attrs & 0x10 != 0 || attrs & 0x1000_0000 != 0
}

fn check_stream_flags(fl: NtfsAttributeFlags) -> Result<()> {
    if fl.contains(NtfsAttributeFlags::COMPRESSED) {
        return Err(FsError::Unsupported(
            "ntfs: compressed (LZNT1) stream: decompression is not implemented".into(),
        ));
    }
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
        file_reading: Support::partial("compressed (LZNT1), EFS-encrypted and dedup/cloud reparse files are refused"),
        random_access: Support::Full,
        symlinks: Support::partial("symlink, junction and WSL reparse points; absolute Windows targets are returned verbatim"),
        hard_links: Support::Full,
        extended_attributes: Support::partial("named data streams exposed as user.* (ntfs-3g mapping); $EA not read"),
        acl: Support::No,
        sparse_files: Support::partial("sparse runs read as zeros; holes are not reported to the copier"),
        compression: Support::No,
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
        let mut io = self.io();
        let f = self.file(&mut io, node)?;
        if !f.is_directory() {
            return Err(FsError::NotADirectory(format!("ntfs record {node}")));
        }
        let index = f.directory_index(&mut io).map_err(nterr)?;
        let mut it = index.entries();
        let mut out = Vec::new();
        let mut guard = 0usize;
        while let Some(e) = it.next(&mut io) {
            guard += 1;
            if guard > 10_000_000 {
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
            let Some(name) = FsName::new(wtf8(key.name().u16_iter())) else {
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
            out.push(DirEntry {
                name,
                node: rec,
                file_type,
            });
        }
        Ok(out)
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
}
