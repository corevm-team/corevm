//! Dedup engine — periodic post-process deduplication of chunk data.
//!
//! Scans dedup-enabled volumes for chunks with duplicate SHA256 hashes,
//! consolidates them into a content-addressed store (.dedup/<sha256>),
//! and removes the original positional chunk files.

use super::verified::{recount, Generation};
use crate::state::CoreSanState;
use crate::storage::chunk;
use std::sync::Arc;
use tokio::time::{interval, Duration};

/// Spawn the dedup engine as a background task.
pub fn spawn(state: Arc<CoreSanState>) {
    if !state.config.dedup.enabled {
        tracing::info!("Dedup engine disabled");
        return;
    }

    let check_interval = state.config.dedup.interval_secs;
    tokio::spawn(async move {
        // Short initial delay to let volumes and backends finish loading
        tokio::time::sleep(Duration::from_secs(10)).await;
        run_dedup_cycle(&state).await;

        let mut tick = interval(Duration::from_secs(check_interval));
        loop {
            tick.tick().await;
            run_dedup_cycle(&state).await;
        }
    });
}

/// Run one dedup cycle across all dedup-enabled volumes.
async fn run_dedup_cycle(state: &CoreSanState) {
    let volumes: Vec<(String, String)> = {
        let db = state.db.read();
        let mut stmt = db
            .prepare("SELECT id, name FROM volumes WHERE dedup = 1 AND status = 'online'")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    };

    if volumes.is_empty() {
        return;
    }

    tracing::info!("Dedup: scanning {} volume(s)", volumes.len());

    for (volume_id, volume_name) in &volumes {
        dedup_volume(state, volume_id, volume_name).await;
    }
}

