//! Exercise the real CVRAM encoder and decoder in separate processes across
//! a CoreSAN restart. This fixture has no running vCPU or external writer.
use super::*;
use crate::san_disk::SanDiskConnection;
use std::{env, fs, path::Path};

const STREAM: Stream = Stream {
    id: [9; 16],
    epoch: 17,
};

fn mirror() -> RamMirror {
    RamMirror::empty(
        STREAM,
        vec![RamSlot {
            id: 0,
            guest_phys: 0,
            offset: 0,
            size: (3 * PAGE) as u64,
        }],
        3 * PAGE,
    )
    .unwrap()
}

#[test]
#[ignore = "only single.py disposable guest with private CoreSAN RAM fixture"]
fn guest_coresan_ram_restart() {
    assert_eq!(env::current_dir().unwrap(), Path::new("/lab"));
    assert_eq!(fs::read_to_string("/sys/block/vdb/ro").unwrap().trim(), "1");
    assert_eq!(fs::read_dir("/sys/class/net").unwrap().count(), 1);
    let phase = env::var("COREVM_RAM_PHASE").unwrap();
    assert!(matches!(phase.as_str(), "write" | "read"));
    let sock = format!("/lab/{phase}-sockets/hv-test.sock");
    assert_eq!(
        fs::canonicalize("/run/vmm-san/hv-test.sock").unwrap(),
        Path::new(&sock)
    );
    let mut disk = SanDiskConnection::open("hv-test", "disk.raw").unwrap();
    assert_eq!(disk.disk_size, 32768);
    let mut source = mirror();
    let mut receiver = mirror();
    let mut ram = GuestMemory::new(3 * PAGE);
    // Force unaligned I/O across several CoreSAN chunk boundaries.
    let mut offset = 4093u64;
    for (i, pages) in [3, 1, 1, 0].into_iter().enumerate() {
        match i {
            0 => ram.ram_mut().as_mut_slice().fill(42),
            1 => ram.ram_mut().as_mut_slice()[PAGE..2 * PAGE].fill(0),
            2 => ram.ram_mut().as_mut_slice()[3 * PAGE - 1] = 91,
            _ => {}
        }
        let frame = source.encode(&ram).unwrap();
        assert!(offset + frame.len() as u64 <= disk.disk_size);
        if phase == "write" {
            disk.pwrite(&frame, offset).unwrap();
            disk.flush().unwrap();
        } else {
            // Derive the expected content independently of all on-disk bytes.
            let mut stored = vec![0; frame.len()];
            assert_eq!(disk.pread(&mut stored, offset).unwrap(), frame.len());
            assert_eq!(stored, frame);
            assert!(receiver.apply_ram(&stored[..stored.len() - 1]).is_err());
            let seq = i as u64;
            assert_eq!(receiver.sequence(), seq);
            let previous = (seq > 0).then_some(Generation {
                stream: STREAM,
                sequence: seq,
            });
            assert_eq!(receiver.apply_ram_with_previous(&stored), Ok(previous));
            assert_eq!(receiver.apply_ram(&stored), Err(RamError::Sequence));
            assert_eq!(
                receiver.accepted_ram(),
                Some((
                    Generation {
                        stream: STREAM,
                        sequence: seq + 1
                    },
                    pages,
                    ram.ram().as_slice()
                ))
            );
        }
        offset += frame.len() as u64;
        source.apply_ram(&frame).unwrap();
    }
    disk.close_confirmed().unwrap();
    if phase == "read" {
        let mut copy = GuestMemory::new(3 * PAGE);
        receiver.restore(&mut copy, STREAM, 4).unwrap();
        assert_eq!(copy.ram().as_slice(), ram.ram().as_slice());
        assert!(require_native_checkpoint().is_err());
    }
    eprintln!("CoreSAN RAM {phase} frames=4 pages=3,1,1,0 close=1");
}
