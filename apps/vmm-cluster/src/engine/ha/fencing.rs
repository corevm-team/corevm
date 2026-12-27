//! Boundary for an authenticated fencing authority. No wire deserialization,
//! policy field, heartbeat or migration observation can mint a Permit.
//! The provider must establish the current membership and storage identities
//! independently of the grants and verify every attestation before construction.

mod coresan;
mod history;
pub(super) use history::{orphaned_generation, orphaned_reservation, orphaned_restart};
pub(super) mod readback;
mod votes;

use super::{Mode, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

pub(crate) const UNAVAILABLE: &str =
    "Automatic takeover blocked: no verified source fencing and exclusive storage writer lease";

#[derive(Clone, PartialEq)]
pub(super) struct Attempt<'a> {
    pub cluster: &'a str,
    pub source_san: &'a str,
    pub target_san: &'a str,
    pub vm: &'a str,
    pub source: &'a str,
    pub target: &'a str,
    pub operation: &'a str,
    pub config: &'a Value,
    pub mode: Mode,
}

// Authoritative binding of a writable image, not a path-derived identity.
// A domain is the unit at which a backend enforces writer exclusion.
struct Binding {
    slot: usize,
    image: String,
    domain: String,
    file: String,
    san: coresan::Evidence,
    previous_epoch: u64,
}

struct Writer {
    node: String,
    session: String,
    epoch: u64,
}

// One committed, linearizable record per storage domain. Voters certify
// the entire transition including attempt, membership, fence and writer set.
struct Grant {
    domain: String,
    fence_receipt: String,
    operation: String,
    membership: votes::Membership,
    voters: votes::Votes,
    previous_writer: String,
    revoked_through: u64,
    fence_index: u64,
    grant_index: u64,
    writers: Vec<Writer>,
    lease: String,
    expires: Instant,
}

pub(super) struct Proof<'a> {
    attempt: Attempt<'a>,
    memberships: BTreeMap<String, votes::Membership>,
    source_node: String,
    target_node: String,
    fenced_host: String,
    fence_receipt: String,
    fence_expires: Instant,
    bindings: Vec<Binding>,
    grants: BTreeMap<String, Grant>,
}

// Move-only. The target must atomically consume the operation exactly once,
// enforcing the same epochs and leases on every write, including after reboot.
pub(super) struct Permit<'a> {
    proof: Proof<'a>,
    validity: std::sync::Arc<Validity>,
    checkpoint: Option<Checkpoint>,
}

#[derive(Clone, PartialEq)]
pub(super) struct Checkpoint {
    pub manifest: String,
    pub generation: u64,
    // Independent durable generations by stable (volume, file) identity.
    pub disks: BTreeMap<(String, String), (u64, String)>,
}

// Share the last observed monotonic time through the activation and its ACK.
// Expiration or a backwards sample permanently invalidates this attempt.
struct Validity {
    last: std::sync::Mutex<Option<Instant>>,
    deadline: Instant,
}

impl Validity {
    // All reads for an attempt share its earliest fence or writer expiry.
    // The timer cancels a stalled transport. Check again after a ready future
    // because it can finish in the same poll as the deadline.
    async fn until_expiry<T>(
        &self,
        io: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        self.check(Instant::now())?;
        let result = tokio::time::timeout_at(self.deadline.into(), io).await;
        match result {
            Ok(reply) => {
                self.check(Instant::now())?;
                reply
            }
            Err(_) => {
                *self.last.lock().map_err(|_| "Lease clock unavailable")? = None;
                Err("Source fence or writer lease expired during verification".into())
            }
        }
    }

    fn check(&self, now: Instant) -> Result<(), String> {
        let mut last = self.last.lock().map_err(|_| "Lease clock unavailable")?;
        let previous = last.ok_or("Fencing attempt already invalidated")?;
        if now < previous || now >= self.deadline {
            *last = None;
            return Err("Source fence or writer lease expired or clock regressed".into());
        }
        *last = Some(now);
        Ok(())
    }
}

// A start response must independently attest the exact operation, VM
// incarnation and every writer epoch. A generic AgentResponse is insufficient.
#[derive(Clone, PartialEq)]
pub(super) struct Receipt {
    transition: readback::Transition,
    operation: String,
    vm: String,
    target: String,
    session: String,
    epochs: BTreeMap<String, u64>,
    checkpoint: Option<Checkpoint>,
}

pub(super) struct Pending {
    expected: Receipt,
    validity: std::sync::Arc<Validity>,
}

// Only a matching activation receipt followed by a fresh readback can
// enter the transaction that finalizes ownership.
pub(super) struct Confirmed(Pending);

