//! Internal trust boundary. Only an authenticated SAN / hypervisor adapter may
//! construct these receipts. Never deserialize them from VM config, heartbeat,
//! mount metadata, a successful FLUSH or the health dashboard.

use super::{ClusterVm, Plan, Value};
use std::{collections::BTreeSet, time::Instant};

#[derive(PartialEq, Debug, Clone)]
struct Attempt<'a> {
    cluster: &'a str,
    vm: &'a str,
    source: &'a str,
    target: &'a str,
    operation: &'a str,
    config: &'a Value,
}

// All components must refer to the same committed final barrier. The adapter
// checks format/profile compatibility, complete vCPU/device inventory, DMA and
// I/O quiescence, layout, hashes and gap-free deltas before issuing a receipt.
#[derive(PartialEq, Debug, Clone)]
struct DiskPoint {
    volume: String,
    file: String,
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

// A quorum-issued exclusive grant for one volume. Voters must be authenticated
// members of the independently resolved current SAN membership, attesting the
// same operation, manifest, fenced source, lease and durable replica.
struct VolumeGrant {
    slot: usize,
    image: String,
    durable: DiskPoint,
    durable_node: String,
    committed_generation: u64,
    fenced_epoch: u64,
    writer_epoch: u64,
    writer: String,
    voters: BTreeSet<String>,
    lease: String,
    expires: Instant,
}

struct Evidence<'a> {
    attempt: Attempt<'a>,
    members: BTreeSet<String>,
    source_san: String,
    target_san: String,
    fenced_host: String,
    fence_receipt: String,
    current_manifest: String,
    current_generation: u64,
    paused: PausedRestore,
    grants: Vec<VolumeGrant>,
}

fn images(config: &Value) -> Result<Vec<(usize, &str)>, String> {
    if config
        .get("iso_image")
        .is_some_and(|iso| iso.as_str() != Some(""))
    {
        return Err("Attached media unsupported for RAM HA".into());
    }
    let mut disks = Vec::new();
    for (slot, raw) in config["disk_images"]
        .as_array()
        .ok_or("Missing disk inventory")?
        .iter()
        .enumerate()
    {
        let path = raw.as_str().ok_or("Invalid disk")?;
        if path.is_empty() {
            continue;
        } // unused slot
        if path.trim().is_empty() || disks.iter().any(|&(_, p)| p == path) {
            return Err("Ambiguous disk".into());
        }
        disks.push((slot, path));
    }
    if disks.is_empty() {
        return Err("No CoreSAN disks".into());
    }
    Ok(disks)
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
            "No consistent paused checkpoint with RAM, CPU, devices, runtime and disk generations",
            "Atomic single-use resume under valid fencing and leases unavailable",
        ]
        .map(String::from),
    );
    missing
}

fn validate(request: &Attempt, proof: &Evidence, now: Instant) -> Result<(), String> {
    if &proof.attempt != request
        || request.source == request.target
        || [
            request.cluster,
            request.vm,
            request.source,
            request.target,
            request.operation,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        || proof.fenced_host != request.source
        || proof.fence_receipt.trim().is_empty()
        || proof.source_san == proof.target_san
        || proof.members.len() < 2
        || proof.members.iter().any(|s| s.trim().is_empty())
        || !proof.members.contains(&proof.source_san)
        || !proof.members.contains(&proof.target_san)
    {
        return Err("Invalid takeover identity, membership or fencing".into());
    }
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
    if disks.len() != restore.disks.len() || disks.len() != proof.grants.len() {
        return Err("Incomplete CoreSAN coverage".into());
    }
    let mut seen = BTreeSet::new();
    let mut writers = std::collections::BTreeMap::new();
    for (((slot, image), grant), (index, disk)) in
        disks.into_iter().zip(&proof.grants).zip(&restore.disks)
    {
        if slot != grant.slot
            || slot != *index
            || image != grant.image
            || disk != &grant.durable
            || disk.volume.trim().is_empty()
            || disk.file.trim().is_empty()
            || disk.chunk_manifest.trim().is_empty()
            || !seen.insert((&disk.volume, &disk.file))
        {
            return Err("CoreSAN volume mapping mismatch".into());
        }
        let lease = (grant.fenced_epoch, grant.writer_epoch, &grant.lease);
        if writers
            .insert(&disk.volume, lease)
            .is_some_and(|old| old != lease)
        {
            return Err("Conflicting writer grants for the same volume".into());
        }
        if grant.voters.len() <= proof.members.len() / 2
            || !grant.voters.is_subset(&proof.members)
            || grant.fenced_epoch == 0
            || grant.writer_epoch <= grant.fenced_epoch
            || grant.writer != proof.target_san
            || grant.lease.trim().is_empty()
            || grant.expires <= now
        {
            return Err("Missing quorum, writer lease or fencing epoch".into());
        }
        if disk.generation == 0
            || grant.durable_node != proof.target_san
            || grant.committed_generation != disk.generation
        {
            return Err("Remote durable generation does not match checkpoint".into());
        }
    }
    Ok(())
}

// Production endpoints do not exist yet. Keep the two transport operations
// deliberately unavailable until their atomicity and authentication are real.
async fn prepare<'a>(request: &Attempt<'a>) -> Result<Evidence<'a>, String> {
    Err(format!(
        "RAM HA blocked: {}",
        blockers(request.config).join(", ")
    ))
}

