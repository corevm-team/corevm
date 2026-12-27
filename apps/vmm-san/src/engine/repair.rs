//! Repair engine — detects under-replicated chunks and creates new replicas.
//!
//! Runs periodically on the leader node. When a node loses chunks (disk failure,
//! hot-remove), the repair engine copies chunks from surviving nodes to restore FTT.
//! Uses the chunk-level API endpoints for peer-to-peer chunk transfers.

use crate::peer::client::PeerClient;
use crate::state::CoreSanState;
use crate::storage::chunk;
use std::sync::Arc;
use tokio::time::{interval, Duration};

/// Spawn the repair engine as a background task.
pub fn spawn(state: Arc<CoreSanState>) {
    tokio::spawn(async move {
        // Short initial delay to let peers connect
        tokio::time::sleep(Duration::from_secs(10)).await;
        let mut tick = interval(Duration::from_secs(10));
        let client = PeerClient::new(&state.config.peer.secret);

        let mut cursor = super::verified::RepairCursor::default();
        loop {
            tick.tick().await;
            if let Err(e) = cursor.retry(&state, &client).await {
                tracing::warn!("Could not read pending repair page: {e}");
            }
            run_chunk_repair(&state, &client).await;
            update_protection_status(&state);
        }
    });
}

/// Batch size for querying under-replicated chunks.
const QUERY_BATCH_SIZE: u32 = 500;

async fn run_chunk_repair(state: &CoreSanState, client: &PeerClient) {
    use crate::services::chunk::ChunkService;

    let mut total_repaired = 0u32;

    loop {
        let under_replicated = {
            let db = state.db.read();
            ChunkService::find_under_replicated(&db, QUERY_BATCH_SIZE)
        };

        if under_replicated.is_empty() {
            break;
        }

        if total_repaired == 0 {
            tracing::info!(
                "Repair: {} under-replicated chunks found",
                under_replicated.len()
            );
        }

        let mut batch_repaired = 0u32;
        for (chunk_id, file_id, chunk_index, volume_id, ftt, synced_nodes) in under_replicated {
            let needed = (ftt + 1).saturating_sub(synced_nodes);
            for _ in 0..needed {
                match repair_single_chunk(state, client, chunk_id, file_id, chunk_index, &volume_id)
                    .await
                {
                    Ok(true) => batch_repaired += 1,
                    Ok(false) => break,
                    Err(e) => {
                        tracing::warn!("Repair {chunk_id}: {e}");
                        break;
                    }
                }
            }
        }

        total_repaired += batch_repaired;

        if batch_repaired == 0 {
            // No progress — peer likely offline, wait and retry next cycle
            tracing::warn!("Repair: no progress (peer offline?), will retry next cycle");
            break;
        }

        tracing::info!("Repair: {} chunks repaired so far", total_repaired);
    }

    if total_repaired > 0 {
        tracing::info!(
            "Repair: cycle complete, {} chunks repaired total",
            total_repaired
        );
    }
}

/// Manual and scheduled repair have the same acceptance criteria.
pub(crate) async fn repair_single_chunk(
    state: &CoreSanState,
    client: &PeerClient,
    chunk_id: i64,
    file_id: i64,
    chunk_index: u32,
    volume_id: &str,
) -> Result<bool, String> {
    use crate::services::chunk::ChunkService;
    let generation = super::verified::Generation::load(&state.db.read(), chunk_id)?;
    if (generation.file, generation.idx, generation.volume.as_str())
        != (file_id, chunk_index, volume_id)
    {
        return Err("repair identity changed".into());
    }
    let nodes = ChunkService::nodes_with_chunk(&state.db.read(), chunk_id);
    let local = nodes.contains(&state.node_id);
    let peers: Vec<_> = state
        .peers
        .iter()
        .filter(|p| {
            p.status == crate::state::PeerStatus::Online
                && p.node_id != state.node_id
                && nodes.contains(&p.node_id) != local
        })
        .map(|p| (p.node_id.clone(), p.address.clone()))
        .collect();
    let mut error = "no suitable online peer".to_owned();
    for (peer, address) in peers {
        if local {
            return super::push_replicator::push_pending(
                state,
                client,
                file_id,
                &peer,
                &address,
                Some(chunk_index),
            )
            .await
            .map(|count| count == 1);
        }
        let data = match generation.fetch(client, state, &peer).await {
            Ok(data) => data,
            Err(e) => {
                error = e;
                continue;
            }
        };
        let backend = {
            let db = state.db.read();
            let raid: String = db
                .query_row(
                    "SELECT local_raid FROM volumes WHERE id=?1",
                    [volume_id],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            chunk::place_chunk(&db, volume_id, &state.node_id, chunk_index, &raid)
                .into_iter()
                .next()
                .ok_or("no healthy backend")?
                .0
        };
        match data.install(state, &generation, &backend, false) {
            Ok(()) => return Ok(true),
            Err(e) => error = e,
        }
    }
    Err(error)
}

/// Update protection_status for all files based on current chunk replica state.
fn update_protection_status(state: &CoreSanState) {
    use crate::services::file::FileService;

    let db = state.db.write();
    let files = FileService::list_files_with_ftt(&db);

    for (file_id, _volume_id, ftt) in files {
        let status = chunk::compute_protection_status(&db, file_id, ftt);
        log_err!(
            FileService::update_protection_status(&db, file_id, status),
            "repair: update_protection_status"
        );
    }
}
