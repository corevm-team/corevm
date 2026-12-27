//! Per-VM PCI configuration. Port and ECAM frontends own separate handles.
//! Lock order: caller's IO, MMIO or device lock -> PCI. PCI is a leaf.
//! Guards never escape this module. No dispatch, IRQ, backend or callback
//! while locked. In particular PCIEXBAR never mutates the MMIO region list.
use super::{PciConfig, PciDevice, PciMmcfgHandler};
use crate::{error::Result, io::IoHandler};
use alloc::sync::Arc;
#[cfg(not(feature = "std"))]
use core::cell::{RefCell as Lock, RefMut as Guard};
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "std")]
use std::sync::{Mutex as Lock, MutexGuard as Guard};

struct Shared {
    config: Lock<PciConfig>,
    // Fast rejection for ordinary RAM. Recheck hits under the config lock.
    aperture: AtomicU64,
}

#[derive(Clone)]
pub struct PciBus(Arc<Shared>);

impl PciBus {
    pub fn new() -> Self {
        let config = PciConfig::new();
        Self(Arc::new(Shared {
            aperture: AtomicU64::new(config.pciexbar),
            config: Lock::new(config),
        }))
    }

    fn lock(&self) -> Guard<'_, PciConfig> {
        #[cfg(feature = "std")]
        {
            self.0.config.lock().expect("PCI configuration poisoned")
        }
        #[cfg(not(feature = "std"))]
        {
            self.0.config.borrow_mut()
        }
    }

    fn publish(&self, config: &PciConfig) {
        if self.0.aperture.load(Ordering::Relaxed) != config.pciexbar {
            self.0.aperture.store(config.pciexbar, Ordering::Release);
        }
    }

    pub fn add_device(&self, device: PciDevice) {
        let mut cfg = self.lock();
        cfg.add_device(device);
        self.publish(&cfg);
    }

    pub fn remove_device(&self, slot: u8) {
        self.lock().remove_device(slot);
    }

    pub fn mmcfg_read(&self, bus: u8, slot: u8, function: u8, reg: usize, size: u8) -> u64 {
        self.lock().mmcfg_read(bus, slot, function, reg, size)
    }

    pub fn mmcfg_write(&self, bus: u8, slot: u8, function: u8, reg: usize, size: u8, val: u64) {
        let mut cfg = self.lock();
        cfg.mmcfg_write(bus, slot, function, reg, size, val);
        self.publish(&cfg);
    }

    pub(crate) fn mmio_bar32(&self, slot: u8, offset: usize) -> Option<u64> {
        self.lock().mmio_bar32(slot, offset)
    }

    pub(crate) fn enabled_bar(&self, slot: u8, offset: usize) -> Option<u64> {
        let mut cfg = self.lock();
        if cfg.mmcfg_read(0, slot, 0, 4, 2) & 2 == 0 {
            return None;
        }
        cfg.mmio_bar32(slot, offset).filter(|base| *base != 0)
    }

    pub(crate) fn vga_lfb_addr(&self, slot: u8) -> u64 {
        self.lock().vga_lfb_addr(slot)
    }

    pub(crate) fn intx_level(&self, slot: u8, route: u8, pending: bool) -> (u32, bool) {
        self.lock().intx_level(slot, route, pending)
    }

    /// Read a 32-bit, single-vector MSI only when the device advertises it.
    pub(crate) fn msi(&self, slot: u8, cap: usize) -> Option<(u32, u32)> {
        let mut cfg = self.lock();
        if cfg.mmcfg_read(0, slot, 0, cap, 1) != 5
            || cfg.mmcfg_read(0, slot, 0, cap + 2, 2) & 1 == 0
        {
            return None;
        }
        Some((
            cfg.mmcfg_read(0, slot, 0, cap + 4, 4) as u32,
            cfg.mmcfg_read(0, slot, 0, cap + 8, 2) as u32,
        ))
    }

    fn window(raw: u64) -> Option<(u64, u64)> {
        let length = (raw >> 1) & 3;
        if raw & 1 == 0 || length == 3 {
            return None;
        }
        let size = 0x1000_0000 >> length;
        let base = raw & !(size - 1);
        (base != 0).then_some((base, size))
    }

    pub(crate) fn ecam_window(&self) -> Option<(u64, u64)> {
        Self::window(self.0.aperture.load(Ordering::Acquire))
    }

    pub(crate) fn ecam(&self, addr: u64, size: u8, write: Option<u64>) -> Option<u64> {
        let (base, span) = self.ecam_window()?;
        if addr.wrapping_sub(base) >= span {
            return None;
        }
        let mut cfg = self.lock();
        let (base, span) = Self::window(cfg.pciexbar)?;
        let offset = addr.checked_sub(base)?;
        if offset >= span {
            return None;
        }
        let (bus, slot, function, reg) = PciMmcfgHandler::decode_offset(offset);
        let value = match write {
            Some(val) => {
                cfg.mmcfg_write(bus, slot, function, reg, size, val);
                self.publish(&cfg);
                0
            }
            None => cfg.mmcfg_read(bus, slot, function, reg, size),
        };
        Some(value)
    }

    fn port_read(&self, cpu: usize, port: u16, size: u8) -> Result<u32> {
        self.lock().port_read(cpu, port, size)
    }

    fn port_write(&self, cpu: usize, port: u16, size: u8, val: u32) -> Result<()> {
        let mut cfg = self.lock();
        cfg.port_write(cpu, port, size, val)?;
        self.publish(&cfg);
        Ok(())
    }
}

impl IoHandler for PciBus {
    fn read(&mut self, port: u16, size: u8) -> Result<u32> {
        self.port_read(crate::ffi::current_io_vcpu() as usize, port, size)
    }

    fn write(&mut self, port: u16, size: u8, val: u32) -> Result<()> {
        self.port_write(crate::ffi::current_io_vcpu() as usize, port, size, val)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests;
