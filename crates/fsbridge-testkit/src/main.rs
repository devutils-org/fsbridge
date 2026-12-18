//! `fsbridge-lab`: reproducible validation lab driver.
//!
//!   fsbridge-lab gen <dir> [--seed N] [--many N] [--big-mib N]
//!   fsbridge-lab manifest <dir>
//!   fsbridge-lab images <src-dir> <out-dir> [--size-mib N]
//!   fsbridge-lab compare <expected.json> <actual.json> [--no-mode] [--no-xattrs] [--mtime-ns N]
//!   fsbridge-lab bench-data <dir> [--large N] [--large-mib N] [--small N] [--small-kib N] [--seed N]
//!   fsbridge-lab evict <path>            (drop page cache of files, no root needed)
//!   fsbridge-lab measure -- <cmd...>     (JSON: wall/user/sys seconds, peak RSS)

use fsbridge_testkit::{bench, dataset, images, manifest};
use std::path::PathBuf;

fn arg<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> T {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let r = match args.get(1).map(String::as_str) {
        Some("gen") => {
            let dir = PathBuf::from(&args[2]);
            let p = dataset::Profile {
                seed: arg(&args, "--seed", 42),
                many_files: arg(&args, "--many", 200),
                big_file_mib: arg(&args, "--big-mib", 8),
                depth: arg(&args, "--depth", 40),
                fat_safe: args.iter().any(|a| a == "--fat-safe"),
                ..Default::default()
            };
            dataset::generate(&dir, &p)
                .map(|notes| {
                    for n in notes {
                        eprintln!("note: {n}");
                    }
                    println!("{}", serde_json::to_string_pretty(&p).unwrap());
                })
                .map_err(|e| e.to_string())
        }
        Some("manifest") => manifest::of_dir(&PathBuf::from(&args[2]))
            .map(|m| println!("{}", serde_json::to_string_pretty(&m).unwrap()))
            .map_err(|e| e.to_string()),
        Some("images") => {
            let src = PathBuf::from(&args[2]);
            let out = PathBuf::from(&args[3]);
            std::fs::create_dir_all(&out).unwrap();
            let size = arg(&args, "--size-mib", 128u64);
            let mut res = Ok(());
            for v in images::EXT4_VARIANTS {
                let img = out.join(format!("{}.img", v.name));
                match images::mkfs_ext(&src, &img, size, v) {
                    Ok(()) => println!("{}", img.display()),
                    Err(e) => {
                        eprintln!("{}: {e}", v.name);
                        res = Err("some images failed".to_string());
                    }
                }
            }
            res
        }
        Some("compare") => {
            let a: manifest::Manifest =
                serde_json::from_slice(&std::fs::read(&args[2]).unwrap()).unwrap();
            let b: manifest::Manifest =
                serde_json::from_slice(&std::fs::read(&args[3]).unwrap()).unwrap();
            let o = manifest::CompareOptions {
                mode: !args.contains(&"--no-mode".to_string()),
                xattrs: !args.contains(&"--no-xattrs".to_string()),
                mtime_granularity_ns: arg(&args, "--mtime-ns", 1),
                ..Default::default()
            };
            let d = manifest::compare(&a, &b, &o);
            for x in &d {
                println!("{x}");
            }
            if d.is_empty() {
                Ok(())
            } else {
                Err(format!("{} difference(s)", d.len()))
            }
        }
        Some("bench-data") => bench::data(
            &PathBuf::from(&args[2]),
            arg(&args, "--large", 4),
            arg(&args, "--large-mib", 1024),
            arg(&args, "--small", 20000),
            arg(&args, "--small-kib", 4),
            arg(&args, "--seed", 42),
        )
        .map_err(|e| e.to_string()),
        #[cfg(target_os = "linux")]
        Some("evict") => bench::evict(&PathBuf::from(&args[2]))
            .map(|n| eprintln!("evicted {n} files"))
            .map_err(|e| e.to_string()),
        #[cfg(unix)]
        Some("measure") => {
            let i = args
                .iter()
                .position(|a| a == "--")
                .map(|i| i + 1)
                .unwrap_or(2);
            bench::measure(&args[i..])
                .map(|v| println!("{v}"))
                .map_err(|e| e.to_string())
        }
        _ => Err(
            "usage: fsbridge-lab gen|manifest|images|compare|bench-data|evict|measure ...".into(),
        ),
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
