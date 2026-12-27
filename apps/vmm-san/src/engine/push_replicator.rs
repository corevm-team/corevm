//! Push-based replication — immediately distributes chunks to all peers.
//!
//! A full channel or per-peer queue signals the existing repair worker.
//! The durable replica rows remain the source of truth for missed notifications.
//!
//! ## Architecture:
//! - A tokio channel (mpsc) receives write events from FUSE/API write paths
//! - A background task processes the channel and pushes chunks + metadata to peers
//! - On failure, the stale-replica poller (engine/replication.rs) catches up later

use crate::peer::client::PeerClient;
use crate::state::CoreSanState;
use std::sync::Arc;
use tokio::sync::mpsc;

/// A write event that needs to be pushed to peers.
#[derive(Clone, Debug)]
pub struct WriteEvent {
    pub volume_id: String,
    pub rel_path: String,
    pub file_id: i64,
    pub version: i64,
    pub writer_node_id: String,
}

// These are wakeups. Stale replicas and unconfirmed thin allocations
// are recorded before the corresponding local commit. Never block a disk
// holding the database writer on a consumer that itself needs that lock.
const QUEUE_LIMIT: usize = 64;
#[derive(Clone)]
pub struct WriteSender {
    tx: mpsc::Sender<WriteEvent>,
    overflow: Arc<tokio::sync::Notify>,
}

pub fn channel() -> (WriteSender, mpsc::Receiver<WriteEvent>) {
    let (tx, rx) = mpsc::channel(QUEUE_LIMIT);
    let overflow = Arc::new(tokio::sync::Notify::new());
    (WriteSender { tx, overflow }, rx)
}

impl WriteSender {
    pub(super) async fn overflowed(&self) {
        self.overflow.notified().await;
    }

    pub fn send(&self, event: WriteEvent) -> Result<(), WriteEvent> {
        match self.tx.try_send(event) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                // One stored permit per pool, even before the retry task starts.
                self.overflow.notify_one();
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(event)) => Err(event),
        }
    }
}

/// Spawn the push replicator with an existing receiver (channel created in main).
pub fn spawn_with_rx(state: Arc<CoreSanState>, rx: mpsc::Receiver<WriteEvent>) {
    tokio::spawn(async move {
        run_push_replicator(state, rx).await;
    });
}

pub(super) async fn run_push_replicator(
    state: Arc<CoreSanState>,
    mut rx: mpsc::Receiver<WriteEvent>,
) {
    use std::collections::{BTreeSet, HashSet, VecDeque};
    // Dispatch by peer, not by flush. Never wait for a whole group of peers.
    // Keep at most one running job and one bounded set of follow-up file IDs
    // per peer. Dropping the JoinSet cancels outstanding HTTP requests.
    let client = Arc::new(PeerClient::new(&state.config.peer.secret));
    let mut jobs = tokio::task::JoinSet::<String>::new();
    let mut busy = HashSet::new();
    let mut pending = VecDeque::<(String, BTreeSet<i64>)>::new();
    let mut batch = Vec::with_capacity(QUEUE_LIMIT);
    loop {
        while jobs.len() < 2 {
            let Some(index) = pending.iter().position(|(peer, _)| !busy.contains(peer)) else {
                break;
            };
            let (peer, files) = pending.remove(index).unwrap();
            let Some(address) = state
                .peers
                .get(&peer)
                .filter(|p| p.status == crate::state::PeerStatus::Online)
                .map(|p| p.address.clone())
            else {
                continue;
            };
            busy.insert(peer.clone());
            let (state, client) = (state.clone(), client.clone());
            jobs.spawn(async move {
                for file in files {
                    if let Err(e) = push_pending(&state, &client, file, &peer, &address, None).await
                    {
                        tracing::warn!("Replication of file {file} to {peer}: {e}");
                        break;
                    }
                }
                peer
            });
        }
        tokio::select! {
            biased;
            done = jobs.join_next(), if !jobs.is_empty() => {
                match done {
                    Some(Ok(peer)) => { busy.remove(&peer); }
                    Some(Err(e)) => {
                        tracing::error!("Replication worker failed: {e}");
                        jobs.shutdown().await;
                        busy.clear();
                    }
                    None => {}
                }
            }
            n = rx.recv_many(&mut batch, QUEUE_LIMIT), if jobs.len() < 2 => {
                if n == 0 { break; }
                if can_replicate(&state) {
                    for p in state.peers.iter().filter(|p|p.status==crate::state::PeerStatus::Online) {
                        let index = pending.iter().position(|(peer,_)|peer==&p.node_id)
                            .unwrap_or_else(|| {
                                pending.push_back((p.node_id.clone(),BTreeSet::new()));
                                pending.len()-1
                            });
                        let files = &mut pending[index].1;
                        state.write_tx.queue_for_peer(files, &batch, &p.node_id);
                    }
                }
                batch.clear();
            }
        }
    }
    tracing::warn!("Push replicator channel closed");
}

