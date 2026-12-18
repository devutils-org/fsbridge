//! Print the manifest (same JSON format as `fsbridge-lab manifest`) of an
//! HFS+ image as seen by this crate, plus volume info on stderr.
//!
//!   cargo run -p fsbridge-hfsplus --example hfsplus-manifest -- <image>

#[path = "../tests/common/mod.rs"]
mod common;

fn main() {
    let p = std::env::args()
        .nth(1)
        .expect("usage: hfsplus-manifest <image>");
    let fs = common::open_file(std::path::Path::new(&p));
    use fsbridge_core::FilesystemReader;
    eprintln!("{}", serde_json::to_string_pretty(&fs.info()).unwrap());
    let m = common::manifest_of_reader(&fs);
    println!("{}", serde_json::to_string_pretty(&m).unwrap());
}
