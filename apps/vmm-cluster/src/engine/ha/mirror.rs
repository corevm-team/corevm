//! Internal trust boundary. Only an authenticated SAN / hypervisor adapter may
//! construct these receipts. Never deserialize them from VM config, heartbeat,
//! mount metadata, a successful FLUSH or the health dashboard.

mod receipts;

use super::{
    fencing::{self, Attempt, Permit},
    Value,
};
use std::time::Instant;

// All components must refer to the same committed final barrier. The adapter
// checks format/profile compatibility, complete vCPU/device inventory, DMA and
// I/O quiescence, layout, hashes and gap-free deltas before issuing a receipt.
struct DiskPoint {
    volume: String,
    file: String,
    rel_path: String,
    file_version: i64,
    local_epoch: i64,
    flush_id: String,
    size_bytes: u64,
    chunk_size: u64,
    pinned_receipt: Vec<u8>,
    chunk_manifest: String,
    generation: u64,
}

struct PausedRestore {
    manifest: String,
    generation: u64,
    ram: u64,
    cpu: u64,
    devices: u64,
    runtime: u64,
    disks: Vec<(usize, DiskPoint)>, // slot and exact image at barrier
}

impl PausedRestore {
    fn checkpoint(&self) -> fencing::Checkpoint {
        fencing::Checkpoint {
            manifest: self.manifest.clone(),
            generation: self.generation,
            disks: self
                .disks
                .iter()
                .map(|(_, disk)| {
                    (
                        (disk.volume.clone(), disk.file.clone()),
                        (disk.generation, disk.chunk_manifest.clone()),
                    )
                })
                .collect(),
        }
    }
}

// Independent latest committed point. A v1 receipt alone does not establish
// that the pinned checkpoint remains the most recent committed generation.
struct CommittedDisk {
    checkpoint: String,
    slot: usize,
    volume: String,
    file: String,
    digest: String,
    file_version: i64,
    generation: u64,
}

struct Evidence<'a> {
    fencing: fencing::Proof<'a>,
    current_manifest: String,
    current_generation: u64,
    paused: PausedRestore,
    committed: Vec<CommittedDisk>,
}

fn images(config: &Value) -> Result<Vec<(usize, &str)>, String> {
    if config
        .get("iso_image")
        .is_some_and(|iso| iso.as_str() != Some(""))
    {
        return Err("Attached media unsupported for RAM HA".into());
    }
    fencing::disks(config)
}

// These are missing provider guarantees, not capabilities supplied by a caller.
// Keep the API diagnosis and the failure-path refusal in sync.
pub(super) fn blockers(config: &Value) -> Vec<String> {
    let mut missing = Vec::new();
    match images(config) {
        Err(e) => missing.push(e),
        Ok(disks) => {
            for (slot, _) in disks {
                missing.push(format!(
                    "Disk slot {slot}: no authenticated CoreSAN volume and file identity"
                ));
            }
        }
    }
    missing.extend(
        [
            "No current CoreSAN quorum certificate",
            "No cluster-wide exclusive target writer lease and epoch",
            "Source host and previous writer fencing not confirmed",
            "No durable remote generation and complete chunk manifest for every disk",
            "Missing pinned CoreSAN v1 receipts and authenticated target re-verification",
            "No consistent paused checkpoint with RAM, CPU, devices, runtime and disk generations",
            "Atomic single-use resume under valid fencing and leases unavailable",
        ]
        .map(String::from),
    );
    missing
}

