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

// The shared secret authenticates the group. It cannot grant membership
// to a removed node. Check the persisted roster under the publication lock.
fn sender<'a>(
    db: &rusqlite::Connection,
    state: &CoreSanState,
    headers: &'a HeaderMap,
    allow_creation: bool,
) -> Result<&'a str, (StatusCode, String)> {
    let secret = &state.config.peer.secret;
    if !secret.is_empty()
        && headers
            .get(crate::auth::PEER_SECRET_HEADER)
            .map(|h| h.as_bytes())
            != Some(secret.as_bytes())
    {
        return Err((StatusCode::UNAUTHORIZED, "invalid peer secret".into()));
    }
    let mut ids = headers.get_all("X-CoreSAN-Sender-Node").iter();
    let Some(id) = ids.next() else {
        return if allow_creation {
            Ok("")
        } else {
            Err((StatusCode::FORBIDDEN, "sender required".into()))
        };
    };
    let node = id.to_str().unwrap_or("");
    if ids.next().is_some()
        || crate::engine::verified::Member::load(db, &state.node_id, node).is_err()
    {
        return Err((StatusCode::FORBIDDEN, "unknown or unavailable peer".into()));
    }
    Ok(node)
}

// Both callers hold the local DB writer lock through publication.
// File versions alone cannot distinguish a delayed request after a UDS fence.
fn check_uds_writer(
    db: &rusqlite::Connection,
    state: &CoreSanState,
    file: i64,
) -> Result<(), (StatusCode, String)> {
    if state.disk_writers.contains_key(&file) {
        return Err((StatusCode::CONFLICT, "disk open for local writes".into()));
    }
    let fenced: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM uds_fences_v1 WHERE file_id=?1)",
        [file],
        |row| row.get(0),
    ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if fenced {
        return Err((StatusCode::CONFLICT, "local UDS writer revoked".into()));
    }
    Ok(())
}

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
    let sender_node_id = sender(&db, &state, &headers, false)?;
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
    check_uds_writer(&db, &state, file_id)?;
    if body.is_empty()
        || body.len() as u64 > vol_chunk_size
        || (chunk_index as u64)
            .checked_mul(vol_chunk_size)
            .is_none_or(|n| n > i64::MAX as u64)
    {
        return Err((StatusCode::BAD_REQUEST, "invalid chunk range".into()));
    }
    let logical_len = {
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
                "SELECT c.sha256,CASE WHEN a.file_id IS NOT NULL THEN c.size_bytes END
                 FROM file_chunks c LEFT JOIN thin_allocations_v1 a ON a.file_id=c.file_id
                 WHERE c.file_id=?1 AND c.chunk_index=?2 AND c.sha256<>''",
                rusqlite::params![file_id, chunk_index],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<u64>>(1)?)),
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let Some((hash, tail)) = expected else {
            return Err((StatusCode::CONFLICT, "unannounced chunk".into()));
        };
        let len = tail.unwrap_or(body.len() as u64);
        if hash != actual_sha256 || len > body.len() as u64 {
            return Err((
                StatusCode::CONFLICT,
                "chunk differs from announced checksum".into(),
            ));
        }
        len
    };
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
            logical_len,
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
        if let Ok(chunk_id) = ChunkService::get_chunk_id(&db, file_id, chunk_index) {
            log_err!(
                ChunkService::track_remote_replica(&db, chunk_id, sender_node_id),
                "write_chunk: track sender replica"
            );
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
        headers.insert(
            "X-CoreSAN-Sender-Node",
            state.node_id.parse().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid node id".to_string(),
                )
            })?,
        );
        headers.insert("X-CoreSAN-File-Version", sample.generation.version.into());
        return Ok((headers, data));
    }
    Err(missing())
}

/// POST /api/file-meta/sync — receive file metadata from a peer.
pub async fn sync_file_meta(
    headers: HeaderMap,
    State(state): State<Arc<CoreSanState>>,
    Json(meta): Json<serde_json::Value>,
) -> Result<HeaderMap, (StatusCode, String)> {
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
    // The lab and management plane provision a new empty volume entry
    // without a peer ID. Never permit this exception for an existing file.
    let creating_empty = version == 0 && size_bytes == 0 && chunk_count == 0
        && sha256.is_empty() && pending.is_empty()
        && db.query_row("SELECT NOT EXISTS(SELECT 1 FROM file_map WHERE (volume_id=?1 AND rel_path=?2) OR id=?3)",
            rusqlite::params![volume_id,rel_path,chunk::deterministic_file_id(volume_id,rel_path)],
            |r|r.get::<_,bool>(0)).map_err(|e|(StatusCode::INTERNAL_SERVER_ERROR,e.to_string()))?;
    sender(&db, &state, &headers, creating_empty)?;

    let file_id = chunk::deterministic_file_id(volume_id, rel_path);
    check_uds_writer(&db, &state, file_id)?;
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
    let allocation = meta
        .get("thin_instance")
        .map(|value| {
            value
                .as_str()
                .filter(|s| {
                    uuid::Uuid::parse_str(s).is_ok_and(|id| !id.is_nil() && id.to_string() == *s)
                })
                .ok_or((StatusCode::BAD_REQUEST, "invalid thin instance".into()))
        })
        .transpose()?;
    let existing = db
        .query_row(
            "SELECT a.allocation_id,f.version,f.size_bytes,f.chunk_count FROM file_map f
         LEFT JOIN thin_allocations_v1 a ON a.file_id=f.id WHERE f.id=?1",
            [file_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, u64>(2)?,
                    r.get::<_, u32>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Some((id, old_version, old_size, old_count)) = existing {
        if id.as_deref() != allocation
            || (allocation.is_some()
                && version == old_version
                && (old_size, old_count) != (size_bytes, chunk_count))
        {
            return Err((StatusCode::CONFLICT, "disk allocation changed".into()));
        }
    }
    let mut reply = HeaderMap::new();
    if let Some(id) = allocation {
        if meta["file_id"].as_i64() != Some(file_id)
            || version <= 0
            || size_bytes == 0
            || chunk_size_bytes == 0
            || size_bytes.div_ceil(chunk_size_bytes) != u64::from(chunk_count)
        {
            return Err((StatusCode::CONFLICT, "invalid thin disk layout".into()));
        }
        reply.insert("X-CoreSAN-Thin-Instance", id.parse().unwrap());
    }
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
        return Ok(reply);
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
        allocation,
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

    tracing::info!(
        "Synced file metadata: {}/{} v{} ({} chunks)",
        volume_id,
        rel_path,
        version,
        chunk_count
    );
    Ok(reply)
}
