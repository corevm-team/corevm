//! A fresh linearizable read from an independent authenticated authority.
//! The provider verifies each voter's attestation over the full record and
//! challenge. A persisted grant, the VM agent or an HTTP success cannot attest.
use super::{votes, BTreeMap, Pending, Proof, Receipt};
use uuid::Uuid;

#[derive(Clone, PartialEq)]
pub(in crate::engine::ha) struct Transition {
    cluster: String,
    source_host: String,
    source_node: String,
    target_node: String,
    pub(super) memberships: BTreeMap<String, votes::Membership>,
    host_fence: String,
    domains: BTreeMap<String, Domain>,
    slots: Vec<(
        vmm_core::cluster::ColdSanIdentity,
        vmm_core::cluster::ColdSanOpen,
    )>,
}

#[derive(Clone, PartialEq)]
struct Domain {
    revoked_through: u64,
    fence_index: u64,
    grant_index: u64,
    lease: String,
}

impl Transition {
    // authorize bound each sole writer to the CoreSAN node, not the VM host ID.
    pub(super) fn writer_grant(&self, domain: &str) -> Option<(&str, u64)> {
        Some((&self.target_node, self.domains.get(domain)?.grant_index))
    }
}

impl From<&Proof<'_>> for Transition {
    fn from(p: &Proof<'_>) -> Self {
        Self {
            cluster: p.attempt.cluster.into(),
            source_host: p.fenced_host.clone(),
            source_node: p.source_node.clone(),
            target_node: p.target_node.clone(),
            memberships: p.memberships.clone(),
            host_fence: p.fence_receipt.clone(),
            slots: p
                .bindings
                .iter()
                .map(|b| (b.san.pinned.clone(), b.san.opened.clone()))
                .collect(),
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
    replies: BTreeMap<String, votes::Readback>,
}

pub(in crate::engine::ha) trait Authority {
    async fn observe(&self, _challenge: &Challenge<'_>) -> Result<Observation, String> {
        Err("Current CoreSAN writer quorum unavailable".into())
    }
}

// A cancelled observation never reaches the code following await. Keep the
// attempt armed for invalidation until the verified reply and lease both pass.
// No mutex is held across the network call.
struct Revalidation<'a> {
    challenge: Challenge<'a>,
    validity: &'a super::Validity,
    verified: bool,
}

impl Drop for Revalidation<'_> {
    fn drop(&mut self) {
        if !self.verified {
            if let Ok(mut last) = self.validity.last.lock() {
                *last = None;
            }
        }
    }
}

impl Revalidation<'_> {
    fn finish(mut self, observation: Observation) -> Result<(), String> {
        self.challenge.verify(observation)?;
        self.validity.check(std::time::Instant::now())?;
        self.verified = true;
        Ok(())
    }
}

impl Pending {
    fn begin_readback(&self) -> Result<Revalidation<'_>, String> {
        self.validity.check(std::time::Instant::now())?;
        Ok(Revalidation {
            challenge: Challenge {
                nonce: Uuid::new_v4(),
                expected: &self.expected,
            },
            validity: &self.validity,
            verified: false,
        })
    }

    pub(in crate::engine::ha) async fn revalidate(
        &self,
        authority: &impl Authority,
    ) -> Result<(), String> {
        let guard = self.begin_readback()?;
        let observation = guard
            .validity
            .until_expiry(authority.observe(&guard.challenge))
            .await?;
        guard.finish(observation)
    }
}

