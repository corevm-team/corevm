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

/// Invoked on the disposable CoreSAN target after restart, before target OPEN.
#[tokio::test]
#[ignore = "requires the isolated two-node CoreSAN restart-target lab on node2"]
async fn guest_coresan_verify() {
    use vmm_core::cluster::ColdSanReceipt;

    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        source: String,
        target: String,
        checkpoint: String,
        volume: String,
        file_id: i64,
        size_bytes: u64,
        receipt: ColdSanReceipt,
    }

    let cwd = env::current_dir().unwrap();
    let suffix = cwd
        .to_str()
        .and_then(|path| path.strip_prefix("/var/tmp/coresan."))
        .expect("Expected private CoreSAN lab directory");
    assert!(suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_alphanumeric()));
    assert_eq!(
        fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap()
            .trim(),
        "node2"
    );
    assert_eq!(fs::read_to_string("/sys/block/vdb/ro").unwrap().trim(), "1");
    let mut interfaces = fs::read_dir("/sys/class/net")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path != Path::new("/sys/class/net/lo"));
    assert!(Path::new("/sys/class/net/lo").is_dir());
    let private = interfaces.next().expect("Missing private CoreSAN link");
    assert!(interfaces.next().is_none());
    // tests/qemu/coresan.py assigns this MAC to node2 on the private stream.
    assert_eq!(
        fs::read_to_string(private.join("address")).unwrap().trim(),
        "52:54:00:77:00:12"
    );

    for name in ["verify.json", "header"] {
        let metadata = fs::symlink_metadata(name).unwrap();
        assert!(metadata.is_file() && metadata.len() <= 32 * 1024);
    }
    let bytes = fs::read("verify.json").unwrap();
    let input: Input = serde_json::from_slice(&bytes).expect("Invalid CoreSAN verify input");
    // Reject positional arrays, including nested manifest and request arrays.
    assert!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            == serde_json::to_value(&input).unwrap()
    );
    for id in [
        &input.source,
        &input.target,
        &input.checkpoint,
        &input.volume,
    ] {
        let parsed = uuid::Uuid::parse_str(id).unwrap();
        assert!(!parsed.is_nil() && parsed.to_string() == *id);
    }
    assert!(input.source != input.target && input.file_id > 0 && input.size_bytes > 0);
    let slot = ColdSanIdentity {
        slot: ColdImageSlot::Disk(0),
        uds_socket: Some(format!("/run/vmm-san/{}.sock", input.volume)),
        volume_id: input.volume,
        rel_path: "probe.raw".into(),
        file_id: input.file_id,
        size_bytes: input.size_bytes,
    };
    let header = fs::read_to_string("header").expect("Missing CoreSAN header");
    let secret = header
        .strip_prefix("X-CoreSAN-Secret: ")
        .expect("Invalid CoreSAN header");
    let reader = LocalOpenReader::new((Ipv4Addr::LOCALHOST, 17443).into(), &input.target, secret)
        .expect("Invalid local CoreSAN configuration");
    let pinned = [input.receipt];
    let verified = reader
        .verify_slots(&input.source, &input.checkpoint, &[slot], &pinned)
        .await
        .expect("Target receipt verification failed");
    assert!(verified == pinned);
    println!("\nAGENT_VERIFY_OK slots=1");
}

