use super::*;

fn poll(net: &mut VirtioNet) -> bool {
    net.process_rx();
    core::mem::take(&mut net.irq_pending)
}

fn init(net: &mut VirtioNet) {
    for (offset, size, value) in [
        (0x16, 2, 0),
        (0x18, 2, 4),
        (0x20, 4, 0x100),
        (0x28, 4, 0x200),
        (0x30, 4, 0x300),
        (0x1c, 2, 1),
        (0x14, 1, 15),
    ] {
        net.write(offset, size, value).unwrap();
    }
}

#[test]
fn rx_poll_waits_for_a_buffer_and_notifies_only_once() {
    let mut ram = [0u8; 2048];
    let mut net = VirtioNet::new([2, 0, 0, 0, 0, 1]);
    net.guest_mem_ptr = ram.as_mut_ptr();
    net.guest_mem_len = ram.len();
    net.receive_packet(&[0x42; 32]);
    for _ in 0..64 {
        assert!(!poll(&mut net));
    }
    init(&mut net);
    for _ in 0..64 {
        assert!(!poll(&mut net));
    }
    assert_eq!((net.rx_buffer.len(), net.isr_status, ram[0x302]), (1, 0, 0));
    ram[0x100..0x108].copy_from_slice(&0x400u64.to_le_bytes());
    ram[0x108] = 128;
    ram[0x10c] = 2;
    ram[0x202] = 1;
    assert!(poll(&mut net));
    assert_eq!(net.read(0x2000, 1).unwrap(), 1);
    assert_eq!(&ram[0x40c..0x42c], &[0x42; 32]);
    for _ in 0..64 {
        assert!(!poll(&mut net));
    }
    assert_eq!((net.rx_buffer.len(), net.isr_status, ram[0x302]), (0, 0, 1));
}

#[test]
fn rx_reset_cancels_pending_irq_before_the_next_poll() {
    let mut ram = [0u8; 2048];
    let mut net = VirtioNet::new([2, 0, 0, 0, 0, 1]);
    net.guest_mem_ptr = ram.as_mut_ptr();
    net.guest_mem_len = ram.len();
    init(&mut net);
    ram[0x100..0x108].copy_from_slice(&0x400u64.to_le_bytes());
    ram[0x108] = 128;
    ram[0x10c] = 2;
    ram[0x202] = 1;
    net.receive_packet(&[7; 32]);
    net.process_rx();
    assert!(net.irq_pending);
    net.write(0x14, 1, 0).unwrap();
    for _ in 0..64 {
        assert!(!poll(&mut net));
    }
    assert_eq!((net.isr_status, ram[0x302]), (0, 1));
}
