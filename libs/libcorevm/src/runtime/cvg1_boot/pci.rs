//! Test-only PCI observation on the single BSP. Do not write MMIO selectors,
//! read ISR, signal the worker or ask a guest to reveal arbitrary device data.
use crate::{
    devices::{bus::PciBus, chipset::ChipsetConfig, virtio_gpu::VirtioGpu},
    ffi::get_vm,
};
use std::io::Write;

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    slot: u8,
    identity: u32,
    command: u16,
    pci_status: u16,
    cap: u8,
    bar: u32,
    status: u8,
    first_status: Option<u8>,
    offered: u64,
    accepted: u64,
    queue_ready: bool,
    trace: [u64; 3],
    ahci: Option<AhciSample>,
}

#[derive(Debug, PartialEq, Eq)]
struct AhciSample {
    command: u16,
    bar5: u32,
    overlap: &'static str,
}

fn serial_sample(bus: &mut PciBus, cs: &ChipsetConfig, gpu: &VirtioGpu) -> Observation {
    let mut p = observe(bus, cs, gpu);
    let slot = cs.slots.ahci;
    let command = bus.mmcfg_read(0, slot, 0, 4, 2) as u16;
    let bar5 = bus.mmcfg_read(0, slot, 0, 0x24, 4) as u32;
    let valid = |bar: u32, length: u64| {
        let start = u64::from(bar);
        start & (length - 1) == 0
            && start >= cs.mmio.pci_mmio_start
            && start + length - 1 <= cs.mmio.pci_mmio_end
    };
    let overlap = if slot != 2
        || p.slot != 6
        || p.identity != 0x1050_1af4
        || bus.mmcfg_read(0, slot, 0, 0, 4) != 0x2922_8086
        || command == u16::MAX
        || p.command == u16::MAX
        || !valid(bar5, 0x1000)
        || !valid(p.bar, 0x4000)
    {
        "unknown"
    } else if command & p.command & 2 != 0 && (p.bar..p.bar + 0x4000).contains(&bar5) {
        // Both apertures are page aligned. Compare only active decoders.
        "active"
    } else {
        "none"
    };
    p.ahci = Some(AhciSample {
        command,
        bar5,
        overlap,
    });
    p
}

fn observe(bus: &mut PciBus, cs: &ChipsetConfig, gpu: &VirtioGpu) -> Observation {
    let slot = cs.slots.virtio_gpu;
    let mut pci = |addr, width| bus.mmcfg_read(0, slot, 0, addr, width);
    let (status, offered, accepted, queue_ready, trace) = gpu.linux_probe_snapshot();
    Observation {
        slot,
        identity: pci(0, 4) as u32,
        command: pci(4, 2) as u16,
        pci_status: pci(6, 2) as u16,
        cap: pci(0x34, 1) as u8,
        bar: pci(0x10, 4) as u32,
        status,
        first_status: gpu.first_status,
        offered,
        accepted,
        queue_ready,
        trace,
        ahci: None,
    }
}

pub(super) struct Log {
    file: std::fs::File,
    handle: u64,
    last: Option<Observation>,
    remaining: u8,
}

impl Log {
    pub(super) fn new(handle: u64) -> Self {
        let file = std::fs::File::create_new(super::path("LAB").join("pci.log")).unwrap();
        let mut log = Self {
            file,
            handle,
            last: None,
            remaining: 32,
        };
        log.sample("prepare");
        let p = log.last.as_ref().unwrap();
        assert_eq!(p.identity, 0x1050_1af4);
        assert_ne!(p.pci_status & 0x10, 0);
        assert_eq!(p.cap, 0x40);
        assert_eq!(p.bar, 0xfeb0_0000);
        assert_eq!(p.status, 0);
        assert_eq!(p.offered, 0x1_0000_0002);
        log
    }

