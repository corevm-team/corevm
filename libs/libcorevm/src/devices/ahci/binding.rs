//! Compare the actual AHCI attachments without serializing file descriptors,
//! reconnecting disks or changing leases. This is not a replication receipt.
use super::{Ahci, AhciDriveKind};
use crate::{
    backend::kvm::register_state::Generation, checkpoint::component_header,
    san_disk::SanDiskConnection,
};

const MAGIC: &[u8; 8] = b"CVSAN\0\0\0";
pub const VERSION: u32 = 1;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingError {
    NoCoreSanDisk,
    PendingIo,
    DirtyCache(u8),
    InvalidLayout,
    NotCoreSan(u8),
    Identity(u8),
    Mismatch,
    Version,
    Generation,
}

fn path_valid(volume: &str, path: &str) -> bool {
    !volume.is_empty()
        && volume.len() <= 255
        && !matches!(volume, "." | "..")
        && volume
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'-' | b'_' | b'.'))
        && path.len() <= 4096
        && !path.chars().any(|c| c.is_control() || c == '\\')
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

// Ascending port order is canonical. A diskless component is only for
// isolated component transfer and can never authorize cluster admission.
pub(crate) fn encode(controller: Option<&Ahci>, g: Generation) -> Result<Vec<u8>, BindingError> {
    let mut out = component_header(MAGIC, VERSION, g).to_vec();
    let Some(hba) = controller else {
        out.push(0);
        return Ok(out);
    };
    let disks = inventory(hba)?;
    out.push(((hba.cap & 31) + 1) as u8);
    out.extend(hba.pi.to_le_bytes());
    for disk in disks {
        let kind = match disk.kind {
            AhciDriveKind::AtaDisk => 1,
            AhciDriveKind::AtapiCdrom => 2,
        };
        out.extend([disk.port, kind]);
        out.extend(disk.file_id.to_le_bytes());
        out.extend(disk.size.to_le_bytes());
        for text in [&disk.volume_id, &disk.rel_path] {
            out.extend((text.len() as u16).to_le_bytes());
            out.extend(text.as_bytes());
        }
    }
    Ok(out)
}

/// Identity of a directly attached UDS disk. Revalidate session, file
/// instance, ownership epoch and content generation with CoreSAN separately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreSanPort {
    pub port: u8,
    pub kind: AhciDriveKind,
    pub volume_id: String,
    pub file_id: u64,
    pub rel_path: String,
    pub size: u64,
}

pub(crate) fn required_disks(hba: Option<&Ahci>) -> Result<Vec<CoreSanPort>, BindingError> {
    let disks = inventory(hba.ok_or(BindingError::NoCoreSanDisk)?)?;
    if !disks.iter().any(|d| d.kind == AhciDriveKind::AtaDisk) {
        return Err(BindingError::NoCoreSanDisk);
    }
    Ok(disks)
}

fn inventory(hba: &Ahci) -> Result<Vec<CoreSanPort>, BindingError> {
    if !hba.pending_io.is_empty() {
        return Err(BindingError::PendingIo);
    }
    let count = (hba.cap & 31) + 1;
    if count > hba.ports.len() as u32 || hba.pi >> count != 0 {
        return Err(BindingError::InvalidLayout);
    }
    let mut disks = Vec::new();
    for (i, p) in hba.ports.iter().enumerate() {
        let port = i as u8;
        if p.ci | p.sact | p.deferred_ci != 0 {
            return Err(BindingError::PendingIo);
        }
        let d = &p.drive;
        if d.cache.dirty_count() != 0 {
            return Err(BindingError::DirtyCache(port));
        }
        if d.present != (hba.pi & (1 << i) != 0) {
            return Err(BindingError::InvalidLayout);
        }
        if !d.present {
            continue;
        }
        if d.disk_fd != -1 || !d.disk.is_empty() {
            return Err(BindingError::NotCoreSan(port));
        }
        let backend = d
            .io_backend
            .as_deref()
            .ok_or(BindingError::NotCoreSan(port))?;
        let any: &dyn core::any::Any = backend;
        let san = any
            .downcast_ref::<SanDiskConnection>()
            .ok_or(BindingError::NotCoreSan(port))?;
        if !path_valid(&san.volume_id, &san.rel_path)
            || san.disk_size == 0
            || san.disk_size != d.total_bytes
            || san.file_id == 0
        {
            return Err(BindingError::Identity(port));
        }
        if disks.iter().any(|d: &CoreSanPort| {
            d.volume_id == san.volume_id && (d.file_id == san.file_id || d.rel_path == san.rel_path)
        }) {
            return Err(BindingError::Identity(port));
        }
        disks.push(CoreSanPort {
            port,
            kind: d.kind,
            volume_id: san.volume_id.clone(),
            rel_path: san.rel_path.clone(),
            file_id: san.file_id,
            size: san.disk_size,
        });
    }
    Ok(disks)
}