impl WriteSender {
    fn queue_for_peer(
        &self,
        files: &mut std::collections::BTreeSet<i64>,
        batch: &[WriteEvent],
        peer: &str,
    ) {
        for event in batch {
            if event.writer_node_id == peer {
                continue;
            }
            if files.len() == QUEUE_LIMIT {
                // A duplicate is already scheduled. Only wake repair for a
                // distinct file that the bounded set could not accept.
                if files.contains(&event.file_id) {
                    continue;
                }
                self.overflow.notify_one();
                break;
            }
            files.insert(event.file_id);
        }
    }
}

#[tokio::test]
async fn busy_peer_pending_set_wakes_repair_without_channel_overflow() {
    use tokio::time::{timeout, Duration};
    let (sender, _rx) = channel();
    // Model the pending set while the peer's current job is still running.
    let mut files = std::collections::BTreeSet::new();
    let event = |file_id, volume: &str| WriteEvent {
        volume_id: volume.into(),
        file_id,
        rel_path: format!("disk-{file_id}"),
        version: 1,
        writer_node_id: "source".into(),
    };
    let first: Vec<_> = (1..=QUEUE_LIMIT as i64).map(|id| event(id, "a")).collect();
    sender.queue_for_peer(&mut files, &first, "target");
    assert_eq!(files.len(), QUEUE_LIMIT);

    // Already dequeued separately. No mpsc send or Full in this test.
    let second = event(QUEUE_LIMIT as i64 + 1, "b");
    let before = files.clone();
    let mut local = second.clone();
    local.writer_node_id = "target".into();
    sender.queue_for_peer(&mut files, &[first[0].clone(), local], "target");
    assert!(timeout(Duration::from_millis(20), sender.overflowed())
        .await
        .is_err());
    sender.queue_for_peer(&mut files, &[first[0].clone(), second.clone()], "target");
    timeout(Duration::from_secs(1), sender.overflowed())
        .await
        .unwrap();
    assert_eq!(files, before);
    assert!(!files.contains(&second.file_id));

    files.pop_first();
    assert!(!files.contains(&second.file_id));
    sender.queue_for_peer(&mut files, std::slice::from_ref(&second), "target");
    assert!(files.contains(&second.file_id));
}

fn can_replicate(state: &CoreSanState) -> bool {
    use crate::state::QuorumStatus::*;
    matches!(
        *state.quorum_status.read().unwrap(),
        Active | Degraded | Solo
    )
}

/// Share the same generation checks between immediate pushes, retries and repair.
/// Release the SQLite snapshot before network I/O. A concurrent write invalidates
/// the checksum or the conditional acknowledgement, leaving the next retry pending.
pub(super) async fn push_pending(
    state: &CoreSanState,
    client: &PeerClient,
    file_id: i64,
    peer: &str,
    address: &str,
    only_chunk: Option<u32>,
) -> Result<usize, String> {
    push_snapshot(state, client, file_id, peer, address, only_chunk, None).await
}

