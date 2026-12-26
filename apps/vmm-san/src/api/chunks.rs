//! Chunk-level API endpoints — receive/serve individual chunks from peers.
//!
//! Safety guarantees:
//! - Atomic write (tmp + fsync + rename) prevents partial chunks on disk
//! - SHA256 verification on write (sender provides expected hash via header)
//! - Read-back verification after write confirms disk integrity
//! - DB updates via ChunkService with proper error handling
//! - No re-replication (peer requests are not forwarded)

use crate::services::chunk::ChunkService;
use crate::services::file::FileService;
use crate::state::CoreSanState;
use crate::storage::chunk;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use sha2::{Digest, Sha256};
use std::sync::Arc;

const EXPECTED_SHA256_HEADER: &str = "X-CoreSAN-Chunk-SHA256";

/// PUT /api/chunks/{volume_id}/{file_id}/{chunk_index} — receive a chunk from a peer.
pub async fn write_chunk(
    headers: HeaderMap,
    State(state): State<Arc<CoreSanState>>,
    Path((volume_id, sender_file_id, chunk_index)): Path<(String, i64, u32)>,
    body: axum::body::Bytes,
) -> Result<StatusCode, (StatusCode, String)> {
    use rusqlite::OptionalExtension;
    let actual_sha256 = format!("{:x}", Sha256::digest(&body));
    if let Some(expected) = headers.get(EXPECTED_SHA256_HEADER) {
        if expected.as_bytes() != actual_sha256.as_bytes() {
            return Err((StatusCode::CONFLICT, "chunk SHA256 mismatch".into()));
        }
    }

    // Resolve legacy path-based IDs only within this volume. Keep the writer
    // lock through placement, publication and registration.
    let db = state.db.write();
    let rel_path = headers
        .get("X-CoreSAN-Rel-Path")
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid file path".into()))?;
    let (file_id, current, local_raid, vol_chunk_size) = db
        .query_row(
            "SELECT f.id, f.version, v.local_raid, v.chunk_size_bytes
         FROM file_map f JOIN volumes v ON f.volume_id=v.id
         WHERE v.id=?1 AND ((?2 IS NULL AND f.id=?3) OR f.rel_path=?2)",
            rusqlite::params![volume_id, rel_path, sender_file_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, u64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "unknown file or volume".into()))?;
    if state.disk_writers.contains_key(&file_id) {
        return Err((StatusCode::CONFLICT, "disk open for local writes".into()));
    }
    if body.is_empty()
        || body.len() as u64 > vol_chunk_size
        || (chunk_index as u64)
            .checked_mul(vol_chunk_size)
            .is_none_or(|n| n > i64::MAX as u64)
    {
        return Err((StatusCode::BAD_REQUEST, "invalid chunk range".into()));
    }
    {
        let raw = headers
            .get("X-CoreSAN-File-Version")
            .ok_or((StatusCode::CONFLICT, "missing file generation".into()))?;
        let version = raw
            .to_str()
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or((StatusCode::BAD_REQUEST, "invalid version".into()))?;
        if current != version || file_id != sender_file_id {
            return Err((
                StatusCode::CONFLICT,
                "file identity or version changed".into(),
            ));
        }
        let expected = db
            .query_row(
                "SELECT sha256 FROM file_chunks WHERE file_id=?1 AND chunk_index=?2 AND sha256<>''",
                rusqlite::params![file_id, chunk_index],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if expected.as_deref() != Some(actual_sha256.as_str()) {
            return Err((
                StatusCode::CONFLICT,
                "chunk differs from announced checksum".into(),
            ));
        }
    }
    let placements = chunk::place_chunk(&db, &volume_id, &state.node_id, chunk_index, &local_raid);
    if placements.is_empty() {
        return Err((StatusCode::NOT_FOUND, "No local backend available".into()));
    }

    // 3. Write to ALL placement backends (mirror writes to all, stripe to one)
    for (_, backend_path) in &placements {
        let path = chunk::chunk_path(backend_path, &volume_id, file_id, chunk_index);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir: {}", e)))?;
        }

        chunk::atomic_write(&path, &body)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")))?;

        // A successful first mirror says nothing about the remaining copies.
        let readback_sha = match std::fs::read(&path) {
            Ok(d) => format!("{:x}", Sha256::digest(&d)),
            Err(e) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("readback failed: {}", e),
                ));
            }
        };
        if readback_sha != actual_sha256 {
            tracing::error!(
                "write_chunk: readback SHA256 mismatch! {}/{}/idx{}",
                volume_id,
                file_id,
                chunk_index
            );
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Readback verification failed".into(),
            ));
        }
    }

    // 5. Update DB — register replica on each placement backend
    {
        ChunkService::receive_chunk(
            &db,
            file_id,
            chunk_index,
            body.len() as u64,
            vol_chunk_size,
            &actual_sha256,
            &placements,
            &state.node_id,
        )
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("chunk metadata: {e}"),
            )
        })?;

        // Also track the sender as having this chunk (so we know it's replicated)
        let sender_node_id = headers
            .get("X-CoreSAN-Sender-Node")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !sender_node_id.is_empty() && sender_node_id != state.node_id {
            if let Ok(chunk_id) = ChunkService::get_chunk_id(&db, file_id, chunk_index) {
                log_err!(
                    ChunkService::track_remote_replica(&db, chunk_id, sender_node_id),
                    "write_chunk: track sender replica"
                );
            }
        }
    }

    tracing::info!(
        "Received chunk {}/{}/idx{} ({} bytes, sha256={})",
        volume_id,
        file_id,
        chunk_index,
        body.len(),
        &actual_sha256[..8]
    );
    Ok(StatusCode::OK)
}

