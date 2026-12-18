//! Print the manifest (same JSON format as `fsbridge-lab manifest`) of a
//! btrfs image: `cargo run -p fsbridge-btrfs --example btrfs-manifest -- IMG [SUBVOL_ID]`.
use fsbridge_btrfs::{BtrfsFs, BtrfsOptions};
use fsbridge_core::FilesystemReader;

#[path = "../tests/common/mod.rs"]
mod common;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dev = fsbridge_block::open_device(&args[1]).expect("open image");
    let opts = BtrfsOptions {
        subvolume: args.get(2).map(|s| s.parse().expect("subvolume id")),
        ..Default::default()
    };
    let fs = BtrfsFs::open_with(dev, opts).expect("open btrfs");
    eprintln!("{:#?}", fs.info());
    let m = common::manifest_of_reader(&fs);
    println!("{}", serde_json::to_string_pretty(&m).unwrap());
}
