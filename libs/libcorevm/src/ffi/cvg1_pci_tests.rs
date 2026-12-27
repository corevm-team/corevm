//! Exercise the actual PCI descriptor and BAR lookup used by the Linux fixture.
//! No backend, guest RAM, host renderer or KVM device is needed.
use super::PciMmioRouter;
use crate::{
    devices::{bus::PciBus, chipset::Q35_CONFIG, virtio_gpu::VirtioGpu},
    io::IoHandler,
    memory::mmio::MmioHandler,
    vm::virtio_gpu_pci_device,
};
use std::os::unix::net::UnixStream;

fn config(bus: &mut PciBus, reg: u32) {
    bus.write(0xcf8, 4, 0x8000_0000 | (6 << 11) | reg).unwrap();
}

#[test]
fn q35_seabios_config_cycles_preserve_the_capability_list() {
    let mut bus = PciBus::new();
    bus.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
    config(&mut bus, 0);
    assert_eq!(bus.read(0xcfc, 4).unwrap(), 0x1050_1af4);
    config(&mut bus, 4);
    bus.write(0xcfc, 4, 7).unwrap();
    assert_eq!(bus.read(0xcfe, 2).unwrap() & 16, 16);
    bus.mmcfg_write(0, 6, 0, 6, 2, 0);
    assert_eq!(bus.read(0xcfe, 2).unwrap() & 16, 16);
    config(&mut bus, 0x10);
    assert_eq!(bus.read(0xcfc, 4).unwrap(), 0xfeb0_0000);
    bus.write(0xcfc, 4, u32::MAX).unwrap();
    assert_eq!(bus.read(0xcfc, 4).unwrap(), 0xffff_c000);
    bus.write(0xcfc, 4, 0xfebf_8000).unwrap();
    assert_eq!(bus.mmcfg_read(0, 6, 0, 0x10, 4), 0xfebf_8000);
    config(&mut bus, 0x34);
    let mut next = bus.read(0xcfc, 1).unwrap();
    for (kind, offset, len) in [(1, 0, 64), (2, 0x1000, 4), (3, 0x2000, 4), (4, 0x3000, 64)] {
        config(&mut bus, next);
        let header = bus.read(0xcfc, 4).unwrap();
        assert_eq!(header & 255, 9);
        assert_eq!(header >> 24, kind);
        config(&mut bus, next + 4);
        assert_eq!(bus.read(0xcfc, 1).unwrap(), 0);
        config(&mut bus, next + 8);
        assert_eq!(bus.read(0xcfc, 4).unwrap(), offset);
        config(&mut bus, next + 12);
        assert_eq!(bus.read(0xcfc, 4).unwrap(), len);
        next = (header >> 8) & 255;
    }
    assert_eq!(next, 0);
}

#[test]
fn linux_bar_relocation_reset_features_and_probe_before_driver_ok() {
    let mut bus = PciBus::new();
    bus.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
    let mut gpu = VirtioGpu::new(16);
    let mut router = PciMmioRouter {
        deferred: None,
        chipset: &Q35_CONFIG,
        pci_bus: &mut bus,
        virtio_gpu: &mut gpu,
        ahci: std::ptr::null_mut(),
        svga: std::ptr::null_mut(),
        e1000: None,
        intel_gpu: std::ptr::null_mut(),
        virtio_net: std::ptr::null_mut(),
        virtio_kbd: std::ptr::null_mut(),
        virtio_tablet: std::ptr::null_mut(),
    };
    assert_eq!(gpu.linux_probe_snapshot().1, 0x1_0000_0002);
    let (client, peer) = UnixStream::pair().unwrap();
    gpu.attach_cvg1_stream(client).unwrap();
    for base in [0xfebf_8000u64, 0xe800_0000, 0xfebe_0000] {
        bus.mmcfg_write(0, 6, 0, 0x10, 4, base);
        assert!(router.gpu_window(0xfeb0_0000, 1).is_none());
        assert!(router.gpu_window(base + 0x3fff, 2).is_none());
        bus.mmcfg_write(0, 6, 0, 4, 2, 0);
        assert!(router.gpu_window(base, 4).is_none());
        bus.mmcfg_write(0, 6, 0, 4, 2, 6);
        let mut mmio = |offset: u64, size: u8, val: Option<u64>| {
            let (dev, addr) = router.gpu_window(base + offset, size).unwrap();
            assert_eq!(addr, offset);
            if let Some(v) = val {
                dev.write(addr, size, v).unwrap();
            }
            dev.read(addr, size).unwrap()
        };
        for s in [0, 1, 3] {
            assert_eq!(mmio(0x14, 1, Some(s)), s);
        }
        for (page, offered, chosen) in [(1, 1, 1), (0, 0x800002, 0x800000)] {
            mmio(0, 4, Some(page));
            assert_eq!(mmio(4, 4, None), offered);
            mmio(8, 4, Some(page));
            mmio(12, 4, Some(chosen));
        }
        assert_eq!(mmio(0x3010, 4, None), 0);
        assert_eq!(mmio(0x14, 1, Some(11)), 11);
        let block: Vec<_> = (0..32).map(|i| mmio(0x3010 + i, 1, None) as u8).collect();
        assert_eq!(&block[..4], b"CVG1");
        assert_eq!(mmio(0x18, 2, None), 256);
        assert_eq!(mmio(0x1c, 2, Some(1)), 1);
        assert_eq!(mmio(0x14, 1, Some(15)), 15);
        let (status, offered, accepted, ready, trace) = gpu.linux_probe_snapshot();
        assert_eq!(
            (status, offered, accepted, ready),
            (15, 0x1_0080_0002, 0x1_0080_0000, true)
        );
        assert_eq!(trace[0], 3);
        assert_eq!(trace[2], 0xffff_ffff);
    }
    drop(peer);
    assert_eq!(gpu.linux_probe_snapshot().1, 0x1_0000_0002);
}

