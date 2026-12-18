//! Debug helper: `cargo run -p fsbridge-xfs --example xfs_manifest -- <image>`
//! prints the volume info on stderr and the manifest (same JSON format as
//! `fsbridge-lab manifest`) on stdout.

#[path = "../tests/common/mod.rs"]
mod common;

use fsbridge_core::FilesystemReader;

fn main() {
    let img = std::env::args()
        .nth(1)
        .expect("usage: xfs_manifest <image>");
    let fs = common::open_image(std::path::Path::new(&img));
    eprintln!("{:#?}", fs.info());
    match common::manifest_of_reader(&fs, &["user.", "trusted.", "security.", "system."]) {
        Ok(m) => println!("{}", serde_json::to_string_pretty(&m).unwrap()),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