fn validate<'a>(
    request: &Attempt,
    proof: Evidence<'a>,
    now: Instant,
) -> Result<(Permit<'a>, PausedRestore), String> {
    if request.mode != super::Mode::RamMirror {
        return Err("Checkpoint verification requires RAM mirror policy".into());
    }
    let mut permit = fencing::authorize(request, proof.fencing, now)?;
    let restore = &proof.paused;
    if proof.current_manifest.trim().is_empty()
        || restore.manifest != proof.current_manifest
        || restore.generation != proof.current_generation
        || restore.generation == 0
        || [restore.ram, restore.cpu, restore.devices, restore.runtime]
            .iter()
            .any(|&g| g != restore.generation)
    {
        return Err("Incomplete or stale paused checkpoint".into());
    }
    let disks = images(request.config)?;
    if disks.len() != restore.disks.len() || disks.len() != proof.committed.len() {
        return Err("Incomplete CoreSAN coverage".into());
    }
    for (((slot, _), replica), (index, disk)) in
        disks.into_iter().zip(&proof.committed).zip(&restore.disks)
    {
        if slot != replica.slot
            || slot != *index
            || !permit.covers(slot, &disk.volume, &disk.file)
            || !permit.matches_flush(
                slot,
                disk.size_bytes,
                disk.file_version,
                disk.local_epoch,
                &disk.flush_id,
            )
            || disk.volume != replica.volume
            || disk.file != replica.file
            || disk.chunk_manifest != replica.digest
            || disk.file_version != replica.file_version
            || disk.chunk_manifest.trim().is_empty()
        {
            return Err("CoreSAN volume mapping mismatch".into());
        }
        if replica.checkpoint != restore.manifest
            || disk.generation == 0
            || replica.generation != disk.generation
        {
            return Err("Remote durable generation does not match checkpoint".into());
        }
    }
    permit.bind_checkpoint(restore.checkpoint());
    Ok((permit, proof.paused))
}

async fn verify_takeover<'a>(
    request: &Attempt<'_>,
    proof: Evidence<'a>,
    target: &impl receipts::Verifier,
    reserve: impl FnOnce(&Permit<'_>) -> Result<(), String>,
) -> Result<(Permit<'a>, receipts::Verified), String> {
    let (permit, restore) = validate(request, proof, Instant::now())?;
    reserve(&permit)?;
    let verified = receipts::verify_all(&permit, restore, target).await?;
    Ok((permit, verified))
}

// CoreSAN /verify exists. Loading a trusted checkpoint, fencing proof,
// paused restore and authenticated target registration is still unavailable.
async fn prepare<'a>(request: &Attempt<'a>) -> Result<(Evidence<'a>, receipts::Target), String> {
    Err(format!(
        "RAM HA blocked: {}",
        blockers(request.config).join(", ")
    ))
}

// Must revalidate current quorum, fencing, manifest and every lease atomically
// with single-use resume and confirm the running operation on the target.
async fn resume_once(
    _permit: Permit<'_>,
    _restore: receipts::Verified,
) -> Result<fencing::Receipt, String> {
    Err("Atomic fenced resume unavailable".into())
}

// HTTPS receipt verification alone provides no authority over writers.
impl fencing::readback::Authority for receipts::Target {}

