//! Companion to guest_coresan_ahci_binding. The only disk endpoint is a
//! disposable vmm-san. Gate its first real READ reply before client delivery.
use super::*;
use crate::san_disk::SanDiskConnection;
use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(10);
const PORT: usize = 2;
const FB: usize = 1024;
const TABLE: usize = 1280;
const PRDT: usize = TABLE + 128;
const DATA: usize = 2048;
const FIRST: u8 = 0x33;
const SECOND: u8 = 0x77;
const SOCK: &str = "/run/vmm-san/hv-test.sock";

// One OPEN, GETSIZE, WRITE across two chunks, FLUSH, two READs and CLOSE.
// The gate never supplies a header or data. Any unexpected frame fails.
const STEPS: [(u32, u64, u32, usize); 7] = [
    (0, 0, 8, 8),
    (5, 0, 0, 8),
    (2, 3584, 1024, 0),
    (3, 0, 0, 0),
    (1, 3584, 512, 512),
    (1, 4096, 512, 512),
    (4, 0, 0, 0),
];

fn relay(listener: UnixListener, held: mpsc::Sender<()>, resume: mpsc::Receiver<()>) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + WAIT;
    let mut client = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("missing guest client: {e}"),
        }
    };
    let mut service = UnixStream::connect("/lab/reset-sockets/hv-test.sock").unwrap();
    for stream in [&client, &service] {
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
    }
    let mut file_id = 0;
    for (cmd, offset, size, reply_size) in STEPS {
        let mut header = [0; 32];
        client.read_exact(&mut header).unwrap();
        assert_eq!(
            u32::from_le_bytes(header[..4].try_into().unwrap()),
            0x53414e31
        );
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), cmd);
        assert_eq!(
            u64::from_le_bytes(header[8..16].try_into().unwrap()),
            file_id
        );
        assert_eq!(
            u64::from_le_bytes(header[16..24].try_into().unwrap()),
            offset
        );
        assert_eq!(u32::from_le_bytes(header[24..28].try_into().unwrap()), size);
        assert_eq!(header[28..], [0; 4]);
        let mut data = vec![
            0;
            if matches!(cmd, 0 | 2) {
                size as usize
            } else {
                0
            }
        ];
        client.read_exact(&mut data).unwrap();
        if cmd == 0 {
            assert_eq!(data, b"disk.raw");
        }
        service.write_all(&header).unwrap();
        service.write_all(&data).unwrap();
        let mut reply = vec![0; 16 + reply_size];
        service.read_exact(&mut reply[..16]).unwrap();
        assert_eq!(
            u32::from_le_bytes(reply[..4].try_into().unwrap()),
            0x53414e52
        );
        assert_eq!(reply[4..8], [0; 4]);
        assert_eq!(
            u32::from_le_bytes(reply[8..12].try_into().unwrap()) as usize,
            reply_size
        );
        assert_eq!(reply[12..16], [0; 4]);
        service.read_exact(&mut reply[16..]).unwrap();
        if cmd == 0 {
            file_id = u64::from_le_bytes(reply[16..].try_into().unwrap());
            assert_ne!(file_id, 0);
        }
        if cmd == 1 && offset == 3584 {
            assert_eq!(reply[16..], [FIRST; 512]);
            held.send(()).unwrap();
            resume.recv_timeout(WAIT).unwrap();
        }
        client.write_all(&reply).unwrap();
    }
}

fn describe(ram: &mut [u8; 4096], lba: u8) {
    ram.fill(0);
    ram[..4].copy_from_slice(&0x10005u32.to_le_bytes()); // CFL=5, PRDTL=1
    ram[8..16].copy_from_slice(&(TABLE as u64).to_le_bytes());
    ram[TABLE..TABLE + 5].copy_from_slice(&[FIS_TYPE_REG_H2D, 0x80, ATA_CMD_READ_DMA_EXT, 0, lba]);
    ram[TABLE + 7] = 0x40;
    ram[TABLE + 12] = 1;
    ram[PRDT..PRDT + 8].copy_from_slice(&(DATA as u64).to_le_bytes());
    ram[PRDT + 12..PRDT + 16].copy_from_slice(&511u32.to_le_bytes());
    ram[DATA..DATA + 512].fill(0xa5);
}

