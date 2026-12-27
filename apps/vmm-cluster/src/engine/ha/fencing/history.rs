//! Durable lower bounds, never evidence of authority. Keep them independent of
//! task retention, VM deletion and controller clocks. Only the issuer can
//! detect a rollback of the entire controller database.
use super::{Checkpoint, Pending, Permit};
use rusqlite::{params, Connection, Transaction};

// A pruned or previously failed task must not turn a reserved writer
// into an available VM. The VM row is written atomically with all domains.
pub(in crate::engine::ha) fn orphaned_reservation(
    db: &Connection,
    vm: &str,
) -> rusqlite::Result<bool> {
    Ok(orphaned_restart(db, vm)? || orphaned_generation(db, vm)?)
}

pub(in crate::engine::ha) fn orphaned_restart(db: &Connection, vm: &str) -> rusqlite::Result<bool> {
    // Running and review tasks have their own interlock. A terminal task,
    // even one marked completed by hand, cannot close a reservation.
    Ok(history_exists(db, "ha_restart_reservations")?
        && db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM main.ha_restart_reservations r
         WHERE r.vm_id=?1 AND r.completed=0 AND NOT EXISTS(
           SELECT 1 FROM main.tasks t WHERE t.id=r.operation AND t.target_id=r.vm_id
           AND t.target_type='vm' AND t.task_type='vm.ha_restart'
           AND t.status IN ('running','needs_review')))",
            )?
            .query_row([vm], |row| row.get::<_, bool>(0))?)
}

pub(in crate::engine::ha) fn orphaned_generation(
    db: &Connection,
    vm: &str,
) -> rusqlite::Result<bool> {
    if !history_exists(db, "ha_generation_history")? {
        return Ok(false);
    }
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM main.ha_generation_history h
         WHERE h.volume='' AND h.object_id=?1 AND NOT EXISTS(
           SELECT 1 FROM main.tasks t WHERE t.id=h.operation AND t.target_id=?1 AND t.target_type='vm'
           AND t.task_type IN ('vm.ha_restore','vm.ha_restart')
           AND (t.status IN ('running','needs_review') OR (t.status='completed' AND t.progress_pct=100))))"
    )?.query_row([vm], |row| row.get(0))
}

fn history_exists(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    // The table is created on the first reservation. Cache statements,
    // never results: the caller may still be inside a write transaction.
    use rusqlite::OptionalExtension;
    let table = db
        .prepare_cached(
            "SELECT type FROM main.sqlite_schema
         WHERE name=?1 COLLATE NOCASE AND type IN ('table','view')",
        )?
        .query_row([name], |r| r.get::<_, String>(0))
        .optional()?;
    match table.as_deref() {
        None => Ok(false),
        Some("table") => Ok(true),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

impl Permit<'_> {
    pub(in crate::engine::ha) fn reserve(&self, tx: &Transaction<'_>) -> Result<(), String> {
        let proof = &self.proof;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS ha_writer_history (
             domain TEXT PRIMARY KEY NOT NULL, epoch INTEGER NOT NULL CHECK(epoch>0),
             writer TEXT NOT NULL, membership INTEGER NOT NULL CHECK(membership>0),
             members TEXT NOT NULL, grant_index INTEGER NOT NULL CHECK(grant_index>0),
             operation TEXT NOT NULL) STRICT",
        )
        .map_err(|e| e.to_string())?;
        for (domain, grant) in &proof.grants {
            let writer = &grant.writers[0];
            let members =
                serde_json::to_string(&grant.membership.members).map_err(|e| e.to_string())?;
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
                        grant.membership.epoch,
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
        match (proof.attempt.mode, &self.checkpoint) {
            (super::Mode::Restart, None) => {
                // Keep completed operation IDs as tombstones. No foreign keys
                // to prunable tasks or to replaceable per-volume writer rows.
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS main.ha_restart_reservations (
                     operation TEXT PRIMARY KEY NOT NULL, vm_id TEXT NOT NULL,
                     target_host_id TEXT NOT NULL,
                     completed INTEGER NOT NULL DEFAULT 0 CHECK(completed IN (0,1))
                     ) STRICT;
                     CREATE UNIQUE INDEX IF NOT EXISTS main.ha_restart_open_vm
                     ON ha_restart_reservations(vm_id) WHERE completed=0;",
                )
                .map_err(|e| e.to_string())?;
                let attempt = &proof.attempt;
                let inserted = tx
                    .execute(
                        "INSERT INTO main.ha_restart_reservations(operation,vm_id,target_host_id)
                     VALUES (?1,?2,?3)",
                        params![attempt.operation, attempt.vm, attempt.target],
                    )
                    .map_err(|e| e.to_string())?;
                if inserted != 1 {
                    return Err("Missing HA restart reservation".into());
                }
                Ok(())
            }
            (super::Mode::RamMirror, Some(point)) => {
                point.reserve(tx, proof.attempt.vm, proof.attempt.operation)
            }
            _ => Err("Invalid checkpoint for HA mode".into()),
        }
    }
}