pub(super) async fn push_snapshot(
    state: &CoreSanState,
    client: &PeerClient,
    file_id: i64,
    peer: &str,
    address: &str,
    only_chunk: Option<u32>,
    expected_instance: Option<&str>,
) -> Result<usize, String> {
    use crate::storage::chunk;
    use sha2::{Digest, Sha256};
    if !can_replicate(state) {
        return Err("node fenced".into());
    }
    let member = super::verified::Member::load(&state.db.read(), &state.node_id, peer)?;
    if member.address != address {
        return Err("peer endpoint changed".into());
    }
    let (mut meta, chunks, mut pending, tag, allocation) = {
        use rusqlite::OptionalExtension;
        let mut db = state.db.read();
        let tx = db.transaction().map_err(|e| e.to_string())?;
        let allocation = tx
            .query_row(
                "SELECT allocation_id FROM thin_allocations_v1 WHERE file_id=?1",
                [file_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if expected_instance.is_some() && allocation.as_deref() != expected_instance {
            return Err("queued allocation was replaced".into());
        }
        if allocation.is_some() {
            let missing: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM thin_missing_v1 WHERE file_id=?1)",
                    [file_id],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if missing {
                return Err("thin disk lost a written chunk".into());
            }
        }
        let meta = tx.query_row(
            "SELECT fm.volume_id, fm.rel_path, fm.size_bytes, fm.sha256, fm.version, fm.chunk_count,
                    v.chunk_size_bytes, v.ftt, v.local_raid
             FROM file_map fm JOIN volumes v ON v.id=fm.volume_id WHERE fm.id=?1",
            [file_id], |r| Ok(serde_json::json!({
                "volume_id": r.get::<_,String>(0)?, "rel_path": r.get::<_,String>(1)?,
                "file_id": file_id, "size_bytes": r.get::<_,u64>(2)?, "sha256": r.get::<_,String>(3)?,
                "version": r.get::<_,i64>(4)?, "chunk_count": r.get::<_,u32>(5)?,
                "chunk_size_bytes": r.get::<_,u64>(6)?, "ftt": r.get::<_,u32>(7)?,
                "local_raid": r.get::<_,String>(8)?,
            })),
        ).map_err(|e|e.to_string())?;
        let mut stmt = tx
            .prepare(
                "SELECT fc.chunk_index, fc.sha256, b.path, fc.dedup_sha256 FROM file_chunks fc
             JOIN chunk_replicas cr ON cr.chunk_id=fc.id JOIN backends b ON b.id=cr.backend_id
             WHERE fc.file_id=?1 AND cr.node_id=?2 AND cr.state='synced' AND b.status<>'offline'
               AND (?4 IS NULL OR fc.chunk_index=?4)
               AND NOT EXISTS (SELECT 1 FROM chunk_replicas remote WHERE remote.chunk_id=fc.id
                               AND remote.node_id=?3 AND remote.state='synced')
             ORDER BY fc.chunk_index",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(
                rusqlite::params![file_id, state.node_id, peer, only_chunk],
                |r| {
                    Ok((
                        r.get::<_, u32>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        // An unavailable local backend must not turn a written range into a
        // zero range on the target. Announce every pending hash even when
        // this pass only transfers one chunk or has no readable copy.
        let mut pending = Vec::new();
        if allocation.is_some() {
            let mut written = tx.prepare(
                "SELECT fc.chunk_index,fc.sha256 FROM file_chunks fc
                 WHERE fc.file_id=?1 AND fc.sha256<>'' AND NOT EXISTS (
                     SELECT 1 FROM chunk_replicas r WHERE r.chunk_id=fc.id AND r.node_id=?2 AND r.state='synced')
                 ORDER BY fc.chunk_index",
            ).map_err(|e|e.to_string())?;
            pending = written
                .query_map(rusqlite::params![file_id, peer], |r| {
                    Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())?;
        }
        (
            meta,
            rows,
            pending,
            crate::db::content_tag(&tx, file_id).map_err(|e| e.to_string())?,
            allocation,
        )
    };
    // Describe the pending bytes before publishing the version. An interrupted
    // transfer must not expose old bytes or make a written chunk look sparse.
    for (idx, sha, _, _) in &chunks {
        if sha.is_empty() {
            return Err(format!("missing checksum for chunk {idx}"));
        }
        if allocation.is_none() && pending.last().map(|(i, _)| i) != Some(idx) {
            pending.push((*idx, sha.clone()));
        }
    }
    if let Some(id) = &allocation {
        meta["thin_instance"] = serde_json::json!(id);
    }
    meta["pending_chunks"] = serde_json::json!(pending);
    let volume = meta["volume_id"].as_str().unwrap();
    let path = meta["rel_path"].as_str().unwrap();
    let version = meta["version"].as_i64().unwrap();
    client
        .push_file_meta(address, &state.node_id, &meta)
        .await?;
    let mut completed = None;
    let mut count = 0;
    for (idx, sha, backend, dedup) in chunks {
        if completed == Some(idx) {
            continue;
        }
        if !can_replicate(state) {
            return Err("quorum lost".into());
        }
        member.check(&state.db.read(), &state.node_id)?;
        let src = match dedup {
            Some(hash) => chunk::dedup_chunk_path(&backend, volume, &hash),
            None => chunk::chunk_path(&backend, volume, file_id, idx),
        };
        let Ok(data) = std::fs::read(&src) else {
            continue;
        };
        if sha.is_empty() || format!("{:x}", Sha256::digest(&data)) != sha {
            tracing::warn!("Skipping unverifiable replica {}", src.display());
            continue;
        }
        client
            .push_chunk_versioned(
                address,
                volume,
                file_id,
                idx,
                data,
                path,
                &state.node_id,
                (version, &sha),
            )
            .await?;
        let db = state.db.write();
        member.check(&db, &state.node_id)?;
        if !can_replicate(state)
            || crate::db::content_tag(&db, file_id).map_err(|e| e.to_string())? != tag
            || !record_ack(&db, file_id, idx, version, &sha, peer)
        {
            return Err("generation changed or acknowledgement failed".into());
        }
        completed = Some(idx);
        count += 1;
    }
    if let Some(instance) = allocation {
        if count != pending.len() {
            return Ok(count); // Pending bytes are not a complete delivery.
        }
        let db = state.db.write();
        if !can_replicate(state) {
            return Err("quorum lost".into());
        }
        // An in-flight reply may belong to a deleted disk at the same path.
        db.execute(
            "INSERT OR IGNORE INTO thin_delivered_v1(file_id,peer)
             SELECT a.file_id,?2 FROM thin_allocations_v1 a JOIN file_map f ON f.id=a.file_id
             WHERE a.file_id=?1 AND a.origin=1 AND a.allocation_id=?3 AND f.content_tag=?4",
            rusqlite::params![file_id, peer, instance, tag],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(count)
}

/// Clean up old write_log entries periodically.
/// Only deletes entries where ALL chunks of the file have been replicated to at least
/// one other node (i.e., not just time-based deletion).
pub fn spawn_log_cleanup(state: Arc<CoreSanState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(tokio::time::Duration::from_secs(300));
        loop {
            tick.tick().await;
            let db = state.db.write();

            // Delete write_log entries older than 1 hour ONLY IF the file's chunks
            // have at least one synced replica on another node.
            // This prevents deleting logs for files that never got replicated.
            let deleted = db
                .execute(
                    "DELETE FROM write_log WHERE written_at < datetime('now', '-1 hour')
                 AND file_id IN (
                    SELECT fm.id FROM file_map fm
                    WHERE NOT EXISTS (
                        SELECT 1 FROM file_chunks fc
                        JOIN volumes v ON v.id = fm.volume_id
                        WHERE fc.file_id = fm.id AND v.ftt > 0
                          AND (SELECT COUNT(DISTINCT cr.node_id) FROM chunk_replicas cr
                               WHERE cr.chunk_id = fc.id AND cr.state = 'synced') < 2
                    )
                 )",
                    [],
                )
                .unwrap_or(0);

            // Also clean up very old entries (>24h) unconditionally as a safety net
            // to prevent unbounded growth if replication is permanently stuck
            let forced = db
                .execute(
                    "DELETE FROM write_log WHERE written_at < datetime('now', '-24 hours')",
                    [],
                )
                .unwrap_or(0);

            if deleted > 0 || forced > 0 {
                tracing::debug!(
                    "Write log cleanup: {} replicated, {} forced-expired",
                    deleted,
                    forced
                );
            }
        }
    });
}

/// An older in-flight push must never clear a newer write's stale marker.
pub(super) fn record_ack(
    db: &rusqlite::Connection,
    file_id: i64,
    idx: u32,
    version: i64,
    sha: &str,
    peer: &str,
) -> bool {
    match db.execute(
        "INSERT OR REPLACE INTO chunk_replicas(chunk_id,backend_id,node_id,state,synced_at)
         SELECT fc.id,'',?1,'synced',?2 FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id
         WHERE f.id=?3 AND fc.chunk_index=?4 AND f.version=?5 AND fc.sha256=?6",
        rusqlite::params![
            peer,
            chrono::Utc::now().to_rfc3339(),
            file_id,
            idx,
            version,
            sha
        ],
    ) {
        Ok(n) => n == 1,
        Err(e) => {
            tracing::error!("Failed to record chunk acknowledgement: {e}");
            false
        }
    }
}
