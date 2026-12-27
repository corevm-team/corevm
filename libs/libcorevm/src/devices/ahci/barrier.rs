//! Cold-transfer barrier. Never opens a new socket or flushes by pathname.
use super::{inspect, required_disks, Ahci, BindingError as Error, CoreSanPort};
use crate::devices::{ahci::DiskIoBackend, disk_cache::DiskCache};

/// Process-local attachment token. Never serialize or reconstruct by path.
#[derive(Clone, Debug)]
pub struct CoreSanPlan {
    pub(super) ports: Vec<CoreSanPort>,
    attachment: std::sync::Arc<()>,
}
impl CoreSanPlan {
    pub fn ports(&self) -> &[CoreSanPort] {
        &self.ports
    }
}

pub(crate) fn plan(hba: Option<&Ahci>) -> Result<CoreSanPlan, Error> {
    let hba = hba.ok_or(Error::NoCoreSanDisk)?;
    let ports = inspect(hba, true)?;
    if !ports
        .iter()
        .any(|d| d.kind == super::AhciDriveKind::AtaDisk)
    {
        return Err(Error::NoCoreSanDisk);
    }
    Ok(CoreSanPlan {
        ports,
        attachment: hba.attachment.clone(),
    })
}

fn drain(
    cache: &mut DiskCache,
    disk: &dyn DiskIoBackend,
    port: u8,
    size: u64,
    active: &impl Fn() -> bool,
) -> Result<(), Error> {
    cache.checkpoint_drain(
        |offset, data| {
            if !active() {
                return Err(Error::Aborted);
            }
            if offset
                .checked_add(data.len() as u64)
                .is_none_or(|end| end > size)
            {
                return Err(Error::Identity(port));
            }
            disk.write_at(data, offset)
                .map_err(|_| Error::WriteFailed(port))
        },
        || {
            if !active() {
                return Err(Error::Aborted);
            }
            disk.flush().map_err(|_| Error::FlushFailed(port))
        },
    )
}

/// The registry excludes replacement throughout. Pin object identity as
/// well as the ordered metadata across provider confirmation.
pub(crate) fn barrier<T>(
    hba: &mut Ahci,
    expected: &CoreSanPlan,
    active: impl Fn() -> bool,
    confirm: impl FnOnce(&[CoreSanPort]) -> Option<T>,
    seal: impl FnOnce() -> bool,
) -> Result<T, Error> {
    let ports = plan(Some(hba))?.ports;
    if !std::sync::Arc::ptr_eq(&expected.attachment, &hba.attachment) || ports != expected.ports {
        return Err(Error::Mismatch);
    }
    let mut connections = Vec::with_capacity(ports.len());
    for p in &ports {
        let drive = &mut hba.ports[p.port as usize].drive;
        let disk = drive
            .io_backend
            .as_deref()
            .ok_or(Error::NotCoreSan(p.port))?;
        connections.push(std::ptr::from_ref(disk));
        drain(&mut drive.cache, disk, p.port, p.size, &active)?;
    }
    if !active() {
        return Err(Error::Aborted);
    }
    let receipt = confirm(&ports).ok_or(Error::Aborted)?;
    if required_disks(Some(hba))? != ports
        || ports.iter().zip(connections).any(|(p, old)| {
            hba.ports[p.port as usize]
                .drive
                .io_backend
                .as_deref()
                .is_none_or(|disk| !std::ptr::addr_eq(old, disk))
        })
    {
        return Err(Error::Mismatch);
    }
    if !active() || !seal() {
        return Err(Error::Aborted);
    }
    close_all(hba, &ports, |_, disk| {
        let any: &mut dyn core::any::Any = disk;
        any.downcast_mut::<crate::san_disk::SanDiskConnection>()
            .is_some_and(|connection| connection.close_confirmed().is_ok())
    })?;
    Ok(receipt)
}