/// Replay the values from the CPU-only BAR diagnostic, using the guest
/// interfaces rather than reading the model's config_space array.
#[test]
fn linux_config_widths_match_through_ecam_and_port_io() {
    use crate::{devices::bus::PciMmcfgHandler, io::IoDispatch, memory::mmio::MmioDispatch};

    let mut pci = Box::new(PciBus::new());
    pci.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
    let mut mmio = MmioDispatch::new();
    let base = Q35_CONFIG.mmio.pci_mmconfig_base;
    mmio.register(base, 0x1000_0000, Box::new(PciMmcfgHandler::new(&mut *pci)));
    let mut io = IoDispatch::new();
    io.register(0xcf8, 8, pci);
    let bdf = base + (6 << 15);
    let region = mmio.find(bdf).unwrap();
    let start = bdf - region.base;
    let ecam = &mut region.handler;

    // Cross-check one write in each direction and the function decoder.
    io.port_out(0xcf8, 4, 0x8000_3010).unwrap();
    io.port_out(0xcfc, 4, 0xfebf_4000).unwrap();
    assert_eq!(ecam.read(start + 0x10, 4).unwrap(), 0xfebf_4000);
    ecam.write(start + 4, 2, 0x0103).unwrap();
    io.port_out(0xcf8, 4, 0x8000_3004).unwrap();
    assert_eq!(io.port_in(0xcfc, 4).unwrap(), 0x0010_0103);

    // Independent wire values. Byte 2 is the PCI descriptor length,
    // byte 3 the virtio type, byte 4 the BAR. Window length is at +12.
    let expected = [
        (0x00, 0x1050_1af4u32),
        (0x04, 0x0010_0103),
        (0x08, 0x0300_0001),
        (0x10, 0xfebf_4000),
        (0x34, 0x40),
        (0x40, 0x0110_5409),
        (0x44, 0),
        (0x48, 0),
        (0x4c, 64),
        (0x54, 0x0214_6c09),
        (0x58, 0),
        (0x5c, 0x1000),
        (0x60, 4),
        (0x64, 0),
        (0x6c, 0x0310_8009),
        (0x70, 0),
        (0x74, 0x2000),
        (0x78, 4),
        (0x80, 0x0410_0009),
        (0x84, 0),
        (0x88, 0x3000),
        (0x8c, 64),
    ];
    for width in [1u8, 2, 4] {
        let mask = u32::MAX >> (32 - 8 * width);
        for (reg, word) in expected {
            io.port_out(0xcf8, 4, 0x8000_3000 | reg).unwrap();
            for lane in (0..4).step_by(width as usize) {
                let want = (word >> (8 * lane)) & mask;
                let port = io.port_in(0xcfc + lane as u16, width).unwrap();
                let addr = start + u64::from(reg) + lane as u64;
                let actual = ecam.read(addr, width).unwrap();
                assert_eq!(port, want, "CFC {reg:#x}+{lane} width={width}");
                assert_eq!(
                    actual,
                    u64::from(want),
                    "ECAM {reg:#x}+{lane} width={width}"
                );
            }
        }
        // A missing function or extended register must not alias function 0.
        for delta in [0x1000, 0x8000, 0x100000, 0x100] {
            assert_eq!(
                ecam.read(start + delta + 0x40, width).unwrap(),
                u64::from(mask)
            );
        }
    }
    // Follow the actual next pointers, reading the two separate byte
    // fields exactly as the modern PCI probe does.
    let mut next = ecam.read(start + 0x34, 1).unwrap();
    for (offset, kind, len) in [(0x40, 1, 16), (0x54, 2, 20), (0x6c, 3, 16), (0x80, 4, 16)] {
        assert_eq!(next, offset);
        let at = start + next;
        let size = ecam.read(at + 2, 1).unwrap();
        let ty = ecam.read(at + 3, 1).unwrap();
        let bar = ecam.read(at + 4, 1).unwrap();
        assert_eq!((size, ty, bar), (len, kind, 0));
        next = ecam.read(at + 1, 1).unwrap();
        eprintln!("ECAM cap={offset:02x} type={ty} len={size} bar={bar} next={next:02x}");
    }
    assert_eq!(next, 0);
}

