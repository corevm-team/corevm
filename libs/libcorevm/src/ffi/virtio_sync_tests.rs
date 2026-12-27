use super::{with_mmio, Batch, Notification};
use crate::devices::{
    virtio_input::{InputDeviceType, VirtioInput},
    virtio_net::VirtioNet,
};
use crate::memory::mmio::MmioHandler;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    thread,
};

#[test]
fn two_vcpus_serialize_rx_input_reset_and_callbacks() {
    fn callback(ctx: *mut ()) {
        // Re-entry must succeed after dropping both the device and MMIO guard.
        let callbacks = unsafe { &*ctx.cast::<AtomicUsize>() };
        with_mmio(|| {
            callbacks.fetch_add(1, Ordering::Relaxed);
        });
    }
    let callbacks = AtomicUsize::new(0);
    let mut ram = [0u8; 2048];
    ram[0x100..0x108].copy_from_slice(&0x400u64.to_le_bytes());
    ram[0x108] = 128;
    ram[0x10c] = 2;
    ram[0x202] = 1;
    let mut net = VirtioNet::new([2, 0, 0, 0, 0, 1]);
    net.guest_mem_ptr = ram.as_mut_ptr();
    net.guest_mem_len = ram.len();
    net.io_activity_cb = Some(callback);
    net.io_activity_ctx = core::ptr::from_ref(&callbacks).cast_mut().cast();
    let mut input = VirtioInput::new(InputDeviceType::Keyboard);
    let mut input_ram = ram;
    input.guest_mem_ptr = input_ram.as_mut_ptr();
    input.guest_mem_len = input_ram.len();
    // try_lock detects overlapping critical sections, it never serializes them.
    let pair = Mutex::new((net, input));
    let phase = std::sync::Barrier::new(2);
    thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..64 {
                phase.wait();
                with_mmio(|| {
                    let mut pair = pair.try_lock().unwrap();
                    let (net, input) = &mut *pair;
                    for dev in [net as &mut dyn MmioHandler, input as &mut dyn MmioHandler] {
                        dev.write(0x14, 1, 0).unwrap();
                        for (offset, width, value) in [
                            (0x18, 2, 4),
                            (0x20, 4, 0x100),
                            (0x28, 4, 0x200),
                            (0x30, 4, 0x300),
                            (0x1c, 2, 1),
                            (0x14, 1, 15),
                        ] {
                            dev.write(offset, width, value).unwrap();
                        }
                        dev.write(0x1000, 2, 0).unwrap();
                    }
                });
                phase.wait();
            }
        });
        for _ in 0..64 {
            phase.wait();
            with_mmio(|| {
                let mut pair = pair.try_lock().unwrap();
                let (net, input) = &mut *pair;
                net.process_rx();
                input.process_eventq();
            });
            phase.wait();
        }
    });
    with_mmio(|| {
        let mut pair = pair.try_lock().unwrap();
        let (net, input) = &mut *pair;
        net.receive_packet(&[7; 32]);
        net.process_rx();
        input.inject_key(30, true);
        input.process_eventq();
        assert_eq!(callbacks.load(Ordering::Relaxed), 0);
        assert!(input.irq_pending);
        assert_eq!(input.isr_status, 1);
        input.write(0x14, 1, 0).unwrap();
        assert_eq!(input.isr_status, 0);
        assert!(!input.irq_pending);
    });
    assert_eq!(callbacks.load(Ordering::Relaxed), 1);
}

#[test]
fn notifications_drain_once_after_outer_scope_and_allow_reentry() {
    fn disk(ctx: *mut (), port: u8) {
        let calls = unsafe { &*ctx.cast::<AtomicUsize>() };
        assert_eq!(port, 3);
        with_mmio(|| {
            calls.fetch_add(1, Ordering::Relaxed);
        });
    }
    let calls = AtomicUsize::new(0);
    let ctx = core::ptr::from_ref(&calls).cast_mut().cast();
    with_mmio(|| {
        {
            let _inner = Batch::begin();
            Notification::Disk(disk, ctx, 3).send();
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    });
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}
