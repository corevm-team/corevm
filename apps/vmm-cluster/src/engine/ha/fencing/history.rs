//! Durable lower bounds, never evidence of authority. Keep them independent of
//! task retention, VM deletion and controller clocks. Only the issuer can
//! detect a rollback of the entire controller database.
use super::{Pending, Permit};
use rusqlite::{params, Connection, Transaction};

impl Permit<'_> {
    pub(in crate::engine::ha) fn reserve(&self, tx: &Transaction<'_>) -> Result<(), String> {
        let proof = &self.0;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS ha_writer_history (
             domain TEXT PRIMARY KEY NOT NULL, epoch INTEGER NOT NULL CHECK(epoch>0),
             writer TEXT NOT NULL, membership INTEGER NOT NULL CHECK(membership>0),
             members TEXT NOT NULL, grant_index INTEGER NOT NULL CHECK(grant_index>0),
             operation TEXT NOT NULL) STRICT",
        )
        .map_err(|e| e.to_string())?;
        let members = serde_json::to_string(&proof.members).map_err(|e| e.to_string())?;
        for (domain, grant) in &proof.grants {
            let writer = &grant.writers[0];
            // rusqlite refuses out-of-range unsigned integers. Never truncate
            // an epoch or use lexical comparisons for consensus indexes.
            let changed = tx
                .execute(
                    "INSERT INTO ha_writer_history AS h
                 (domain,epoch,writer,membership,members,grant_index,operation)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(domain) DO UPDATE SET epoch=excluded.epoch,
                 writer=excluded.writer,membership=excluded.membership,
                 members=excluded.members,grant_index=excluded.grant_index,
                 operation=excluded.operation
                 WHERE h.operation<>excluded.operation AND h.grant_index<?8
                 AND (h.epoch<?9 OR (h.epoch=?9 AND h.writer=?10))
                 AND (h.membership<excluded.membership OR
                      (h.membership=excluded.membership AND h.members=excluded.members))",
                    params![
                        domain,
                        writer.epoch,
                        writer.node,
                        proof.membership_epoch,
                        members,
                        grant.grant_index,
                        grant.operation,
                        grant.fence_index,
                        grant.revoked_through,
                        grant.previous_writer
                    ],
                )
                .map_err(|e| e.to_string())?;
            if changed != 1 {
                return Err("Stale or conflicting writer transition".into());
            }
        }
        Ok(())
    }
}

impl Pending {
    pub(in crate::engine::ha) fn check_current(&self, db: &Connection) -> Result<(), String> {
        for (domain, epoch) in &self.expected.epochs {
            db.query_row(
                "SELECT 1 FROM ha_writer_history WHERE domain=?1 AND epoch=?2 AND operation=?3",
                params![domain, epoch, self.expected.operation],
                |_| Ok(()),
            )
            .map_err(|_| "Writer reservation unavailable or superseded")?;
        }
        self.validity.check(std::time::Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use rusqlite::Connection;
    use std::time::Duration;

    #[test]
    fn clock_reversal_or_expiration_cannot_revive_pending_ack() {
        let config = serde_json::json!({"disk_images":["one"]});
        let request = super::super::tests::attempt(&config);
        let now = Instant::now();
        for jump in [1, 5, 10000] {
            let permit = authorize(&request, fixture(&request, now), now).unwrap();
            let pending = permit.pending();
            let reply = permit.pending().simulated_reply();
            permit.check_live(now + Duration::from_secs(2)).unwrap();
            assert!(pending
                .confirm(reply, now + Duration::from_secs(jump))
                .is_err());
            assert!(permit.check_live(now + Duration::from_secs(3)).is_err());
        }
    }

    #[test]
    fn conflicting_second_domain_rolls_back_first_and_newer_fence_supersedes_ack() {
        let config = serde_json::json!({"disk_images":["one","two"]});
        let request = super::super::tests::attempt(&config);
        let now = Instant::now();
        let db = Connection::open_in_memory().unwrap();
        fn make<'a>(request: &Attempt<'a>, now: Instant) -> Proof<'a> {
            let mut proof = fixture(request, now);
            let mut second = fixture(request, now).grants.remove("vol").unwrap();
            second.domain = "vol2".into();
            proof.bindings[1].domain = second.domain.clone();
            proof.grants.insert(second.domain.clone(), second);
            proof
        };
        let save = |permit: &Permit<'_>| -> Result<(), String> {
            let tx = db.unchecked_transaction().unwrap();
            permit.reserve(&tx)?;
            tx.commit().unwrap();
            Ok(())
        };
        let old = authorize(&request, make(&request, now), now).unwrap();
        save(&old).unwrap();
        let pending = old.pending();
        let new = Attempt {
            operation: "next",
            ..request.clone()
        };
        let transition = || {
            let mut proof = make(&new, now);
            for b in &mut proof.bindings {
                b.previous_epoch = 6;
            }
            for g in proof.grants.values_mut() {
                g.revoked_through = 6;
                g.writers[0].epoch = 7;
                g.fence_index = 15;
                g.grant_index = 16;
            }
            proof
        };
        let faults: &[fn(&mut Proof)] = &[
            |p| {
                p.membership_epoch = 6;
                for g in p.grants.values_mut() {
                    g.membership_epoch = 6;
                }
            },
            |p| {
                p.members.insert("extra".into());
                for g in p.grants.values_mut() {
                    g.voters.insert("a".into());
                }
            },
            |p| p.grants.get_mut("vol2").unwrap().fence_index = 13,
            |p| {
                p.bindings[1].previous_epoch = 5;
                p.grants.get_mut("vol2").unwrap().revoked_through = 5;
            },
            |p| p.grants.get_mut("vol2").unwrap().writers[0].epoch = u64::MAX,
        ];
        for fault in faults {
            let mut proof = transition();
            fault(&mut proof);
            assert!(save(&authorize(&new, proof, now).unwrap()).is_err());
            pending.check_current(&db).unwrap();
        }
        save(&authorize(&new, transition(), now).unwrap()).unwrap();
        assert!(pending.check_current(&db).is_err());
    }
}
