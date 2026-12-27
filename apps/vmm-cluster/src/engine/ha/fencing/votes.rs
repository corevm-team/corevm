//! Vote attribution for both the committed grant and its fresh readback.
//! The authority must authenticate each voter over the entire record and
//! extract the volume from that attestation, never from the routing key.
use std::collections::{BTreeMap, BTreeSet};

// Independently authenticated for each volume. Never derive the electorate
// from the responders, a replica count or the local peer monitor.
#[derive(Clone, PartialEq)]
pub(super) struct Membership {
    pub epoch: u64,
    pub members: BTreeSet<String>,
}

// Voter -> attested volume. One entry per distinct member.
pub(super) type Votes = BTreeMap<String, String>;

pub(super) fn majority(domain: &str, members: &BTreeSet<String>, votes: &Votes) -> bool {
    votes.len() > members.len() / 2
        && votes
            .iter()
            .all(|(node, volume)| members.contains(node) && volume == domain)
}

// Keep each authenticated volume reply together with the challenge its
// voters actually answered. Never stamp a cached majority with a new nonce.
pub(super) struct Readback {
    pub nonce: uuid::Uuid,
    pub votes: Votes,
}

pub(super) fn complete(
    nonce: uuid::Uuid,
    epochs: &BTreeMap<String, u64>,
    memberships: &BTreeMap<String, Membership>,
    replies: &BTreeMap<String, Readback>,
) -> bool {
    !epochs.is_empty()
        && memberships.len() == epochs.len()
        && replies.len() == epochs.len()
        && epochs.keys().all(|domain| {
            replies
                .get(domain)
                .zip(memberships.get(domain))
                .is_some_and(|(reply, group)| {
                    reply.nonce == nonce && majority(domain, &group.members, &reply.votes)
                })
        })
}

#[cfg(test)]
pub(super) fn fixture(domain: &str, nodes: &[&str]) -> Votes {
    nodes
        .iter()
        .map(|node| (node.to_string(), domain.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_volume_readback_requires_independent_attributed_majorities() {
        let a = "11223344-1122-4334-8112-123456789012";
        let b = "21223344-1122-4334-8112-123456789012";
        let epochs = [(a.into(), 5), (b.into(), 5)].into();
        let group = Membership {
            epoch: 7,
            members: ["a".into(), "b".into(), "c".into()].into(),
        };
        let memberships = [(a.into(), group.clone()), (b.into(), group)].into();
        let nonce = uuid::Uuid::new_v4();
        let reply = |votes| Readback { nonce, votes };
        let check = |first, second| {
            complete(
                nonce,
                &epochs,
                &memberships,
                &[(a.into(), reply(first)), (b.into(), reply(second))].into(),
            )
        };
        let first = fixture(a, &["a", "b", "c"]);
        let second = fixture(b, &["b", "c"]);
        assert!(check(first.clone(), second.clone()));
        assert!(!complete(
            nonce,
            &epochs,
            &memberships,
            &[(a.into(), reply(first.clone()))].into()
        ));
        assert!(!check(second, first.clone()));
        for invalid in [
            Votes::new(),
            fixture(b, &["b"]),
            fixture(a, &["b", "c"]),
            [("b".into(), b.into()), ("c".into(), a.into())].into(),
        ] {
            assert!(!check(first.clone(), invalid));
        }
    }
}