const PAIR_OFFSET: u64 = 4093;
const PAIR_BYTES: usize = 48;
const PAIR_SIZE: u64 = PAIR_OFFSET + PAIR_BYTES as u64;
const PAIR_FILES: [(usize, &str); 2] = [(0, "probe.raw"), (2, "second.raw")];

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct PairInput {
    source: String,
    target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volumes: Option<[String; 2]>,
    checkpoint: String,
    data: [String; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    slots: Option<[PairSlot; 2]>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct PairSlot {
    slot: usize,
    source: String,
    target: String,
    checkpoint: String,
    volume: String,
    rel_path: String,
    file_id: i64,
    size_bytes: u64,
    receipt: vmm_core::cluster::ColdSanReceipt,
}

impl PairInput {
    // The host chooses either a single volume or two ordered, distinct volumes.
    // Never derive this mapping from an OPEN response or a received receipt.
    fn ordered_volumes(&self) -> Option<[&str; 2]> {
        let ids = match (&self.volume, &self.volumes) {
            (Some(id), None) => [id.as_str(); 2],
            (None, Some([a, b])) if a != b => [a.as_str(), b.as_str()],
            _ => return None,
        };
        ids.iter()
            .all(|id| uuid::Uuid::parse_str(id).is_ok_and(|v| !v.is_nil() && v.to_string() == *id))
            .then_some(ids)
    }
}

#[test]
fn pair_volume_contract_is_explicit_and_ordered() {
    let a = "abcdef01-2222-4333-8444-555555555555";
    let b = "abcdef02-2222-4333-8444-555555555555";
    let mut input = PairInput {
        source: a.into(),
        target: b.into(),
        volume: Some(a.into()),
        volumes: None,
        checkpoint: a.into(),
        data: [String::new(), String::new()],
        slots: None,
    };
    assert_eq!(input.ordered_volumes(), Some([a, a]));
    input.volumes = Some([a.into(), b.into()]);
    assert!(input.ordered_volumes().is_none());
    input.volume = None;
    assert_eq!(input.ordered_volumes(), Some([a, b]));
    for invalid in [
        a.to_owned(),
        String::new(),
        b.to_uppercase(),
        uuid::Uuid::nil().to_string(),
    ] {
        input.volumes = Some([a.into(), invalid]);
        assert!(input.ordered_volumes().is_none());
    }
    input.volumes = None;
    assert!(input.ordered_volumes().is_none());
}

fn pair_lab(target: bool) -> (PairInput, LocalOpenReader) {
    let (host, mac) = if target {
        ("node2", "52:54:00:77:00:12")
    } else {
        ("node1", "52:54:00:77:00:11")
    };
    let cwd = env::current_dir().unwrap();
    let suffix = cwd
        .to_str()
        .and_then(|p| p.strip_prefix("/var/tmp/coresan."))
        .expect("Expected private CoreSAN lab directory");
    assert!(suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_alphanumeric()));
    assert_eq!(
        fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap()
            .trim(),
        host
    );
    assert_eq!(fs::read_to_string("/sys/block/vdb/ro").unwrap().trim(), "1");
    let mut interfaces = fs::read_dir("/sys/class/net")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path != Path::new("/sys/class/net/lo"));
    assert!(Path::new("/sys/class/net/lo").is_dir());
    let private = interfaces.next().expect("Missing private CoreSAN link");
    assert!(interfaces.next().is_none());
    assert_eq!(
        fs::read_to_string(private.join("address")).unwrap().trim(),
        mac
    );

    for name in ["pair.json", "header"] {
        let metadata = fs::symlink_metadata(name).unwrap();
        assert!(metadata.is_file() && metadata.len() <= 32 * 1024);
    }
    let bytes = fs::read("pair.json").unwrap();
    let input: PairInput = serde_json::from_slice(&bytes).expect("Invalid CoreSAN pair input");
    assert!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
            == serde_json::to_value(&input).unwrap()
    );
    assert_eq!(input.slots.is_some(), target);
    input
        .ordered_volumes()
        .expect("Invalid CoreSAN pair volumes");
    for id in [&input.source, &input.target, &input.checkpoint] {
        let parsed = uuid::Uuid::parse_str(id).unwrap();
        assert!(!parsed.is_nil() && parsed.to_string() == *id);
    }
    assert!(input.source != input.target && input.data[0] != input.data[1]);
    for data in &input.data {
        assert!(data.len() == PAIR_BYTES && data.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    let header = fs::read_to_string("header").expect("Missing CoreSAN header");
    let secret = header
        .strip_prefix("X-CoreSAN-Secret: ")
        .expect("Invalid CoreSAN header");
    let node = if target { &input.target } else { &input.source };
    let reader = LocalOpenReader::new((Ipv4Addr::LOCALHOST, 17443).into(), node, secret)
        .expect("Invalid local CoreSAN configuration");
    (input, reader)
}

fn pair_identity(volume: &str, index: usize, file_id: i64) -> ColdSanIdentity {
    let (slot, path) = PAIR_FILES[index];
    assert!(file_id > 0);
    ColdSanIdentity {
        slot: ColdImageSlot::Disk(slot),
        volume_id: volume.to_owned(),
        rel_path: path.into(),
        file_id,
        size_bytes: PAIR_SIZE,
        uds_socket: Some(format!("/run/vmm-san/{volume}.sock")),
    }
}

fn absent(path: &str) -> bool {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Ok(_) => false,
        Err(e) => panic!("Cannot inspect pair marker {path}: {e}"),
    }
}