/// Reproduce cpu-p_hagikr up to its last sample, then issue the modern
/// transport accesses locally. No guest, worker or direct config_space reads.
#[test]
fn linux_relocated_capabilities_route_from_pci_config_to_device() {
    use crate::devices::bus::PciMmcfgHandler;

    let mut bus = Box::new(PciBus::new());
    bus.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
    let mut gpu = VirtioGpu::new(16);
    let (client, _peer) = UnixStream::pair().unwrap();
    gpu.attach_cvg1_stream(client).unwrap();
    assert_eq!(gpu.read(4, 4).unwrap(), 0x800002); // attachment self-check

    // BIOS configuration mechanism 1, then PCI sizing with decoding off.
    config(&mut bus, 0x10);
    assert_eq!(bus.read(0xcfc, 4).unwrap(), 0xfeb0_0000);
    bus.write(0xcfc, 4, 0xfebf_4000).unwrap();
    config(&mut bus, 4);
    bus.write(0xcfc, 2, 0x0103).unwrap();
    let ptr = &mut *bus as *mut PciBus;
    let mut ecam = PciMmcfgHandler::new(&bus);
    let bdf = 6 << 15;
    let mut router = PciMmioRouter {
        deferred: None,
        chipset: &Q35_CONFIG,
        pci_bus: ptr,
        virtio_gpu: &mut gpu,
        ahci: std::ptr::null_mut(),
        svga: std::ptr::null_mut(),
        e1000: None,
        intel_gpu: std::ptr::null_mut(),
        virtio_net: std::ptr::null_mut(),
        virtio_kbd: std::ptr::null_mut(),
        virtio_tablet: std::ptr::null_mut(),
    };
    let command = ecam.read(bdf + 4, 2).unwrap();
    let base = ecam.read(bdf + 0x10, 4).unwrap();
    assert_eq!((command, base), (0x0103, 0xfebf_4000));
    ecam.write(bdf + 4, 2, command & !3).unwrap();
    assert!(router.gpu_window(base, 1).is_none());
    ecam.write(bdf + 0x10, 4, 0xffff_ffff).unwrap();
    let mask = ecam.read(bdf + 0x10, 4).unwrap() as u32;
    let span = u64::from(mask.wrapping_neg());
    assert_eq!(span, 0x4000);
    ecam.write(bdf + 0x10, 4, base).unwrap();
    ecam.write(bdf + 4, 2, command).unwrap();
    assert!(router.gpu_window(0xfeb0_0000, 1).is_none());
    assert!(router.gpu_window(base + span - 1, 2).is_none());
    assert!(router.gpu_window(base + span, 1).is_none());

    // Cross-check every ECAM field through the same BDF's CFC lanes.
    let mut cfg = |reg: u64, size: u8| {
        let v = ecam.read(bdf + reg, size).unwrap();
        // The boxed bus remains live. ECAM has returned and all accesses
        // through this pointer, including the router's, are sequential.
        let bus = unsafe { &mut *ptr };
        config(bus, reg as u32 & !3);
        assert_eq!(
            v,
            u64::from(bus.read(0xcfc + (reg & 3) as u16, size).unwrap())
        );
        v
    };
    assert_eq!(cfg(0, 4), 0x1050_1af4);
    assert_eq!(cfg(4, 4), 0x0010_0103);
    assert_eq!(cfg(0x0e, 1) & 0x7f, 0);
    assert_eq!(cfg(0x2c, 4), 0x1100_1af4);
    let mut cap = cfg(0x34, 1);
    let mut regions = [0; 4];
    let mut multiplier = None;
    for _ in 0..4 {
        assert!((0x40..=0xf0).contains(&cap) && cap & 3 == 0);
        assert_eq!(cfg(cap, 1), 9);
        let kind = cfg(cap + 3, 1);
        assert!((1..=4).contains(&kind));
        let i = kind as usize - 1;
        assert_eq!(regions[i], 0);
        assert_eq!(cfg(cap + 2, 1), if kind == 2 { 20 } else { 16 });
        let bar = cfg(cap + 4, 1);
        assert_eq!(bar, 0);
        let resource = cfg(0x10 + 4 * bar, 4);
        assert_eq!(resource, base);
        let offset = cfg(cap + 8, 4);
        let length = cfg(cap + 12, 4);
        assert_eq!(offset, [0, 0x1000, 0x2000, 0x3000][i]);
        assert_eq!(length, [64, 4, 4, 64][i]);
        assert!(offset + length <= span);
        let addr = resource + offset;
        regions[i] = addr;
        for byte in 0..length {
            let (_, decoded) = router.gpu_window(addr + byte, 1).unwrap();
            assert_eq!(decoded, offset + byte);
        }
        if kind == 2 {
            multiplier = Some(cfg(cap + 16, 4));
        }
        eprintln!("type={kind} bar={bar} addr={addr:08x} len={length}");
        cap = cfg(cap + 1, 1);
    }
    assert_eq!(cap, 0);
    let [common, notify, isr, device] = regions;
    assert_eq!(multiplier, Some(0));
    let (assigned, _) = router.gpu_window(common, 1).unwrap();
    let (status, offered, accepted, ready, trace) = assigned.linux_probe_snapshot();
    assert_eq!(
        (status, offered, accepted, ready, trace),
        (0, 0x1_0080_0002, 0, false, [1, 0, 0])
    );
    assert_eq!(assigned.first_status, None);

    // From here on this is a controlled probe beyond the guest's last sample.
    assigned.isr_status = 3;
    let mut access = |addr, width, write: Option<u64>| {
        let (dev, reg) = router.gpu_window(addr, width).unwrap();
        assert_eq!(reg, addr - base);
        if let Some(value) = write {
            dev.write(reg, width, value).unwrap();
        }
        dev.read(reg, width).unwrap()
    };
    assert_eq!(access(isr, 1, None), 3);
    assert_eq!(access(isr, 1, None), 0);
    assert_eq!(access(device + 8, 4, None), 1);
    assert_eq!(access(common + 0x12, 2, None), 2);
    for value in [0, 1, 3] {
        assert_eq!(access(common + 0x14, 1, Some(value)), value);
    }
    for (page, features) in [(1, 1), (0, 0x800002)] {
        access(common, 4, Some(page));
        assert_eq!(access(common + 4, 4, None), features);
        access(common + 8, 4, Some(page));
        access(common + 12, 4, Some(features));
    }
    assert_eq!(access(common + 0x14, 1, Some(11)), 11);
    assert_eq!(
        access(device + 0x10, 4, None),
        u32::from_le_bytes(*b"CVG1") as u64
    );
    for queue in 0..2 {
        access(common + 0x16, 2, Some(queue));
        let doorbell = notify + multiplier.unwrap() * access(common + 0x1e, 2, None);
        assert_eq!(doorbell, notify);
        assert_eq!(access(doorbell, 2, Some(queue)), 0);
    }
    assert_eq!(
        router.gpu_window(common, 1).unwrap().0.first_status,
        Some(1)
    );
}

