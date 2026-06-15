//! Integrity engine — periodic checksum verification of chunk replicas.
//!
//! Verifies every chunk on every local backend by reading it and comparing SHA-256.
//! Corrupt chunks are marked as 'error' and the repair engine fixes them.

use std::sync::Arc;
use sha2::{Sha256, Digest};
use tokio::time::{interval, Duration};
use crate::state::CoreSanState;
use crate::storage::chunk;

/// Spawn the integrity engine as a background task.
pub fn spawn(state: Arc<CoreSanState>) {
    if !state.config.integrity.enabled {
        tracing::info!("Integrity engine disabled");
        return;
    }

    let check_interval = state.config.integrity.interval_secs;
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(check_interval));
        loop {
            tick.tick().await;
            run_integrity_check(&state).await;
        }
    });
}

/// Run one full integrity check cycle — verifies all local chunk replicas.
async fn run_integrity_check(state: &CoreSanState) {
    // Get all local synced chunk replicas with expected checksums
    let chunks: Vec<(i64, i64, String, String, u32, String, String, Option<String>)> = {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT fc.id, fc.file_id, fc.sha256, fc.crc32, fc.chunk_index, cr.backend_id, b.path, fc.dedup_sha256
             FROM chunk_replicas cr
             JOIN file_chunks fc ON fc.id = cr.chunk_id
             JOIN backends b ON b.id = cr.backend_id
             JOIN file_map fm ON fm.id = fc.file_id
             WHERE cr.node_id = ?1 AND cr.state = 'synced' AND (fc.sha256 != '' OR fc.crc32 != '')"
        ).unwrap();
        stmt.query_map(
            rusqlite::params![&state.node_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?)),
        ).unwrap().filter_map(|r| r.ok()).collect()
    };

    if chunks.is_empty() {
        return;
    }

    tracing::info!("Integrity check: verifying {} local chunk replicas", chunks.len());

    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut skipped = 0u64;

    for (chunk_id, file_id, expected_sha256, expected_crc32, chunk_index, backend_id, backend_path, dedup_sha256) in chunks {
        // Get volume_id for chunk path
        let volume_id: String = {
            let db = state.db.read();
            db.query_row(
                "SELECT volume_id FROM file_map WHERE id = ?1",
                rusqlite::params![file_id], |row| row.get(0),
            ).unwrap_or_default()
        };

        let path = if let Some(ref dsha) = dedup_sha256 {
            chunk::dedup_chunk_path(&backend_path, &volume_id, dsha)
        } else {
            chunk::chunk_path(&backend_path, &volume_id, file_id, chunk_index)
        };

        let data = match tokio::fs::read(&path).await {
            Ok(d) => d,
            Err(e) => {
                // A read FAILURE is not proof of corruption. Transient errors (EIO from a
                // flaky disk, EMFILE, a momentarily-unmounted backend) must NEVER mark the
                // replica 'error' — doing so can permanently degrade, and with FTT=0
                // destroy, the only good copy of a chunk. Genuinely missing chunks are
                // recovered by the repair engine's under-replication path; here we just
                // skip and retry on the next cycle.
                tracing::warn!("Integrity: chunk {} unreadable on backend {} (transient?): {} — skipping (not degrading)",
                    chunk_id, backend_id, e);
                skipped += 1;
                continue;
            }
        };

        // Verify against whichever checksum is stored (crc32 preferred, sha256 fallback).
        let (expected_sha256, actual_sha256) = if !expected_crc32.is_empty() {
            (expected_crc32.clone(), chunk::chunk_checksum(&data))
        } else {
            (expected_sha256.clone(), format!("{:x}", Sha256::digest(&data)))
        };

        if actual_sha256 == expected_sha256 {
            passed += 1;
        } else {
            // CONFIRMED corruption: the chunk was read but its hash differs. Only degrade
            // this replica if another synced copy still exists — never strand the LAST
            // good copy with no recovery path (and guard against the known false-positive
            // where a concurrent un-dedup changed the content between query and verify).
            failed += 1;
            let synced_copies: i64 = {
                let db = state.db.read();
                db.query_row(
                    "SELECT COUNT(*) FROM chunk_replicas WHERE chunk_id = ?1 AND state = 'synced'",
                    rusqlite::params![chunk_id], |row| row.get(0),
                ).unwrap_or(0)
            };
            if synced_copies > 1 {
                mark_chunk_error(state, chunk_id, &backend_id, &expected_sha256, &actual_sha256);
                tracing::warn!("Integrity FAIL: chunk {} corrupt on backend {} (expected={}, actual={}) — marked error ({} other synced copies remain)",
                    chunk_id, backend_id,
                    &expected_sha256[..8.min(expected_sha256.len())],
                    &actual_sha256[..8.min(actual_sha256.len())],
                    synced_copies - 1);
            } else {
                tracing::error!("Integrity CRITICAL: chunk {} corrupt on backend {} but it is the LAST synced copy — NOT degrading (would lose the chunk); peer/manual recovery required",
                    chunk_id, backend_id);
            }

            // Record the verification result.
            let db = state.db.write();
            db.execute(
                "INSERT INTO integrity_log (file_id, backend_id, expected_sha256, actual_sha256, passed)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![file_id, &backend_id, &expected_sha256, &actual_sha256],
            ).ok();
            continue;
        }

        // Log a passing result.
        {
            let db = state.db.write();
            db.execute(
                "INSERT INTO integrity_log (file_id, backend_id, expected_sha256, actual_sha256, passed)
                 VALUES (?1, ?2, ?3, ?4, 1)",
                rusqlite::params![file_id, &backend_id, &expected_sha256, &actual_sha256],
            ).ok();
        }
    }

    tracing::info!("Integrity check complete: {} passed, {} failed, {} skipped (unreadable/transient)", passed, failed, skipped);
}

fn mark_chunk_error(state: &CoreSanState, chunk_id: i64, backend_id: &str, _expected: &str, _actual: &str) {
    let db = state.db.write();
    db.execute(
        "UPDATE chunk_replicas SET state = 'error'
         WHERE chunk_id = ?1 AND backend_id = ?2",
        rusqlite::params![chunk_id, backend_id],
    ).ok();
}
