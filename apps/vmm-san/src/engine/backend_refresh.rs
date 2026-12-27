//! Backend stats refresh engine — periodically updates free/total bytes for all backends.

use crate::state::CoreSanState;
use crate::storage::backend;
use std::sync::Arc;
use tokio::time::{interval, Duration};

/// Spawn the backend refresh engine as a background task.
pub fn spawn(state: Arc<CoreSanState>) {
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            if let Err(error) = refresh_all_backends(&state) {
                tracing::warn!(%error, "Cannot refresh CoreSAN backend inventory");
            }
        }
    });
}

fn refresh_all_backends(state: &CoreSanState) -> rusqlite::Result<()> {
    refresh_using(state, |path| {
        (backend::is_healthy(path), backend::refresh_stats(path))
    })
}

pub(super) fn refresh_using(
    state: &CoreSanState,
    mut probe: impl FnMut(&str) -> (bool, (u64, u64)),
) -> rusqlite::Result<()> {
    let backends = {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT id, path FROM backends WHERE node_id = ?1 AND status IN ('online','degraded','draining')"
        )?;
        let rows = stmt.query_map([&state.node_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (id, path) in backends {
        // Filesystem probes can stall. Keep the single writer available for VM I/O.
        let (healthy, (total, free)) = probe(&path);
        let status = if healthy { "online" } else { "degraded" };
        let now = chrono::Utc::now().to_rfc3339();
        if let Err(error) = state.db.write().execute(
            "UPDATE backends SET total_bytes = ?1, free_bytes = ?2,
                 status = CASE WHEN status='draining' THEN status ELSE ?3 END, last_check = ?4
             WHERE id = ?5 AND node_id = ?6 AND path = ?7 AND status IN ('online','degraded','draining')",
            rusqlite::params![total, free, status, now, id, state.node_id, path],
        ) {
            tracing::warn!(%error, backend = %id, "Cannot update CoreSAN backend statistics");
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn refresh_once_for_test(state: &CoreSanState) {
    refresh_all_backends(state).unwrap();
}