async fn wait_for_pair_gate(name: &str, directory: bool) {
    loop {
        assert!(absent("pair.abort"));
        if directory {
            assert!(absent("release"), "Early CLOSE request");
        }
        if !absent(name) {
            let metadata = fs::symlink_metadata(name).unwrap();
            assert!(if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            });
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[tokio::test]
#[ignore = "requires the isolated CoreSAN pair lab on node1"]
async fn guest_coresan_pair_source() {
    let (input, reader) = pair_lab(false);
    for path in [
        "ready.json",
        "release",
        "drain.go",
        "drain.done",
        "confirm.go",
        "confirmed.json",
        "pair.abort",
    ] {
        assert!(absent(path));
    }
    let volumes = input.ordered_volumes().unwrap();
    let mut disks = [0, 1].map(|i| SanDiskConnection::open(volumes[i], PAIR_FILES[i].1).unwrap());
    assert_ne!(disks[0].file_id, disks[1].file_id);
    assert!(disks.iter().all(|disk| disk.disk_size == 0));
    let slots = [0, 1].map(|i| pair_identity(volumes[i], i, disks[i].file_id.try_into().unwrap()));
    for (disk, payload) in disks.iter().zip(&input.data) {
        disk.pwrite(payload.as_bytes(), PAIR_OFFSET).unwrap();
        disk.flush().unwrap();
    }
    let ready = reader.read_slots(&slots).await.unwrap();
    assert_eq!(ready.len(), 2);
    {
        let file = fs::File::create_new("ready.tmp").unwrap();
        serde_json::to_writer(&file, &ready).unwrap();
        file.sync_all().unwrap();
    }
    fs::rename("ready.tmp", "ready.json").unwrap();

    let drained = tokio::time::timeout(std::time::Duration::from_secs(90), async {
        // After preflight the same writer must flush every open session again,
        // even when the data has not changed. The host checks both independently.
        wait_for_pair_gate("drain.go", true).await;
        assert!(absent("confirm.go"));
        let current = reader.read_slots(&slots).await.unwrap();
        assert_eq!(current.len(), ready.len());
        for (pinned, live) in ready.iter().zip(&current) {
            pinned.recheck(live).unwrap();
        }
        for disk in &disks {
            disk.flush().unwrap();
        }
        let drained = reader.read_slots(&slots).await.unwrap();
        reader
            .check_drained_opens(&slots, &ready, &drained)
            .unwrap();
        assert!(absent("confirm.go") && absent("release") && absent("pair.abort"));
        fs::File::create_new("drain.done").unwrap();
        wait_for_pair_gate("confirm.go", true).await;
        let latest = reader.read_slots(&slots).await.unwrap();
        assert_eq!(latest.len(), drained.len());
        for (pinned, live) in drained.iter().zip(&latest) {
            pinned.recheck(live).unwrap();
        }
        let receipts = reader
            .confirm_slots(&input.target, &input.checkpoint, &slots, &latest)
            .await
            .unwrap();
        assert_eq!(receipts.len(), 2);
        let bytes = serde_json::to_vec(&receipts).unwrap();
        assert!(bytes.len() <= 8192);
        let mut file = fs::File::create_new("confirmed.tmp").unwrap();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(absent("release") && absent("confirmed.json") && absent("pair.abort"));
        fs::rename("confirmed.tmp", "confirmed.json").unwrap();
        wait_for_pair_gate("release", false).await;
        drained
    })
    .await
    .expect("Timed out waiting for CoreSAN release");
    let latest = reader.read_slots(&slots).await.unwrap();
    assert_eq!(latest.len(), drained.len());
    for (pinned, current) in drained.iter().zip(&latest) {
        pinned.recheck(current).unwrap();
    }
    for disk in &mut disks {
        disk.close_confirmed().unwrap();
    }
    if input.volumes.is_some() {
        println!("\nAGENT_PAIR_SOURCE_VOLUMES_V1_OK slots=2");
    } else {
        println!("\nAGENT_PAIR_SOURCE_OK slots=2");
    }
}

#[tokio::test]
#[ignore = "requires the isolated CoreSAN pair lab on node2 after restart"]
async fn guest_coresan_pair_target() {
    fn service_pid(name: &str) -> i32 {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(name).unwrap();
        assert!(meta.is_file() && meta.nlink() == 1 && meta.uid() == 0 && meta.len() <= 11);
        let text = fs::read_to_string(name).unwrap();
        let pid = text.strip_suffix('\n').unwrap().parse::<i32>().unwrap();
        assert!(pid > 0 && text == format!("{pid}\n"));
        pid
    }

    let (input, reader) = pair_lab(true);
    let volumes = input.ordered_volumes().unwrap();
    let expected = input.slots.as_ref().expect("Missing target receipts");
    let slots = [0, 1].map(|i| {
        let entry = &expected[i];
        assert_eq!((entry.slot, entry.rel_path.as_str()), PAIR_FILES[i]);
        assert!(entry.source == input.source && entry.target == input.target);
        assert!(entry.checkpoint == input.checkpoint && entry.volume == volumes[i]);
        assert_eq!(entry.size_bytes, PAIR_SIZE);
        pair_identity(volumes[i], i, entry.file_id)
    });
    assert_ne!(slots[0].file_id, slots[1].file_id);
    let pid = service_pid("pid");
    assert_ne!(pid, service_pid("previous.pid"));
    let images = slots
        .each_ref()
        .map(|slot| vmm_core::cluster::ColdSanImage {
            slot: slot.slot,
            path: format!("/vmm/san/lab-{}/{}", slot.volume_id, slot.rel_path),
            volume_id: slot.volume_id.clone(),
        });
    let slots = reader
        .inspect_target(&input.target, pid, &images, &slots)
        .await
        .unwrap();
    let pinned = input.slots.unwrap().map(|entry| entry.receipt);
    let verified = reader
        .verify_slots(&input.source, &input.checkpoint, &slots, &pinned)
        .await
        .unwrap();
    assert!(verified == pinned);

    // A restart or changed mapping during VERIFY must prevent the first OPEN.
    let rechecked = reader
        .inspect_target(&input.target, pid, &images, &slots)
        .await
        .unwrap();
    assert_eq!(rechecked, slots);
    // OPEN acquires a local lease. Verify the entire pair before either OPEN.
    let mut opened = Vec::new();
    for (slot, payload) in slots.iter().zip(&input.data) {
        let mut disk = SanDiskConnection::open(&slot.volume_id, &slot.rel_path).unwrap();
        assert_eq!(disk.file_id, slot.file_id as u64);
        assert_eq!(disk.disk_size, PAIR_SIZE);
        let mut bytes = [0xff; PAIR_BYTES + 1];
        assert_eq!(
            disk.pread(&mut bytes, PAIR_OFFSET - 1).unwrap(),
            bytes.len()
        );
        assert_eq!(bytes[0], 0);
        assert!(&bytes[1..] == payload.as_bytes());
        opened.push((&slot.volume_id, disk.file_id));
        disk.close_confirmed().unwrap();
    }
    if input.volumes.is_some() {
        let file = fs::File::create_new("opened.json").unwrap();
        serde_json::to_writer(&file, &opened).unwrap();
        file.sync_all().unwrap();
        println!("\nAGENT_PAIR_TARGET_VOLUMES_V1_OK slots=2");
    } else {
        println!("\nAGENT_PAIR_TARGET_LOCAL_IDENTITY_V1_OK slots=2");
    }
}
