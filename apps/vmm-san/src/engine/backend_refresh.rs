//! Backend stats refresh engine — periodically updates free/total bytes for all backends.

use std::sync::Arc;
use tokio::time::{interval, Duration};
use crate::state::CoreSanState;
use crate::storage::backend;

/// Spawn the backend refresh engine as a background task.
pub fn spawn(state: Arc<CoreSanState>) {
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            refresh_all_backends(&state);
        }
    });
}

fn refresh_all_backends(state: &CoreSanState) {
    let backends: Vec<(String, String, String)> = {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT id, path, claimed_disk_id FROM backends WHERE node_id = ?1 AND status != 'offline'"
        ).unwrap();
        stmt.query_map(
            rusqlite::params![&state.node_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap().filter_map(|r| r.ok()).collect()
    };

    let db = state.db.write();
    let now = chrono::Utc::now().to_rfc3339();

    for (id, path, claimed_disk_id) in backends {
        let healthy = backend::is_healthy(&path);
        let (total, free) = backend::refresh_stats(&path);

        // A backend that claimed a physical disk MUST be a real mountpoint. If the mount
        // is missing the directory lives on the OS root fs — chunks written there are
        // silently misplaced and lost on the next successful mount. Mark such backends
        // 'degraded' so placement (which requires status='online') skips them; 'degraded'
        // (not 'offline') keeps them re-checked so they recover automatically once mounted.
        let claimed = !claimed_disk_id.is_empty();
        let mounted = !claimed || backend::is_mountpoint(&path);
        if !mounted {
            tracing::error!(
                "Backend {} at {} claims disk {} but is NOT mounted — marking degraded to prevent writing chunks to the root filesystem",
                id, path, claimed_disk_id
            );
        }

        let status = if !mounted {
            "degraded"
        } else if healthy {
            "online"
        } else {
            "degraded"
        };
        db.execute(
            "UPDATE backends SET total_bytes = ?1, free_bytes = ?2, status = ?3, last_check = ?4
             WHERE id = ?5",
            rusqlite::params![total, free, status, &now, &id],
        ).ok();
    }
}
