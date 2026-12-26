use crate::{
    devices::{
        bus::{PciBus, PciDevice},
        virtio_input::{InputDeviceType, VirtioInput},
        virtio_net::VirtioNet,
    },
    memory::mmio::MmioHandler,
};

// Split rings at 0x1000/0x2000, one buffer offered on each queue.
fn configure(device: &mut dyn MmioHandler, ram: &mut [u8], id: u16) -> u64 {
    let net = id == 0x1041;
    let mut pci = PciDevice::new(0x1af4, id, 0, 0, 0);
    pci.device = 7;
    super::setup_virtio_pci_caps(&mut pci, if net { 16 } else { 256 });
    let mut bus = PciBus::new();
    bus.add_device(pci);
    let mut read = |reg| bus.mmcfg_read(0, 7, 0, reg, 4);
    let notify = read(0x54 + 8);
    assert_eq!((notify, read(0x54 + 12), read(0x54 + 16)), (0x1000, 4, 0));
    for q in 0..2 {
        let base = 0x1000 * (q + 1);
        let ring = &mut ram[base as usize..];
        ring[..8].copy_from_slice(&(base + 0x300u64).to_le_bytes());
        let len: u32 = if net { 32 } else { 8 };
        ring[8..12].copy_from_slice(&len.to_le_bytes());
        ring[12] = if q == 0 { 2 } else { 0 };
        ring[0x102] = 1;
        device.write(0x16, 2, q).unwrap();
        assert_eq!(device.read(0x1e, 2).unwrap(), q);
        device.write(0x18, 2, 4).unwrap();
        for (reg, addr) in [(0x20, base), (0x28, base + 0x100), (0x30, base + 0x200)] {
            device.write(reg, 4, addr).unwrap();
        }
        device.write(0x1c, 2, 1).unwrap();
    }
    device.write(0x14, 1, 15).unwrap();
    notify
}

#[test]
fn shared_notify_rx_does_not_consume_tx() {
    let mut ram = alloc::vec![0u8; 0x3000];
    let mut net = VirtioNet::new([2, 0, 0, 0, 0, 1]);
    let notify = configure(&mut net, &mut ram, 0x1041);
    net.guest_mem_ptr = ram.as_mut_ptr();
    net.guest_mem_len = ram.len();
    ram[0x230c..0x2320].fill(0x42);
    net.receive_packet(&[0x24; 20]);
    net.write(notify, 2, 2).unwrap();
    net.write(notify + 2, 2, 1).unwrap();
    net.write(notify, 1, 1).unwrap();
    net.write(notify, 2, 0).unwrap();
    assert_eq!((ram[0x1202], ram[0x2202]), (0, 0));
    // BSP retry, without an additional packet from the backend.
    net.process_rx();
    assert_eq!((ram[0x1202], ram[0x2202]), (1, 0));
    assert_eq!(&ram[0x130c..0x1320], &[0x24; 20]);
    assert!(net.take_tx_packets().is_empty());
    net.write(notify, 2, 1).unwrap();
    assert_eq!(ram[0x2202], 1);
    assert_eq!(net.take_tx_packets().as_slice(), &[[0x42; 20]]);
}

#[test]
fn shared_notify_input_status_does_not_consume_event() {
    let mut ram = alloc::vec![0u8; 0x3000];
    let mut input = VirtioInput::new(InputDeviceType::Keyboard);
    let notify = configure(&mut input, &mut ram, 0x1052);
    input.guest_mem_ptr = ram.as_mut_ptr();
    input.guest_mem_len = ram.len();
    ram[0x2300..0x2308].copy_from_slice(&[0x11, 0, 1, 0, 1, 0, 0, 0]);
    input.inject_key(30, true);
    input.write(0x16, 2, 0).unwrap();
    input.write(notify, 2, 1).unwrap();
    assert_eq!((ram[0x1202], ram[0x2202]), (0, 1));
    assert_eq!(input.led_state, 2);
    assert_eq!(&ram[0x2208..0x220c], &[0; 4]);
    input.write(notify, 2, 0).unwrap();
    assert_eq!(ram[0x1202], 1);
    assert_eq!(&ram[0x1300..0x1308], &[1, 0, 30, 0, 1, 0, 0, 0]);
}

#[test]
fn status_queue_accepts_split_events_and_honors_no_interrupt() {
    let mut ram = alloc::vec![0u8; 0x3000];
    let mut input = VirtioInput::new(InputDeviceType::Keyboard);
    let notify = configure(&mut input, &mut ram, 0x1052);
    // Two readable descriptors split the event before its value.
    ram[0x2008] = 4;
    ram[0x200c] = 1;
    ram[0x200e] = 1;
    ram[0x2010..0x2018].copy_from_slice(&0x2304u64.to_le_bytes());
    ram[0x2018] = 4;
    ram[0x2100] = 1;
    ram[0x2300..0x2308].copy_from_slice(&[0x11, 0, 2, 0, 1, 0, 0, 0]);
    input.guest_mem_ptr = ram.as_mut_ptr();
    input.guest_mem_len = ram.len();
    input.write(notify, 2, 1).unwrap();
    input.write(notify, 2, 1).unwrap();
    assert_eq!(input.led_state, 4);
    assert_eq!(ram[0x2202], 1);
    assert_eq!(input.isr_status, 0);
    input.write(0x14, 1, 0).unwrap();
    assert_eq!(input.led_state, 0);
}

#[test]
fn invalid_notify_and_bad_status_chain_do_not_complete() {
    let mut ram = alloc::vec![0u8; 0x3000];
    let mut input = VirtioInput::new(InputDeviceType::Keyboard);
    let notify = configure(&mut input, &mut ram, 0x1052);
    input.guest_mem_ptr = ram.as_mut_ptr();
    input.guest_mem_len = ram.len();
    input.write(notify + 2, 2, 1).unwrap();
    input.write(notify, 2, 2).unwrap();
    input.write(notify, 1, 1).unwrap();
    for flags in [1, 2, 4] {
        ram[0x200c] = flags;
        input.write(notify, 2, 1).unwrap();
        assert_eq!(ram[0x2202], 0);
    }
    assert_eq!(input.isr_status, 0);
    ram[0x200c] = 0;
    input.write(notify, 2, 1).unwrap();
    assert_eq!(ram[0x2202], 1);
    assert_eq!(input.isr_status, 1);
}