/// Deduplicate a single volume: find duplicate SHA256 hashes and consolidate.
async fn dedup_volume(state: &CoreSanState, volume_id: &str, volume_name: &str) {
    // Find duplicate SHA256 hashes among non-deduplicated chunks.
    // Skip files with active write leases to avoid conflicts.
    let duplicates: Vec<(String, i64)> = {
        let db = state.db.read();
        let mut stmt = db
            .prepare(
                "SELECT fc.sha256, COUNT(*) as cnt
             FROM file_chunks fc
             JOIN file_map fm ON fm.id = fc.file_id
             WHERE fm.volume_id = ?1
               AND fc.dedup_sha256 IS NULL
               AND fc.sha256 != '' AND fm.write_owner=''
               AND fm.updated_at < datetime('now', '-60 seconds')
             GROUP BY fc.sha256
             HAVING cnt > 1
             LIMIT 100",
            )
            .unwrap();
        stmt.query_map(rusqlite::params![volume_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
        .filter_map(|r| r.ok())
        .collect()
    };

    if duplicates.is_empty() {
        cleanup_orphaned(state, volume_id);
        return;
    }

    tracing::info!(
        "Dedup: volume '{}' has {} duplicate SHA256 groups to process",
        volume_name,
        duplicates.len()
    );

    let mut consolidated = 0u64;
    let mut saved_bytes = 0u64;

    for (sha256, _dup_count) in &duplicates {
        match consolidate_sha256(state, volume_id, sha256).await {
            Ok(saved) => {
                consolidated += 1;
                saved_bytes += saved;
            }
            Err(e) => {
                tracing::warn!(
                    "Dedup: failed to consolidate sha256={} in volume {}: {}",
                    sha256,
                    volume_name,
                    e
                );
            }
        }
    }

    // Cleanup: remove dedup_store entries with ref_count = 0
    cleanup_orphaned(state, volume_id);

    if consolidated > 0 {
        tracing::info!(
            "Dedup: volume '{}' consolidated {} groups, saved {} bytes",
            volume_name,
            consolidated,
            saved_bytes
        );
    }
}

#[derive(PartialEq)]
struct Candidate {
    generation: Generation,
    backend: String,
    root: String,
}

fn candidates(
    db: &rusqlite::Connection,
    node: &str,
    volume: &str,
    sha: &str,
) -> Result<Vec<Candidate>, String> {
    let mut stmt=db.prepare(
        "SELECT fc.id,b.id,b.path FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id
         JOIN chunk_replicas cr ON cr.chunk_id=fc.id JOIN backends b ON b.id=cr.backend_id
         WHERE f.volume_id=?1 AND fc.sha256=?2 AND fc.dedup_sha256 IS NULL AND f.write_owner=''
         AND f.updated_at<datetime('now','-60 seconds') AND cr.node_id=?3 AND b.node_id=?3
         AND cr.state='synced' AND b.status='online'
         AND NOT EXISTS (SELECT 1 FROM chunk_replicas r LEFT JOIN backends other ON other.id=r.backend_id
             WHERE r.chunk_id=fc.id AND r.node_id=?3 AND (r.state<>'synced' OR other.status IS NOT 'online'))
         ORDER BY fc.id,b.id"
    ).map_err(|e|e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![volume, sha, node], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|e| e.to_string())?;
    rows.map(|row| {
        let (id, backend, root) = row.map_err(|e| e.to_string())?;
        Ok(Candidate {
            generation: Generation::load(db, id)?,
            backend,
            root,
        })
    })
    .collect()
}

/// Only publish a group if every generation and placement still matches the
/// snapshot taken before reading. Hold the writer lock through positional cleanup.
pub(super) async fn consolidate_sha256(
    state: &CoreSanState,
    volume: &str,
    sha: &str,
) -> Result<u64, String> {
    let group = candidates(&state.db.read(), &state.node_id, volume, sha)?;
    let Some(first) = group.first() else {
        return Ok(0);
    };
    if group.last().unwrap().generation.id == first.generation.id {
        return Ok(0);
    }
    let bytes = tokio::fs::read(first.generation.path(&first.root)?)
        .await
        .map_err(|e| e.to_string())?;
    first.generation.verify(&bytes)?;
    let db = state.db.write();
    if candidates(&db, &state.node_id, volume, sha)? != group {
        return Err("dedup generation or placement changed".into());
    }
    let mut backends = std::collections::BTreeMap::new();
    for c in &group {
        if !c.generation.matches(bytes.len(), sha) {
            return Err("invalid duplicate size".into());
        }
        backends.insert(&c.backend, &c.root);
    }
    let mut allocated = 0;
    for root in backends.values() {
        let path = chunk::dedup_chunk_path(root, volume, sha);
        if !path.exists() {
            allocated += bytes.len() as u64;
        }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        // Never trust a pre-existing content-addressed file merely by name.
        chunk::atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
        first
            .generation
            .verify(&std::fs::read(path).map_err(|e| e.to_string())?)?;
    }
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut previous = None;
    for c in &group {
        if previous == Some(c.generation.id) {
            continue;
        }
        let n=tx.execute("UPDATE file_chunks SET dedup_sha256=?1 WHERE id=?2 AND sha256=?1 AND dedup_sha256 IS NULL",
            rusqlite::params![sha,c.generation.id]).map_err(|e|e.to_string())?;
        if n != 1 {
            return Err("dedup pointer update failed".into());
        }
        previous = Some(c.generation.id);
    }
    for backend in backends.keys() {
        recount(&tx, volume, sha, backend, &state.node_id, bytes.len())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    let mut removed = 0u64;
    for c in &group {
        if std::fs::remove_file(c.generation.path(&c.root)?).is_ok() {
            removed += bytes.len() as u64;
        }
    }
    Ok(removed.saturating_sub(allocated))
}

pub(super) fn cleanup_orphaned(state: &CoreSanState, volume: &str) {
    let db = state.db.write();
    let result = (|| -> rusqlite::Result<()> {
        let mut stmt = db.prepare(
            "SELECT d.sha256,b.id,b.path FROM dedup_store d JOIN backends b ON b.id=d.backend_id
             WHERE d.volume_id=?1 AND b.node_id=?2 AND b.status='online'
             AND NOT EXISTS(SELECT 1 FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id
                 JOIN chunk_replicas cr ON cr.chunk_id=fc.id WHERE f.volume_id=d.volume_id
                 AND fc.dedup_sha256=d.sha256 AND cr.backend_id=b.id AND cr.node_id=b.node_id)",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![volume, state.node_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (sha, backend, root) in rows {
            if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if let Err(e) = std::fs::remove_file(chunk::dedup_chunk_path(&root, volume, &sha)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    continue;
                }
            }
            db.execute(
                "DELETE FROM dedup_store WHERE volume_id=?1 AND backend_id=?2 AND sha256=?3",
                rusqlite::params![volume, backend, sha],
            )?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        tracing::warn!("Dedup cleanup: {e}");
    }
}
