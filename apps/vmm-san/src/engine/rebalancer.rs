//! Local rebalancer — redistributes chunks across local disks when backends change.
//!
//! Handles:
//! 1. Backend goes offline/degraded → evacuate chunks to other local backends
//! 2. Backend draining → move all chunks off before removal
//!
//! Safety guarantees:
//! - Only runs when quorum is Active or Solo (not during Fenced/Sanitizing)
//! - Verifies SHA256 after copy before removing the old replica
//! - Uses atomic write (tmp + fsync + rename) for the destination

use super::verified::Generation;
use crate::state::CoreSanState;
use std::sync::Arc;
use tokio::time::{interval, Duration};

const REBALANCE_INTERVAL_SECS: u64 = 30;
const MAX_CHUNKS_PER_CYCLE: u32 = 50;

/// Spawn the rebalancer as a background task.
pub fn spawn(state: Arc<CoreSanState>) {
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(REBALANCE_INTERVAL_SECS));
        loop {
            tick.tick().await;

            // Only rebalance when quorum is healthy — prevent split-brain rebalancing
            let quorum = *state.quorum_status.read().unwrap();
            match quorum {
                crate::state::QuorumStatus::Active | crate::state::QuorumStatus::Solo => {}
                _ => {
                    tracing::trace!("Rebalancer: skipping (quorum={:?})", quorum);
                    continue;
                }
            }

            run_rebalance(&state);
        }
    });
}

pub(super) fn run_rebalance(state: &CoreSanState) {
    use crate::services::chunk::ChunkService;

    let db = state.db.write();

    // Phase 1: Repair missing local mirror copies
    repair_local_mirrors(&db, state);

    // Phase 2: Evacuate chunks from degraded/draining backends
    let chunks_to_move =
        ChunkService::find_chunks_on_bad_backends(&db, &state.node_id, MAX_CHUNKS_PER_CYCLE);

    if chunks_to_move.is_empty() {
        return;
    }

    tracing::info!(
        "Rebalancer: {} chunks to evacuate from degraded/draining backends",
        chunks_to_move.len()
    );

    let mut moved = 0u32;
    let mut failed = 0u32;

    for ctm in &chunks_to_move {
        let target=db.query_row(
            "SELECT id FROM backends WHERE node_id=?1 AND status='online' AND id<>?2
             ORDER BY EXISTS(SELECT 1 FROM chunk_replicas cr WHERE cr.backend_id=backends.id
                             AND cr.node_id=backends.node_id AND cr.chunk_id=?3),
                      free_bytes DESC LIMIT 1",
            rusqlite::params![state.node_id,ctm.backend_id,ctm.chunk_id],|r|r.get::<_,String>(0));
        let Ok(target) = target else {
            failed += 1;
            continue;
        };
        match copy_local(&db, state, ctm.chunk_id, &ctm.backend_id, &target, true) {
            Ok(()) => moved += 1,
            Err(e) => {
                failed += 1;
                tracing::warn!("Evacuation of {} failed: {e}", ctm.chunk_id);
            }
        }
    }

    if moved > 0 || failed > 0 {
        tracing::info!("Rebalancer: {} moved, {} failed", moved, failed);
    }

    // Check if any draining backends are now empty
    let drained: Vec<String> = {
        let mut stmt = db
            .prepare(
                "SELECT b.id FROM backends b
             WHERE b.node_id = ?1 AND b.status = 'draining'
               AND NOT EXISTS (SELECT 1 FROM chunk_replicas cr WHERE cr.backend_id = b.id)",
            )
            .unwrap();
        stmt.query_map(rusqlite::params![&state.node_id], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    };

    for backend_id in drained {
        tracing::info!("Rebalancer: backend {} fully drained", backend_id);
        log_err!(
            db.execute(
                "UPDATE backends SET status = 'offline' WHERE id = ?1",
                rusqlite::params![&backend_id],
            ),
            "rebalancer: mark drained backend offline"
        );
    }
}

/// The caller holds the DB writer lock throughout source selection and copy.
fn copy_local(
    db: &rusqlite::Connection,
    state: &CoreSanState,
    id: i64,
    source: &str,
    target: &str,
    evacuate: bool,
) -> Result<(), String> {
    let generation = Generation::load(db, id)?;
    let root: String = db
        .query_row(
            "SELECT b.path FROM backends b JOIN chunk_replicas cr ON cr.backend_id=b.id
         WHERE b.id=?1 AND b.node_id=?2 AND cr.node_id=?2 AND cr.chunk_id=?3
         AND b.status<>'offline' AND cr.state='synced'",
            rusqlite::params![source, state.node_id, id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let src = generation.path(&root)?;
    let data = std::fs::read(&src)
        .map_err(|e| e.to_string())
        .and_then(|bytes| {
            generation.verify(&bytes)?;
            Ok(bytes)
        });
    let bytes = match data {
        Ok(bytes) => bytes,
        Err(e) => {
            db.execute("UPDATE chunk_replicas SET state='error' WHERE chunk_id=?1 AND backend_id=?2 AND node_id=?3",
                rusqlite::params![id,source,state.node_id]).map_err(|err|err.to_string())?;
            return Err(e);
        }
    };
    generation.publish(db, state, target, &bytes, evacuate.then_some(source), false)?;
    // Shared objects are collected only after a locked reference recount.
    if evacuate && generation.dedup.is_none() {
        if let Err(e) = std::fs::remove_file(&src) {
            tracing::warn!("Evacuated source cleanup: {e}");
        }
    }
    Ok(())
}

fn repair_local_mirrors(db: &rusqlite::Connection, state: &CoreSanState) {
    let candidates = (|| -> rusqlite::Result<Vec<(i64, String, String)>> {
        let mut stmt=db.prepare(
            "SELECT fc.id,src.id,dst.id FROM file_chunks fc
             JOIN file_map f ON f.id=fc.file_id JOIN volumes v ON v.id=f.volume_id
             JOIN chunk_replicas cr ON cr.chunk_id=fc.id
             JOIN backends src ON src.id=cr.backend_id
             JOIN backends dst ON dst.node_id=src.node_id
             WHERE cr.node_id=?1 AND src.node_id=?1 AND src.status='online' AND dst.status='online'
               AND v.status='online' AND v.local_raid IN ('mirror','stripe_mirror') AND cr.state='synced'
               AND NOT EXISTS (SELECT 1 FROM chunk_replicas r WHERE r.chunk_id=fc.id AND r.node_id=?1
                               AND r.backend_id=dst.id AND r.state='synced')
             LIMIT ?2")?;
        let rows = stmt.query_map(
            rusqlite::params![state.node_id, MAX_CHUNKS_PER_CYCLE],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        rows.collect()
    })();
    let candidates = match candidates {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Mirror scan: {e}");
            return;
        }
    };
    let mut done = std::collections::HashSet::new();
    for (id, source, target) in candidates {
        if done.contains(&(id, target.clone())) {
            continue;
        }
        match copy_local(db, state, id, &source, &target, false) {
            Ok(()) => {
                done.insert((id, target));
            }
            Err(e) => tracing::warn!("Mirror repair for {id} failed: {e}"),
        }
    }
}