/// Probe the complete type-0 resource header as seen at 00:06.0. Linux
/// sizes an expansion ROM with its address mask, not just all ones.
#[test]
fn linux_gpu_resource_sizing_has_only_bar0() {
    use crate::devices::bus::PciMmcfgHandler;

    for ecam in [true, false] {
        let mut bus = PciBus::new();
        bus.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
        let mut access = |reg: u32, width: u8, write: Option<u32>| -> u32 {
            if ecam {
                let mut mmcfg = PciMmcfgHandler::new(&mut bus);
                let offset = (6 << 15) + u64::from(reg);
                if let Some(value) = write {
                    mmcfg.write(offset, width, value.into()).unwrap();
                }
                mmcfg.read(offset, width).unwrap() as u32
            } else {
                config(&mut bus, reg & !3);
                let port = 0xcfc + (reg & 3) as u16;
                if let Some(value) = write {
                    bus.write(port, width, value).unwrap();
                }
                bus.read(port, width).unwrap()
            }
        };
        let base = 0xfebf_4000;
        assert_eq!(access(0x10, 4, Some(base)), base);
        assert_eq!(access(4, 2, Some(0x0100)), 0x0100);
        let mut masks = [0; 7];
        for (i, reg) in [0x10, 0x14, 0x18, 0x1c, 0x20, 0x24, 0x30]
            .into_iter()
            .enumerate()
        {
            let saved = access(reg, 4, None);
            assert_eq!(saved, if i == 0 { base } else { 0 });
            let probe = if reg == 0x30 { 0xffff_f800 } else { u32::MAX };
            masks[i] = access(reg, 4, Some(saved | probe));
            assert_eq!(access(reg, 4, Some(saved)), saved);
        }
        assert_eq!(masks, [0xffff_c000, 0, 0, 0, 0, 0, 0], "ecam={ecam}");
        for reg in [0x14, 0x18, 0x1c, 0x20, 0x24, 0x30] {
            for val in [0xffff_ffff, 0xffff_fffe, 0xffff_fff0, base | 1] {
                assert_eq!(access(reg, 4, Some(val)), 0, "reg={reg:x} ecam={ecam}");
            }
            assert_eq!(access(reg + 2, 2, Some(0xffff)), 0);
            assert_eq!(access(reg + 1, 1, Some(0xff)), 0);
            assert_eq!(access(reg, 4, None), 0);
        }
        assert_eq!(access(0x10, 4, Some(base | 0x3ff0)), base);
        assert_eq!(access(0x11, 1, Some(0x7f)), 0x40);
        assert_eq!(access(0x10, 4, None), base);
        assert_eq!(access(4, 2, Some(0x0103)), 0x0103);
        assert_eq!(access(4, 4, None), 0x0010_0103);
        assert_eq!(access(0x34, 1, None), 0x40);
    }
}

