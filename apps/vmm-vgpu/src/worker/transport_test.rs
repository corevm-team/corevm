//! Exercise the real control queue and worker, replacing only Vulkan compute.
use super::*;
use libcorevm::{
    devices::virtio_gpu::{cvg1, VirtioGpu},
    MmioHandler,
};

#[test]
fn native_control_queue_to_worker_and_back() {
    let (host, worker) = UnixStream::pair().unwrap();
    let channel = Channel {
        reader: Box::new(worker.try_clone().unwrap()),
        writer: Box::new(worker.try_clone().unwrap()),
        shutdown: Some(worker),
    };
    let task = thread::spawn(move || {
        let c = Config {
            vm: 101,
            epoch: None,
            percent: 37,
            limit: 2 << 30,
            mode: Mode::Cap,
            path: PathBuf::new(),
        };
        let mut pool = Scheduler::new(3 << 30).unwrap();
        let mut frames = 0;
        serve(
            &mut pool,
            vec![c],
            vec![channel],
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |vm, _, frame| {
                assert_eq!(vm, 101);
                let mut out = frame.to_vec();
                for pixel in out.chunks_exact_mut(4) {
                    for component in &mut pixel[..3] {
                        *component ^= 255;
                    }
                }
                Ok((out, 370_000))
            },
            |m| frames = m.frames,
        )
        .unwrap();
        assert_eq!(
            (pool.reserved_bytes(), pool.used_bytes(), frames),
            (0, 0, 3)
        );
    });

    const DESC: usize = 0x1000;
    const AVAIL: usize = 0x2000;
    const USED: usize = 0x3000;
    const IN: usize = 0x4000;
    const OUT: usize = 0x9000;
    const HEADER: usize = 24;
    let mut ram = vec![0u8; 0xe000].into_boxed_slice();
    let mut device = VirtioGpu::new(16);
    device.guest_mem_ptr = ram.as_mut_ptr();
    device.guest_mem_len = ram.len();
    device.attach_cvg1_stream(host).unwrap();
    for (offset, width, value) in [
        (0x14, 1, 3),
        (8, 4, 0),
        (12, 4, cvg1::FEATURE),
        (8, 4, 1),
        (12, 4, 1),
        (0x14, 1, 11),
        (0x18, 2, 8),
        (0x20, 4, DESC as u64),
        (0x28, 4, AVAIL as u64),
        (0x30, 4, USED as u64),
        (0x1c, 2, 1),
        (0x14, 1, 15),
    ] {
        device.write(offset, width, value).unwrap();
    }
    // One readable request followed by one writable response descriptor.
    for (index, address, length, flags) in [
        (0, IN, HEADER + cvg1::REQUEST_BYTES, 1u16),
        (1, OUT, HEADER + cvg1::FRAME_BYTES, 2u16),
    ] {
        let d = &mut ram[DESC + index * 16..][..16];
        d[0..8].copy_from_slice(&(address as u64).to_le_bytes());
        d[8..12].copy_from_slice(&(length as u32).to_le_bytes());
        d[12..14].copy_from_slice(&flags.to_le_bytes());
        d[14] = 1;
    }
    ram[IN..IN + 4].copy_from_slice(&cvg1::SUBMIT.to_le_bytes());
    ram[IN + HEADER..IN + HEADER + 4].copy_from_slice(b"CVG1");
    for seq in 1..=3u8 {
        ram[IN + HEADER + 4..IN + HEADER + cvg1::REQUEST_BYTES].fill(seq);
        ram[OUT..].fill(0xa5);
        ram[AVAIL + 2] = seq;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            device.process();
            if ram[USED + 2] == seq {
                break;
            }
            assert!(Instant::now() < deadline, "VirtIO request did not complete");
            thread::sleep(Duration::from_micros(100));
        }
        assert_eq!(&ram[OUT..OUT + 4], &cvg1::OK.to_le_bytes());
        assert!(ram[OUT + HEADER..OUT + HEADER + PIXELS]
            .chunks_exact(4)
            .all(|p| p == [!seq, !seq, !seq, seq]));
        assert_eq!(ram[OUT + HEADER + PIXELS], 0xa5);
    }
    assert!(device.abort_cvg1());
    task.join().unwrap();
}
