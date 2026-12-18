//! Mutation fuzzer for image backends: flips random bytes of a real image
//! (biased towards metadata areas) and walks the whole tree, reading every
//! file. Any panic is a bug. usage: mutfuzz <image> <iterations> [seed]
//!
//! Mutations target the byte ranges a clean walk actually reads (minus file
//! data), sampled per 512-byte block. Set MUTFUZZ_NO_CSUM=1 to open ext4
//! without checksum verification so mutations reach the deep parsers
//! instead of being rejected by crc32c.
use fsbridge_block::{BlockDevice, DeviceRef, MemDevice};
use std::sync::Mutex;

#[derive(Debug)]
struct Recorder {
    inner: MemDevice,
    seen: Mutex<std::collections::BTreeSet<u64>>,
}

impl BlockDevice for Recorder {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fsbridge_block::Result<()> {
        if buf.len() <= 16384 {
            let mut s = self.seen.lock().unwrap();
            let mut b = offset / 512;
            while b * 512 < offset + buf.len() as u64 {
                s.insert(b * 512);
                b += 1;
            }
        }
        self.inner.read_at(offset, buf)
    }
    fn describe(&self) -> String {
        "recorder".into()
    }
}
use fsbridge_core::FilesystemReader;
use std::sync::Arc;

fn walk(fs: &dyn FilesystemReader) -> usize {
    let mut stack = vec![(fs.root(), 0u32)];
    let mut n = 0;
    while let Some((node, depth)) = stack.pop() {
        if depth > 16 || n > 5000 {
            break;
        }
        let _ = fs.metadata(node);
        if let Ok(es) = fs.read_dir(node) {
            for e in es {
                n += 1;
                let _ = fs.read_link(e.node);
                let _ = fs.xattrs(e.node);
                let mut b = vec![0u8; 65536];
                let _ = fs.read_at(e.node, 0, &mut b);
                stack.push((e.node, depth + 1));
            }
        }
    }
    n
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let img = std::fs::read(&a[1]).unwrap();
    let iters: u64 = a[2].parse().unwrap();
    let mut seed: u64 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(1);
    let mut rnd = move || {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let probe = fsbridge_probe::probe(&MemDevice::new(img.clone())).expect("unknown filesystem");
    if fsbridge_engine::backend_for(probe.kind).is_none() {
        // Detection-only formats (ZFS, ReFS): nothing to walk; the probe
        // itself is fuzzed by fsbridge-probe's `probefuzz` example.
        println!(
            "{}: detection only, no reader to fuzz (see probefuzz)",
            probe.kind.name()
        );
        return;
    }
    let no_csum = std::env::var_os("MUTFUZZ_NO_CSUM").is_some();
    let is_ext = matches!(
        probe.kind,
        fsbridge_probe::FsKind::Ext2 | fsbridge_probe::FsKind::Ext3 | fsbridge_probe::FsKind::Ext4
    );
    let open = move |d: DeviceRef| -> fsbridge_core::Result<Arc<dyn FilesystemReader>> {
        if is_ext && no_csum {
            let o = fsbridge_ext4::Ext4Options {
                verify_checksums: false,
                ..Default::default()
            };
            return Ok(Arc::new(fsbridge_ext4::Ext4Fs::open_with(d, o)?));
        }
        (fsbridge_engine::backend_for(probe.kind).expect("backend"))(d)
    };
    // Hot regions: every 512-byte block read (in small reads) by a clean walk.
    let rec = Arc::new(Recorder {
        inner: MemDevice::new(img.clone()),
        seen: Mutex::new(Default::default()),
    });
    walk(
        open(rec.clone() as DeviceRef)
            .expect("clean image must open")
            .as_ref(),
    );
    let hot: Vec<usize> = rec
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|&o| o as usize)
        .collect();
    eprintln!("{} hot blocks", hot.len());
    let (mut ok, mut err) = (0, 0);
    for i in 0..iters {
        let mut m = img.clone();
        for _ in 0..(1 + rnd() % 16) {
            let base = hot[(rnd() as usize) % hot.len()];
            let off = (base + (rnd() as usize) % 512).min(m.len() - 1);
            m[off] = match rnd() % 4 {
                0 => 0,
                1 => 0xFF,
                _ => rnd() as u8,
            };
        }
        let dev: DeviceRef = Arc::new(MemDevice::new(m));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match open(dev) {
            Ok(fs) => {
                walk(fs.as_ref());
                true
            }
            Err(_) => false,
        }));
        match r {
            Ok(true) => ok += 1,
            Ok(false) => err += 1,
            Err(_) => {
                eprintln!("PANIC at iteration {i}");
                std::process::exit(101);
            }
        }
    }
    println!("{iters} mutants: {ok} opened and walked, {err} rejected at open, 0 panics");
}