// Must revalidate current quorum, fencing, manifest and every lease atomically
// with single-use resume and confirm the running operation on the target.
async fn resume_once(_proof: Evidence<'_>) -> Result<(), String> {
    Err("Atomic fenced resume unavailable".into())
}

pub(super) async fn takeover(
    vm: &ClusterVm,
    source: &str,
    p: &Plan,
    task: &str,
    recheck: impl Fn() -> Result<(), String>,
    sent: &mut bool,
) -> Result<(), String> {
    let request = Attempt {
        cluster: &vm.cluster_id,
        vm: &vm.id,
        source,
        target: &p.node.node_id,
        operation: task,
        config: &p.config,
    };
    images(request.config)?;
    let proof = prepare(&request).await?;
    recheck()?;
    validate(&request, &proof, Instant::now())?;
    *sent = true;
    resume_once(proof).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn fixture<'a>(request: &Attempt<'a>, now: Instant) -> Evidence<'a> {
        let grants = images(request.config)
            .unwrap()
            .into_iter()
            .map(|(slot, path)| VolumeGrant {
                slot,
                image: path.into(),
                durable: DiskPoint {
                    volume: "vol".into(),
                    file: format!("file-{slot}"),
                    chunk_manifest: format!("chunks-{slot}"),
                    generation: 9,
                },
                durable_node: "b".into(),
                committed_generation: 9,
                fenced_epoch: 4,
                writer_epoch: 5,
                writer: "b".into(),
                voters: ["b".into(), "c".into()].into(),
                lease: "lease".into(),
                expires: now + Duration::from_secs(5),
            })
            .collect::<Vec<_>>();
        let disks = grants.iter().map(|g| (g.slot, g.durable.clone())).collect();
        Evidence {
            attempt: request.clone(),
            members: ["a".into(), "b".into(), "c".into()].into(),
            source_san: "a".into(),
            target_san: "b".into(),
            fenced_host: "src".into(),
            fence_receipt: "fence".into(),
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
            grants,
        }
    }

    #[test]
    fn exact_checkpoint_and_every_disk_are_required() {
        let config = serde_json::json!({"disk_images":["one","","two"]});
        let request = Attempt {
            cluster: "c",
            vm: "vm",
            source: "src",
            target: "dst",
            operation: "op",
            config: &config,
        };
        let now = Instant::now();
        let valid = fixture(&request, now);
        assert!(validate(&request, &valid, now).is_ok());
        assert!(validate(&request, &valid, now + Duration::from_secs(5)).is_err());
        let faults: &[fn(&mut Evidence)] = &[
            |p| p.attempt.operation = "old",
            |p| p.attempt.vm = "other",
            |p| p.fenced_host = "dst".into(),
            |p| p.fence_receipt.clear(),
            |p| p.target_san = "a".into(),
            |p| p.current_generation = 7,
            |p| p.paused.cpu = 0,
            |p| p.paused.devices = 5,
            |p| p.paused.ram = 7,
            |p| p.paused.runtime = 0,
            |p| p.paused.manifest = "old".into(),
            |p| p.grants.truncate(1),
            |p| p.paused.disks.truncate(1),
            |p| p.grants[1].image = "other".into(),
            |p| p.grants[1].slot = 1,
            |p| p.grants[1].durable.volume.clear(),
            |p| p.grants[1].durable.file = "other".into(),
            |p| p.grants[1].durable.chunk_manifest.clear(),
            |p| p.grants[1].durable.generation = 8,
            |p| p.grants[1].committed_generation = 10,
            |p| p.grants[1].durable_node = "a".into(),
            |p| p.grants[1].writer = "a".into(),
            |p| p.grants[1].lease.clear(),
            |p| p.grants[1].writer_epoch = 4,
            |p| p.grants[1].writer_epoch = 6,
            |p| p.grants[1].fenced_epoch = 0,
            |p| p.grants[1].voters = ["b".into()].into(),
            |p| p.grants[1].voters = ["b".into(), "unknown".into()].into(),
        ];
        for (i, fault) in faults.iter().enumerate() {
            let mut proof = fixture(&request, now);
            fault(&mut proof);
            assert!(
                validate(&request, &proof, now).is_err(),
                "accepted fault {i}"
            );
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
            json!({"disk_images":["a"],"iso_image":"local"}),
        ] {
            assert!(images(&config).is_err());
        }
    }
}