    pub(super) fn sample(&mut self, phase: &str) {
        if self.remaining == 0 {
            return;
        }
        let Some(vm) = get_vm(self.handle) else {
            return;
        };
        // Called before launch or by this test's only vCPU between exits.
        let bus = unsafe { vm.pci_bus_ptr.as_mut() }.unwrap();
        let gpu = vm.virtio_gpu_ref().unwrap();
        let p = if phase == "serial" {
            serial_sample(bus, vm.chipset, gpu)
        } else {
            observe(bus, vm.chipset, gpu)
        };
        record(
            &mut self.file,
            &mut self.last,
            &mut self.remaining,
            phase,
            p,
        );
    }
}

fn record(
    out: &mut impl Write,
    last: &mut Option<Observation>,
    remaining: &mut u8,
    phase: &str,
    p: Observation,
) {
    // Reserve the last sample for a late transition. Emit the field once.
    let first = p
        .first_status
        .filter(|_| last.as_ref().is_none_or(|old| old.first_status.is_none()));
    if *remaining == 0 || (*remaining == 1 && p.first_status.is_none()) || last.as_ref() == Some(&p)
    {
        return;
    }
    write!(out,"{phase} slot={:02x} id={:08x} command={:04x} pci_status={:04x} cap={:02x} bar={:08x} status={:02x} offered={:016x} accepted={:016x} controlq={} feature_pages={:x} status_writes={:016x} probe_reads={:08x}",
            p.slot,p.identity,p.command,p.pci_status,p.cap,p.bar,p.status,p.offered,p.accepted,p.queue_ready,p.trace[0],p.trace[1],p.trace[2]).unwrap();
    if let Some(a) = &p.ahci {
        write!(
            out,
            " ahci_command={:04x} ahci_bar5={:08x} ahci_overlap={}",
            a.command, a.bar5, a.overlap
        )
        .unwrap();
    }
    if let Some(value) = first {
        write!(out, " first_status={value:02x}").unwrap();
    }
    writeln!(out).unwrap();
    *remaining -= 1;
    *last = Some(p);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        devices::chipset::Q35_CONFIG, memory::mmio::MmioHandler, vm::virtio_gpu_pci_device,
    };

    #[test]
    fn serial_ahci_decoding_and_first_status_share_one_sample() {
        let cs = &Q35_CONFIG;
        let mut bus = PciBus::new();
        bus.add_device(virtio_gpu_pci_device(cs));
        bus.mmcfg_write(0, 6, 0, 4, 2, 0x0103);
        bus.mmcfg_write(0, 6, 0, 0x10, 4, 0xfebf8000);
        let mut gpu = VirtioGpu::new(16);
        let read = |bus: &mut PciBus| serial_sample(bus, cs, &gpu).ahci.unwrap().overlap;
        assert_eq!(read(&mut bus), "unknown");
        let mut ahci = crate::devices::ahci::create_ahci_pci_device(0xf0000000);
        ahci.device = cs.slots.ahci;
        bus.add_device(ahci);
        for (addr, expected) in [
            (0, "unknown"),
            (0xffff_ffff, "unknown"),
            (0xfebf7000, "none"),
            (0xfebfc000, "none"),
            (0xfebf8000, "active"),
            (0xfebf9000, "active"),
            (0xfebfa000, "active"),
            (0xfebfb000, "active"),
        ] {
            bus.mmcfg_write(0, 2, 0, 0x24, 4, addr);
            assert_eq!(read(&mut bus), expected);
        }
        for slot in [2, 6] {
            bus.mmcfg_write(0, slot, 0, 4, 2, 1);
            assert_eq!(read(&mut bus), "none");
            bus.mmcfg_write(0, slot, 0, 4, 2, 3);
        }
        bus.mmcfg_write(0, 6, 0, 0x10, 4, 0xffff_ffff);
        assert_eq!(read(&mut bus), "unknown");
        bus.mmcfg_write(0, 6, 0, 0x10, 4, 0xfebf8000);
        let mut out = Vec::new();
        let mut last = None;
        let mut left = 32;
        record(
            &mut out,
            &mut last,
            &mut left,
            "attached",
            observe(&mut bus, cs, &gpu),
        );
        // Identical GPU state must not suppress the first serial observation.
        record(
            &mut out,
            &mut last,
            &mut left,
            "serial",
            serial_sample(&mut bus, cs, &gpu),
        );
        bus.mmcfg_write(0, 2, 0, 0x24, 4, 0xfebfc000);
        gpu.write(0x14, 1, 1).unwrap();
        gpu.write(0x14, 1, 0).unwrap();
        record(
            &mut out,
            &mut last,
            &mut left,
            "serial",
            serial_sample(&mut bus, cs, &gpu),
        );
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(!lines[0].contains("ahci_"));
        assert!(lines[1].ends_with(" ahci_command=0003 ahci_bar5=febfb000 ahci_overlap=active"));
        assert!(lines[2]
            .ends_with(" ahci_command=0003 ahci_bar5=febfc000 ahci_overlap=none first_status=01"));
        assert_eq!(text.matches("first_status=").count(), 1);
    }

    #[test]
    fn first_status_has_a_reserved_last_sample() {
        let mut bus = PciBus::new();
        bus.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
        let mut gpu = VirtioGpu::new(16);
        let mut out = Vec::new();
        let mut last = None;
        let mut remaining = 1;
        gpu.write(0x14, 1, 0).unwrap();
        record(
            &mut out,
            &mut last,
            &mut remaining,
            "serial",
            serial_sample(&mut bus, &Q35_CONFIG, &gpu),
        );
        assert!(out.is_empty());
        gpu.write(0x14, 1, 0x80).unwrap();
        gpu.write(0x14, 1, 0).unwrap();
        record(
            &mut out,
            &mut last,
            &mut remaining,
            "serial",
            serial_sample(&mut bus, &Q35_CONFIG, &gpu),
        );
        assert_eq!(remaining, 0);
        assert!(out.ends_with(b" first_status=80\n"));
    }

    #[test]
    fn first_status_survives_reset_and_is_logged_once() {
        let mut bus = PciBus::new();
        bus.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
        let mut gpu = VirtioGpu::new(16);
        let mut out = Vec::new();
        let mut last = None;
        let mut remaining = 32;
        for value in [0, 0] {
            gpu.write(0x14, 1, value).unwrap();
            assert_eq!(gpu.first_status, None);
        }
        // Unsupported feature masks FEATURES_OK and DRIVER_OK back to zero.
        gpu.write(0x0c, 4, 1).unwrap();
        gpu.write(0x14, 1, 0x0c).unwrap();
        assert_eq!(gpu.read(0x14, 1).unwrap(), 0);
        record(
            &mut out,
            &mut last,
            &mut remaining,
            "attached",
            observe(&mut bus, &Q35_CONFIG, &gpu),
        );
        assert_eq!(gpu.first_status, None);
        // Only ACKNOWLEDGE survives. Overwrite the entire rolling write trace
        // before the next sample, including a reset.
        for value in [0x0d, 0, 1, 3, 0, 1, 3, 0, 1, 0] {
            gpu.write(0x14, 1, value).unwrap();
            assert_eq!(gpu.first_status, Some(1));
        }
        assert_eq!(gpu.read(0x14, 1).unwrap(), 0);
        record(
            &mut out,
            &mut last,
            &mut remaining,
            "serial",
            serial_sample(&mut bus, &Q35_CONFIG, &gpu),
        );
        gpu.write(0x14, 1, 3).unwrap();
        record(
            &mut out,
            &mut last,
            &mut remaining,
            "serial",
            serial_sample(&mut bus, &Q35_CONFIG, &gpu),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("first_status=").count(), 1);
        let line = text.lines().nth(1).unwrap();
        assert!(line.contains(" status=00 ") && line.ends_with(" first_status=01"));
        assert_eq!(text.lines().count(), 3);
    }
}