#[test]
fn linux_gpu_resource_windows_exclude_fixed_q35_reservations() {
    use crate::devices::bus::PciDevice;
    let cs = &Q35_CONFIG;
    let mut bus = PciBus::new();
    let mut vga = PciDevice::new(0x1234, 0x1111, 3, 0, 0);
    vga.device = cs.slots.vga;
    vga.set_bar_64bit_prefetchable(0, cs.mmio.vga_bar0 as u32, 16 << 20);
    vga.set_bar(2, cs.mmio.vga_bar2 as u32, 0x1000, true);
    bus.add_device(vga);
    bus.remove_device(cs.slots.vga);
    bus.add_device(virtio_gpu_pci_device(cs));
    assert_eq!(bus.mmcfg_read(0, cs.slots.vga, 0, 0, 4), 0xffff_ffff);
    let slot = cs.slots.virtio_gpu;
    assert_eq!(bus.mmcfg_read(0, slot, 0, 0, 4), 0x1050_1af4);
    // Class VGA is advertised, but the VGA proxy windows remain separate
    // from the virtio transport. No framebuffer or ROM in BAR1..5.
    assert_eq!(bus.mmcfg_read(0, slot, 0, 0xa, 2), 0x0300);
    bus.mmcfg_write(0, slot, 0, 0x10, 4, 0xffff_ffff);
    let span = (bus.mmcfg_read(0, slot, 0, 0x10, 4) as u32).wrapping_neg() as u64;
    bus.mmcfg_write(0, slot, 0, 0x10, 4, 0xfebf_4000);
    let start = bus.mmcfg_read(0, slot, 0, 0x10, 4);
    let end = start + span;
    assert_eq!((start, end), (0xfebf_4000, 0xfebf_8000));
    assert!(start >= cs.mmio.pci_mmio_start && end <= cs.mmio.pci_mmio_end + 1);
    // Match the native lab fixture's RAM, default SVGA allocations and BIOS.
    for (name, addr, size) in [
        ("RAM", 0, 768 << 20),
        ("legacy VGA", 0xa0000, 0x20000),
        ("VGA BIOS", 0xc0000, 0x40000),
        ("ECAM", cs.mmio.pci_mmconfig_base, 0x1000_0000),
        ("VBE", cs.mmio.vbe_lfb, 16 << 20),
        ("SVGA", cs.mmio.vga_bar0, 16 << 20),
        ("DISPI", cs.mmio.vga_bar2, 0x1000),
        ("IOAPIC", 0xfec0_0000, 0x1000),
        ("RCRB", 0xfed1_c000, 0x4000),
        ("LAPIC", 0xfee0_0000, 0x1000),
        ("SeaBIOS", 0xfffc_0000, 0x40000),
    ] {
        assert!(end <= addr || start >= addr + size, "overlap with {name}");
    }
}