impl Checkpoint {
    // VM checkpoints and file generations have independent sequences. An
    // unchanged file may recur, but never with different data at the same index.
    fn entries<'a>(
        &'a self,
        vm: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a str, u64, &'a str)> {
        std::iter::once(("", vm, self.generation, self.manifest.as_str())).chain(
            self.disks
                .iter()
                .map(|((vol, file), (generation, digest))| {
                    (vol.as_str(), file.as_str(), *generation, digest.as_str())
                }),
        )
    }

    fn reserve(&self, tx: &Transaction<'_>, vm: &str, operation: &str) -> Result<(), String> {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS ha_generation_history (
            volume TEXT NOT NULL, object_id TEXT NOT NULL, generation INTEGER NOT NULL CHECK(generation>0),
            digest TEXT NOT NULL, operation TEXT NOT NULL, PRIMARY KEY(volume,object_id)) STRICT")
            .map_err(|e|e.to_string())?;
        for (volume, id, generation, digest) in self.entries(vm) {
            let changed = tx
                .execute(
                    "INSERT INTO ha_generation_history AS h VALUES (?1,?2,?3,?4,?5)
                ON CONFLICT(volume,object_id) DO UPDATE SET generation=excluded.generation,
                digest=excluded.digest,operation=excluded.operation
                WHERE (h.generation<excluded.generation AND (h.volume<>'' OR h.digest<>excluded.digest)) OR
                (h.volume<>'' AND h.generation=excluded.generation AND h.digest=excluded.digest)",
                    params![volume, id, generation, digest, operation],
                )
                .map_err(|e| e.to_string())?;
            if changed != 1 {
                return Err("Replayed checkpoint or stale disk generation".into());
            }
        }
        Ok(())
    }
}

impl Pending {
    pub(in crate::engine::ha) fn check_current(&self, db: &Connection) -> Result<(), String> {
        for (domain, epoch) in &self.expected.epochs {
            let group = self
                .expected
                .transition
                .memberships
                .get(domain)
                .ok_or("Missing reserved membership")?;
            let members = serde_json::to_string(&group.members).map_err(|e| e.to_string())?;
            let (writer, grant_index) = self
                .expected
                .transition
                .writer_grant(domain)
                .ok_or("Missing reserved writer grant")?;
            db.query_row(
                "SELECT 1 FROM ha_writer_history WHERE domain=?1 AND epoch=?2 AND operation=?3
                 AND membership=?4 AND members=?5 AND writer=?6 AND grant_index=?7",
                params![
                    domain,
                    epoch,
                    self.expected.operation,
                    group.epoch,
                    members,
                    writer,
                    grant_index
                ],
                |_| Ok(()),
            )
            .map_err(|_| "Writer reservation unavailable or superseded")?;
        }
        if let Some(point) = &self.expected.checkpoint {
            for (volume, id, generation, digest) in point.entries(&self.expected.vm) {
                db.query_row(
                    "SELECT 1 FROM ha_generation_history WHERE volume=?1 AND object_id=?2
                    AND generation=?3 AND digest=?4 AND operation=?5",
                    params![volume, id, generation, digest, self.expected.operation],
                    |_| Ok(()),
                )
                .map_err(|_| "Checkpoint reservation unavailable or superseded")?;
            }
        } else {
            db.query_row(
                "SELECT 1 FROM main.ha_restart_reservations
                 WHERE operation=?1 AND vm_id=?2 AND target_host_id=?3 AND completed=0",
                params![
                    self.expected.operation,
                    self.expected.vm,
                    self.expected.target
                ],
                |_| Ok(()),
            )
            .map_err(|_| "Restart reservation unavailable or superseded")?;
        }
        self.validity.check(std::time::Instant::now())
    }
}