/// After sealing, no port can be returned to service. Detach every backend
/// even after a failure, retaining the first unconfirmed port for diagnosis.
fn close_all(
    hba: &mut Ahci,
    ports: &[CoreSanPort],
    mut confirm: impl FnMut(u8, &mut dyn DiskIoBackend) -> bool,
) -> Result<(), Error> {
    let mut first_failure = None;
    for p in ports {
        let backend = hba.ports[p.port as usize].drive.io_backend.take();
        if !backend.is_some_and(|mut disk| confirm(p.port, disk.as_mut())) {
            first_failure.get_or_insert(Error::CloseUnconfirmed(p.port));
        }
    }
    first_failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::disk_cache::CacheMode;
    use std::{io, sync::Mutex};

    struct Fault(Mutex<Vec<u64>>, Option<u64>);
    impl DiskIoBackend for Fault {
        fn read_at(&self, _: &mut [u8], _: u64) -> io::Result<usize> {
            unreachable!()
        }
        fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
            assert_eq!(data, &[1; 4096]);
            self.0.lock().unwrap().push(offset);
            if self.1 == Some(offset) {
                return Err(io::Error::other("write"));
            }
            Ok(())
        }
        fn flush(&self) -> io::Result<()> {
            self.0.lock().unwrap().push(u64::MAX);
            if self.1 == Some(u64::MAX) {
                return Err(io::Error::other("flush"));
            }
            Ok(())
        }
    }

    #[test]
    fn close_visits_every_port_once_and_requires_all_replies() {
        let ports = [0, 2, 5].map(|port| CoreSanPort {
            port,
            kind: if port == 2 {
                super::super::AhciDriveKind::AtapiCdrom
            } else {
                super::super::AhciDriveKind::AtaDisk
            },
            volume_id: "fixture".into(),
            file_id: u64::from(port) + 1,
            rel_path: format!("disk-{port}"),
            size: 8192,
        });
        // Cover every combination of rejected replies, including multiple
        // failures, a failing first or last port, and complete success.
        for failures in 0u8..8 {
            let mut hba = Ahci::new(6);
            for p in &ports {
                let fault = Box::new(Fault(Mutex::default(), None));
                if p.port == 2 {
                    hba.attach_san_cdrom(p.port as usize, p.size, fault);
                } else {
                    hba.attach_san_backend(p.port as usize, p.size, fault);
                }
            }
            let mut calls = Vec::new();
            let result = close_all(&mut hba, &ports, |port, _| {
                let bit = 1 << calls.len();
                calls.push(port);
                failures & bit == 0
            });
            assert_eq!(calls, [0, 2, 5]);
            let expected = if failures == 0 {
                Ok(())
            } else {
                Err(Error::CloseUnconfirmed(
                    calls[failures.trailing_zeros() as usize],
                ))
            };
            assert_eq!(result, expected);
            assert!(hba.ports.iter().all(|p| p.drive.io_backend.is_none()));
            assert_eq!(
                close_all(&mut hba, &ports, |_, _| panic!("duplicate CLOSE")),
                Err(Error::CloseUnconfirmed(0))
            );
        }
    }

    #[test]
    fn failed_write_flush_or_cancel_retains_dirty_blocks() {
        for failure in [Some(4096), Some(u64::MAX), None] {
            let mut cache = DiskCache::new(1, CacheMode::WriteBack);
            for offset in [4096, 0] {
                assert!(cache.write(offset, &[1; 4096]));
            }
            let fault = Fault(Mutex::default(), failure);
            let result = drain(&mut cache, &fault, 2, 8192, &|| {
                failure.is_some() || fault.0.lock().unwrap().is_empty()
            });
            match failure {
                Some(4096) => assert_eq!(result, Err(Error::WriteFailed(2))),
                Some(_) => assert_eq!(result, Err(Error::FlushFailed(2))),
                None => assert_eq!(result, Err(Error::Aborted)),
            }
            assert_eq!(cache.dirty_count(), 2);
            let retry = Fault(Mutex::default(), None);
            drain(&mut cache, &retry, 2, 8192, &|| true).unwrap();
            assert_eq!(cache.dirty_count(), 0);
            drain(&mut cache, &retry, 2, 8192, &|| true).unwrap();
            assert_eq!(*retry.0.lock().unwrap(), [0, 4096, u64::MAX, u64::MAX]);
        }
    }

    #[test]
    fn rejects_dispatched_io_cache_loss_and_out_of_range_writes() {
        let mut h = Ahci::new(6);
        h.dispatched_io = 1;
        assert_eq!(plan(Some(&h)).unwrap_err(), (Error::PendingIo));
        h.dispatched_io = 0;
        h.configure_cache(1, 1, CacheMode::WriteBack);
        let c = &mut h.ports[1].drive.cache;
        assert!(c.write(4096, &[1; 4096]));
        let fault = Fault(Mutex::default(), None);
        assert_eq!(drain(c, &fault, 1, 8191, &|| true), Err(Error::Identity(1)));
        assert!(fault.0.lock().unwrap().is_empty());
        h.configure_cache(1, 0, CacheMode::None);
        assert_eq!(plan(Some(&h)).unwrap_err(), (Error::UncertainIo(1)));
    }
}