#[test]
fn linux_gpu_resource_masks_preserve_other_header_types() {
    use crate::devices::bus::PciDevice;
    let mut bus = PciBus::new();
    let mut dev = PciDevice::new(0x1234, 0x1111, 3, 0, 0);
    dev.device = 6;
    dev.set_bar_64bit_prefetchable(0, 0xfd00_0000, 16 << 20);
    dev.set_bar(2, 0xcc0, 32, false);
    dev.set_bar(5, 0xf000_0000, 0x1000, true);
    dev.rom_bar_size = 0xffff_0000;
    bus.add_device(dev);
    for (reg, mask, restore) in [
        (0x10, 0xff00_000c, 0xfd00_000c),
        (0x14, 0xffff_ffff, 0),
        (0x18, 0xffff_ffe1, 0xcc1),
        (0x24, 0xffff_f000, 0xf000_0000),
        (0x30, 0xffff_0000, 0),
    ] {
        config(&mut bus, reg);
        let probe = if reg == 0x30 { 0xffff_f800 } else { u32::MAX };
        bus.write(0xcfc, 4, probe).unwrap();
        assert_eq!(bus.mmcfg_read(0, 6, 0, reg as usize, 4), mask);
        bus.mmcfg_write(0, 6, 0, reg as usize, 4, restore);
        assert_eq!(u64::from(bus.read(0xcfc, 4).unwrap()), restore);
    }
    bus.mmcfg_write(0, 6, 0, 0x30, 4, 0xfdab_ffff);
    assert_eq!(bus.read(0xcfc, 4).unwrap(), 0xfdab_0001);
}

#[test]
fn vga_bar64_high_half_sizing_and_restore_never_alias_low() {
    use crate::devices::{bus::PciDevice, chipset::I440FX_CONFIG};
    for cs in [&Q35_CONFIG, &I440FX_CONFIG] {
        let slot = cs.slots.vga;
        let mut bus = PciBus::new();
        let mut vga = PciDevice::new(0x1234, 0x1111, 3, 0, 0);
        vga.device = slot;
        vga.set_bar_64bit_prefetchable(0, cs.mmio.vga_bar0 as u32, 16 << 20);
        vga.set_bar(2, cs.mmio.vga_bar2 as u32, 0x1000, true);
        bus.add_device(vga);
        let port = |bus: &mut PciBus, reg, value: Option<u32>| {
            bus.write(0xcf8, 4, 0x8000_0000 | (u32::from(slot) << 11) | reg)
                .unwrap();
            if let Some(value) = value {
                bus.write(0xcfc, 4, value).unwrap();
            }
            bus.read(0xcfc, 4).unwrap()
        };
        let low = cs.mmio.vga_bar0 | 0xc;
        assert_eq!(bus.mmio_bar32(slot, 0x10), Some(cs.mmio.vga_bar0));
        assert_eq!(bus.mmio_bar32(slot, 0x14), None);
        for high in [1u32, 0x1234_5678, 0] {
            port(&mut bus, 0x14, Some(high));
            assert_eq!(bus.mmcfg_read(0, slot, 0, 0x14, 4), u64::from(high));
            for via_port in [false, true] {
                for (reg, mask) in [(0x10, 0xff00_000c), (0x14, u32::MAX)] {
                    if via_port {
                        port(&mut bus, reg, Some(u32::MAX));
                        assert_eq!(bus.mmcfg_read(0, slot, 0, reg as usize, 4), u64::from(mask));
                    } else {
                        bus.mmcfg_write(0, slot, 0, reg as usize, 4, u32::MAX.into());
                        assert_eq!(port(&mut bus, reg, None), mask);
                    }
                }
                assert_eq!(bus.mmio_bar32(slot, 0x10), None);
                bus.mmcfg_write(0, slot, 0, 0x10, 4, low);
                bus.mmcfg_write(0, slot, 0, 0x14, 4, u64::from(high));
                assert_eq!(port(&mut bus, 0x14, None), high);
                assert_eq!(
                    bus.mmio_bar32(slot, 0x10),
                    (high == 0).then_some(cs.mmio.vga_bar0)
                );
                assert_eq!(
                    bus.vga_lfb_addr(slot),
                    if high == 0 { cs.mmio.vga_bar0 } else { 0 }
                );
                assert_eq!(bus.mmio_bar32(slot, 0x18), Some(cs.mmio.vga_bar2));
                assert_eq!(port(&mut bus, 0x10, None), low as u32);
                assert_eq!(port(&mut bus, 0x18, None), cs.mmio.vga_bar2 as u32);
            }
        }
        bus.mmcfg_write(0, slot, 0, 0x17, 1, 0x80);
        assert_eq!(port(&mut bus, 0x14, None), 0x8000_0000);
        assert_eq!(bus.vga_lfb_addr(slot), 0);
        bus.write(0xcfe, 2, 0).unwrap();
        assert_eq!(bus.vga_lfb_addr(slot), cs.mmio.vga_bar0);
        bus.remove_device(slot);
        assert_eq!(bus.vga_lfb_addr(slot), 0);
        let mut igpu = PciDevice::new(0x8086, 0x1912, 3, 0, 0);
        igpu.device = slot;
        igpu.set_bar(0, 0xfe00_0000, 0x400000, true);
        bus.add_device(igpu);
        assert_eq!(bus.vga_lfb_addr(slot), 0);
    }
}

