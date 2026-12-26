//! A fresh linearizable read from an independent authenticated authority.
//! The provider verifies each voter's attestation over the full record and
//! challenge. A persisted grant, the VM agent or an HTTP success cannot attest.
use super::{BTreeMap, BTreeSet, Pending, Proof, Receipt};
use uuid::Uuid;

#[derive(Clone, PartialEq)]
pub(in crate::engine::ha) struct Transition {
    cluster: String,
    source_host: String,
    source_node: String,
    target_node: String,
    membership_epoch: u64,
    members: BTreeSet<String>,
    host_fence: String,
    domains: BTreeMap<String, Domain>,
}

#[derive(Clone, PartialEq)]
struct Domain {
    revoked_through: u64,
    fence_index: u64,
    grant_index: u64,
    lease: String,
}

impl From<&Proof<'_>> for Transition {
    fn from(p: &Proof<'_>) -> Self {
        Self {
            cluster: p.attempt.cluster.into(),
            source_host: p.fenced_host.clone(),
            source_node: p.source_node.clone(),
            target_node: p.target_node.clone(),
            membership_epoch: p.membership_epoch,
            members: p.members.clone(),
            host_fence: p.fence_receipt.clone(),
            domains: p
                .grants
                .iter()
                .map(|(id, g)| {
                    (
                        id.clone(),
                        Domain {
                            revoked_through: g.revoked_through,
                            fence_index: g.fence_index,
                            grant_index: g.grant_index,
                            lease: g.lease.clone(),
                        },
                    )
                })
                .collect(),
        }
    }
}

pub(in crate::engine::ha) struct Challenge<'a> {
    nonce: Uuid,
    expected: &'a Receipt,
}

pub(in crate::engine::ha) struct Observation {
    nonce: Uuid,
    current: Receipt,
    voters: BTreeMap<String, BTreeSet<String>>,
}

pub(in crate::engine::ha) trait Authority {
    async fn observe(&self, _challenge: &Challenge<'_>) -> Result<Observation, String> {
        Err("Current CoreSAN writer quorum unavailable".into())
    }
}

impl Pending {
    pub(in crate::engine::ha) async fn revalidate(
        &self,
        authority: &impl Authority,
    ) -> Result<(), String> {
        self.validity.check(std::time::Instant::now())?;
        let challenge = Challenge {
            nonce: Uuid::new_v4(),
            expected: &self.expected,
        };
        let observation = authority.observe(&challenge).await?;
        challenge.verify(observation)?;
        self.validity.check(std::time::Instant::now())
    }
}

impl Challenge<'_> {
    fn verify(self, observation: Observation) -> Result<(), String> {
        let members = &self.expected.transition.members;
        if observation.nonce != self.nonce
            || &observation.current != self.expected
            || !observation.voters.keys().eq(self.expected.epochs.keys())
            || observation
                .voters
                .values()
                .any(|v| v.len() <= members.len() / 2 || !v.is_subset(members))
        {
            return Err("Missing fresh quorum or superseded CoreSAN writer".into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::engine::ha) fn simulated(&self, votes: &[&str]) -> Observation {
        Observation {
            nonce: self.nonce,
            current: self.expected.clone(),
            voters: self
                .expected
                .epochs
                .keys()
                .map(|domain| {
                    (
                        domain.clone(),
                        votes.iter().map(|v| v.to_string()).collect(),
                    )
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{authorize, fixture, tests::attempt};
    use super::*;
    #[test]
    fn readback_requires_fresh_majority_for_the_exact_transition() {
        let config = serde_json::json!({"disk_images":["/vmm/san/demo/disk-0"]});
        let request = attempt(&config);
        let now = std::time::Instant::now();
        let pending = authorize(&request, fixture(&request, now), now)
            .unwrap()
            .pending();
        let challenge = || Challenge {
            nonce: Uuid::new_v4(),
            expected: &pending.expected,
        };
        let old = challenge().simulated(&["b", "c"]);
        assert!(challenge().verify(old).is_err());
        let faults: &[fn(&mut Observation)] = &[
            |o| o.current.operation = "other".into(),
            |o| o.current.vm = "other".into(),
            |o| o.current.target = "other".into(),
            |o| o.current.session = "old".into(),
            |o| o.current.transition.cluster.clear(),
            |o| o.current.transition.membership_epoch += 1,
            |o| o.current.transition.members.clear(),
            |o| o.current.transition.source_node.clear(),
            |o| o.current.transition.source_host.clear(),
            |o| o.current.transition.target_node.clear(),
            |o| o.current.transition.host_fence.clear(),
            |o| o.current.transition.domains.clear(),
            |o| {
                o.current
                    .transition
                    .domains
                    .get_mut(super::super::TEST_VOLUME)
                    .unwrap()
                    .lease
                    .clear()
            },
            |o| {
                o.current
                    .transition
                    .domains
                    .get_mut(super::super::TEST_VOLUME)
                    .unwrap()
                    .grant_index += 1
            },
            |o| *o.current.epochs.get_mut(super::super::TEST_VOLUME).unwrap() += 1,
            |o| o.voters.clear(),
        ];
        for fault in faults {
            let c = challenge();
            let mut answer = c.simulated(&["b", "c"]);
            fault(&mut answer);
            assert!(c.verify(answer).is_err());
        }
        for votes in [["a", "a"], ["a", "unknown"], ["b", "c"]] {
            let c = challenge();
            let answer = c.simulated(&votes);
            assert_eq!(c.verify(answer).is_ok(), votes == ["b", "c"]);
        }
    }
}
