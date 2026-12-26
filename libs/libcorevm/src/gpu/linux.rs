use super::*;
use std::{fs, io, os::unix::fs::FileTypeExt, path::Path};

fn attr(path: &Path) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_owned())
}

fn hex(path: &Path) -> io::Result<u32> {
    let val = fs::read_to_string(path)?;
    u32::from_str_radix(val.trim().trim_start_matches("0x"), 16)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

fn link(path: &Path) -> Option<String> {
    Some(fs::read_link(path).ok()?.file_name()?.to_str()?.to_owned())
}

fn char_device(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.file_type().is_char_device())
}

fn entries(path: &Path) -> io::Result<Vec<String>> {
    let mut names = fs::read_dir(path)?
        .map(|e| {
            e?.file_name()
                .into_string()
                .map_err(|_| io::ErrorKind::InvalidData.into())
        })
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

fn profiles(path: &Path) -> Option<Vec<Profile>> {
    let dir = path.join("mdev_supported_types");
    if !dir.try_exists().ok()? {
        return Some(Vec::new());
    }
    Some(
        entries(&dir)
            .ok()?
            .into_iter()
            .map(|id| {
                let p = dir.join(&id);
                Profile {
                    id,
                    name: attr(&p.join("name")),
                    device_api: attr(&p.join("device_api")),
                    available_instances: attr(&p.join("available_instances"))
                        .and_then(|v| v.parse().ok()),
                    description: attr(&p.join("description")),
                }
            })
            .collect(),
    )
}

pub(super) fn scan(root: &Path) -> io::Result<Inventory> {
    let pci = root.join("sys/bus/pci/devices");
    let vfio = root.join("dev/vfio");
    let mut devices = Vec::new();
    for bdf in entries(&pci)? {
        let p = pci.join(&bdf);
        let class = hex(&p.join("class"))?;
        if class >> 16 != 0x03 && class >> 8 != 0x1200 {
            continue;
        }
        let iommu = p.join("iommu_group");
        let group = link(&iommu).and_then(|v| {
            let id = v.parse::<u32>().ok()?;
            Some(Group {
                id,
                members: entries(&iommu.join("devices")).ok()?,
                domain_type: attr(&iommu.join("type")),
                vfio_node: char_device(&vfio.join(id.to_string())),
            })
        });
        let model = attr(
            &root
                .join("proc/driver/nvidia/gpus")
                .join(&bdf)
                .join("information"),
        )
        .and_then(|s| {
            s.lines()
                .find_map(|line| line.strip_prefix("Model:").map(|v| v.trim().to_owned()))
        });
        let number = |name| attr(&p.join(name)).and_then(|v| v.parse().ok());
        devices.push(Device {
            bdf,
            model,
            group,
            vendor: hex(&p.join("vendor"))?
                .try_into()
                .map_err(|_| io::ErrorKind::InvalidData)?,
            device: hex(&p.join("device"))?
                .try_into()
                .map_err(|_| io::ErrorKind::InvalidData)?,
            driver: link(&p.join("driver")),
            physical_function: link(&p.join("physfn")),
            boot_vga: match number("boot_vga") {
                Some(0) => Some(false),
                Some(1) => Some(true),
                _ => None,
            },
            vram_bytes: attr(&p.join("mem_info_vram_total")).and_then(|v| v.parse().ok()),
            sriov_total_vfs: number("sriov_totalvfs"),
            sriov_num_vfs: number("sriov_numvfs"),
            profiles: profiles(&p),
        });
    }
    Ok(Inventory {
        devices,
        vfio_control: char_device(&vfio.join("vfio")),
        unsafe_noiommu: match attr(
            &root.join("sys/module/vfio/parameters/enable_unsafe_noiommu_mode"),
        )
        .as_deref()
        {
            Some("Y" | "1") => Some(true),
            Some("N" | "0") => Some(false),
            _ => None,
        },
    })
}