/// GET /api/chunks/{volume_id}/{file_id}/{chunk_index} — serve a chunk to a peer.
pub async fn read_chunk(
    State(state): State<Arc<CoreSanState>>,
    Path((volume_id, file_id, chunk_index)): Path<(String, i64, u32)>,
) -> Result<(HeaderMap, Vec<u8>), (StatusCode, String)> {
    use crate::engine::integrity::Sample;
    let missing = || {
        (
            StatusCode::NOT_FOUND,
            "no verified chunk available".to_string(),
        )
    };
    let (id, replicas) = {
        let db = state.db.read();
        let id = ChunkService::get_chunk_id(&db, file_id, chunk_index).map_err(|_| missing())?;
        (
            id,
            ChunkService::get_local_replicas(&db, file_id, chunk_index, &state.node_id),
        )
    };
    for (backend, _) in replicas {
        let snapshot = || Sample::load(&state.db.read(), &state.node_id, id, &backend);
        let Ok(sample) = snapshot() else { continue };
        if sample.generation.volume != volume_id {
            return Err(missing());
        }
        let (data, actual) = sample.read().await;
        let Some(data) = data else {
            sample
                .record(&state, &actual, false)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            continue;
        };
        if snapshot().as_ref() != Ok(&sample) {
            continue;
        }
        let mut headers = HeaderMap::new();
        headers.insert("X-CoreSAN-File-Version", sample.generation.version.into());
        return Ok((headers, data));
    }
    Err(missing())
}

/// POST /api/file-meta/sync — receive file metadata from a peer.
pub async fn sync_file_meta(
    State(state): State<Arc<CoreSanState>>,
    Json(meta): Json<serde_json::Value>,
) -> Result<StatusCode, (StatusCode, String)> {
    let volume_id = meta["volume_id"]
        .as_str()
        .ok_or((StatusCode::BAD_REQUEST, "missing volume_id".into()))?;
    let rel_path = meta["rel_path"]
        .as_str()
        .ok_or((StatusCode::BAD_REQUEST, "missing rel_path".into()))?;
    let size_bytes = meta["size_bytes"].as_u64().unwrap_or(0);
    let sha256 = meta["sha256"].as_str().unwrap_or("");
    let version = meta["version"].as_i64().unwrap_or(0);
    let chunk_count = u32::try_from(meta["chunk_count"].as_u64().unwrap_or(0))
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid chunk count".into()))?;
    let pending: Vec<(u32, String)> = match meta.get("pending_chunks") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| (StatusCode::BAD_REQUEST, "invalid pending chunks".into()))?,
        None => Vec::new(),
    };
    if pending.iter().any(|(idx, sha)| {
        *idx >= chunk_count || sha.len() != 64 || !sha.bytes().all(|c| c.is_ascii_hexdigit())
    }) {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid pending chunk identity".into(),
        ));
    }
    let chunk_size_bytes = meta["chunk_size_bytes"]
        .as_u64()
        .unwrap_or(chunk::DEFAULT_CHUNK_SIZE);

    let db = state.db.write();

    if state
        .disk_writers
        .contains_key(&chunk::deterministic_file_id(volume_id, rel_path))
    {
        return Err((StatusCode::CONFLICT, "disk open for local writes".into()));
    }
    let valid: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM volumes WHERE id=?1 AND chunk_size_bytes=?2)
         AND NOT EXISTS(SELECT 1 FROM file_map WHERE volume_id=?1 AND rel_path=?3 AND version>?4)",
            rusqlite::params![volume_id, chunk_size_bytes, rel_path, version],
            |r| r.get(0),
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !valid {
        return Err((
            StatusCode::CONFLICT,
            "incompatible volume or stale file metadata".into(),
        ));
    }

    // Metadata-only announcements can precede the pending list. Once sealed,
    // a same-version retry may only repeat the confirmed layout and hashes.
    use rusqlite::OptionalExtension;
    let sealed = db
        .query_row(
            "SELECT f.id,f.size_bytes,f.chunk_count FROM file_map f
         JOIN replication_receipts_v1 r ON r.file_id=f.id
         WHERE f.volume_id=?1 AND f.rel_path=?2 AND f.version=?3",
            rusqlite::params![volume_id, rel_path, version],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, u32>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Some((id, size, count)) = sealed {
        if (size, count) != (size_bytes, chunk_count) {
            return Err((StatusCode::CONFLICT, "confirmed disk layout differs".into()));
        }
        for (index, sha) in &pending {
            let matches: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM file_chunks WHERE file_id=?1 AND chunk_index=?2 AND sha256=?3)",
                rusqlite::params![id,index,sha], |row| row.get(0)
            ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR,e.to_string()))?;
            if !matches {
                return Err((StatusCode::CONFLICT, "confirmed chunk differs".into()));
            }
        }
        return Ok(StatusCode::OK);
    }

    FileService::sync_metadata(
        &db,
        volume_id,
        rel_path,
        size_bytes,
        sha256,
        version,
        chunk_count,
        chunk_size_bytes,
        &pending,
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

    tracing::info!(
        "Synced file metadata: {}/{} v{} ({} chunks)",
        volume_id,
        rel_path,
        version,
        chunk_count
    );
    Ok(StatusCode::OK)
}