impl Pending {
    // Activation consumes the permit. Keep the same absolute deadline for
    // the reply and the running-state readback through its pending handle.
    pub(super) async fn until_expiry<T>(
        &self,
        io: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        self.validity.until_expiry(io).await
    }

    pub(super) async fn confirm_activation(
        self,
        receipt: Receipt,
        authority: &impl readback::Authority,
    ) -> Result<Confirmed, String> {
        let pending = self.confirm(receipt, Instant::now())?;
        pending.revalidate(authority).await?;
        Ok(Confirmed(pending))
    }

    pub(super) fn confirm(self, receipt: Receipt, now: Instant) -> Result<Self, String> {
        self.validity.check(now)?;
        if receipt != self.expected {
            return Err("Missing current confirmation of the exclusive writer".into());
        }
        Ok(self)
    }

    #[cfg(test)]
    pub(super) fn simulated_reply(self) -> Receipt {
        self.expected
    }
}

impl Permit<'_> {
    pub(super) fn bind_checkpoint(&mut self, checkpoint: Checkpoint) {
        self.checkpoint = Some(checkpoint);
    }

    pub(super) fn require_checkpoint(&self, checkpoint: &Checkpoint) -> Result<(), String> {
        if self.checkpoint.as_ref() != Some(checkpoint) {
            return Err("Verified restore differs from reserved checkpoint".into());
        }
        Ok(())
    }

    pub(super) fn pending(&self) -> Pending {
        let proof = &self.proof;
        // authorize checked a non-empty inventory and exactly one session
        // per domain, identical across all disks.

        let mut session = String::new();
        let mut epochs = BTreeMap::new();
        for (domain, grant) in &proof.grants {
            session.clone_from(&grant.writers[0].session);
            epochs.insert(domain.clone(), grant.writers[0].epoch);
        }
        Pending {
            expected: Receipt {
                transition: proof.into(),
                operation: proof.attempt.operation.into(),
                vm: proof.attempt.vm.into(),
                target: proof.attempt.target.into(),
                session,
                epochs,
                checkpoint: self.checkpoint.clone(),
            },
            validity: self.validity.clone(),
        }
    }

    pub(super) async fn until_expiry<T>(
        &self,
        io: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        self.validity.until_expiry(io).await
    }

    pub(super) fn check_live(&self, now: Instant) -> Result<(), String> {
        self.validity.check(now)
    }

    pub(super) fn source_storage_node(&self) -> &str {
        &self.proof.source_node
    }

    pub(super) fn storage_node(&self) -> &str {
        &self.proof.target_node
    }

    pub(super) fn coresan_rel_path(&self, slot: usize) -> Option<&str> {
        Some(
            &self
                .proof
                .bindings
                .iter()
                .find(|b| b.slot == slot)?
                .san
                .pinned
                .rel_path,
        )
    }

    pub(super) fn require_inventory(
        &self,
        images: &[vmm_core::cluster::ColdSanImage],
    ) -> Result<(), String> {
        if images.len() != self.proof.bindings.len()
            || images.iter().zip(&self.proof.bindings).any(|(image, b)| {
                image.slot != vmm_core::cluster::ColdImageSlot::Disk(b.slot)
                    || image.path != b.image
                    || image.volume_id != b.domain
            })
        {
            return Err(
                "Registered CoreSAN image does not match the authorized UDS binding".into(),
            );
        }
        Ok(())
    }

    pub(super) fn matches_flush(
        &self,
        slot: usize,
        size: u64,
        version: i64,
        epoch: i64,
        flush: &str,
    ) -> bool {
        self.proof
            .bindings
            .iter()
            .find(|b| b.slot == slot)
            .is_some_and(|b| {
                b.san.pinned.size_bytes == size
                    && b.san.check(b, &self.proof.source_node).is_ok_and(|f| {
                        f.version == version && f.writer_epoch == epoch && f.flush_id == flush
                    })
            })
    }

    pub(super) fn covers(&self, slot: usize, volume: &str, file: &str) -> bool {
        self.proof
            .bindings
            .iter()
            .any(|b| b.slot == slot && b.domain == volume && b.file == file)
    }
}

// Diagnostics must retain the other slots even if one entry is corrupt.
// Only disks() may supply an inventory to admission or activation.
#[derive(Default)]
pub(super) struct Inventory<'a> {
    pub disks: Vec<(usize, &'a str)>,
    pub invalid: BTreeSet<usize>,
}