pub(super) async fn takeover(
    request: &Attempt<'_>,
    reserve: impl FnOnce(&Permit<'_>) -> Result<(), String>,
    recheck: impl Fn(&fencing::Pending) -> Result<(), String>,
    sent: &mut bool,
) -> Result<fencing::Confirmed, String> {
    images(request.config)?;
    let (proof, target) = prepare(request).await?;
    let (permit, restore) = verify_takeover(request, proof, &target, reserve).await?;
    permit.require_checkpoint(&restore.paused().checkpoint())?;
    let pending = permit.pending();
    pending.revalidate(&target).await?;
    recheck(&pending)?;
    permit.check_live(Instant::now())?;
    *sent = true;
    let receipt = pending.until_expiry(resume_once(permit, restore)).await?;
    pending.confirm_activation(receipt, &target).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn request(config: &Value) -> Attempt<'_> {
        Attempt {
            source_san: "a",
            target_san: "b",
            cluster: "c",
            vm: "vm",
            source: "src",
            target: "dst",
            operation: "op",
            config,
            mode: super::super::Mode::RamMirror,
        }
    }

    fn fixture<'a>(request: &Attempt<'a>, now: Instant) -> Evidence<'a> {
        let disks: Vec<_> = images(request.config)
            .unwrap()
            .into_iter()
            .map(|(slot, _)| (slot, receipts::test_disk(slot)))
            .collect();
        let committed = disks
            .iter()
            .map(|(slot, d)| CommittedDisk {
                checkpoint: "checkpoint".into(),
                slot: *slot,
                volume: d.volume.clone(),
                file: d.file.clone(),
                digest: d.chunk_manifest.clone(),
                file_version: d.file_version,
                generation: d.generation,
            })
            .collect();
        Evidence {
            fencing: fencing::fixture(request, now),
            current_manifest: "checkpoint".into(),
            current_generation: 6,
            paused: PausedRestore {
                manifest: "checkpoint".into(),
                generation: 6,
                ram: 6,
                cpu: 6,
                devices: 6,
                runtime: 6,
                disks,
            },
            committed,
        }
    }

    #[test]
    fn exact_checkpoint_and_every_disk_are_required() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","","/vmm/san/demo/disk-2"]});
        let request = request(&config);
        let now = Instant::now();
        let valid = fixture(&request, now);
        assert!(validate(&request, valid, now).is_ok());
        assert!(validate(
            &request,
            fixture(&request, now),
            now + Duration::from_secs(5)
        )
        .is_err());
        let faults: &[fn(&mut Evidence)] = &[
            |p| p.current_generation = 7,
            |p| p.paused.cpu = 0,
            |p| p.paused.devices = 5,
            |p| p.paused.ram = 7,
            |p| p.paused.runtime = 0,
            |p| p.paused.manifest = "old".into(),
            |p| p.committed.truncate(1),
            |p| p.committed[1].checkpoint = "other".into(),
            |p| p.paused.disks.truncate(1),
            |p| p.committed[1].slot = 1,
            |p| p.committed[1].volume.clear(),
            |p| p.committed[1].file = "other".into(),
            |p| p.committed[1].digest.clear(),
            |p| p.committed[1].generation = 8,
            |p| p.committed[1].file_version = 10,
            |p| {
                p.committed[1].file = "other".into();
                p.paused.disks[1].1.file = "other".into();
            },
        ];
        for (i, fault) in faults.iter().enumerate() {
            let mut proof = fixture(&request, now);
            fault(&mut proof);
            assert!(
                validate(&request, proof, now).is_err(),
                "accepted fault {i}"
            );
        }
    }

    struct TargetMock<'a> {
        expected: Vec<Vec<u8>>,
        calls: std::cell::Cell<usize>,
        fault: &'a str,
    }

    impl<'a> TargetMock<'a> {
        fn new(proof: &Evidence, fault: &'a str) -> Self {
            Self {
                expected: proof
                    .paused
                    .disks
                    .iter()
                    .map(|(_, d)| d.pinned_receipt.clone())
                    .collect(),
                calls: 0.into(),
                fault,
            }
        }
    }

    impl receipts::Verifier for TargetMock<'_> {
        async fn post(
            &self,
            target: &str,
            path: &str,
            pinned: &[u8],
        ) -> Result<receipts::Response, String> {
            assert_eq!(path, "/api/replication/v1/verify");
            assert_eq!(target, "b");
            let index = self.calls.get();
            self.calls.set(index + 1);
            assert_eq!(pinned, self.expected[index]);
            let mut reply = receipts::Response {
                peer: target.into(),
                status: 200,
                body: pinned.to_vec(),
            };
            // The first disk succeeds even in partial-failure scenarios.
            if index == 1 {
                let mut wire: Value = serde_json::from_slice(pinned).unwrap();
                match self.fault {
                    "stalled" => return std::future::pending().await,
                    "timeout" => return Err("timeout".into()),
                    "wrong-peer" => reply.peer = "a".into(),
                    "conflict" => reply.status = 409,
                    "redirect" => reply.status = 307,
                    "accepted" => reply.status = 202,
                    "empty" => wire = Value::Null,
                    "other-disk" => wire = serde_json::from_slice(&self.expected[0]).unwrap(),
                    "epoch" => wire["target_epoch"] = 1.into(),
                    "tick" => wire["target_tick"] = 1.into(),
                    "superseded" => wire["receipt_id"] = uuid::Uuid::new_v4().to_string().into(),
                    "reflush" => {
                        wire["manifest"]["flush_id"] = uuid::Uuid::new_v4().to_string().into()
                    }
                    "changed-version" => wire["manifest"]["version"] = 18.into(),
                    "extra" => wire["approved"] = true.into(),
                    "" => {}
                    _ => panic!("unexpected call"),
                }
                reply.body = serde_json::to_vec_pretty(&wire).unwrap();
            }
            Ok(reply)
        }
    }

    #[tokio::test]
    async fn confirmation_requires_reserved_checkpoint_and_all_file_generations() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","","/vmm/san/demo/disk-2"]});
        let request = request(&config);
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let proof = fixture(&request, Instant::now());
        let target = TargetMock::new(&proof, "");
        let (permit, verified) = verify_takeover(&request, proof, &target, |permit| {
            let tx = db.unchecked_transaction().unwrap();
            permit.reserve(&tx)?;
            tx.commit().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        permit.pending().check_current(&db).unwrap();
        // Both replicas agree with an old paused image. That ACK must still
        // fail against this operation's independently reserved checkpoint.
        let mut stale = fixture(&request, Instant::now());
        stale.paused.disks[1].1.generation -= 1;
        stale.committed[1].generation -= 1;
        let (other, _) = validate(&request, stale, Instant::now()).unwrap();
        assert!(other
            .require_checkpoint(&verified.paused().checkpoint())
            .is_err());
        assert!(permit
            .pending()
            .confirm(other.pending().simulated_reply(), Instant::now())
            .is_err());
        let pending = permit
            .pending()
            .confirm(permit.pending().simulated_reply(), Instant::now())
            .unwrap();
        db.execute("UPDATE ha_generation_history SET generation=generation+1 WHERE volume='11223344-1122-4334-8112-123456789012' AND object_id=?1",[fencing::test_file_id(2).to_string()]).unwrap();
        assert!(pending.check_current(&db).is_err());
    }

    #[tokio::test]
    async fn second_disk_verification_cannot_outlive_the_writer_lease() {
        let config = serde_json::json!({"bios_type":"seabios","disk_images":["/vmm/san/demo/disk-0","","/vmm/san/demo/disk-2"]});
        let request = request(&config);
        // The fixture supplies a five-second lease. Begin near its end.
        let proof = fixture(&request, Instant::now() - Duration::from_millis(4700));
        let target = TargetMock::new(&proof, "stalled");
        let (permit, restore) = validate(&request, proof, Instant::now()).unwrap();
        let pending = permit.pending();
        let receipt = permit.pending().simulated_reply();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            receipts::verify_all(&permit, restore, &target),
        )
        .await
        .expect("stalled target exceeded the lease")
        .err()
        .expect("unexpected verified restore");
        assert!(error.contains("expired"), "{error}");
        assert_eq!(target.calls.get(), 2);
        assert!(pending.confirm(receipt, Instant::now()).is_err());
    }

    #[tokio::test]
    async fn only_exact_fresh_verify_for_every_pinned_disk_passes() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","","/vmm/san/demo/disk-2"]});
        let request = request(&config);
        for fault in [
            "",
            "timeout",
            "wrong-peer",
            "conflict",
            "redirect",
            "accepted",
            "empty",
            "other-disk",
            "epoch",
            "tick",
            "superseded",
            "reflush",
            "changed-version",
            "extra",
        ] {
            let proof = fixture(&request, Instant::now());
            let target = TargetMock::new(&proof, fault);
            let result = verify_takeover(&request, proof, &target, |_| Ok(())).await;
            assert_eq!(result.is_ok(), fault.is_empty(), "{fault}");
            assert_eq!(target.calls.get(), 2);
        }
    }

    #[tokio::test]
    async fn disk_receipts_cannot_replace_fencing_or_atomic_resume() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","","/vmm/san/demo/disk-2"]});
        let request = request(&config);
        let mut stale = request.clone();
        stale.operation = "old";
        let proof = fixture(&stale, Instant::now());
        let target = TargetMock::new(&proof, "unexpected");
        assert!(verify_takeover(&request, proof, &target, |_| Ok(()))
            .await
            .is_err());
        assert_eq!(target.calls.get(), 0);

        let proof = fixture(&request, Instant::now());
        let target = TargetMock::new(&proof, "");
        let (permit, verified) = verify_takeover(&request, proof, &target, |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(target.calls.get(), 2);
        assert!(resume_once(permit, verified).await.is_err());
        let mut sent = false;
        assert!(takeover(&request, |_| Ok(()), |_| Ok(()), &mut sent)
            .await
            .is_err());
        assert!(!sent);
    }

    #[tokio::test]
    async fn invalid_pins_or_missing_native_state_block_before_any_target_request() {
        use serde_json::json;
        let config = json!({"disk_images":["/vmm/san/demo/disk-0","","/vmm/san/demo/disk-2"]});
        let request = request(&config);
        for (field, invalid) in [
            ("/manifest/request/checkpoint_id", json!("old")),
            ("/manifest/request/source_node", json!("c")),
            ("/manifest/request/target_node", json!("a")),
            (
                "/manifest/request/file_id",
                json!(fencing::test_file_id(2) - 1),
            ),
            (
                "/manifest/request/file_id",
                json!(fencing::test_file_id(2).to_string()),
            ),
            ("/manifest/request/volume_id", json!("other")),
            ("/manifest/request/rel_path", json!("disk-0")),
            ("/manifest/format", json!(2)),
            ("/manifest/version", json!(18)),
            ("/manifest/writer_epoch", json!(4)),
            (
                "/manifest/flush_id",
                json!(uuid::Uuid::new_v4().to_string()),
            ),
            ("/manifest/size_bytes", json!(4098)),
            ("/manifest/chunk_size", json!(0)),
            ("/manifest/chunk_count", json!(1)),
            ("/manifest/manifest_sha256", json!("a".repeat(64))),
            ("/manifest/manifest_sha256", json!("z".repeat(64))),
            ("/receipt_id", json!("not-a-uuid")),
            ("/target_tick", json!(-1)),
            ("/target_epoch", json!(-1)),
        ] {
            let mut proof = fixture(&request, Instant::now());
            let body = &mut proof.paused.disks[1].1.pinned_receipt;
            let mut wire: Value = serde_json::from_slice(body).unwrap();
            *wire.pointer_mut(field).unwrap() = invalid;
            *body = serde_json::to_vec(&wire).unwrap();
            let target = TargetMock::new(&proof, "unexpected");
            assert!(
                verify_takeover(&request, proof, &target, |_| Ok(()))
                    .await
                    .is_err(),
                "{field}"
            );
            assert_eq!(target.calls.get(), 0, "{field}");
        }
        let faults: &[fn(&mut Evidence)] = &[
            |p| p.paused.cpu = 0,
            |p| p.paused.devices = 0,
            |p| p.current_generation += 1,
            |p| p.committed[1].generation += 1,
            |p| p.paused.disks[1].1.pinned_receipt.clear(),
            |p| p.paused.disks[1].1.pinned_receipt = p.paused.disks[0].1.pinned_receipt.clone(),
            |p| {
                let first: Value =
                    serde_json::from_slice(&p.paused.disks[0].1.pinned_receipt).unwrap();
                let second = &mut p.paused.disks[1].1.pinned_receipt;
                let mut wire: Value = serde_json::from_slice(second).unwrap();
                wire["receipt_id"] = first["receipt_id"].clone();
                *second = serde_json::to_vec(&wire).unwrap();
            },
            |p| {
                let disk = &mut p.paused.disks[1].1;
                disk.rel_path = "other".into();
                let mut wire: Value = serde_json::from_slice(&disk.pinned_receipt).unwrap();
                wire["manifest"]["request"]["rel_path"] = "other".into();
                disk.pinned_receipt = serde_json::to_vec(&wire).unwrap();
            },
        ];
        for fault in faults {
            let mut proof = fixture(&request, Instant::now());
            fault(&mut proof);
            let target = TargetMock::new(&proof, "unexpected");
            assert!(verify_takeover(&request, proof, &target, |_| Ok(()))
                .await
                .is_err());
            assert_eq!(target.calls.get(), 0);
        }
    }

    #[test]
    fn malformed_or_ambiguous_inventory_is_blocked() {
        use serde_json::json;
        for config in [
            json!({}),
            json!({"disk_images":[]}),
            json!({"disk_images":[""]}),
            json!({"disk_images":["a",null]}),
            json!({"disk_images":["a","a"]}),
            json!({"disk_images":["a","","","","","unsupported"]}),
            json!({"disk_images":["a"],"iso_image":"local"}),
        ] {
            assert!(images(&config).is_err());
        }
    }
}
