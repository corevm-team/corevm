//! Background replication engine — processes stale chunk replicas and syncs them.
//!
//! Operates autonomously without vmm-cluster — peers talk directly to each other.
//! Works at chunk level: pulls/pushes individual chunks, not whole files.

use crate::peer::client::PeerClient;
use crate::state::CoreSanState;
use std::sync::Arc;
use tokio::time::{interval, Duration, Instant, Interval};

const RETRY_GAP: Duration = Duration::from_secs(1);

async fn wait_for_page(
    tick: &mut Interval,
    sender: &super::push_replicator::WriteSender,
    earliest: Instant,
) {
    // Prefer a pending overflow when the periodic tick is also ready.
    tokio::select! {
        biased;
        _ = sender.overflowed() => tick.reset(),
        _ = tick.tick() => {}
    }
    // Reuse the same timer. Further Full events cannot extend this deadline
    // or spin the worker while it is cooling down.
    if Instant::now() < earliest {
        tick.reset_at(earliest);
        tick.tick().await;
    }
}

/// Spawn the replication engine as a background task.
pub fn spawn(state: Arc<CoreSanState>) {
    tokio::spawn(run(state, interval(Duration::from_secs(5))));
}

pub(super) async fn run(state: Arc<CoreSanState>, mut tick: Interval) {
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cursor = 0;
    let client = PeerClient::new(&state.config.peer.secret);
    let mut earliest = Instant::now();
    loop {
        wait_for_page(&mut tick, &state.write_tx, earliest).await;
        let quorum = *state.quorum_status.read().unwrap();
        if quorum == crate::state::QuorumStatus::Fenced
            || quorum == crate::state::QuorumStatus::Sanitizing
        {
            tracing::trace!("Node fenced, skipping replication cycle");
        } else {
            cursor = retry_page(&state, &client, cursor).await;
        }
        earliest = Instant::now() + RETRY_GAP;
    }
}

/// Stale chunk replica: a chunk on some node/backend that needs re-syncing.
struct StaleChunkReplica {
    rowid: i64,
    chunk_id: i64,
    file_id: i64,
    chunk_index: u32,
    volume_id: String,
    backend_id: String,
    node_id: String,
}

#[cfg(test)]
pub(super) async fn process_stale_chunk_replicas(state: &CoreSanState, client: &PeerClient) {
    retry_page(state, client, 0).await;
}

// Cursor is only a scheduling hint. The durable stale rows survive cancellation
// and restart. Wrap at the end so persistent failures cannot starve later rows.
pub(super) async fn retry_page(state: &CoreSanState, client: &PeerClient, after: i64) -> i64 {
    let stale = {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT cr.chunk_id, fc.file_id, fc.chunk_index, fm.volume_id,
                    cr.backend_id, cr.node_id, cr.rowid
             FROM chunk_replicas cr
             JOIN file_chunks fc ON fc.id = cr.chunk_id
             JOIN file_map fm ON fm.id = fc.file_id
             LEFT JOIN backends b ON b.id = cr.backend_id
             WHERE cr.state = 'stale' AND cr.rowid>?2 AND (
                (cr.node_id=?1 AND b.status='online') OR
                (cr.node_id<>?1 AND EXISTS (SELECT 1 FROM peers p WHERE p.node_id=cr.node_id AND p.status='online'))
             )
             ORDER BY cr.rowid
             LIMIT 200"
        ).unwrap();
        stmt.query_map(rusqlite::params![state.node_id, after], |row| {
            Ok(StaleChunkReplica {
                rowid: row.get(6)?,
                chunk_id: row.get(0)?,
                file_id: row.get(1)?,
                chunk_index: row.get(2)?,
                volume_id: row.get(3)?,
                backend_id: row.get(4)?,
                node_id: row.get(5)?,
            })
        })
        .unwrap()
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>()
    };

    let next = if stale.len() == 200 {
        stale.last().unwrap().rowid
    } else {
        0
    };

    tracing::debug!("Replication: {} stale chunk replicas to sync", stale.len());

    let mut retried = std::collections::HashSet::new();
    let mut failed = std::collections::HashSet::new();
    let mut resume = None;
    for replica in stale {
        if failed.contains(&replica.node_id) {
            // The page boundary must not hide an untried file behind a
            // persistent error. The query uses rowid > cursor, so restart
            // just before the first skipped file, even on a full page.
            if resume.is_none() && !retried.contains(&(replica.file_id, replica.node_id.clone())) {
                resume = Some(replica.rowid - 1);
            }
            continue;
        }
        if replica.node_id == state.node_id {
            sync_local_chunk(state, client, &replica).await;
        } else if retried.insert((replica.file_id, replica.node_id.clone())) {
            let address = state
                .peers
                .get(&replica.node_id)
                .filter(|p| p.status == crate::state::PeerStatus::Online)
                .map(|p| p.address.clone());
            if let Some(address) = address {
                if let Err(e) = super::push_replicator::push_pending(
                    state,
                    client,
                    replica.file_id,
                    &replica.node_id,
                    &address,
                    None,
                )
                .await
                {
                    failed.insert(replica.node_id.clone());
                    tracing::warn!("Retry to {} failed: {e}", replica.node_id);
                }
            }
        }
    }
    resume.unwrap_or(next)
}

/// Sync a stale local chunk replica by pulling chunk data from a peer.
async fn sync_local_chunk(state: &CoreSanState, client: &PeerClient, replica: &StaleChunkReplica) {
    let Ok(generation) = super::verified::Generation::load(&state.db.read(), replica.chunk_id)
    else {
        return;
    };
    let mut sources =
        crate::services::chunk::ChunkService::nodes_with_chunk(&state.db.read(), replica.chunk_id);
    sources.sort_unstable();
    for node in sources {
        if node == state.node_id {
            continue;
        }

        let result = match generation.fetch(client, state, &node).await {
            Ok(data) => data.install(state, &generation, &replica.backend_id, false),
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => return,
            Err(e) => tracing::warn!(
                "Repair {}/{} idx {} from {node}: {e}",
                replica.volume_id,
                replica.file_id,
                replica.chunk_index
            ),
        }
        if generation.current(&state.db.read()).is_err() {
            return;
        }
    }
}

#[tokio::test]
async fn overflow_coalesces_and_spaces_retry_pages() {
    use super::push_replicator::{channel, WriteEvent};
    use tokio::time::timeout;

    let (sender, rx) = channel();
    let event = WriteEvent {
        volume_id: "v".into(),
        rel_path: "disk".into(),
        file_id: 1,
        version: 1,
        writer_node_id: "source".into(),
    };
    for _ in 0..rx.max_capacity() {
        sender.send(event.clone()).unwrap();
    }
    let mut tick = interval(Duration::from_secs(5));
    tick.tick().await;
    let burst = || {
        for _ in 0..32 {
            sender.clone().send(event.clone()).unwrap();
        }
    };
    timeout(Duration::from_secs(3), async {
        burst();
        wait_for_page(&mut tick, &sender, Instant::now()).await;
        let earliest = Instant::now() + RETRY_GAP;
        assert!(timeout(Duration::from_millis(20), sender.overflowed())
            .await
            .is_err());
        burst();
        wait_for_page(&mut tick, &sender, earliest).await;
        assert!(Instant::now() >= earliest);
    })
    .await
    .unwrap();
    drop(rx);
    assert!(sender.send(event).is_err());
}