impl Challenge<'_> {
    fn verify(&self, observation: Observation) -> Result<(), String> {
        let memberships = &self.expected.transition.memberships;
        if observation.nonce != self.nonce
            || &observation.current != self.expected
            || !votes::complete(
                self.nonce,
                &self.expected.epochs,
                memberships,
                &observation.replies,
            )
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
            replies: self
                .expected
                .epochs
                .keys()
                .map(|domain| {
                    (
                        domain.clone(),
                        votes::Readback {
                            nonce: self.nonce,
                            votes: votes::fixture(domain, votes),
                        },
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

    #[tokio::test]
    async fn stalled_readback_drops_observation_and_invalidates_the_attempt() {
        use std::{sync::Mutex, time::Duration};
        use tokio::sync::oneshot;

        struct Hanging(Mutex<Option<oneshot::Receiver<()>>>);
        impl Authority for Hanging {
            async fn observe(&self, _: &Challenge<'_>) -> Result<Observation, String> {
                let wait = self.0.lock().unwrap().take().expect("unexpected retry");
                let _ = wait.await;
                panic!("sender must stay alive throughout the observation");
            }
        }

        let config = serde_json::json!({"disk_images":["/vmm/san/demo/disk-0"]});
        let request = attempt(&config);
        let (sender, receiver) = oneshot::channel();
        let authority = Hanging(Mutex::new(Some(receiver)));
        let now = std::time::Instant::now();
        let mut proof = fixture(&request, now);
        proof.fence_expires = now + Duration::from_millis(150);
        let permit = authorize(&request, proof, now).unwrap();
        let pending = permit.pending();
        let sibling = permit.pending();

        // The outer timeout is only a watchdog. The fence must end the wait.
        tokio::time::timeout(Duration::from_secs(2), pending.revalidate(&authority))
            .await
            .expect("readback outlived the fence")
            .expect_err("missing quorum response accepted");
        // Only a polled, then dropped observation closes this receiver.
        assert!(sender.is_closed());
        assert!(pending.validity.last.lock().unwrap().is_none());
        assert!(sibling.revalidate(&authority).await.is_err());
    }

    #[test]
    fn ram_late_volume_readback_cannot_complete_the_next_activation_check() {
        use super::super::{two_volume_fixture, Mode, SECOND_VOLUME};
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","/vmm/san/other/disk-1"]});
        let mut request = attempt(&config);
        request.mode = Mode::RamMirror;
        for late_reply in [false, true] {
            let now = std::time::Instant::now();
            let permit = authorize(&request, two_volume_fixture(&request, now), now).unwrap();
            let pending = permit.pending();
            let earlier = pending.begin_readback().unwrap();
            let mut delayed = earlier.challenge.simulated(&["b", "c"]);
            let complete = earlier.challenge.simulated(&["b", "c"]);
            earlier.finish(complete).unwrap();
            permit.check_live(std::time::Instant::now()).unwrap();

            // The entire transition and both majorities are unchanged. Only A
            // replied to the latest challenge. B's reply is absent or from the previous round.
            let latest = pending.begin_readback().unwrap();
            let mut answer = latest.challenge.simulated(&["b", "c"]);
            answer.replies.remove(SECOND_VOLUME).unwrap();
            if late_reply {
                answer.replies.insert(
                    SECOND_VOLUME.into(),
                    delayed.replies.remove(SECOND_VOLUME).unwrap(),
                );
            }
            let sibling = permit.pending();
            let ack = permit.pending().simulated_reply();
            assert_eq!(
                latest.finish(answer).err().as_deref(),
                Some("Missing fresh quorum or superseded CoreSAN writer")
            );
            assert!(permit.check_live(std::time::Instant::now()).is_err());
            assert!(sibling.confirm(ack, std::time::Instant::now()).is_err());
            assert!(pending.begin_readback().is_err());
        }
    }

    #[test]
    fn ram_volume_membership_is_pinned_through_readback() {
        use super::super::{two_volume_fixture, Mode, SECOND_VOLUME};
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","/vmm/san/other/disk-1"]});
        let mut request = attempt(&config);
        request.mode = Mode::RamMirror;
        let now = std::time::Instant::now();
        let make = || {
            let mut proof = two_volume_fixture(&request, now);
            let group = proof.memberships.get_mut(SECOND_VOLUME).unwrap();
            group.epoch = 9;
            group.members = ["a".into(), "b".into(), "d".into(), "e".into()].into();
            let grant = proof.grants.get_mut(SECOND_VOLUME).unwrap();
            grant.membership = group.clone();
            grant.voters = votes::fixture(SECOND_VOLUME, &["b", "d", "e"]);
            proof
        };
        for epoch_only in [false, true] {
            let mut stale = make();
            let grant = stale.grants.get_mut(SECOND_VOLUME).unwrap();
            if epoch_only {
                grant.membership.epoch -= 1;
            } else {
                grant.membership.members.insert("f".into());
            }
            assert!(authorize(&request, stale, now).is_err());
        }
        let pending = authorize(&request, make(), now).unwrap().pending();
        let reply = || {
            let c = Challenge {
                nonce: Uuid::new_v4(),
                expected: &pending.expected,
            };
            let mut answer = c.simulated(&["b", "c"]);
            answer.replies.get_mut(SECOND_VOLUME).unwrap().votes =
                votes::fixture(SECOND_VOLUME, &["b", "d", "e"]);
            (c, answer)
        };
        let (c, answer) = reply();
        c.verify(answer).unwrap();
        for invalid in [&["b", "d"][..], &["b", "c", "d"][..]] {
            let mut proof = make();
            let votes = votes::fixture(SECOND_VOLUME, invalid);
            proof.grants.get_mut(SECOND_VOLUME).unwrap().voters = votes.clone();
            assert!(authorize(&request, proof, now).is_err());
            let (c, mut answer) = reply();
            answer.replies.get_mut(SECOND_VOLUME).unwrap().votes = votes;
            assert!(c.verify(answer).is_err());
        }
        // All three voters still belong to B. Changing only a non-voter or
        // only the membership epoch must also invalidate the old transition.
        for epoch_only in [false, true] {
            let (c, mut answer) = reply();
            let group = answer
                .current
                .transition
                .memberships
                .get_mut(SECOND_VOLUME)
                .unwrap();
            if epoch_only {
                group.epoch += 1;
            } else {
                group.members.insert("f".into());
            }
            assert!(c.verify(answer).is_err());
        }
    }

    #[test]
    fn ram_two_volume_quorum_rejects_misrouted_grant_and_readback() {
        use super::super::{two_volume_fixture, Mode, SECOND_VOLUME, TEST_VOLUME};
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","/vmm/san/other/disk-1"]});
        let mut request = attempt(&config);
        request.mode = Mode::RamMirror;
        let now = std::time::Instant::now();
        let mut proof = two_volume_fixture(&request, now);
        let copied = proof.grants[TEST_VOLUME].voters.clone();
        proof.grants.get_mut(SECOND_VOLUME).unwrap().voters = copied;
        assert_eq!(
            authorize(&request, proof, now).err().as_deref(),
            Some("Missing current quorum for writer transition")
        );

        let pending = authorize(&request, two_volume_fixture(&request, now), now)
            .unwrap()
            .pending();
        let challenge = Challenge {
            nonce: Uuid::new_v4(),
            expected: &pending.expected,
        };
        let mut answer = challenge.simulated(&["b", "c"]);
        // Same epoch and signers. Swapping only the attributed replies
        // leaves both routing keys and the complete current record intact.
        let a = answer.replies.remove(TEST_VOLUME).unwrap();
        let b = answer.replies.insert(SECOND_VOLUME.into(), a).unwrap();
        answer.replies.insert(TEST_VOLUME.into(), b);
        assert!(challenge.verify(answer).is_err());
    }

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
            |o| {
                o.current
                    .transition
                    .memberships
                    .get_mut(super::super::TEST_VOLUME)
                    .unwrap()
                    .epoch += 1
            },
            |o| o.current.transition.memberships.clear(),
            |o| o.current.transition.source_node.clear(),
            |o| o.current.transition.source_host.clear(),
            |o| o.current.transition.target_node.clear(),
            |o| o.current.transition.host_fence.clear(),
            |o| o.current.transition.domains.clear(),
            |o| o.current.transition.slots.clear(),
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
            |o| o.replies.clear(),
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