impl super::Confirmed {
    // Only called after confirm and the final authority readback, inside
    // the transaction that assigns the VM and completes the matching task.
    pub(in crate::engine::ha) fn finish(self, tx: &Transaction<'_>) -> Result<(), String> {
        self.0.check_current(tx)?;
        let ack = &self.0.expected;
        if ack.checkpoint.is_none() {
            let changed = tx
                .execute(
                    "UPDATE main.ha_restart_reservations SET completed=1
                 WHERE operation=?1 AND vm_id=?2 AND target_host_id=?3 AND completed=0
                 AND EXISTS(SELECT 1 FROM main.vms WHERE id=?2 AND host_id=?3 AND state='running')
                 AND EXISTS(SELECT 1 FROM main.tasks WHERE id=?1 AND target_id=?2
                   AND task_type='vm.ha_restart' AND target_type='vm'
                   AND status='completed' AND progress_pct=100)",
                    params![ack.operation, ack.vm, ack.target],
                )
                .map_err(|e| e.to_string())?;
            if changed != 1 {
                return Err("Restart assignment or task not confirmed".into());
            }
        }
        self.0.validity.check(std::time::Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use rusqlite::Connection;
    use std::time::Duration;

    #[test]
    fn clock_reversal_or_expiration_cannot_revive_pending_ack() {
        let config = serde_json::json!({"disk_images":["/vmm/san/demo/disk-0"]});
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
    fn reopened_history_rejects_one_renewed_volume_membership() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","/vmm/san/other/disk-1"]});
        let request = super::super::tests::attempt(&config);
        let now = Instant::now();
        let db = Connection::open_in_memory().unwrap();
        let original = authorize(&request, two_volume_fixture(&request, now), now).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        original.reserve(&tx).unwrap();
        tx.commit().unwrap();
        let path =
            std::env::temp_dir().join(format!("ha-membership-{}.sqlite", uuid::Uuid::new_v4()));
        db.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        drop(db);
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let cleanup = Cleanup(path);
        let reopened =
            Connection::open_with_flags(&cleanup.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();

        // Same members, operation and writer epochs. Only B now certifies
        // a newer membership epoch than the local reservation retained.
        let old = original.pending();
        let mut renewed = original.proof;
        let group = renewed.memberships.get_mut(SECOND_VOLUME).unwrap();
        group.epoch += 1;
        let grant = renewed.grants.get_mut(SECOND_VOLUME).unwrap();
        grant.membership = group.clone();
        grant.grant_index += 1;
        let current = authorize(&request, renewed, now).unwrap().pending();
        assert_eq!(current.expected.operation, old.expected.operation);
        assert_eq!(current.expected.epochs, old.expected.epochs);
        let groups = &current.expected.transition.memberships;
        assert_eq!(groups[TEST_VOLUME].members, groups[SECOND_VOLUME].members);
        assert_eq!(
            groups[TEST_VOLUME].epoch,
            old.expected.transition.memberships[TEST_VOLUME].epoch
        );
        assert!(
            groups[SECOND_VOLUME].epoch > old.expected.transition.memberships[SECOND_VOLUME].epoch
        );
        assert_eq!(
            current.check_current(&reopened).err().as_deref(),
            Some("Writer reservation unavailable or superseded")
        );
        // Local consistency of the old record alone never authorizes a start.
        old.check_current(&reopened).unwrap();
        assert_eq!(reopened.total_changes(), 0);
    }

    fn check_changed_reservation(change: &str) {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","/vmm/san/other/disk-1"]});
        let request = super::super::tests::attempt(&config);
        assert_ne!(request.target, request.target_san);
        let now = Instant::now();
        let mut proof = two_volume_fixture(&request, now);
        proof.grants.get_mut(SECOND_VOLUME).unwrap().grant_index = 17;
        let permit = authorize(&request, proof, now).unwrap();
        let pending = permit.pending();
        let db = Connection::open_in_memory().unwrap();
        let tx = db.unchecked_transaction().unwrap();
        permit.reserve(&tx).unwrap();
        tx.commit().unwrap();
        pending.check_current(&db).unwrap();

        let tx = db.unchecked_transaction().unwrap();
        assert_eq!(tx.execute(change, [SECOND_VOLUME]).unwrap(), 1);
        assert_eq!(
            pending.check_current(&tx).unwrap_err(),
            "Writer reservation unavailable or superseded"
        );
        tx.rollback().unwrap();
        pending.check_current(&db).unwrap();
    }

    #[test]
    fn reserved_grant_rejects_host_id_in_place_of_coresan_writer() {
        check_changed_reservation("UPDATE ha_writer_history SET writer='dst' WHERE domain=?1");
    }

    #[test]
    fn reserved_grant_rejects_changed_index_alone() {
        check_changed_reservation(
            "UPDATE ha_writer_history SET grant_index=grant_index+1 WHERE domain=?1",
        );
    }

    #[test]
    fn conflicting_second_domain_rolls_back_first_and_newer_fence_supersedes_ack() {
        let config =
            serde_json::json!({"disk_images":["/vmm/san/demo/disk-0","/vmm/san/demo/disk-1"]});
        let request = super::super::tests::attempt(&config);
        let now = Instant::now();
        let db = Connection::open_in_memory().unwrap();
        let save = |permit: &Permit<'_>| -> Result<(), String> {
            let tx = db.unchecked_transaction().unwrap();
            permit.reserve(&tx)?;
            tx.commit().unwrap();
            Ok(())
        };
        let old = authorize(&request, two_volume_fixture(&request, now), now).unwrap();
        save(&old).unwrap();
        let pending = old.pending();
        for change in ["membership=membership+1", "members='[]'"] {
            db.execute_batch("SAVEPOINT changed_membership").unwrap();
            db.execute(
                &format!("UPDATE ha_writer_history SET {change} WHERE domain=?1"),
                [SECOND_VOLUME],
            )
            .unwrap();
            assert!(pending.check_current(&db).is_err());
            db.execute_batch("ROLLBACK TO changed_membership; RELEASE changed_membership")
                .unwrap();
        }
        let new = Attempt {
            vm: "other",
            operation: "next",
            ..request.clone()
        };
        let transition = || {
            let mut proof = two_volume_fixture(&new, now);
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
                p.memberships.get_mut(SECOND_VOLUME).unwrap().epoch = 6;
                p.grants.get_mut(SECOND_VOLUME).unwrap().membership.epoch = 6;
            },
            |p| {
                let g = p.grants.get_mut(SECOND_VOLUME).unwrap();
                g.membership.members.insert("extra".into());
                p.memberships
                    .insert(SECOND_VOLUME.into(), g.membership.clone());
                g.voters.insert("a".into(), g.domain.clone());
            },
            |p| p.grants.get_mut(SECOND_VOLUME).unwrap().fence_index = 13,
            |p| {
                p.bindings[1].previous_epoch = 5;
                p.grants.get_mut(SECOND_VOLUME).unwrap().revoked_through = 5;
            },
            |p| p.grants.get_mut(SECOND_VOLUME).unwrap().writers[0].epoch = u64::MAX,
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

    #[test]
    fn restart_hold_survives_task_loss_and_volume_reuse() {
        let config = serde_json::json!({"disk_images":["/vmm/san/demo/disk-0"]});
        let request = super::super::tests::attempt(&config);
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path =
            Cleanup(std::env::temp_dir().join(format!("ha-restart-{}.db", uuid::Uuid::new_v4())));
        let db = Connection::open(&path.0).unwrap();
        crate::db::init(&db).unwrap();
        db.execute_batch(
            "INSERT INTO tasks(id,task_type,target_type,target_id,status)
            VALUES('op','vm.ha_restart','vm','vm','running')",
        )
        .unwrap();
        let competing = Connection::open(&path.0).unwrap();
        let save = |attempt: &Attempt<'_>, fresh: bool| -> Result<(), String> {
            let now = Instant::now();
            let proof = fixture(attempt, now);
            let permit = authorize(
                attempt,
                if fresh { after_new_fence(proof) } else { proof },
                now,
            )?;
            let tx = competing.unchecked_transaction().unwrap();
            permit.reserve(&tx)?;
            tx.commit().unwrap();
            Ok(())
        };
        competing.busy_timeout(Duration::ZERO).unwrap();
        let now = Instant::now();
        let first = authorize(&request, fixture(&request, now), now).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        first.reserve(&tx).unwrap();
        let other_tx = competing.unchecked_transaction().unwrap();
        let busy = other_tx
            .execute("UPDATE tasks SET status='failed' WHERE id='op'", [])
            .unwrap_err();
        assert_eq!(
            busy.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        other_tx.rollback().unwrap();
        tx.commit().unwrap();
        assert!(!orphaned_reservation(&db, "vm").unwrap());
        db.execute_batch("UPDATE tasks SET status='completed',progress_pct=100")
            .unwrap();
        assert!(orphaned_reservation(&db, "vm").unwrap());
        db.execute_batch("DELETE FROM tasks").unwrap();
        // Writer update succeeds first. The VM uniqueness violation must
        // roll the entire transition back so another VM can reserve epoch 7.
        let next = Attempt {
            operation: "next",
            ..request.clone()
        };
        assert!(save(&next, true)
            .unwrap_err()
            .contains("ha_restart_reservations.vm_id"));
        let other = Attempt {
            vm: "other",
            ..next
        };
        save(&other, true).unwrap();
        let reused = Attempt {
            vm: "third",
            ..request
        };
        let now = Instant::now();
        let mut proof = after_new_fence(fixture(&reused, now));
        proof.bindings[0].previous_epoch = 8;
        let grant = proof.grants.get_mut(TEST_VOLUME).unwrap();
        grant.revoked_through = 8;
        grant.fence_index = 19;
        grant.grant_index = 20;
        grant.writers[0].epoch = 9;
        let permit = authorize(&reused, proof, now).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        assert!(permit
            .reserve(&tx)
            .unwrap_err()
            .contains("ha_restart_reservations.operation"));
        tx.rollback().unwrap();

        drop(competing);
        drop(db);
        let reopened =
            Connection::open_with_flags(&path.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();

        assert!(orphaned_reservation(&reopened, "vm").unwrap());
        assert!(orphaned_reservation(&reopened, "other").unwrap());
        assert!(!orphaned_reservation(&reopened, "third").unwrap());
        assert_eq!(
            reopened
                .query_row(
                    "SELECT operation FROM ha_writer_history WHERE epoch=7",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "next"
        );
        assert_eq!(reopened.total_changes(), 0);
    }

    #[test]
    fn replayed_vm_or_file_generation_cannot_advance_history() {
        let db = Connection::open_in_memory().unwrap();
        let mut point = Checkpoint {
            manifest: "one".into(),
            generation: 5,
            disks: [((TEST_VOLUME.into(), "file".into()), (9, "hash".into()))].into(),
        };
        let save = |point: &Checkpoint| -> Result<(), String> {
            let tx = db.unchecked_transaction().unwrap();
            point.reserve(&tx, "vm", "task")?;
            tx.commit().unwrap();
            Ok(())
        };
        save(&point).unwrap();
        assert!(save(&point).is_err());
        point.generation = 6;
        assert!(save(&point).is_err());
        point.manifest = "two".into();
        for (generation, digest) in [(8, "hash"), (9, "conflict")] {
            *point.disks.values_mut().next().unwrap() = (generation, digest.into());
            assert!(save(&point).is_err());
        }
        *point.disks.values_mut().next().unwrap() = (9, "hash".into());
        save(&point).unwrap();
    }

    #[test]
    #[ignore = "Two separate test processes in a disposable guest working directory"]
    fn guest_writer_replay_after_process_exit() {
        let phase = std::env::var("HA_GUEST_PHASE").unwrap();
        let path = std::path::Path::new("ha-guest.sqlite");
        assert_eq!(path.exists(), phase == "retry");
        let db = Connection::open(path).unwrap();
        let config = serde_json::json!({"disk_images":["/vmm/san/demo/disk-0"]});
        let request = Attempt {
            operation: &phase,
            ..super::super::tests::attempt(&config)
        };
        let now = Instant::now();
        let permit = authorize(&request, fixture(&request, now), now).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        match phase.as_str() {
            "first" => {
                permit.reserve(&tx).unwrap();
                tx.commit().unwrap();
                permit.pending().check_current(&db).unwrap();
            }
            "retry" => {
                assert_eq!(
                    permit.reserve(&tx).unwrap_err(),
                    "Stale or conflicting writer transition"
                );
                tx.rollback().unwrap();
                assert_eq!(
                    db.query_row(
                        "SELECT operation,epoch FROM ha_writer_history WHERE domain='11223344-1122-4334-8112-123456789012'",
                        [],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    )
                    .unwrap(),
                    ("first".into(), 5)
                );
            }
            _ => panic!("Unknown phase"),
        }
    }
}
