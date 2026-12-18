//! Write an image in the compact fixture format used by the tests.
//!
//!   cargo run -p fsbridge-hfsplus --example hfsplus-sparsify -- <image> <out.sparse>

#[path = "../tests/common/mod.rs"]
mod common;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).unwrap();
    let enc = common::sparse_encode(&data);
    assert_eq!(common::sparse_decode(&enc), data);
    std::fs::write(&a[2], &enc).unwrap();
    eprintln!("{} -> {} bytes", data.len(), enc.len());
}
