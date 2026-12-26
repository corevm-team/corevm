//! Boundary for an authenticated fencing authority. No wire deserialization,
//! policy field, heartbeat or migration observation can mint a Permit.
//! The provider must establish the current membership and storage identities
//! independently of the grants and verify every attestation before construction.

mod history;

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
    coresan_rel_path: Option<String>,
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
    membership_epoch: u64,
    voters: BTreeSet<String>,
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
    members: BTreeSet<String>,
    membership_epoch: u64,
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
    fn check(&self, now: Instant) -> Result<(), String> {
        let mut last = self.last.lock().map_err(|_| "Lease clock unavailable")?;
        if last.is_none_or(|t| now < t) || now >= self.deadline {
            *last = None;
            return Err("Source fence or writer lease expired or clock regressed".into());
        }
        *last = Some(now);
        Ok(())
    }
}

// A start response must independently attest the exact operation, VM
// incarnation and every writer epoch. A generic AgentResponse is insufficient.
#[derive(PartialEq)]
pub(super) struct Receipt {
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

impl Pending {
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
        self.proof
            .bindings
            .iter()
            .find(|b| b.slot == slot)?
            .coresan_rel_path
            .as_deref()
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

pub(super) fn disks(config: &Value) -> Result<Vec<(usize, &str)>, String> {
    let inventory = inspect(config);
    if let Some(slot) = inventory.invalid.first() {
        return Err(format!("Invalid or ambiguous disk slot {slot}"));
    }
    if inventory.disks.is_empty() {
        return Err("Missing disk inventory or no writable disks".into());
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
        || proof.source_node == proof.target_node
        || proof.membership_epoch == 0
        || proof.members.len() < 2
        || proof.members.iter().any(|s| s.trim().is_empty())
        || !proof.members.contains(&proof.source_node)
        || !proof.members.contains(&proof.target_node)
    {
        return Err("Invalid takeover identity, membership or host fence".into());
    }
    let images = disks(request.config)?;
    if images.len() != proof.bindings.len() {
        return Err("Incomplete disk fencing".into());
    }
    let mut files = BTreeSet::new();
    let mut domains = BTreeSet::new();
    let mut session = None;
    for ((slot, path), binding) in images.into_iter().zip(&proof.bindings) {
        if slot != binding.slot
            || path != binding.image
            || binding.domain.trim().is_empty()
            || binding.file.trim().is_empty()
            || !files.insert((&binding.domain, &binding.file))
        {
            return Err("Disk identity missing, aliased or mismatched".into());
        }
        let grant = proof
            .grants
            .get(&binding.domain)
            .ok_or("Missing writer grant")?;
        domains.insert(&binding.domain);
        if grant.domain != binding.domain
            || grant.fence_receipt != proof.fence_receipt
            || grant.operation != request.operation
            || grant.membership_epoch != proof.membership_epoch
            || grant.voters.len() <= proof.members.len() / 2
            || !grant.voters.is_subset(&proof.members)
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

// CoreSAN deterministic_file_id("vol", "disk-{slot}") for receipt fixtures.
#[cfg(test)]
pub(super) fn test_file_id(slot: usize) -> i64 {
    [
        8749991312210315454,
        2626375185744102316,
        6111195053846939903,
    ][slot]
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
            domain: "vol".into(),
            file: test_file_id(slot).to_string(),
            coresan_rel_path: Some(format!("disk-{slot}")),
            previous_epoch: 4,
        })
        .collect();
    let grant = Grant {
        domain: "vol".into(),
        fence_receipt: "host-fence".into(),
        operation: request.operation.into(),
        membership_epoch: 7,
        voters: ["b".into(), "c".into()].into(),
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
        members: ["a".into(), "b".into(), "c".into()].into(),
        membership_epoch: 7,
        source_node: "a".into(),
        target_node: "b".into(),
        fenced_host: request.source.into(),
        fence_receipt: "host-fence".into(),
        fence_expires: expires,
        bindings,
        grants: [("vol".into(), grant)].into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    pub(super) fn attempt(config: &Value) -> Attempt<'_> {
        Attempt {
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
        let config = serde_json::json!({"disk_images":["one","","two"]});
        let request = attempt(&config);
        let now = Instant::now();
        let permit = authorize(&request, fixture(&request, now), now).unwrap();
        assert!(permit.covers(2, "vol", &test_file_id(2).to_string()));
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
            |p| p.members.clear(),
            |p| p.membership_epoch += 1,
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
        let config = serde_json::json!({"disk_images":["one"]});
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
                r.epochs.insert("vol".into(), 4);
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
        let config = serde_json::json!({"disk_images":["one","two"]});
        let request = attempt(&config);
        let now = Instant::now();
        let two_domains = || {
            let mut proof = fixture(&request, now);
            proof.bindings[1].domain = "vol2".into();
            let mut second = fixture(&request, now).grants.remove("vol").unwrap();
            second.lease = "other".into();
            second.domain = "vol2".into();
            proof.grants.insert("vol2".into(), second);
            proof
        };
        assert!(authorize(&request, two_domains(), now).is_ok());
        let faults: &[fn(&mut Grant)] = &[
            |g| g.operation = "old".into(),
            |g| g.domain = "vol".into(),
            |g| g.fence_receipt = "stale".into(),
            |g| g.writers[0].session = "different-incarnation".into(),
            |g| g.voters = ["b".into()].into(),
            |g| g.voters = ["b".into(), "unknown".into()].into(),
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
            fault(proof.grants.get_mut("vol2").unwrap());
            assert!(
                authorize(&request, proof, now).is_err(),
                "accepted grant fault {i}"
            );
        }
    }
}
