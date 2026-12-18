//! Cluster map of a non-resident attribute (decoded data runs) and the
//! logic built on it: allocated ranges for sparse copies and the layout of
//! compression units.

/// One data run: `len` clusters starting at virtual cluster `vcn`, stored at
/// logical cluster `lcn` (`None` = sparse, reads as zeros).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub vcn: u64,
    pub len: u64,
    pub lcn: Option<u64>,
}

/// Upper bound on the number of runs kept in memory for one attribute
/// (a 1 TiB file fragmented into 4 KiB pieces has 2^28 runs; anything near
/// this cap is either absurdly fragmented or hostile).
pub const MAX_RUNS: usize = 1 << 22;

/// Builds a validated, contiguous run list.
#[derive(Debug, Default)]
pub struct RunsBuilder {
    runs: Vec<Run>,
    next_vcn: u64,
}

impl RunsBuilder {
    /// Start a new attribute extent (attribute list): its first VCN must be
    /// exactly where the previous extent ended.
    pub fn start_extent(&mut self, lowest_vcn: i64) -> Result<(), &'static str> {
        if u64::try_from(lowest_vcn).ok() != Some(self.next_vcn) {
            return Err("attribute extents are not contiguous (lowest VCN mismatch)");
        }
        Ok(())
    }

    pub fn push(&mut self, len: u64, lcn: Option<u64>) -> Result<(), &'static str> {
        if len == 0 {
            return Err("empty data run");
        }
        if self.runs.len() >= MAX_RUNS {
            return Err("too many data runs");
        }
        let vcn = self.next_vcn;
        let next = vcn
            .checked_add(len)
            .ok_or("data runs overflow the VCN space")?;
        if let Some(l) = lcn {
            l.checked_add(len).ok_or("data run past the LCN space")?;
        }
        self.next_vcn = next;
        // Merge with the previous run when contiguous (same kind).
        if let Some(last) = self.runs.last_mut() {
            let contiguous = match (last.lcn, lcn) {
                (None, None) => true,
                (Some(a), Some(b)) => a + last.len == b,
                _ => false,
            };
            if contiguous {
                last.len += len;
                return Ok(());
            }
        }
        self.runs.push(Run { vcn, len, lcn });
        Ok(())
    }

    pub fn finish(self) -> Vec<Run> {
        self.runs
    }
}

/// First VCN past the run list (number of clusters it maps).
pub fn end_vcn(runs: &[Run]) -> u64 {
    runs.last().map_or(0, |r| r.vcn.saturating_add(r.len))
}

/// Checks that the run list maps every cluster holding valid data: the
/// first `ceil(valid / cluster)` clusters, rounded up to whole compression
/// units of `unit` clusters for a compressed stream (`unit` = 1 otherwise).
/// A shorter list (truncated mapping pairs) is corruption: reporting the
/// unmapped tail as a hole would turn lost data into silent zeros.
pub fn check_coverage(runs: &[Run], cluster: u64, unit: u64, valid: u64) -> Result<(), String> {
    if cluster == 0 || unit == 0 {
        return Err("zero cluster or compression unit size".into());
    }
    let need = valid
        .div_ceil(cluster)
        .div_ceil(unit)
        .checked_mul(unit)
        .ok_or("valid data length overflows the VCN space")?;
    let have = end_vcn(runs);
    if have < need {
        return Err(format!(
            "data runs map {have} clusters but the valid data length ({valid} bytes) needs {need}"
        ));
    }
    Ok(())
}

fn push_merged(out: &mut Vec<(u64, u64)>, start: u64, end: u64) {
    if end <= start {
        return;
    }
    match out.last_mut() {
        Some(last) if last.0 + last.1 >= start => {
            let e = (last.0 + last.1).max(end);
            last.1 = e - last.0;
        }
        _ => out.push((start, end - start)),
    }
}

/// Allocated byte ranges of an uncompressed stream, clipped to `limit`
/// (bytes past the valid data length read as zeros and are reported as
/// holes).
pub fn allocated_ranges(runs: &[Run], cluster: u64, limit: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for r in runs.iter().filter(|r| r.lcn.is_some()) {
        let start = r.vcn.saturating_mul(cluster);
        if start >= limit {
            break;
        }
        let end = r
            .vcn
            .saturating_add(r.len)
            .saturating_mul(cluster)
            .min(limit);
        push_merged(&mut out, start, end);
    }
    out
}

/// Data ranges of a compressed stream: every compression unit holding at
/// least one allocated cluster (compressed or stored); fully sparse units
/// are holes.
pub fn compressed_ranges(runs: &[Run], cluster: u64, unit: u64, limit: u64) -> Vec<(u64, u64)> {
    let ub = unit.saturating_mul(cluster);
    let mut out = Vec::new();
    for r in runs.iter().filter(|r| r.lcn.is_some()) {
        let first = r.vcn / unit;
        let last = (r.vcn + r.len - 1) / unit;
        let start = first.saturating_mul(ub);
        if start >= limit {
            break;
        }
        let end = last.saturating_add(1).saturating_mul(ub).min(limit);
        push_merged(&mut out, start, end);
    }
    out
}

/// Pieces `(lcn, clusters)` covering `[vcn, vcn + n)`, or `None` if the run
/// list does not cover the whole range.
pub fn map_range(runs: &[Run], vcn: u64, n: u64) -> Option<Vec<(Option<u64>, u64)>> {
    let end = vcn.checked_add(n)?;
    let mut i = runs.partition_point(|r| r.vcn + r.len <= vcn);
    let mut pos = vcn;
    let mut out = Vec::new();
    while pos < end {
        let r = runs.get(i)?;
        if r.vcn > pos {
            return None;
        }
        let skip = pos - r.vcn;
        let take = (r.len - skip).min(end - pos);
        out.push((r.lcn.map(|l| l + skip), take));
        pos += take;
        i += 1;
    }
    Some(out)
}

