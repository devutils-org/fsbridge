//! Benchmark helpers: seeded data sets, page-cache eviction without root,
//! and a resource-measuring process runner.

use crate::Rng;
use std::io::Write;
use std::path::Path;

/// `large` files of `large_mib` MiB (incompressible) and `small` files of
/// `small_kib` KiB spread over 100 directories.
pub fn data(
    dir: &Path,
    large: u32,
    large_mib: u32,
    small: u32,
    small_kib: u32,
    seed: u64,
) -> std::io::Result<()> {
    let mut rng = Rng::new(seed);
    if large > 0 {
        let d = dir.join("large");
        std::fs::create_dir_all(&d)?;
        let mut buf = vec![0u8; 1 << 20];
        for i in 0..large {
            let mut f = std::io::BufWriter::new(std::fs::File::create(
                d.join(format!("large_{i:03}.bin")),
            )?);
            for _ in 0..large_mib {
                rng.fill(&mut buf);
                f.write_all(&buf)?;
            }
            f.flush()?;
        }
    }
    if small > 0 {
        let mut buf = vec![0u8; small_kib as usize * 1024];
        for i in 0..small {
            let d = dir.join("small").join(format!("d{:02}", i % 100));
            std::fs::create_dir_all(&d)?;
            rng.fill(&mut buf);
            std::fs::write(d.join(format!("f{i:06}.dat")), &buf)?;
        }
    }
    Ok(())
}

/// Drop the page cache of every regular file under `root` (clean pages
/// only; call `sync` first). Uses posix_fadvise(DONTNEED): no privileges,
/// no global effect on the system.
#[cfg(target_os = "linux")]
pub fn evict(root: &Path) -> std::io::Result<u64> {
    use std::os::unix::io::AsRawFd;
    let mut n = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        let md = std::fs::symlink_metadata(&p)?;
        if md.is_dir() {
            for e in std::fs::read_dir(&p)? {
                stack.push(e?.path());
            }
        } else if md.is_file() {
            let f = std::fs::File::open(&p)?;
            // SAFETY: valid fd for the lifetime of `f`.
            unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
            n += 1;
        }
    }
    Ok(n)
}

/// Run a command and report wall/user/sys time and peak RSS of the child
/// tree (getrusage(RUSAGE_CHILDREN) after wait: the runner has no other
/// children).
#[cfg(unix)]
pub fn measure(cmd: &[String]) -> std::io::Result<serde_json::Value> {
    let t0 = std::time::Instant::now();
    use std::os::fd::AsFd;
    // The measured command's stdout goes to our stderr: stdout carries only
    // the JSON result.
    let err = std::io::stderr().as_fd().try_clone_to_owned()?;
    let st = std::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdout(err)
        .status()?;
    let wall = t0.elapsed().as_secs_f64();
    // SAFETY: plain out-parameter struct.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    Ok(serde_json::json!({
        "wall_s": wall,
        "user_s": tv(ru.ru_utime),
        "sys_s": tv(ru.ru_stime),
        "max_rss_kib": ru.ru_maxrss,
        "exit": st.code(),
    }))
}
