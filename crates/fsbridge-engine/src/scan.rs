//! Enumerate host block devices without opening them.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct HostDevice {
    pub path: String,
    pub size: u64,
    pub model: Option<String>,
    pub removable: bool,
    pub read_only: bool,
    pub rotational: Option<bool>,
    pub logical_sector: Option<u32>,
    pub physical_sector: Option<u32>,
    pub transport: Option<String>,
    pub partitions: Vec<String>,
}

#[cfg(target_os = "linux")]
pub fn scan() -> Result<Vec<HostDevice>, String> {
    let rd = |p: std::path::PathBuf| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
    };
    let mut out = Vec::new();
    let entries = std::fs::read_dir("/sys/block").map_err(|e| format!("/sys/block: {e}"))?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("zram")
            || name.starts_with("dm-")
        {
            continue;
        }
        let base = std::path::Path::new("/sys/block").join(&name);
        let sectors: u64 = rd(base.join("size"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let mut parts: Vec<String> = std::fs::read_dir(&base)
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(&name))
                    .map(|n| format!("/dev/{n}"))
                    .collect()
            })
            .unwrap_or_default();
        parts.sort();
        let transport = if name.starts_with("nvme") {
            Some("nvme".to_string())
        } else if name.starts_with("mmcblk") {
            Some("mmc/sd".to_string())
        } else {
            std::fs::read_link(base.join("device"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
                .map(|p| {
                    if p.contains("usb") {
                        "usb".to_string()
                    } else {
                        "ata/scsi".to_string()
                    }
                })
        };
        out.push(HostDevice {
            path: format!("/dev/{name}"),
            size: sectors * 512,
            model: rd(base.join("device/model")),
            removable: rd(base.join("removable")).as_deref() == Some("1"),
            read_only: rd(base.join("ro")).as_deref() == Some("1"),
            rotational: rd(base.join("queue/rotational")).map(|s| s == "1"),
            logical_sector: rd(base.join("queue/logical_block_size")).and_then(|s| s.parse().ok()),
            physical_sector: rd(base.join("queue/physical_block_size"))
                .and_then(|s| s.parse().ok()),
            transport,
            partitions: parts,
        });
    }
    Ok(out)
}

#[cfg(not(target_os = "linux"))]
pub fn scan() -> Result<Vec<HostDevice>, String> {
    Err("device enumeration is only implemented on Linux; pass a device path (e.g. /dev/disk2, \\\\.\\PhysicalDrive1) to `fsbridge probe`".into())
}