/// How one compression unit is stored.
#[derive(Debug, PartialEq, Eq)]
pub enum UnitLayout {
    /// Every cluster sparse: the unit reads as zeros.
    Sparse,
    /// Every cluster allocated: the unit is stored uncompressed.
    Stored(Vec<(u64, u64)>),
    /// Some clusters allocated, followed by sparse ones: the allocated
    /// clusters hold an LZNT1 stream.
    Compressed(Vec<(u64, u64)>),
}

/// Classify a compression unit from its cluster pieces (as returned by
/// [`map_range`]). Allocated clusters must all precede the sparse ones.
pub fn unit_layout(pieces: &[(Option<u64>, u64)]) -> Result<UnitLayout, &'static str> {
    let mut alloc = Vec::new();
    let mut seen_sparse = false;
    for &(lcn, n) in pieces {
        match lcn {
            Some(l) => {
                if seen_sparse {
                    return Err("allocated clusters after a sparse run inside a compression unit");
                }
                alloc.push((l, n));
            }
            None => seen_sparse = true,
        }
    }
    Ok(match (alloc.is_empty(), seen_sparse) {
        (true, _) => UnitLayout::Sparse,
        (false, false) => UnitLayout::Stored(alloc),
        (false, true) => UnitLayout::Compressed(alloc),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(parts: &[(u64, Option<u64>)]) -> Vec<Run> {
        let mut b = RunsBuilder::default();
        for &(n, l) in parts {
            b.push(n, l).unwrap();
        }
        b.finish()
    }

    #[test]
    fn sparse_ranges_and_merge() {
        // hole 0x4c4, 1 data cluster, hole 0x53b (an ntfs-3g sparse file)
        let r = build(&[(0x4c4, None), (1, Some(0x869)), (0x53b, None)]);
        assert_eq!(r.len(), 3);
        assert_eq!(
            allocated_ranges(&r, 4096, 10 << 20),
            vec![(0x4c4 * 4096, 4096)]
        );
        // Clipped to the valid data length.
        assert_eq!(
            allocated_ranges(&r, 4096, 5_000_006),
            vec![(0x4c4 * 4096, 5_000_006 - 0x4c4 * 4096)]
        );
        // Contiguous runs are merged.
        let r = build(&[(2, Some(10)), (3, Some(12)), (1, Some(100))]);
        assert_eq!(r.len(), 2);
        assert_eq!(allocated_ranges(&r, 512, u64::MAX), vec![(0, 3072)]);
    }

    #[test]
    fn compression_units() {
        // unit 0: 5 clusters compressed + 11 sparse; unit 1: 16 stored;
        // unit 2: sparse; unit 3: 3 clusters + 13 sparse.
        let r = build(&[
            (5, Some(100)),
            (11, None),
            (16, Some(200)),
            (16, None),
            (3, Some(300)),
            (13, None),
        ]);
        assert_eq!(
            compressed_ranges(&r, 4096, 16, u64::MAX),
            vec![(0, 2 * 65536), (3 * 65536, 65536)]
        );
        let l = |u: u64| unit_layout(&map_range(&r, u * 16, 16).unwrap()).unwrap();
        assert_eq!(l(0), UnitLayout::Compressed(vec![(100, 5)]));
        assert_eq!(l(1), UnitLayout::Stored(vec![(200, 16)]));
        assert_eq!(l(2), UnitLayout::Sparse);
        assert_eq!(l(3), UnitLayout::Compressed(vec![(300, 3)]));
        assert!(map_range(&r, 4 * 16, 16).is_none());
        assert!(unit_layout(&[(None, 3), (Some(1), 13)]).is_err());
    }

    #[test]
    fn coverage() {
        let r = build(&[(2, Some(10)), (3, None), (1, Some(100))]);
        assert_eq!(end_vcn(&r), 6);
        assert_eq!(end_vcn(&[]), 0);
        assert!(check_coverage(&r, 4096, 1, 6 * 4096).is_ok());
        assert!(check_coverage(&r, 4096, 1, 6 * 4096 + 1).is_err());
        assert!(check_coverage(&[], 4096, 1, 0).is_ok());
        assert!(check_coverage(&[], 4096, 1, 1).is_err());
        // Compressed: whole units must be mapped.
        let r = build(&[(5, Some(100)), (11, None), (3, Some(300))]);
        assert!(check_coverage(&r, 4096, 16, 16 * 4096).is_ok());
        assert!(check_coverage(&r, 4096, 16, 16 * 4096 + 1).is_err());
        let r = build(&[(5, Some(100)), (11, None), (3, Some(300)), (13, None)]);
        assert!(check_coverage(&r, 4096, 16, 17 * 4096).is_ok());
        assert!(check_coverage(&r, 4096, 16, u64::MAX).is_err());
        assert!(check_coverage(&r, 0, 16, 1).is_err());
    }

    #[test]
    fn builder_rejects_garbage() {
        let mut b = RunsBuilder::default();
        assert!(b.push(0, None).is_err());
        b.push(u64::MAX, None).unwrap();
        assert!(b.push(1, None).is_err());
        let mut b = RunsBuilder::default();
        assert!(b.push(2, Some(u64::MAX)).is_err());
        b.push(4, Some(1)).unwrap();
        assert!(b.start_extent(3).is_err());
        assert!(b.start_extent(-1).is_err());
        b.start_extent(4).unwrap();
    }
}
