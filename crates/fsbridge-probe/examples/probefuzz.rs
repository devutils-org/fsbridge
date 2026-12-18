//! Mutation fuzzer for the signature probe (ZFS labels, ReFS headers and
//! every other signature): flips random bytes in the regions a clean probe
//! actually reads (non-zero 512-byte blocks only) and probes again. Any panic
//! is a bug. Works on images of any size: mutations live in an overlay, the
//! image is never loaded whole nor modified.
//!
//! usage: probefuzz <image> <iterations> [seed]
//!
//! The whole device and every partition found by fsbridge-partition are
//! fuzzed. Set PROBEFUZZ_NO_CSUM=1 to also run the ZFS label decoder with
//! checksum verification disabled, so mutations reach the nvlist decoder.
use fsbridge_block::{open_device, BlockDevice, DeviceRef, SliceDevice};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub struct Overlay {
    pub base: DeviceRef,
    pub muts: Vec<(u64, u8)>,
    pub seen: Option<Mutex<BTreeSet<u64>>>,
}

impl BlockDevice for Overlay {
    fn size(&self) -> u64 {
        self.base.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        self.base.read_at(offset, buf)?;
        let end = offset + buf.len() as u64;
        if let Some(seen) = &self.seen {
            let mut s = seen.lock().unwrap();
            for (i, c) in buf.chunks(512).enumerate() {
                if c.iter().any(|&b| b != 0) {
                    s.insert(offset + i as u64 * 512);
                }
            }
        }
        for &(o, v) in &self.muts {
            if o >= offset && o < end {
                buf[(o - offset) as usize] = v;
            }
        }
        Ok(())
    }
    fn describe(&self) -> String {
        "overlay".into()
    }
}

/// Fuzz one device. Returns (mutants still detected as the clean kind,
/// mutants detected otherwise or not at all), or the iteration that panicked.
pub fn fuzz(base: DeviceRef, iters: u64, seed: u64, no_csum: bool) -> Result<(u64, u64), u64> {
    let mut seed = seed;
    let mut rnd = move || {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let rec = Overlay {
        base: base.clone(),
        muts: vec![],
        seen: Some(Mutex::new(BTreeSet::new())),
    };
    let clean = fsbridge_probe::probe(&rec).map(|r| r.kind);
    if no_csum {
        let _ = fsbridge_probe::zfs::inspect_opts(&rec, false);
    }
    let hot: Vec<u64> = rec
        .seen
        .unwrap()
        .into_inner()
        .unwrap()
        .into_iter()
        .collect();
    if hot.is_empty() {
        return Ok((0, 0));
    }
    let size = base.size();
    let (mut same, mut other) = (0, 0);
    for i in 0..iters {
        let mut muts = vec![];
        for _ in 0..(1 + rnd() % 16) {
            let b = hot[(rnd() as usize) % hot.len()];
            let o = (b + rnd() % 512).min(size - 1);
            let v = match rnd() % 4 {
                0 => 0,
                1 => 0xFF,
                _ => rnd() as u8,
            };
            muts.push((o, v));
        }
        let dev = Overlay {
            base: base.clone(),
            muts,
            seen: None,
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if no_csum {
                let _ = fsbridge_probe::zfs::inspect_opts(&dev, false);
            }
            fsbridge_probe::probe_all(&dev).first().map(|r| r.kind)
        }));
        match r {
            Ok(k) if k == clean => same += 1,
            Ok(_) => other += 1,
            Err(_) => return Err(i),
        }
    }
    Ok((same, other))
}

#[allow(dead_code)]
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dev = open_device(&a[1]).expect("open image");
    let iters: u64 = a[2].parse().unwrap();
    let seed: u64 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(1);
    let no_csum = std::env::var_os("PROBEFUZZ_NO_CSUM").is_some();
    let mut targets: Vec<(String, DeviceRef)> = vec![("whole".into(), dev.clone())];
    if let Ok(t) = fsbridge_partition::discover(dev.as_ref()) {
        for p in &t.partitions {
            if let Ok(s) = SliceDevice::new(dev.clone(), p.start, p.size, format!("@{}", p.index)) {
                targets.push((format!("@{}", p.index), Arc::new(s)));
            }
        }
    }
    let mut parts = vec![];
    for (name, d) in targets {
        let kind = fsbridge_probe::probe(d.as_ref())
            .map(|r| r.kind.name())
            .unwrap_or("none");
        match fuzz(d, iters, seed, no_csum) {
            Ok((s, o)) => parts.push(format!("{name}({kind}) {s} same/{o} other")),
            Err(i) => {
                eprintln!("PANIC in {name} at iteration {i}");
                std::process::exit(101);
            }
        }
    }
    println!("{iters} mutants per target: {}, 0 panics", parts.join("; "));
}
