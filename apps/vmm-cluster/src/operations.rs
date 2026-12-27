//! Serialize VM mutations in one cluster controller. A durable migration row
//! also blocks takeover after restart. This is not a storage fencing token.
use crate::{engine::ha, state::ClusterState};
use dashmap::DashSet;
use rusqlite::Connection;
use std::sync::Arc;

#[must_use]
pub struct VmOperation {
    active: Arc<DashSet<String>>,
    id: String,
}

impl VmOperation {
    // Acquire before taking the DB lock. No DashMap guard survives an await.
    pub fn acquire(state: &ClusterState, id: &str) -> Result<Self, String> {
        let guard = Self::reserve(&state.active_vms, id)?;
        let db = state
            .db
            .lock()
            .map_err(|_| "Cluster database unavailable")?;
        check_migration(&db, id)?;
        Ok(guard)
    }

    fn reserve(active: &Arc<DashSet<String>>, id: &str) -> Result<Self, String> {
        if !active.insert(id.to_owned()) {
            return Err("Another operation is in progress for this VM".into());
        }
        Ok(Self {
            active: Arc::clone(active),
            id: id.into(),
        })
    }
}

impl Drop for VmOperation {
    fn drop(&mut self) {
        self.active.remove(&self.id);
    }
}

// Keep the journal reads and any heartbeat write on one SQLite snapshot.
// Another connection can commit a reservation despite our process-local lock.
// In WAL mode an intervening commit will then prevent a stale update.
fn with_snapshot<T>(
    db: &Connection,
    inspect: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    if !db.is_autocommit() {
        return inspect(db);
    }
    let tx = db.unchecked_transaction()?;
    let result = inspect(&tx)?;
    tx.commit()?;
    Ok(result)
}

// A terminal task alone cannot release a CoreSAN writer.
fn handoff_blocked(db: &Connection, id: &str) -> rusqlite::Result<bool> {
    let active: bool = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM migrations WHERE vm_id=?1
         AND status IN ('pending','in_progress','needs_review'))
         OR EXISTS(SELECT 1 FROM tasks WHERE target_id=?1
           AND task_type IN ('vm.ha_restart','vm.ha_restore')
           AND status IN ('queued','pending','running','needs_review'))",
        )?
        .query_row([id], |r| r.get(0))?;
    Ok(active || ha::orphaned_reservation(db, id)? || ha::unresolved_close(db, id)?)
}

fn check_migration(db: &Connection, id: &str) -> Result<(), String> {
    if with_snapshot(db, |db| handoff_blocked(db, id))
        .map_err(|e| format!("Cannot verify migration state: {e}"))?
    {
        return Err("VM migration or HA recovery is active or requires manual review".into());
    }
    Ok(())
}

