//! Disposable Debian overlay only. Exercise the agent and disk client in the
//! same process so that CoreSAN observes the real UDS peer PID for both slots.
use super::coresan_open::LocalOpenReader;
use libcorevm::san_disk::SanDiskConnection;
use std::{env, fs, net::Ipv4Addr, path::Path};
use vmm_core::cluster::{ColdImageSlot, ColdSanIdentity};

const SIZE: usize = 8192;

fn binding(disk: &SanDiskConnection, slot: usize) -> ColdSanIdentity {
    ColdSanIdentity {
        slot: ColdImageSlot::Disk(slot),
        volume_id: disk.volume_id.clone(),
        rel_path: disk.rel_path.clone(),
        file_id: i64::try_from(disk.file_id).unwrap(),
        size_bytes: SIZE as u64,
        uds_socket: Some(format!("/run/vmm-san/{}.sock", disk.volume_id)),
    }
}

#[tokio::test]
#[ignore = "requires single.py, a disposable Debian overlay and private CoreSAN fixtures"]
async fn guest_coresan_open() {
    assert_eq!(env::current_dir().unwrap(), Path::new("/lab"));
    assert_eq!(fs::read_to_string("/sys/block/vdb/ro").unwrap().trim(), "1");
    let interfaces: Vec<_> = fs::read_dir("/sys/class/net")
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(interfaces, ["lo"]);
    let volume = env::var("COREVM_OPEN_VOLUME").unwrap();
    let id = uuid::Uuid::parse_str(&volume).unwrap();
    assert!(!id.is_nil() && id.to_string() == volume);
    let port: u16 = env::var("COREVM_OPEN_PORT").unwrap().parse().unwrap();
    let reader = LocalOpenReader::new(
        (Ipv4Addr::LOCALHOST, port).into(),
        &env::var("COREVM_OPEN_NODE").unwrap(),
        &env::var("COREVM_OPEN_SECRET").unwrap(),
    )
    .unwrap();

    let mut a = SanDiskConnection::open(&volume, "disk-a.raw").unwrap();
    let mut b = SanDiskConnection::open(&volume, "disk-b.raw").unwrap();
    assert_eq!((a.disk_size, b.disk_size), (0, 0));
    assert_ne!(a.file_id, b.file_id);
    // Deliberately skip one AHCI slot. The result order follows the capture.
    let slots = [binding(&a, 0), binding(&b, 2)];
    a.pwrite(&[0x41; SIZE], 0).unwrap();
    b.pwrite(&[0x42; SIZE], 0).unwrap();
    a.flush().unwrap();
    assert!(reader.read_slots(&slots).await.is_err());
    b.flush().unwrap();
    let initial = reader.read_slots(&slots).await.unwrap();
    assert_eq!(initial.len(), 2);
    assert_eq!(reader.read_slots(&slots).await.unwrap(), initial);

    b.pwrite(b"new", 4095).unwrap();
    assert!(reader.read_slots(&slots).await.is_err());
    b.flush().unwrap();
    let latest = reader.read_slots(&slots).await.unwrap();
    initial[0].recheck(&latest[0]).unwrap();
    initial[1].after_drain(&latest[1]).unwrap();
    assert!(initial[1].recheck(&latest[1]).is_err());
    let mut data = [0; 5];
    b.pread(&mut data, 4094).unwrap();
    assert_eq!(&data, b"BnewB");

    b.close_confirmed().unwrap();
    assert!(reader.read_slots(&slots).await.is_err());
    let mut reopened = SanDiskConnection::open(&volume, "disk-b.raw").unwrap();
    assert_eq!(reopened.file_id, b.file_id);
    assert_eq!(reopened.disk_size, SIZE as u64);
    reopened.flush().unwrap();
    let replaced = reader.read_slots(&slots).await.unwrap();
    assert!(latest[1].after_drain(&replaced[1]).is_err());
    latest[0].recheck(&replaced[0]).unwrap();
    reopened.close_confirmed().unwrap();
    a.close_confirmed().unwrap();
    for slot in &slots {
        assert!(reader.read_slots(std::slice::from_ref(slot)).await.is_err());
    }
}
