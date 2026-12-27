use super::*;
use crate::{
    devices::q35_mch::create_q35_mch,
    memory::{GuestMemory, MemoryBus},
};
use std::{sync::Barrier, thread};

const BASE: u64 = 0xb000_0000;
const OTHER: u64 = 0xc000_0000;
const SLOT: u8 = 2;
const BDF: u64 = (SLOT as u64) << 15;
const BAR: u32 = 0xfebf_c000;
const CAP: usize = 0xd0;

fn fixture() -> PciBus {
    let bus = PciBus::new();
    bus.add_device(create_q35_mch(BASE));
    // Synthetic endpoint combines BAR5 and MSI for concurrent sampling.
    // The production AHCI model uses legacy INTx.
    let mut device = PciDevice::new(0x8086, 0x2922, 1, 6, 1);
    device.device = SLOT;
    device.set_bar(5, BAR, 4096, true);
    device.add_msi_capability(CAP);
    bus.add_device(device);
    bus
}

fn select(bus: &PciBus, cpu: usize, slot: u8, reg: u32) {
    bus.port_write(cpu, 0xcf8, 4, 0x8000_0000 | u32::from(slot) << 11 | reg)
        .unwrap();
}

#[test]
fn two_vcpus_cf8_latches_and_ecam_subword_updates() {
    let bus = fixture();
    let step = Barrier::new(2);
    thread::scope(|scope| {
        let vcpu1 = bus.clone();
        let step = &step;
        scope.spawn(move || {
            select(&vcpu1, 1, 0, 0);
            for _ in 0..256 {
                step.wait();
                vcpu1.ecam(BASE + BDF + 0x3e, 1, Some(0x5a)).unwrap();
                step.wait();
            }
            assert_eq!(vcpu1.port_read(1, 0xcfc, 4).unwrap(), 0x29c0_8086);
        });
        select(&bus, 0, SLOT, 0x3c);
        for _ in 0..256 {
            bus.port_write(0, 0xcfc, 4, 0).unwrap();
            step.wait();
            bus.port_write(0, 0xcfc, 1, 0x16).unwrap();
            step.wait();
            assert_eq!(bus.port_read(0, 0xcfc, 4).unwrap(), 0x005a_0016);
        }
    });
}

#[test]
fn two_vcpus_pciexbar_relocation_disable_and_self_write() {
    let bus = fixture();
    let step = Barrier::new(2);
    thread::scope(|scope| {
        let step = &step;
        let vcpu1 = bus.clone();
        scope.spawn(move || {
            let mut mem = GuestMemory::new(4096);
            mem.install_ecam(Box::new(vcpu1));
            step.wait();
            assert_eq!(mem.dispatch_mmio_read(BASE, 4), None);
            assert_eq!(mem.read_u32(OTHER).unwrap(), 0x29c0_8086);
            // ECAM moves itself. No recursive lock or dispatch-vector mutation.
            mem.write_u32(OTHER + 0x60, BASE as u32 | 1).unwrap();
            assert!(!mem.dispatch_mmio_write(OTHER + BDF + 0x24, 4, 0));
            assert_eq!(
                mem.dispatch_mmio_read(BASE + BDF + 0x24, 4),
                Some(BAR.into())
            );
            step.wait();
            step.wait();
            assert_eq!(mem.dispatch_mmio_read(BASE, 4), None);
            step.wait();
            step.wait();
            assert_eq!(mem.dispatch_mmio_read(BASE, 4), None);
            assert_eq!(
                mem.dispatch_mmio_read(BASE + (1 << 32), 4),
                Some(0x29c0_8086)
            );
        });
        select(&bus, 0, 0, 0x60);
        bus.port_write(0, 0xcfc, 4, OTHER as u32 | 1).unwrap();
        step.wait();
        step.wait();
        assert_eq!(bus.port_read(0, 0xcfc, 4).unwrap(), BASE as u32 | 1);
        bus.port_write(0, 0xcfc, 1, 0).unwrap();
        step.wait();
        step.wait();
        select(&bus, 0, 0, 0x64);
        bus.port_write(0, 0xcfc, 4, 1).unwrap();
        select(&bus, 0, 0, 0x60);
        bus.port_write(0, 0xcfc, 1, 1).unwrap();
        step.wait();
    });
}

#[test]
fn two_vcpus_enabled_bar_and_msi_are_coherent_snapshots() {
    let bus = fixture();
    let step = Barrier::new(2);
    assert_eq!(bus.msi(SLOT, 0x80), None);
    thread::scope(|scope| {
        let other = bus.clone();
        let step = &step;
        scope.spawn(move || {
            for i in 0..512u64 {
                let write =
                    |reg, width, val| other.ecam(BASE + BDF + reg, width, Some(val)).unwrap();
                write(4, 2, 0);
                write(0x24, 4, 0xe000_0000);
                write(0xd2, 2, 0);
                write(0xd4, 4, 0xfee0_0000 + ((i & 1) << 12));
                step.wait();
                write(0xd8, 2, 0x40 + (i & 1));
                write(0xd2, 2, 1);
                write(0x24, 4, BAR.into());
                write(4, 2, 2);
                step.wait();
            }
        });
        for _ in 0..512 {
            step.wait();
            if let Some((addr, data)) = bus.msi(SLOT, CAP) {
                assert!(matches!(
                    (addr, data),
                    (0xfee0_0000, 0x40) | (0xfee0_1000, 0x41)
                ));
            }
            if let Some(base) = bus.enabled_bar(SLOT, 0x24) {
                assert_eq!(base, u64::from(BAR));
            }
            step.wait();
        }
    });
    assert_eq!(bus.msi(SLOT, CAP), Some((0xfee0_1000, 0x41)));
    assert_eq!(bus.enabled_bar(SLOT, 0x24), Some(BAR.into()));
    // A caller can re-enter configuration after taking snapshots.
    assert!(bus.0.config.try_lock().is_ok());
}

#[test]
fn two_vcpus_port_progress_during_mmio_callback_after_ecam_move() {
    use std::{sync::mpsc, time::Duration};
    struct Callback(PciBus, mpsc::Sender<()>, mpsc::Receiver<()>);
    impl crate::memory::MmioHandler for Callback {
        fn read(&mut self, _: u64, _: u8) -> crate::error::Result<u64> {
            unreachable!()
        }

        fn write(&mut self, _: u64, _: u8, _: u64) -> crate::error::Result<()> {
            assert!(self.0 .0.config.try_lock().is_ok());
            self.1.send(()).unwrap();
            self.2.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(self.0.enabled_bar(SLOT, 0x24), Some(BAR.into()));
            Ok(())
        }
    }

    let bus = fixture();
    let mut mem = GuestMemory::new(4096);
    mem.install_ecam(Box::new(bus.clone()));
    let (begin, entered) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    mem.add_mmio(BASE, 4096, Box::new(Callback(bus.clone(), begin, finished)));
    mem.write_u32(BASE + 0x60, OTHER as u32 | 1).unwrap();
    thread::scope(|scope| {
        scope.spawn(move || {
            entered.recv_timeout(Duration::from_secs(3)).unwrap();
            select(&bus, 1, SLOT, 4);
            bus.port_write(1, 0xcfc, 2, 2).unwrap();
            done.send(()).unwrap();
        });
        assert!(mem.dispatch_mmio_write(BASE, 4, 0));
        assert_eq!(mem.dispatch_mmio_read(OTHER + BDF + 4, 2), Some(2));
    });
}