pub(super) fn inspect(config: &Value) -> Inventory<'_> {
    let mut inventory = Inventory::default();
    let mut seen = BTreeMap::new();
    let Some(images) = config["disk_images"].as_array() else {
        return inventory;
    };
    for (slot, raw) in images.iter().enumerate() {
        match raw.as_str() {
            Some("") => continue,
            Some(path) if slot < 5 && !path.trim().is_empty() && !path.contains('\0') => {
                if let Some(previous) = seen.insert(path, slot) {
                    inventory.invalid.extend([previous, slot]);
                }
                inventory.disks.push((slot, path));
            }
            _ => {
                inventory.invalid.insert(slot);
            }
        }
    }
    inventory
        .disks
        .retain(|(slot, _)| !inventory.invalid.contains(slot));
    inventory
}

// A path can disqualify an image but can never prove a UDS OPEN.
pub(super) fn san_path(slot: usize, image: &str) -> bool {
    vmm_core::cluster::ColdImageSlot::Disk(slot)
        .split(image)
        .is_ok()
}

pub(super) fn disks(config: &Value) -> Result<Vec<(usize, &str)>, String> {
    let inventory = inspect(config);
    if let Some(slot) = inventory.invalid.first() {
        return Err(format!("Invalid or ambiguous disk slot {slot}"));
    }
    if inventory.disks.is_empty() {
        return Err("Missing disk inventory or no writable disks".into());
    }
    if config
        .get("iso_image")
        .is_some_and(|s| s.as_str() != Some(""))
    {
        return Err("Attached media unsupported for CoreSAN HA".into());
    }
    if let Some((slot, _)) = inventory
        .disks
        .iter()
        .find(|(slot, image)| !san_path(*slot, image))
    {
        return Err(format!("Disk slot {slot}: CoreSAN UDS path required"));
    }
    Ok(inventory.disks)
}

pub(super) fn authorize<'a>(
    request: &Attempt<'_>,
    proof: Proof<'a>,
    now: Instant,
) -> Result<Permit<'a>, String> {
    if &proof.attempt != request
        || request.mode == Mode::Off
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
        || proof.source_node != request.source_san
        || proof.target_node != request.target_san
        || proof.source_node == proof.target_node
        || !proof.memberships.keys().eq(proof.grants.keys())
    {
        return Err("Invalid takeover identity, membership or host fence".into());
    }
    let images = disks(request.config)?;
    if images.len() != proof.bindings.len() {
        return Err("Incomplete disk fencing".into());
    }
    let mut files = BTreeSet::new();
    let mut sessions = BTreeSet::new();
    let mut flushes = BTreeSet::new();
    let mut domains = BTreeSet::new();
    let mut session = None;
    for ((slot, path), binding) in images.into_iter().zip(&proof.bindings) {
        if slot != binding.slot
            || path != binding.image
            || !uuid::Uuid::parse_str(&binding.domain)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == binding.domain)
            || binding.file.trim().is_empty()
            || !files.insert((&binding.domain, &binding.file))
        {
            return Err("Disk identity missing, aliased or mismatched".into());
        }
        let open = binding.san.check(binding, &proof.source_node)?;
        if !sessions.insert(open.session_id) || !flushes.insert(open.flush_id) {
            return Err("Reused CoreSAN OPEN or FLUSH".into());
        }
        let grant = proof
            .grants
            .get(&binding.domain)
            .ok_or("Missing writer grant")?;
        let group = proof
            .memberships
            .get(&binding.domain)
            .ok_or("Missing CoreSAN volume membership")?;
        domains.insert(&binding.domain);
        if grant.domain != binding.domain
            || grant.fence_receipt != proof.fence_receipt
            || grant.operation != request.operation
            || grant.membership != *group
            || group.epoch == 0
            || !group.members.contains(&proof.source_node)
            || !group.members.contains(&proof.target_node)
            || group
                .members
                .iter()
                .any(|s| s.is_empty() || s.trim() != s || s.chars().any(char::is_control))
            || !votes::majority(&binding.domain, &group.members, &grant.voters)
        {
            return Err("Missing current quorum for writer transition".into());
        }
        let [writer] = grant.writers.as_slice() else {
            return Err("Expected exactly one active writer session".into());
        };
        if grant.previous_writer != proof.source_node
            || binding.previous_epoch == 0
            || grant.revoked_through != binding.previous_epoch
            || writer.epoch <= grant.revoked_through
            || grant.fence_index == 0
            || grant.grant_index <= grant.fence_index
            || writer.node != proof.target_node
            || writer.session.trim().is_empty()
            || session
                .replace(&writer.session)
                .is_some_and(|s| s != &writer.session)
            || grant.lease.trim().is_empty()
        {
            return Err("Unconfirmed writer exclusion or invalid target lease".into());
        }
    }
    if domains.len() != proof.grants.len() {
        return Err("Unrelated writer grants".into());
    }
    let deadline = proof
        .grants
        .values()
        .fold(proof.fence_expires, |d, g| d.min(g.expires));
    let permit = Permit {
        proof,
        validity: std::sync::Arc::new(Validity {
            last: std::sync::Mutex::new(Some(now)),
            deadline,
        }),
        checkpoint: None,
    };
    permit.check_live(now)?;
    Ok(permit)
}