/// Call while holding the controller DB lock. Only the recorded owner can
/// update the VM. An agent may retain stale inventory after a handover.
pub fn record_heartbeat(
    db: &Connection,
    active: &DashSet<String>,
    host: &str,
    id: &str,
    status: &str,
) -> rusqlite::Result<usize> {
    if active.contains(id) {
        return Ok(0);
    }
    // Most heartbeats are unchanged. Avoid walking historical journals on
    // these and on reports from a former owner.
    let changed: bool = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM vms WHERE id=?2 AND host_id=?3
         AND state<>?1 AND state<>'orphaned')",
        )?
        .query_row([status, id, host], |row| row.get(0))?;
    if !changed {
        return Ok(0);
    }
    with_snapshot(db, |db| {
        if handoff_blocked(db, id)? {
            return Ok(0);
        }
        db.prepare_cached(
            "UPDATE vms SET state=?1, updated_at=datetime('now')
             WHERE id=?2 AND host_id=?3 AND state<>?1 AND state<>'orphaned'",
        )?
        .execute([status, id, host])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_per_vm_and_released_on_drop() {
        let active = Arc::new(DashSet::new());
        let guard = VmOperation::reserve(&active, "a").unwrap();
        assert!(VmOperation::reserve(&active, "a").is_err());
        let _other = VmOperation::reserve(&active, "b").unwrap();
        drop(guard);
        assert!(VmOperation::reserve(&active, "a").is_ok());
    }

    #[test]
    fn stale_hosts_and_unresolved_handoffs_cannot_overwrite_state() {
        let db = Connection::open_in_memory().unwrap();
        let active = Arc::new(DashSet::new());
        assert!(check_migration(&db, "v").is_err());
        db.execute_batch(
            "CREATE TABLE vms(id,host_id,state,updated_at);
            CREATE TABLE migrations(vm_id,status);
            CREATE TABLE tasks(id,target_type,target_id,task_type,status,details_json);
            INSERT INTO vms VALUES('v','owner','stopped',NULL);
            INSERT INTO migrations VALUES('other','in_progress');",
        )
        .unwrap();
        let update = |host| record_heartbeat(&db, &active, host, "v", "running").unwrap();
        assert_eq!(update("old"), 0);
        let guard = VmOperation::reserve(&active, "v").unwrap();
        assert_eq!(update("owner"), 0);
        drop(guard);
        for status in ["in_progress", "needs_review"] {
            db.execute("INSERT INTO migrations VALUES('v',?1)", [status])
                .unwrap();
            assert!(check_migration(&db, "v").is_err());
            assert_eq!(update("owner"), 0);
            db.execute(
                "UPDATE migrations SET status='completed' WHERE vm_id='v'",
                [],
            )
            .unwrap();
        }
        assert!(check_migration(&db, "v").is_ok());
        assert_eq!(update("owner"), 1);
        db.execute(
            "INSERT INTO tasks(target_id,task_type,status) VALUES('v','vm.ha_restore','needs_review')",
            [],
        )
        .unwrap();
        assert!(check_migration(&db, "v").is_err());
        assert_eq!(
            record_heartbeat(&db, &active, "owner", "v", "stopped").unwrap(),
            0
        );
    }

    #[test]
    fn heartbeat_joins_the_callers_transaction_and_preserves_rollback() {
        let (state, _) = ha::tests::fixture();
        let db = state.db.lock().unwrap();
        let tx = db.unchecked_transaction().unwrap();
        assert_eq!(
            record_heartbeat(&tx, &state.active_vms, "a", "vm", "stopped").unwrap(),
            1
        );
        assert!(!tx.is_autocommit());
        tx.rollback().unwrap();
        let status: String = db
            .query_row("SELECT state FROM vms WHERE id='vm'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "running");
    }

    #[test]
    fn stale_snapshot_cannot_write_after_another_controller_reserves_the_vm() {
        let path = std::env::temp_dir().join(format!("handoff-{}.sqlite", uuid::Uuid::new_v4()));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let tmp = Cleanup(path);
        let db = Connection::open(&tmp.0).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE vms(id,host_id,state,updated_at);
            CREATE TABLE migrations(vm_id,status);
            CREATE TABLE tasks(id,target_type,target_id,task_type,status,details_json);
            INSERT INTO vms VALUES('vm','owner','running',NULL);",
        )
        .unwrap();
        let other = Connection::open(&tmp.0).unwrap();
        let active = DashSet::new();
        let stale = with_snapshot(&db, |snapshot| {
            assert!(!handoff_blocked(snapshot, "vm")?);
            other.execute("INSERT INTO migrations VALUES('vm','in_progress')", [])?;
            record_heartbeat(snapshot, &active, "owner", "vm", "stopped")
        });
        assert_eq!(
            stale.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert!(db.is_autocommit());
        assert_eq!(
            record_heartbeat(&db, &active, "owner", "vm", "stopped").unwrap(),
            0
        );
        let status: String = db
            .query_row("SELECT state FROM vms WHERE id='vm'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "running");
    }

    #[test]
    fn terminal_rows_cannot_hide_a_writer_or_an_unresolved_close() {
        let (state, _) = ha::tests::fixture();
        let blocked = || {
            assert!(VmOperation::acquire(&state, "vm").is_err());
            assert!(!state.active_vms.contains("vm"));
            let db = state.db.lock().unwrap();
            assert_eq!(
                record_heartbeat(&db, &state.active_vms, "a", "vm", "stopped").unwrap(),
                0
            );
        };
        let sql = |statement| state.db.lock().unwrap().execute_batch(statement).unwrap();
        sql(
            "CREATE TABLE ha_generation_history(volume, object_id, operation);
             INSERT INTO ha_generation_history VALUES('','vm','restore');",
        );
        blocked();
        sql(
            "INSERT INTO tasks(id,target_type,target_id,task_type,status)
             VALUES('restore','vm','vm','vm.ha_restore','failed');",
        );
        blocked();
        sql("UPDATE tasks SET status='completed' WHERE id='restore';");
        blocked();
        sql(
            "INSERT INTO migrations(id,vm_id,vm_name,source_host_id,target_host_id,status)
             VALUES(1,'vm','guest','a','c','completed');
             INSERT INTO tasks(id,target_type,target_id,task_type,status,progress_pct,details_json)
             VALUES('move','vm','vm','vm.migrate','completed',100,'{\"ack_journal_version\":1}');
             UPDATE tasks SET progress_pct=100 WHERE id='restore';",
        );
        // The HA reservation is accounted for. A missing CLOSE journal still vetoes.
        blocked();
        sql("CREATE TABLE migration_stop_checkpoints(invalid_column);");
        let db = state.db.lock().unwrap();
        db.execute("UPDATE tasks SET details_json=NULL WHERE id='move'", [])
            .unwrap();
        assert!(check_migration(&db, "vm").is_err());
        assert!(record_heartbeat(&db, &state.active_vms, "a", "vm", "stopped").is_err());
        assert_eq!(
            record_heartbeat(&db, &state.active_vms, "a", "vm", "running").unwrap(),
            0
        );
        assert_eq!(
            record_heartbeat(&db, &state.active_vms, "c", "vm", "stopped").unwrap(),
            0
        );
    }
}