fn issue(h: &mut Ahci, ram: &mut [u8; 4096], lba: u8) -> IoBatch {
    describe(ram, lba);
    h.write(HBA_GHC, 4, GHC_IE.into()).unwrap();
    for (reg, value) in [
        (PORT_CLB, 0),
        (PORT_FB, FB as u32),
        (PORT_IE, PORT_IS_DHRS | PORT_IS_TFES),
        (PORT_CMD, PORT_CMD_ST | PORT_CMD_FRE),
        (PORT_CI, 1),
    ] {
        h.write(0x100 + PORT as u64 * 0x80 + reg, 4, value.into())
            .unwrap();
    }
    let batch = h.take_batch();
    assert_eq!(batch.requests.len(), 1);
    let r = &batch.requests[0];
    assert_eq!(
        (r.port_idx, r.slot, r.disk_offset, r.total),
        (PORT, 0, u64::from(lba) * 512, 512)
    );
    assert!(r.io_backend.is_some() && r.fd < 0 && !r.is_write && !r.is_flush);
    batch
}

#[test]
#[ignore = "only single.py disposable guest with private CoreSAN reset fixture"]
fn guest_coresan_ahci_reset() {
    assert_eq!(
        std::env::current_dir().unwrap(),
        std::path::Path::new("/lab")
    );
    assert_eq!(
        std::fs::read_to_string("/sys/block/vdb/ro").unwrap().trim(),
        "1"
    );
    assert_eq!(std::fs::read_dir("/sys/class/net").unwrap().count(), 1);
    assert!(std::path::Path::new("/lab/reset-sockets/hv-test.sock").exists());
    let listener = UnixListener::bind(SOCK).unwrap();
    let (held, ready) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    thread::scope(|scope| {
        let gate = scope.spawn(move || relay(listener, held, release));
        let disk = SanDiskConnection::open("hv-test", "disk.raw").unwrap();
        assert_eq!(disk.disk_size, 8192);
        let id = disk.file_id;
        let mut payload = [FIRST; 1024];
        payload[512..].fill(SECOND);
        disk.pwrite(&payload, 3584).unwrap();
        disk.flush().unwrap();

        let mut ram = [0; 4096];
        let mut h = Ahci::new(6);
        h.attach_san_backend(PORT, disk.disk_size, Box::new(disk));
        h.set_guest_memory(ram.as_mut_ptr(), ram.len());
        let mut old = issue(&mut h, &mut ram, 7);
        // Keep the controller and its boxed connection alive across the
        // worker. The worker accesses only its owned batch and the UDS.
        thread::scope(|workers| {
            let read = workers.spawn(move || {
                old.requests[0].execute();
                old
            });
            ready.recv_timeout(WAIT).unwrap();
            assert!(!read.is_finished());
            h.write(HBA_GHC, 4, GHC_HR.into()).unwrap();
            let mut new = issue(&mut h, &mut ram, 8);
            let before = ram;
            assert!(!read.is_finished());
            resume.send(()).unwrap();
            let old = read.join().unwrap();
            assert!(!old.requests[0].failed);
            assert_eq!(old.requests[0].buf, [FIRST; 512]);
            h.complete_batch(old);
            assert_eq!(ram, before, "stale PRDT, PRDBC or FIS write");
            let p = &h.ports[PORT];
            assert_eq!((p.ci, p.deferred_ci, p.is, p.pending_dhrs), (1, 1, 0, 0));
            assert_eq!((h.is, h.diag_completions, h.irq_raised()), (0, 0, false));
            new.requests[0].execute();
            assert!(!new.requests[0].failed);
            h.complete_batch(new);
        });
        assert_eq!(ram[DATA..DATA + 512], [SECOND; 512]);
        assert_eq!(ram[4..8], 512u32.to_le_bytes());
        assert_eq!(ram[FB + 64], FIS_TYPE_REG_D2H);
        let p = &mut h.ports[PORT];
        assert_eq!(
            (p.ci, p.deferred_ci, p.is, p.pending_dhrs),
            (0, 0, PORT_IS_DHRS, 1)
        );
        assert_eq!(
            (h.is, h.diag_completions, h.irq_raised()),
            (1 << PORT, 1, true)
        );
        let backend = h.ports[PORT].drive.io_backend.take().unwrap();
        let mut disk = (backend as Box<dyn std::any::Any>)
            .downcast::<SanDiskConnection>()
            .unwrap();
        assert_eq!(disk.file_id, id);
        disk.close_confirmed().unwrap();
        gate.join().unwrap();
    });
    std::fs::remove_file(SOCK).unwrap();
    eprintln!("CoreSAN AHCI reset verified port=2 slot=0 held=1 stale_dma=0 stale_irq=0 completed=1 close=1");
}