#[test]
fn q35_gpu_intx_mask_preserves_pending_isr_until_ack() {
    let cs = &Q35_CONFIG;
    let slot = cs.slots.virtio_gpu;
    let irq = cs.irqs.virtio_gpu;
    let mut bus = PciBus::new();
    bus.add_device(virtio_gpu_pci_device(cs));
    let mut gpu = VirtioGpu::new(16);
    assert_eq!(bus.mmcfg_read(0, slot, 0, 0x3c, 2), 0x0110);
    gpu.isr_status = 1;
    config(&mut bus, 4);
    for (command, level) in [(0x103, true), (0x503, false), (0x103, true)] {
        bus.write(0xcfc, 2, command).unwrap();
        assert_eq!(bus.intx_level(slot, irq, gpu.isr_status != 0), (16, level));
    }
    bus.mmcfg_write(0, slot, 0, 5, 1, 5);
    assert_eq!(bus.intx_level(slot, irq, gpu.isr_status != 0), (16, false));
    assert_eq!(gpu.read(0x2000, 1).unwrap(), 1);
    bus.mmcfg_write(0, slot, 0, 5, 1, 1);
    assert_eq!(bus.intx_level(slot, irq, gpu.isr_status != 0), (16, false));
}

#[test]
fn q35_gpu_interrupt_line_is_writable_but_pin_is_fixed() {
    let mut bus = PciBus::new();
    bus.add_device(virtio_gpu_pci_device(&Q35_CONFIG));
    config(&mut bus, 0x3c);
    bus.write(0xcfc, 4, 0x0000_ff0a).unwrap();
    assert_eq!(bus.mmcfg_read(0, 6, 0, 0x3c, 2), 0x010a);
    assert_eq!(
        bus.intx_level(6, Q35_CONFIG.irqs.virtio_gpu, true),
        (16, true)
    );
    // Legacy PIC routing still honors the programmable line.
    assert_eq!(bus.intx_level(6, 9, true), (10, true));
    bus.mmcfg_write(0, 6, 0, 0x3c, 2, 0x0009);
    bus.mmcfg_write(0, 6, 0, 0x3d, 1, 4);
    assert_eq!(bus.read(0xcfc, 2).unwrap(), 0x0109);
    bus.write(0xcfc, 1, 0xff).unwrap();
    assert_eq!(bus.intx_level(6, 9, true), (9, true));
}