#[cfg(test)]
pub(super) fn test_flush(slot: usize) -> String {
    format!("11111111-1111-4111-8111-{slot:012}")
}

#[cfg(test)]
pub(super) const TEST_VOLUME: &str = "11223344-1122-4334-8112-123456789012";

#[cfg(test)]
const SECOND_VOLUME: &str = "21223344-1122-4334-8112-123456789012";

// Simulated independent authority reports a later tenure on A (epoch 6),
// fenced by a new majority. No controller code may manufacture such a grant.
#[cfg(test)]
pub(super) fn after_new_fence(mut proof: Proof<'_>) -> Proof<'_> {
    proof.fence_receipt = "new-fence".into();
    for b in &mut proof.bindings {
        b.previous_epoch = 6;
    }
    for g in proof.grants.values_mut() {
        g.fence_receipt = proof.fence_receipt.clone();
        g.revoked_through = 6;
        g.fence_index = 16;
        g.grant_index = 17;
        g.lease = "new-lease".into();
        g.writers[0].epoch = 7;
        g.writers[0].session = "new-session".into();
    }
    proof
}

// CoreSAN deterministic_file_id(TEST_VOLUME, "disk-{slot}") for receipt fixtures.
#[cfg(test)]
pub(super) fn test_file_id(slot: usize) -> i64 {
    [4676524153614074455, 227866015163734011, 4756631424063679387][slot]
}

#[cfg(test)]
pub(super) fn fixture<'a>(request: &Attempt<'a>, now: Instant) -> Proof<'a> {
    let expires = now + std::time::Duration::from_secs(5);
    let bindings = disks(request.config)
        .unwrap()
        .into_iter()
        .map(|(slot, path)| Binding {
            slot,
            image: path.into(),
            domain: TEST_VOLUME.into(),
            file: test_file_id(slot).to_string(),
            san: coresan::fixture(slot, TEST_VOLUME),
            previous_epoch: 4,
        })
        .collect();
    let grant = Grant {
        domain: TEST_VOLUME.into(),
        fence_receipt: "host-fence".into(),
        operation: request.operation.into(),
        membership: votes::Membership {
            epoch: 7,
            members: ["a".into(), "b".into(), "c".into()].into(),
        },
        voters: votes::fixture(TEST_VOLUME, &["b", "c"]),
        previous_writer: "a".into(),
        revoked_through: 4,
        fence_index: 12,
        grant_index: 13,
        writers: vec![Writer {
            node: "b".into(),
            session: "new".into(),
            epoch: 5,
        }],
        lease: "lease".into(),
        expires,
    };
    Proof {
        attempt: request.clone(),
        memberships: [(TEST_VOLUME.into(), grant.membership.clone())].into(),
        source_node: "a".into(),
        target_node: "b".into(),
        fenced_host: request.source.into(),
        fence_receipt: "host-fence".into(),
        fence_expires: expires,
        bindings,
        grants: [(TEST_VOLUME.into(), grant)].into(),
    }
}

