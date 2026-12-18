//! Write the crafted variant of the dfvfs fixture (fragmented file,
//! fork-data xattr, file and directory hard links) for oracle generation.
//!
//!   cargo run -p fsbridge-hfsplus --example hfsplus-craft -- <out.img>

#[path = "../tests/common/mod.rs"]
mod common;

fn main() {
    let out = std::env::args()
        .nth(1)
        .expect("usage: hfsplus-craft <out.img>");
    let img = common::craft::craft_dfvfs(common::fixture("dfvfs-hfsplus.raw"));
    std::fs::write(out, img).unwrap();
}
