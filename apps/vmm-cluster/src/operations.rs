//! Serialize VM mutations in one cluster controller. A durable migration row
//! also blocks takeover after restart. This is not a storage fencing token.
use crate::state::ClusterState;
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

fn check_migration(db: &Connection, id: &str) -> Result<(), String> {
    let blocked: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM migrations WHERE vm_id=?1
         AND status IN ('pending','in_progress','needs_review'))
         OR EXISTS(SELECT 1 FROM tasks WHERE target_id=?1
           AND task_type IN ('vm.ha_restart','vm.ha_restore')
           AND status IN ('queued','pending','running','needs_review'))",
            [id],
            |r| r.get(0),
        )
        .map_err(|e| format!("Cannot verify migration state: {e}"))?;
    if blocked {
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
    db.prepare_cached(
        "UPDATE vms SET state=?1, updated_at=datetime('now')
         WHERE id=?2 AND host_id=?3 AND state<>?1 AND state<>'orphaned'
         AND NOT EXISTS (SELECT 1 FROM migrations WHERE vm_id=?2
                         AND status IN ('pending','in_progress','needs_review'))
         AND NOT EXISTS(SELECT 1 FROM tasks WHERE target_id=?2
           AND task_type IN ('vm.ha_restart','vm.ha_restore')
           AND status IN ('queued','pending','running','needs_review'))",
    )?
    .execute([status, id, host])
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
            CREATE TABLE migrations(vm_id,status); CREATE TABLE tasks(target_id,task_type,status);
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
            "INSERT INTO tasks VALUES('v','vm.ha_restore','needs_review')",
            [],
        )
        .unwrap();
        assert!(check_migration(&db, "v").is_err());
        assert_eq!(
            record_heartbeat(&db, &active, "owner", "v", "stopped").unwrap(),
            0
        );
    }
}
