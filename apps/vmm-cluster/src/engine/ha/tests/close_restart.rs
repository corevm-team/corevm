//! Migration v1 predates the stop checkpoint table. Reopen the published
//! schema without creating any newer tables or synthesizing a CLOSE.
use super::*;

fn legacy(db: &Connection, running: bool) {
    db.execute_batch(r#"CREATE TABLE IF NOT EXISTS migration_ack_journal(
        migration_id INTEGER NOT NULL REFERENCES migrations(id),
        seq INTEGER NOT NULL CHECK(seq>0),
        vm_id TEXT NOT NULL, task_id TEXT NOT NULL,
        source_host_id TEXT NOT NULL, target_host_id TEXT NOT NULL,
        step TEXT NOT NULL, recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
        PRIMARY KEY(migration_id,seq), UNIQUE(migration_id,step)
    );
    INSERT INTO migrations(id,vm_id,vm_name,source_host_id,target_host_id,status)
        VALUES(1,'vm','guest','a','b','completed');
    INSERT INTO tasks(id,task_type,target_type,target_id,status,progress_pct,details_json)
        VALUES('move','vm.migrate','vm','vm','completed',100,
        '{"ack_journal_version":1,"migration_id":1,"source_host":"a","target_host":"b","migration_type":"cold"}');"#).unwrap();
    let steps: &[&str] = if running {
        &[
            "reserved",
            "target_absent",
            "check_target_intent",
            "target_checked",
            "check_source_intent",
            "source_checked",
            "preflight_running",
            "stop_intent",
            "stop_accepted",
            "source_stopped",
            "fence_intent",
            "source_fenced",
            "install_intent",
            "target_installed",
            "target_assigned",
            "start_intent",
            "start_accepted",
            "target_running",
            "retire_intent",
            "source_retired",
        ]
    } else {
        &[
            "reserved",
            "target_absent",
            "check_target_intent",
            "target_checked",
            "check_source_intent",
            "source_checked",
            "preflight_stopped",
            "source_stopped",
            "fence_intent",
            "source_fenced",
            "install_intent",
            "target_installed",
            "target_assigned",
            "target_stopped",
            "retire_intent",
            "source_retired",
        ]
    };
    for (index, step) in steps.iter().enumerate() {
        db.execute("INSERT INTO migration_ack_journal(migration_id,seq,vm_id,task_id,source_host_id,target_host_id,step)
            VALUES(1,?1,'vm','move','a','b',?2)",params![index+1,step]).unwrap();
    }
}

#[test]
fn upgrade_reopen_keeps_unverified_stop_separate_from_restore() {
    for running in [false, true] {
        for missing_task in [false, true] {
            journal::reopened(
                |db| {
                    legacy(db, running);
                    if missing_task {
                        journal::reserve(db);
                    }
                },
                |db| {
                    let p = Policy::load(db, "vm").unwrap().unwrap();
                    assert_eq!(p.recovery_needs_review, missing_task);
                    assert_eq!(p.busy, running || missing_task);
                    assert_eq!(unresolved_close(db, "vm").unwrap(), running);
                    assert!(!unresolved_close(db, "other").unwrap());
                    let gaps = serde_json::to_value(p.evidence_gaps(p.mode)).unwrap();
                    assert_eq!(gaps.as_array().unwrap().contains(&json!({"code":"verify_coresan_flush_and_close","role":"source","host_id":"a"})),running);
                },
            );
        }
    }
}

#[test]
fn upgrade_reopen_failed_migration_preserves_the_stop_boundary() {
    for last in [7, 8] {
        journal::reopened(
            |db| {
                legacy(db, true);
                db.execute("DELETE FROM migration_ack_journal WHERE seq > ?1", [last])
                    .unwrap();
                db.execute_batch(
                    "UPDATE migrations SET status='failed';
                UPDATE tasks SET status='failed',progress_pct=0 WHERE id='move'",
                )
                .unwrap();
            },
            |db| {
                assert_eq!(unresolved_close(db, "vm").unwrap(), last == 8);
                assert_eq!(Policy::load(db, "vm").unwrap().unwrap().busy, last == 8);
            },
        );
    }
}

#[test]
fn upgrade_reopen_missing_v1_table_cannot_clear_a_recorded_intent() {
    journal::reopened(
        |db| {
            legacy(db, true);
            db.execute_batch("DROP TABLE migration_ack_journal")
                .unwrap();
        },
        |db| assert!(unresolved_close(db, "vm").unwrap()),
    );
}