pub(crate) fn verify(
    frame: &[u8],
    controller: Option<&Ahci>,
    g: Generation,
) -> Result<(), BindingError> {
    let expected = encode(controller, g)?;
    if frame.get(..12) != Some(&expected[..12]) {
        return Err(BindingError::Version);
    }
    if frame.get(12..44) != Some(&expected[12..44]) {
        return Err(BindingError::Generation);
    }
    if frame != expected {
        return Err(BindingError::Mismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const G: Generation = Generation {
        stream: crate::checkpoint::Stream {
            id: [2; 16],
            epoch: 4,
        },
        sequence: 1,
    };

    #[test]
    fn dirty_cache_below_flush_threshold_blocks_capture() {
        let mut h = Ahci::new(6);
        h.attach_disk(2, vec![0; 4096], AhciDriveKind::AtaDisk);
        h.configure_cache(2, 1, crate::devices::disk_cache::CacheMode::WriteBack);
        assert!(h.ports[2].drive.cache.write(0, &[1; 4096]));
        assert!(!h.any_cache_needs_flush());
        assert_eq!(encode(Some(&h), G), Err(BindingError::DirtyCache(2)));
    }

    #[test]
    fn rejects_non_coresan_and_incomplete_io() {
        let mut h = Ahci::new(6);
        assert_eq!(required_disks(None), Err(BindingError::NoCoreSanDisk));
        assert_eq!(required_disks(Some(&h)), Err(BindingError::NoCoreSanDisk));
        for field in [0, 1, 2] {
            let p = &mut h.ports[2];
            match field {
                0 => p.ci = 1,
                1 => p.deferred_ci = 1,
                _ => p.sact = 1,
            }
            assert_eq!(encode(Some(&h), G), Err(BindingError::PendingIo));
            h.ports[2] = super::super::AhciPort::new();
        }
        h.attach_disk(2, vec![0; 512], AhciDriveKind::AtaDisk);
        assert_eq!(encode(Some(&h), G), Err(BindingError::NotCoreSan(2)));
        let mut h = Ahci::new(2);
        h.attach_disk_fd(2, -1, 512, AhciDriveKind::AtaDisk);
        assert_eq!(encode(Some(&h), G), Err(BindingError::InvalidLayout));
        for path in [
            "",
            "../disk",
            "a/../disk",
            "/disk",
            "x//disk",
            "./disk",
            "x\\y",
            "a\0b",
        ] {
            assert!(!path_valid("hv", path));
        }
    }

    /// Only run under the disposable Debian helper with an isolated vmm-san.
    #[test]
    #[ignore = "requires guest-only CoreSAN service and ephemeral disk"]
    fn guest_coresan_ahci_binding() {
        assert_eq!(
            std::env::current_dir().unwrap(),
            std::path::Path::new("/lab")
        );
        assert_eq!(
            std::fs::read_to_string("/sys/block/vdb/ro").unwrap().trim(),
            "1"
        );
        assert_eq!(std::fs::read_dir("/sys/class/net").unwrap().count(), 1);
        let id = "hv-test";
        let path = "disk.raw";
        let open = || SanDiskConnection::open(id, path).unwrap();
        let conn = open();
        let size = conn.disk_size;
        assert_eq!(size, 8192);
        let payload = b"CoreVM-Hypervisor";
        conn.pwrite(payload, 4093).unwrap();
        conn.flush().unwrap();
        let mut src = Ahci::new(6);
        src.attach_san_backend(2, size, Box::new(conn));
        let disks = required_disks(Some(&src)).unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].port, 2);
        assert_eq!(disks[0].rel_path, path);
        assert_eq!(disks[0].volume_id, id);
        assert_eq!(disks[0].size, size);
        let frame = encode(Some(&src), G).unwrap();
        drop(src);
        let mut dst = Ahci::new(6);
        let conn = open();
        let mut buf = [0; 17];
        assert_eq!(conn.pread(&mut buf, 4093).unwrap(), payload.len());
        assert_eq!(&buf, payload);
        dst.attach_san_backend(2, size, Box::new(conn));
        verify(&frame, Some(&dst), G).unwrap();
        assert_eq!(disks, required_disks(Some(&dst)).unwrap());
        for i in [8, 12, 36, 44, 45, 49, 50, 51, 59, 69, frame.len() - 1] {
            let mut bad = frame.clone();
            bad[i] ^= 1;
            assert!(verify(&bad, Some(&dst), G).is_err(), "{i}");
        }
        dst.ports[2].drive.total_bytes -= 1;
        assert_eq!(
            verify(&frame, Some(&dst), G),
            Err(BindingError::Identity(2))
        );
        dst.ports[2].drive.total_bytes = size;
        dst.ports.swap(0, 2);
        dst.pi = 1;
        assert_eq!(verify(&frame, Some(&dst), G), Err(BindingError::Mismatch));
        dst.attach_disk(1, vec![0; 512], AhciDriveKind::AtaDisk);
        assert_eq!(
            verify(&frame, Some(&dst), G),
            Err(BindingError::NotCoreSan(1))
        );
    }
}
