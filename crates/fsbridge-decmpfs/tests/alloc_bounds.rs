//! Allocation bounds on hostile input, measured with a counting global
//! allocator. Kept in its own test binary (one test) so no other test
//! allocates concurrently and skews the peak.
//!
//! The library itself is `#![forbid(unsafe_code)]`; the `unsafe` below is
//! limited to this test harness: implementing `GlobalAlloc` requires it,
//! and every call is forwarded unchanged to `System`.

use fsbridge_decmpfs::{Decmpfs, CHUNK_SIZE, MAX_CHUNKS};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged to the system allocator.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged to the system allocator.
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn header(t: u32, size: u64) -> Vec<u8> {
    let mut v = b"fpmc".to_vec();
    v.extend_from_slice(&t.to_le_bytes());
    v.extend_from_slice(&size.to_le_bytes());
    v
}

/// Peak bytes allocated (above the level at entry) while running `f`.
fn peak_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = CURRENT.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let r = f();
    (r, PEAK.load(Ordering::SeqCst) - base)
}

/// A 16-byte header declaring `MAX_CHUNKS` chunks (64 GiB) over a 4-byte
/// resource fork must be refused without an allocation sized by the
/// declared chunk count (16 MiB for the chunk table).
#[test]
fn huge_declared_size_over_tiny_fork() {
    let n = MAX_CHUNKS;
    let size = n * CHUNK_SIZE as u64;
    // Offset-table types: the first offset matches the declared count, so
    // the open gets as far as reading the table, which the fork cannot hold.
    let fork_lzvn: Vec<u8> = ((4 * (n + 1)) as u32).to_le_bytes().to_vec();
    let x8 = header(8, size);
    let x12 = header(12, size);
    // zlib layout: valid resource header, chunk count = n, nothing else.
    let mut fork_zlib = vec![0u8; 0x100];
    fork_zlib[0..4].copy_from_slice(&0x100u32.to_be_bytes());
    fork_zlib[8..12].copy_from_slice(&8u32.to_be_bytes());
    fork_zlib.extend_from_slice(&4u32.to_be_bytes());
    fork_zlib.extend_from_slice(&(n as u32).to_le_bytes());
    let x4 = header(4, size);

    for (x, fork) in [(&x8, &fork_lzvn), (&x12, &fork_lzvn), (&x4, &fork_zlib)] {
        let (r, peak) = peak_during(|| Decmpfs::open(x, Some(fork)).map(|_| ()));
        assert!(r.is_err(), "hostile table accepted");
        assert!(
            peak < 64 * 1024,
            "open of a {}-byte fork allocated {peak} bytes",
            fork.len()
        );
    }
}
