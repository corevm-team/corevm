#[path = "barrier.rs"]
pub(crate) mod barrier;
// Compare the actual AHCI attachments without serializing file descriptors,
// reconnecting disks or changing leases. This is not a replication receipt.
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
    UncertainIo(u8),
    WriteFailed(u8),
    FlushFailed(u8),
    Aborted,
    CloseUnconfirmed(u8),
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
    inspect(hba, false)
}

// A file ID is local to a volume. A second OPEN may also return a
// different ID for the same path. Neither alias is a separate attachment.
fn push_unique(disks: &mut Vec<CoreSanPort>, disk: CoreSanPort) -> Result<(), BindingError> {
    if disks.iter().any(|d| {
        d.volume_id == disk.volume_id && (d.file_id == disk.file_id || d.rel_path == disk.rel_path)
    }) {
        return Err(BindingError::Identity(disk.port));
    }
    disks.push(disk);
    Ok(())
}

fn inspect(hba: &Ahci, allow_dirty: bool) -> Result<Vec<CoreSanPort>, BindingError> {
    if hba.dispatched_io != 0 || !hba.pending_io.is_empty() {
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
        if d.cache.uncertain {
            return Err(BindingError::UncertainIo(port));
        }
        if d.cache.dirty_count() != 0
            && (!allow_dirty || !d.present || d.kind != AhciDriveKind::AtaDisk)
        {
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
        push_unique(
            &mut disks,
            CoreSanPort {
                port,
                kind: d.kind,
                volume_id: san.volume_id.clone(),
                rel_path: san.rel_path.clone(),
                file_id: san.file_id,
                size: san.disk_size,
            },
        )?;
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

/// Exercise the real queue and completion bookkeeping without disk access.
/// The failed completion is intentional and must never establish durability.
#[cfg(test)]
pub(crate) fn cancel_during_dispatch(cancel: impl FnOnce()) {
    let mut guest = [0u8; 512];
    let mut hba = Ahci::new(1);
    hba.set_guest_memory(guest.as_mut_ptr(), guest.len());
    hba.pending_io.push(super::DeferredIo {
        fd: -1,
        disk_offset: 0,
        buf: Vec::new(),
        is_write: false,
        is_flush: true,
        failed: false,
        port_idx: 0,
        slot: 0,
        cmd_hdr_addr: 32,
        prdt_base: 0,
        prdtl: 0,
        total: 0,
        io_backend: None,
    });
    let mut pending = hba.take_pending_io();
    assert_eq!(inventory(&hba), Err(BindingError::PendingIo));
    cancel();
    assert_eq!(inventory(&hba), Err(BindingError::PendingIo));
    pending[0].failed = true;
    hba.complete_io(&pending[0]);
    assert_eq!(inventory(&hba), Err(BindingError::UncertainIo(0)));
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
    fn native_san_slot_rejects_missing_or_occupied_port() {
        let mut hba = Ahci::new(2);
        assert!(hba.check_san_slot(1).is_ok());
        assert!(hba.check_san_slot(2).is_err());
        assert!(hba.check_san_slot(usize::MAX).is_err());
        hba.attach_disk(1, vec![0; 512], AhciDriveKind::AtapiCdrom);
        assert!(hba.check_san_slot(1).is_err());
        assert!(hba.check_san_slot(0).is_ok());
    }

    #[test]
    fn native_san_inventory_rejects_handle_and_path_aliases_across_slots() {
        let first = CoreSanPort {
            port: 0,
            kind: AhciDriveKind::AtaDisk,
            volume_id: "a".into(),
            file_id: 7,
            rel_path: "disk.raw".into(),
            size: 4096,
        };
        let mut disks = vec![first.clone()];
        for (port, kind) in [(1, AhciDriveKind::AtapiCdrom), (2, AhciDriveKind::AtaDisk)] {
            for (file_id, path) in [(7, "other.raw"), (8, "disk.raw"), (7, "disk.raw")] {
                let alias = CoreSanPort {
                    port,
                    kind,
                    file_id,
                    rel_path: path.into(),
                    ..first.clone()
                };
                assert_eq!(
                    push_unique(&mut disks, alias),
                    Err(BindingError::Identity(port))
                );
                assert_eq!(disks, [first.clone()]);
            }
        }
        // Separate volumes have independent file ID and path namespaces.
        let other = CoreSanPort {
            port: 2,
            volume_id: "b".into(),
            ..first
        };
        push_unique(&mut disks, other).unwrap();
        assert_eq!(disks.len(), 2);
    }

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
        src.configure_cache(2, 1, crate::devices::disk_cache::CacheMode::WriteBack);
        let mut block = [0x5a; 4096];
        block[4093..].copy_from_slice(&payload[..3]);
        assert!(src.ports[2].drive.cache.write(0, &block));
        let plan = barrier::plan(Some(&src)).unwrap();
        assert_eq!(plan.ports(), disks);
        let mut wrong = plan.clone();
        wrong.ports[0].file_id ^= 1;
        assert_eq!(
            barrier::barrier::<()>(&mut src, &wrong, || true, |_| panic!(), || panic!()),
            Err(BindingError::Mismatch)
        );
        assert_eq!(src.ports[2].drive.cache.dirty_count(), 1);
        assert_eq!(
            barrier::barrier::<()>(
                &mut src,
                &plan,
                || true,
                |actual| {
                    assert_eq!(actual, disks);
                    None
                },
                || panic!()
            ),
            Err(BindingError::Aborted)
        );
        assert_eq!(src.ports[2].drive.cache.dirty_count(), 0);
        let mut readback = [0; 4096];
        assert_eq!(
            src.ports[2]
                .drive
                .io_backend
                .as_ref()
                .unwrap()
                .read_at(&mut readback, 0)
                .unwrap(),
            block.len()
        );
        assert_eq!(readback, block);
        let frame = encode(Some(&src), G).unwrap();
        assert_eq!(
            barrier::barrier(&mut src, &plan, || true, |_| Some(()), || false),
            Err(BindingError::Aborted)
        );
        assert_eq!(required_disks(Some(&src)).unwrap(), disks);
        assert_eq!(
            barrier::barrier(&mut src, &plan, || true, |_| Some(()), || true),
            Ok(())
        );
        assert!(src.ports[2].drive.io_backend.is_none());
        drop(src);
        let mut dst = Ahci::new(6);
        let conn = open();
        let mut buf = [0; 17];
        assert_eq!(conn.pread(&mut buf, 4093).unwrap(), payload.len());
        assert_eq!(&buf, payload);
        readback.fill(0);
        assert_eq!(conn.pread(&mut readback, 0).unwrap(), block.len());
        assert_eq!(readback, block);
        dst.attach_san_backend(2, size, Box::new(conn));
        verify(&frame, Some(&dst), G).unwrap();
        assert_eq!(
            barrier::barrier::<()>(&mut dst, &plan, || true, |_| panic!(), || panic!()),
            Err(BindingError::Mismatch)
        );
        assert_eq!(disks, required_disks(Some(&dst)).unwrap());
        for i in [8, 12, 36, 44, 45, 49, 50, 51, 59, 69, frame.len() - 1] {
            let mut bad = frame.clone();
            bad[i] ^= 1;
            assert!(verify(&bad, Some(&dst), G).is_err(), "{i}");
        }
        let current = barrier::plan(Some(&dst)).unwrap();
        // A separate pair of real sessions can lose the service between
        // FLUSH and CLOSE while the first disk is still open for the FLUSH test.
        let pair = || {
            let mut hba = Ahci::new(6);
            let ata = SanDiskConnection::open(id, "close.raw").unwrap();
            let atapi = SanDiskConnection::open(id, "close.iso").unwrap();
            hba.attach_san_backend(0, ata.disk_size, Box::new(ata));
            hba.attach_san_cdrom(4, atapi.disk_size, Box::new(atapi));
            hba
        };
        let mut both = pair();
        let both_plan = barrier::plan(Some(&both)).unwrap();
        assert_eq!(
            barrier::barrier(
                &mut both,
                &both_plan,
                || true,
                |ports| Some(ports.len()),
                || true
            ),
            Ok(2)
        );
        assert!(both.ports.iter().all(|p| p.drive.io_backend.is_none()));
        let mut lost = pair();
        let lost_plan = barrier::plan(Some(&lost)).unwrap();
        let outcome = barrier::barrier(
            &mut lost,
            &lost_plan,
            || true,
            |_| {
                std::fs::write("/lab/stop-for-flush", b"").unwrap();
                for _ in 0..200 {
                    if std::path::Path::new("/lab/service-ended").exists() {
                        return Some(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                panic!("test service did not exit");
            },
            || true,
        );
        assert_eq!(outcome, Err(BindingError::CloseUnconfirmed(0)));
        assert!(lost.ports.iter().all(|p| p.drive.io_backend.is_none()));
        assert_eq!(
            barrier::barrier::<()>(&mut dst, &current, || true, |_| panic!(), || panic!()),
            Err(BindingError::FlushFailed(2))
        );
        assert!(dst.ports[2].drive.io_backend.is_some());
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
