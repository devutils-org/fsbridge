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
            // The `device` link is relative (`../../../4:0:0:0`): the bus
            // shows only in the fully resolved sysfs path.
            std::fs::canonicalize(&base)
                .ok()
                .map(|p| sysfs_transport(&p.to_string_lossy()).to_string())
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

/// Bus of a SCSI-like block device from its resolved sysfs path.
#[cfg(any(target_os = "linux", test))]
fn sysfs_transport(resolved: &str) -> &'static str {
    if resolved.split('/').any(|c| c.starts_with("usb")) {
        "usb"
    } else {
        "ata/scsi"
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn usb_bus_from_resolved_sysfs_path() {
        let usb = "/sys/devices/pci0000:00/0000:00:01.2/0000:2a:00.3/usb3/3-2/3-2:1.0/host4/target4:0:0/4:0:0:0/block/sda";
        assert_eq!(super::sysfs_transport(usb), "usb");
        let sata = "/sys/devices/pci0000:00/0000:00:17.0/ata1/host0/target0:0:0/0:0:0:0/block/sdb";
        assert_eq!(super::sysfs_transport(sata), "ata/scsi");
    }
}

#[cfg(not(target_os = "linux"))]
pub fn scan() -> Result<Vec<HostDevice>, String> {
    Err("device enumeration is only implemented on Linux; pass a device path (e.g. /dev/disk2, \\\\.\\PhysicalDrive1) to `fsbridge probe`".into())
}