#[test]
fn q35_gpu_intx_reroute_retries_the_actual_line_before_raising_another() {
    let mut gpu = VirtioGpu::new(16);
    let mut events = Vec::new();
    let mut poll = |line, pending, success| {
        gpu.update_intx(line, pending, |irq, level| {
            events.push((irq, level));
            success
        })
    };
    assert_eq!(poll(9, true, true), (true, true));
    assert_eq!(poll(9, true, true), (true, false));
    assert_eq!(poll(10, false, false), (true, false));
    assert_eq!(poll(10, true, true), (true, true));
    assert_eq!(poll(10, false, true), (false, false));
    assert_eq!(poll(9, true, false), (false, false));
    assert_eq!(poll(9, true, true), (true, true));
    assert_eq!(
        events,
        [
            (9, true),
            (9, false),
            (9, false),
            (10, true),
            (10, false),
            (9, true),
            (9, true)
        ]
    );
}

#[test]
fn gpu_intx_has_a_dedicated_ioapic_route_on_both_chipsets() {
    use crate::devices::{
        acpi_tables::{generate_acpi_tables_configured, AcpiDeviceConfig},
        chipset::I440FX_CONFIG,
    };

    // Parse the actual fw_cfg table stream before firmware relocation.
    fn table<'a>(mut stream: &'a [u8], name: &[u8; 4]) -> &'a [u8] {
        loop {
            let len = u32::from_le_bytes(stream[4..8].try_into().unwrap()) as usize;
            assert!(len >= 8);
            let (current, rest) = stream.split_at(len);
            if &current[..4] == name {
                return current;
            }
            stream = rest;
        }
    }

    for cs in [&Q35_CONFIG, &I440FX_CONFIG] {
        let slot = cs.slots.virtio_gpu;
        for populated in [false, true] {
            let mut bus = PciBus::new();
            bus.add_device(virtio_gpu_pci_device(cs));
            let devices = AcpiDeviceConfig {
                slots: cs.slots,
                irqs: cs.irqs,
                pci_mmio_start: cs.mmio.pci_mmio_start,
                pci_mmio_end: cs.mmio.pci_mmio_end,
                has_virtio_gpu: true,
                has_virtio_net: populated,
                has_virtio_input: populated,
                has_e1000: populated,
                has_ac97: populated,
                has_uhci: populated,
                ..Default::default()
            };
            let (_, tables, _) = generate_acpi_tables_configured(false, 1, &devices);
            let sci = u16::from_le_bytes(table(&tables, b"FACP")[46..48].try_into().unwrap());
            assert_eq!(sci, 9);
            let line = bus.mmcfg_read(0, slot, 0, 0x3c, 1) as u8;
            assert_eq!(bus.mmcfg_read(0, slot, 0, 0x3d, 1), 1);
            let mut entries = &table(&tables, b"APIC")[44..];
            let mut ioapic = false;
            let mut overrides = Vec::new();
            while !entries.is_empty() {
                let (entry, rest) = entries.split_at(entries[1] as usize);
                match entry[0] {
                    1 => ioapic = entry[8..12] == [0; 4],
                    2 => overrides.push((
                        entry[3],
                        u32::from_le_bytes(entry[4..8].try_into().unwrap()),
                        u16::from_le_bytes(entry[8..10].try_into().unwrap()),
                    )),
                    _ => {}
                }
                entries = rest;
            }
            assert!(ioapic);
            assert!(overrides.contains(&(9, 9, 0x000d)));
            let dsdt = table(&tables, b"DSDT");
            let routes: Vec<_> = dsdt
                .windows(13)
                .filter(|r| r[..6] == [0x12, 12, 4, 12, 0xff, 0xff] && r[10..12] == [0, 10])
                .collect();
            assert_eq!(routes.len(), if populated { 9 } else { 3 });
            assert!(routes
                .iter()
                .any(|r| r[6] == slot && r[9] == 0 && r[12] == line));
            eprintln!("GPU slot={slot} INTA line={line} SCI={sci} ISO={overrides:?}");
            assert_ne!(u16::from(line), sci);
            assert!((16..24).contains(&line));
            assert!(overrides.iter().all(|&(_, gsi, _)| gsi != u32::from(line)));
            assert_eq!(routes.iter().filter(|r| r[12] == line).count(), 1);

            // A BIOS legacy line hint must not move the fixed ACPI route.
            for hint in [9, 11, 0xff] {
                bus.mmcfg_write(0, slot, 0, 0x3c, 1, hint);
                assert_eq!(
                    bus.intx_level(slot, cs.irqs.virtio_gpu, true),
                    (line.into(), true)
                );
            }
        }
    }
}