#[cfg(test)]
fn two_volume_fixture<'a>(request: &Attempt<'a>, now: Instant) -> Proof<'a> {
    let mut proof = fixture(request, now);
    proof.bindings[1].domain = SECOND_VOLUME.into();
    proof.bindings[1].san = coresan::fixture(1, SECOND_VOLUME);
    let mut second = fixture(request, now).grants.remove(TEST_VOLUME).unwrap();
    second.lease = "other".into();
    second.domain = SECOND_VOLUME.into();
    second.voters = votes::fixture(SECOND_VOLUME, &["b", "c"]);
    proof
        .memberships
        .insert(SECOND_VOLUME.into(), second.membership.clone());
    proof.grants.insert(SECOND_VOLUME.into(), second);
    proof
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    pub(super) fn attempt(config: &Value) -> Attempt<'_> {
        Attempt {
            source_san: "a",
            target_san: "b",
            cluster: "cluster",
            vm: "vm",
            source: "src",
            target: "dst",
            operation: "op",
            config,
            mode: Mode::Restart,
        }
    }

    #[test]
    fn fence_is_bound_to_attempt_membership_and_exact_inventory() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","","/vmm/san/demo/disk-2"]});
        let request = attempt(&config);
        let now = Instant::now();
        let permit = authorize(&request, fixture(&request, now), now).unwrap();
        assert!(permit.covers(2, TEST_VOLUME, &test_file_id(2).to_string()));
        assert!(permit.check_live(now + Duration::from_secs(5)).is_err());
        let faults: &[fn(&mut Proof)] = &[
            |p| p.attempt.cluster = "wrong",
            |p| p.attempt.vm = "wrong",
            |p| p.attempt.target = "wrong",
            |p| p.attempt.operation = "old",
            |p| p.attempt.mode = Mode::RamMirror,
            |p| p.fenced_host = "dst".into(),
            |p| p.fence_receipt.clear(),
            |p| p.fence_expires -= Duration::from_secs(5),
            |p| p.target_node = "a".into(),
            |p| p.memberships.clear(),
            |p| p.memberships.get_mut(TEST_VOLUME).unwrap().epoch += 1,
            |p| p.bindings.truncate(1),
            |p| p.bindings[1].image = "other".into(),
            |p| p.bindings[1].slot = 1,
            |p| p.bindings[1].domain = "unknown".into(),
            |p| p.bindings[1].file = test_file_id(0).to_string(),
            |p| p.bindings[1].previous_epoch = 5,
            |p| p.grants.clear(),
        ];
        for (i, fault) in faults.iter().enumerate() {
            let mut proof = fixture(&request, now);
            fault(&mut proof);
            assert!(
                authorize(&request, proof, now).is_err(),
                "accepted fault {i}"
            );
        }
    }

    #[test]
    fn stale_or_unrelated_ack_cannot_confirm_activation() {
        let config = serde_json::json!({"disk_images":["/vmm/san/demo/disk-0"]});
        let request = attempt(&config);
        let now = Instant::now();
        let permit = authorize(&request, fixture(&request, now), now).unwrap();
        let pending = || permit.pending();
        let reply = || pending().simulated_reply();
        assert!(pending().confirm(reply(), now).is_ok());
        let faults: &[fn(&mut Receipt)] = &[
            |r| r.operation = "old".into(),
            |r| r.vm = "other".into(),
            |r| r.target = "other".into(),
            |r| r.session = "previous".into(),
            |r| r.epochs.clear(),
            |r| {
                r.epochs.insert(TEST_VOLUME.into(), 4);
            },
            |r| {
                r.checkpoint = Some(Checkpoint {
                    manifest: "old".into(),
                    generation: 1,
                    disks: Default::default(),
                })
            },
        ];
        for fault in faults {
            let mut receipt = reply();
            fault(&mut receipt);
            assert!(pending().confirm(receipt, now).is_err());
        }
        assert!(pending()
            .confirm(reply(), now + Duration::from_secs(5))
            .is_err());
    }

    #[test]
    fn every_domain_requires_a_unique_session_after_committed_revocation() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","/vmm/san/demo/disk-1"]});
        let request = attempt(&config);
        let now = Instant::now();
        let two_domains = || two_volume_fixture(&request, now);
        assert!(authorize(&request, two_domains(), now).is_ok());
        let faults: &[fn(&mut Grant)] = &[
            |g| g.operation = "old".into(),
            |g| g.domain = TEST_VOLUME.into(),
            |g| g.fence_receipt = "stale".into(),
            |g| g.writers[0].session = "different-incarnation".into(),
            |g| g.voters = votes::fixture(SECOND_VOLUME, &["b"]),
            |g| g.voters = votes::fixture(SECOND_VOLUME, &["b", "unknown"]),
            |g| g.previous_writer = "c".into(),
            |g| g.revoked_through = 0,
            |g| g.fence_index = 0,
            |g| g.fence_index = g.grant_index,
            |g| g.grant_index = 1,
            |g| g.writers.clear(),
            |g| g.writers[0].session.clear(),
            |g| g.writers[0].node = "a".into(),
            |g| g.writers[0].epoch = 4,
            |g| {
                g.writers.push(Writer {
                    node: "a".into(),
                    session: "old".into(),
                    epoch: 4,
                })
            },
            |g| {
                g.writers.push(Writer {
                    node: "b".into(),
                    session: "duplicate".into(),
                    epoch: 5,
                })
            },
            |g| g.lease.clear(),
            |g| g.expires -= Duration::from_secs(5),
        ];
        for (i, fault) in faults.iter().enumerate() {
            let mut proof = two_domains();
            fault(proof.grants.get_mut(SECOND_VOLUME).unwrap());
            assert!(
                authorize(&request, proof, now).is_err(),
                "accepted grant fault {i}"
            );
        }
    }
}
