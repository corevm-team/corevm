//! DRS (Distributed Resource Scheduler) Engine — generates placement recommendations.
//!
//! Runs periodically, reads DRS rules from the database, analyzes load imbalance
//! across hosts, and creates recommendations for VM migrations.

use std::sync::Arc;
use tokio::time::{interval, Duration};
use crate::state::ClusterState;

const DRS_INTERVAL_SECS: u64 = 300; // 5 minutes

/// Spawn the DRS engine as a background task.
pub fn spawn(state: Arc<ClusterState>) {
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(DRS_INTERVAL_SECS));
        loop {
            tick.tick().await;
            analyze_and_recommend(&state);
        }
    });
}

mod vm_drs;

fn analyze_and_recommend(state: &Arc<ClusterState>) {
    if let Err(error) = vm_drs::tick(state) {
        tracing::warn!("DRS evaluation failed: {error}");
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drs_avoids_recommending_orphaned_generation() {
        let state = Arc::new(crate::engine::ha::tests::fixture().0);
        {
            let db = state.db.lock().unwrap();
            db.execute_batch(
            "UPDATE hosts SET cpu_usage_valid=1; UPDATE hosts SET cpu_cores=8,free_ram_mb=8000,cpu_usage_pct=0 WHERE id='b';
             UPDATE hosts SET free_ram_mb=0,cpu_usage_pct=100 WHERE id='c';
             UPDATE vms SET host_id='c' WHERE id='vm';
             CREATE TABLE ha_generation_history(volume TEXT,object_id TEXT,operation TEXT);
             INSERT INTO ha_generation_history VALUES('','vm','op');
             CREATE TABLE ha_writer_history(domain TEXT PRIMARY KEY,operation TEXT,writer TEXT,writer_session TEXT);
             INSERT INTO ha_writer_history VALUES
               ('11223344-1122-4334-8112-123456789012','op','b','one'),
               ('21223344-1122-4334-8112-123456789012','op','b','one');
             INSERT INTO tasks(id,task_type,target_type,target_id,status,progress_pct)
               VALUES('op','vm.ha_restore','vm','vm','completed',100);",
        ).unwrap();
        }
        let count = || {
            state.db.lock().unwrap().query_row(
        "SELECT count(*) FROM drs_recommendations WHERE vm_id='vm' AND source_host_id='c' AND target_host_id='b'",
        [],|r|r.get::<_,i64>(0)).unwrap()
        };
        analyze_and_recommend(&state);
        assert_eq!(count(), 1);
        {
            let db = state.db.lock().unwrap();
            db.execute_batch(
            "UPDATE drs_recommendations SET status='expired';
             DELETE FROM tasks WHERE id='op';"
        ).unwrap();
            assert!(crate::engine::ha::orphaned_reservation(&db, "vm").unwrap());
        }
        assert!(crate::operations::VmOperation::acquire(&state, "vm").is_err());
        analyze_and_recommend(&state);
        assert_eq!(
            count(),
            1,
            "no new recommendation while manual review is required"
        );

        // The smaller VM is blocked. A larger, eligible VM on the same host
        // must still be considered, without touching existing recommendations.
        {
            let db = state.db.lock().unwrap();
            db.execute_batch(r#"
            INSERT INTO vms(id,name,cluster_id,host_id,state,config_json)
            VALUES ('free','free','c','c','running','{"ram_mb":2048,"disk_images":["/vmm/san/demo/free"]}'),
                   ('other','other','c','a','stopped','{"ram_mb":1024,"disk_images":["/vmm/san/demo/other"]}');
            INSERT INTO drs_recommendations(cluster_id,vm_id,source_host_id,target_host_id,reason,status)
            VALUES ('c','vm','c','b','blocked','pending'),
                   ('c','free','a','b','another source','pending'),
                   ('c','vm','c','b','in progress','applying'),
                   ('c','other','a','b','unrelated','pending');
        "#).unwrap();
        }
        let snapshot = || {
            let db = state.db.lock().unwrap();
            let mut stmt = db
                .prepare(
                    "SELECT id,cluster_id,vm_id,source_host_id,target_host_id,
                    reason,priority,status,created_at
             FROM drs_recommendations ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |row| {
                (0..9)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let before = snapshot();
        analyze_and_recommend(&state);
        let after = snapshot();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(&after[..before.len()], before.as_slice());
        let db = state.db.lock().unwrap();
        let pending: i64 = db
            .query_row(
                "SELECT count(*) FROM drs_recommendations WHERE cluster_id='c' AND vm_id='free'
         AND source_host_id='c' AND target_host_id='b' AND status='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending, 1);

        // Failing to replace the free VM's recommendation must not expire it.
        db.execute_batch(
            "CREATE TEMP TRIGGER reject_replacement BEFORE INSERT ON drs_recommendations
         BEGIN SELECT RAISE(ABORT,'test rejection'); END;",
        )
        .unwrap();
        drop(db);
        analyze_and_recommend(&state);
        assert_eq!(snapshot(), after);
    }
}
