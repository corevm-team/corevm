//! Volume CRUD endpoints with per-volume resilience policy.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;
use crate::state::CoreSanState;
use crate::peer::client::PeerClient;

#[derive(Deserialize)]
pub struct CreateVolumeRequest {
    pub name: String,
    /// Maximum volume size in bytes (required).
    pub max_size_bytes: u64,
    #[serde(default = "default_ftt")]
    pub ftt: u32,
    #[serde(default = "default_local_raid")]
    pub local_raid: String,
    #[serde(default = "default_chunk_size")]
    pub chunk_size_bytes: u64,
    #[serde(default = "default_access_protocols")]
    pub access_protocols: Vec<String>,
    #[serde(default)]
    pub dedup: bool,
}

fn default_ftt() -> u32 { 1 }
fn default_local_raid() -> String { "stripe".into() }
fn default_chunk_size() -> u64 { crate::storage::chunk::DEFAULT_CHUNK_SIZE }
fn default_access_protocols() -> Vec<String> { vec!["fuse".into()] }

#[derive(Deserialize)]
pub struct UpdateVolumeRequest {
    pub ftt: Option<u32>,
    pub local_raid: Option<String>,
    pub access_protocols: Option<Vec<String>>,
    pub dedup: Option<bool>,
}

#[derive(Serialize)]
pub struct VolumeResponse {
    pub id: String,
    pub name: String,
    pub ftt: u32,
    pub local_raid: String,
    pub chunk_size_bytes: u64,
    pub max_size_bytes: u64,
    pub status: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub backend_count: u32,
    pub created_at: String,
    pub access_protocols: Vec<String>,
    pub dedup: bool,
    pub dedup_stats: Option<DedupStats>,
}

#[derive(Serialize)]
pub struct DedupStats {
    pub logical_bytes: u64,
    pub physical_bytes: u64,
    pub saved_bytes: u64,
    pub dedup_ratio: f64,
    pub dedup_chunk_count: u64,
    pub pending_chunk_count: u64,
}

fn query_dedup_stats(db: &rusqlite::Connection, volume_id: &str, dedup: bool) -> Option<DedupStats> {
    if !dedup {
        return None;
    }

    // A truncate can move EOF while shared objects are still stored at full
    // length. Count each visible reference once, independent of its replicas.
    let logical_bytes: u64 = db.query_row(
        "SELECT COALESCE(SUM(MIN(fc.size_bytes, fm.size_bytes - fc.offset_bytes)), 0)
         FROM file_chunks fc
         JOIN file_map fm ON fm.id = fc.file_id
         WHERE fm.volume_id = ?1 AND fc.dedup_sha256 IS NOT NULL
           AND fc.offset_bytes < fm.size_bytes",
        rusqlite::params![volume_id], |row| row.get(0),
    ).unwrap_or(0);

    // One stored object per (volume, backend, hash), even after a shrink.
    let physical_bytes: u64 = db.query_row(
        "SELECT COALESCE(SUM(size_bytes), 0) FROM dedup_store WHERE volume_id = ?1",
        rusqlite::params![volume_id], |row| row.get(0),
    ).unwrap_or(0);

    let dedup_chunk_count: u64 = db.query_row(
        "SELECT COUNT(*) FROM dedup_store WHERE volume_id = ?1",
        rusqlite::params![volume_id], |row| row.get(0),
    ).unwrap_or(0);

    let pending_chunk_count: u64 = db.query_row(
        "SELECT COUNT(*) FROM (
            SELECT fc.sha256 FROM file_chunks fc
            JOIN file_map fm ON fm.id = fc.file_id
            WHERE fm.volume_id = ?1 AND fc.dedup_sha256 IS NULL AND fc.sha256 != ''
            GROUP BY fc.sha256 HAVING COUNT(*) > 1
        )",
        rusqlite::params![volume_id], |row| row.get(0),
    ).unwrap_or(0);

    let saved_bytes = logical_bytes.saturating_sub(physical_bytes);
    let dedup_ratio = if physical_bytes > 0 {
        logical_bytes as f64 / physical_bytes as f64
    } else {
        1.0
    };

    Some(DedupStats {
        logical_bytes,
        physical_bytes,
        saved_bytes,
        dedup_ratio,
        dedup_chunk_count,
        pending_chunk_count,
    })
}

/// POST /api/volumes — create a new volume with resilience policy.
pub async fn create(
    State(state): State<Arc<CoreSanState>>,
    Json(body): Json<CreateVolumeRequest>,
) -> Result<(StatusCode, Json<VolumeResponse>), (StatusCode, String)> {
    // Validate access_protocols
    let valid_protocols = ["fuse", "s3", "iscsi"];
    for proto in &body.access_protocols {
        if !valid_protocols.contains(&proto.as_str()) {
            return Err((StatusCode::BAD_REQUEST,
                format!("Unknown access protocol '{}'. Valid: {:?}", proto, valid_protocols)));
        }
    }
    if body.access_protocols.is_empty() {
        return Err((StatusCode::BAD_REQUEST,
            "access_protocols must contain at least one protocol".into()));
    }

    // Validate FTT
    if body.ftt > 2 {
        return Err((StatusCode::BAD_REQUEST, "ftt must be 0, 1, or 2".into()));
    }
    if !["stripe", "mirror", "stripe_mirror"].contains(&body.local_raid.as_str()) {
        return Err((StatusCode::BAD_REQUEST,
            "local_raid must be 'stripe', 'mirror', or 'stripe_mirror'".into()));
    }

    // Validate claimed disks and RAID requirements
    {
        let db = state.db.read();
        let claimed_count: i64 = db.query_row(
            "SELECT COUNT(*) FROM backends WHERE node_id = ?1 AND status = 'online' AND claimed_disk_id != ''",
            rusqlite::params![&state.node_id], |row| row.get(0),
        ).unwrap_or(0);

        if claimed_count == 0 {
            return Err((StatusCode::BAD_REQUEST,
                "No disks claimed. Claim at least one disk before creating a volume.".into()));
        }

        // RAID-specific disk count requirements
        let min_disks: i64 = match body.local_raid.as_str() {
            "mirror" => 2,
            "stripe_mirror" => 4,
            _ => 1, // stripe needs at least 1
        };

        if claimed_count < min_disks {
            return Err((StatusCode::BAD_REQUEST,
                format!("{} RAID requires at least {} claimed disks, but only {} available.",
                    body.local_raid, min_disks, claimed_count)));
        }
    }

    // Validate volume size
    if body.max_size_bytes == 0 {
        return Err((StatusCode::BAD_REQUEST,
            "max_size_bytes is required and must be > 0".into()));
    }

    // Validate enough nodes for FTT
    let total_nodes = 1 + state.peers.iter()
        .filter(|p| p.status == crate::state::PeerStatus::Online)
        .count() as u32;
    let required = body.ftt + 1;

    if required > total_nodes {
        return Err((StatusCode::BAD_REQUEST,
            format!("FTT={} requires {} nodes, but only {} available. Add more peers first.",
                body.ftt, required, total_nodes)));
    }

    let id = Uuid::new_v4().to_string();
    let db = state.db.write();

    // Check available capacity on local claimed disks (RAID-corrected)
    let (usable_total, usable_free) = usable_capacity_for_raid(&db, &state.node_id, &body.local_raid);

    if usable_free < body.max_size_bytes {
        return Err((StatusCode::BAD_REQUEST,
            format!("Not enough storage. Volume needs {} but only {} usable ({} RAID, {} claimed disks).",
                format_size(body.max_size_bytes), format_size(usable_free),
                body.local_raid, format_size(usable_total))));
    }

    let protocols_json = serde_json::to_string(&body.access_protocols).unwrap_or_else(|_| "[\"fuse\"]".into());

    db.execute(
        "INSERT INTO volumes (id, name, ftt, chunk_size_bytes, local_raid, max_size_bytes, access_protocols, dedup, status)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'online')",
        rusqlite::params![&id, &body.name, body.ftt, body.chunk_size_bytes, &body.local_raid, body.max_size_bytes, &protocols_json, body.dedup as i32],
    ).map_err(|e| (StatusCode::CONFLICT, format!("Failed to create volume: {}", e)))?;

    // Create FUSE mount point for this volume (only if FUSE protocol enabled)
    if body.access_protocols.contains(&"fuse".into()) {
        let fuse_path = state.config.data.fuse_root.join(&body.name);
        if !fuse_path.exists() {
            std::fs::create_dir_all(&fuse_path).ok();
        }
    }

    // Backends are ONLY claimed disks (/vmm/san-disks/*).
    // The root filesystem must NEVER be used as a storage backend.

    tracing::info!("Created volume '{}' (id={}, ftt={}, local_raid={}, chunk={}MB, protocols={:?})",
        body.name, id, body.ftt, body.local_raid, body.chunk_size_bytes / (1024 * 1024), body.access_protocols);

    drop(db);

    // Mount FUSE for the new volume (only if FUSE protocol enabled)
    if body.access_protocols.contains(&"fuse".into()) {
        let fuse_path = state.config.data.fuse_root.join(&body.name);
        let rt = tokio::runtime::Handle::current();
        let state_clone = Arc::clone(&state);
        let vol_id = id.clone();
        let vol_name = body.name.clone();

        let allow_other = std::fs::read_to_string("/etc/fuse.conf")
            .map(|c| c.lines().any(|l| l.trim() == "user_allow_other" && !l.starts_with('#')))
            .unwrap_or(false) || unsafe { libc::getuid() } == 0;

        let mount_path = fuse_path.clone();
        std::thread::spawn(move || {
            let fs_name = format!("coresan:{}", vol_name);
            let mut options = vec![fuser::MountOption::FSName(fs_name)];
            if allow_other {
                options.push(fuser::MountOption::AllowOther);
                options.push(fuser::MountOption::AutoUnmount);
            }
            match fuser::mount2(
                crate::engine::fuse_mount::CoreSanFS::new(state_clone, vol_id, rt),
                &mount_path, &options,
            ) {
                Ok(_) => tracing::info!("FUSE unmounted: {}", mount_path.display()),
                Err(e) => tracing::error!("FUSE mount failed for {}: {}", mount_path.display(), e),
            }
        });
        tracing::info!("FUSE mounted: /vmm/san/{}", body.name);
    }

    // Start disk server for this volume (direct VM I/O via UDS)
    crate::engine::disk_server::spawn_volume_listener(
        Arc::clone(&state), id.clone(), body.name.clone(),
    );

    // Sync volume to all peers so they mount it too
    let vol_json = serde_json::json!({
        "id": &id, "name": &body.name, "ftt": body.ftt,
        "chunk_size_bytes": body.chunk_size_bytes, "local_raid": &body.local_raid,
        "max_size_bytes": body.max_size_bytes,
        "access_protocols": &body.access_protocols,
        "dedup": body.dedup,
    });
    let peers: Vec<String> = state.peers.iter()
        .filter(|p| p.status == crate::state::PeerStatus::Online)
        .map(|p| p.address.clone())
        .collect();

    let secret = state.config.peer.secret.clone();
    tokio::spawn(async move {
        let client = crate::peer::client::PeerClient::new(&secret);
        for addr in peers {
            if let Err(e) = client.sync_volume(&addr, &vol_json).await {
                tracing::warn!("Failed to sync volume to {}: {}", addr, e);
            }
        }
    });

    // Start object server listener for this volume if S3 protocol enabled
    if body.access_protocols.contains(&"s3".into()) {
        crate::engine::object_server::spawn_volume_listener(
            Arc::clone(&state), id.clone(), body.name.clone(),
        );
    }

    Ok((StatusCode::CREATED, Json(VolumeResponse {
        id,
        name: body.name.clone(),
        ftt: body.ftt,
        local_raid: body.local_raid,
        chunk_size_bytes: body.chunk_size_bytes,
        max_size_bytes: body.max_size_bytes,
        status: "online".into(),
        total_bytes: 0,
        free_bytes: 0,
        backend_count: 0,
        created_at: chrono::Utc::now().to_rfc3339(),
        access_protocols: body.access_protocols,
        dedup: body.dedup,
        dedup_stats: None,
    })))
}

/// GET /api/volumes — list all volumes with capacity stats.
pub async fn list(
    State(state): State<Arc<CoreSanState>>,
) -> Result<Json<Vec<VolumeResponse>>, StatusCode> {
    list_with_capacity(&state.db.read())
}

fn list_with_capacity(db: &rusqlite::Connection) -> Result<Json<Vec<VolumeResponse>>, StatusCode> {
    let db_error = |_| StatusCode::INTERNAL_SERVER_ERROR;

    let backends = capacity_backends(db).map_err(db_error)?;
    let backend_count = backends.len() as u32;

    let mut stmt = db.prepare(
        "SELECT id, name, ftt, local_raid, chunk_size_bytes, status, created_at, max_size_bytes, access_protocols, dedup
         FROM volumes ORDER BY name"
    ).map_err(db_error)?;

    let volumes = stmt.query_map([], |row| {
        let vol_id: String = row.get(0)?;
        let local_raid: String = row.get(3)?;
        // Calculate RAID-corrected capacity from claimed disks only
        let (total_bytes, free_bytes) = compute_raid_capacity(&backends, &local_raid);
        let protocols_json: String = row.get::<_, String>(8).unwrap_or_else(|_| "[\"fuse\"]".into());
        let access_protocols: Vec<String> = serde_json::from_str(&protocols_json).unwrap_or_else(|_| vec!["fuse".into()]);
        let dedup = row.get::<_, i32>(9).unwrap_or(0) != 0;
        let dedup_stats = query_dedup_stats(db, &vol_id, dedup);
        Ok(VolumeResponse {
            id: vol_id,
            name: row.get(1)?,
            ftt: row.get(2)?,
            local_raid,
            chunk_size_bytes: row.get(4)?,
            status: row.get(5)?,
            created_at: row.get(6)?,
            max_size_bytes: row.get(7)?,
            total_bytes,
            free_bytes,
            backend_count,
            access_protocols,
            dedup,
            dedup_stats,
        })
    }).map_err(db_error)?
      .collect::<rusqlite::Result<Vec<_>>>()
      .map_err(db_error)?;

    Ok(Json(volumes))
}

/// GET /api/volumes/{id} — volume detail.
pub async fn get(
    State(state): State<Arc<CoreSanState>>,
    Path(id): Path<String>,
) -> Result<Json<VolumeResponse>, StatusCode> {
    let db = state.db.read();

    let backends = capacity_backends(&db).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let backend_count = backends.len() as u32;

    let vol = db.query_row(
        "SELECT id, name, ftt, local_raid, chunk_size_bytes, status, created_at, max_size_bytes, access_protocols, dedup
         FROM volumes WHERE id = ?1",
        rusqlite::params![&id],
        |row| {
            let vol_id: String = row.get(0)?;
            let local_raid: String = row.get(3)?;
            let (total_bytes, free_bytes) = compute_raid_capacity(&backends, &local_raid);
            let protocols_json: String = row.get::<_, String>(8).unwrap_or_else(|_| "[\"fuse\"]".into());
            let access_protocols: Vec<String> = serde_json::from_str(&protocols_json).unwrap_or_else(|_| vec!["fuse".into()]);
            let dedup = row.get::<_, i32>(9).unwrap_or(0) != 0;
            let dedup_stats = query_dedup_stats(&db, &vol_id, dedup);
            Ok(VolumeResponse {
                id: vol_id,
                name: row.get(1)?,
                ftt: row.get(2)?,
                local_raid,
                chunk_size_bytes: row.get(4)?,
                status: row.get(5)?,
                created_at: row.get(6)?,
                max_size_bytes: row.get(7)?,
                total_bytes,
                free_bytes,
                backend_count,
                access_protocols,
                dedup,
                dedup_stats,
            })
        },
    ).map_err(|_| StatusCode::NOT_FOUND)?;

    Ok(Json(vol))
}

/// PUT /api/volumes/{id} — update resilience policy (triggers rebalance).
pub async fn update(
    State(state): State<Arc<CoreSanState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateVolumeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let db = state.db.write();

    // Verify volume exists
    let exists: bool = db.query_row(
        "SELECT COUNT(*) FROM volumes WHERE id = ?1",
        rusqlite::params![&id], |row| row.get::<_, i64>(0),
    ).map(|c| c > 0).unwrap_or(false);

    if !exists {
        return Err((StatusCode::NOT_FOUND, "Volume not found".into()));
    }

    if let Some(ftt) = body.ftt {
        if ftt > 2 {
            return Err((StatusCode::BAD_REQUEST, "ftt must be 0, 1, or 2".into()));
        }
        db.execute("UPDATE volumes SET ftt = ?1 WHERE id = ?2",
            rusqlite::params![ftt, &id]).ok();
    }
    if let Some(ref raid) = body.local_raid {
        if !["stripe", "mirror", "stripe_mirror"].contains(&raid.as_str()) {
            return Err((StatusCode::BAD_REQUEST,
                "local_raid must be 'stripe', 'mirror', or 'stripe_mirror'".into()));
        }
        db.execute("UPDATE volumes SET local_raid = ?1 WHERE id = ?2",
            rusqlite::params![raid, &id]).ok();
    }
    if let Some(ref protocols) = body.access_protocols {
        let valid_protocols = ["fuse", "s3", "iscsi"];
        for proto in protocols {
            if !valid_protocols.contains(&proto.as_str()) {
                return Err((StatusCode::BAD_REQUEST,
                    format!("Unknown access protocol '{}'. Valid: {:?}", proto, valid_protocols)));
            }
        }
        if protocols.is_empty() {
            return Err((StatusCode::BAD_REQUEST,
                "access_protocols must contain at least one protocol".into()));
        }
        let protocols_json = serde_json::to_string(protocols).unwrap_or_else(|_| "[\"fuse\"]".into());
        db.execute("UPDATE volumes SET access_protocols = ?1 WHERE id = ?2",
            rusqlite::params![&protocols_json, &id]).ok();
    }

    if let Some(dedup) = body.dedup {
        db.execute("UPDATE volumes SET dedup = ?1 WHERE id = ?2",
            rusqlite::params![dedup as i32, &id]).ok();
    }

    tracing::info!("Updated volume {} policy", id);

    Ok(Json(serde_json::json!({ "success": true, "rebalance_triggered": true })))
}

/// Query parameters for DELETE /api/volumes/{id}.
#[derive(Deserialize)]
pub struct DeleteVolumeQuery {
    /// If true, force-delete all files, chunks, and replicas before removing the volume.
    #[serde(default)]
    pub force: bool,
}

/// DELETE /api/volumes/{id}?force=true|false — remove volume.
/// Default (force=false): rejects if the volume still has files.
/// With force=true: deletes all files, chunks, chunk_replicas, and on-disk chunk data first.
pub async fn delete(
    State(state): State<Arc<CoreSanState>>,
    Path(id): Path<String>,
    Query(query): Query<DeleteVolumeQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let db = state.db.write();

    // Get volume name for FUSE cleanup
    let name: Option<String> = db.query_row(
        "SELECT name FROM volumes WHERE id = ?1",
        rusqlite::params![&id], |row| row.get(0),
    ).ok();

    if name.is_none() {
        return Err((StatusCode::NOT_FOUND, "Volume not found".into()));
    }

    if query.force {
        // Force delete: remove all file data for this volume

        // Collect backend paths so we can delete chunk files on disk
        let backend_paths: Vec<String> = {
            let mut stmt = db.prepare(
                "SELECT path FROM backends WHERE status = 'online' AND claimed_disk_id != ''"
            ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
            let rows = stmt.query_map([], |row| row.get(0)).unwrap();
            rows.filter_map(|r| r.ok()).collect()
        };

        // Delete chunk_replicas for all chunks belonging to this volume
        db.execute(
            "DELETE FROM chunk_replicas WHERE chunk_id IN (
                SELECT fc.id FROM file_chunks fc
                JOIN file_map fm ON fm.id = fc.file_id
                WHERE fm.volume_id = ?1
            )",
            rusqlite::params![&id],
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Delete replicas failed: {}", e)))?;

        // Delete file_chunks for all files in this volume
        db.execute(
            "DELETE FROM file_chunks WHERE file_id IN (
                SELECT id FROM file_map WHERE volume_id = ?1
            )",
            rusqlite::params![&id],
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Delete chunks failed: {}", e)))?;

        // Delete file_map entries
        let deleted_files: usize = db.execute(
            "DELETE FROM file_map WHERE volume_id = ?1",
            rusqlite::params![&id],
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Delete files failed: {}", e)))?;

        tracing::info!("Force-delete volume {}: removed {} file records", id, deleted_files);

        // Delete chunk files on disk: .coresan/{volume_id}/ on each backend
        for bp in &backend_paths {
            let vol_dir = std::path::Path::new(bp).join(".coresan").join(&id);
            if vol_dir.exists() {
                match std::fs::remove_dir_all(&vol_dir) {
                    Ok(_) => tracing::info!("Removed chunk directory: {}", vol_dir.display()),
                    Err(e) => tracing::warn!("Failed to remove {}: {}", vol_dir.display(), e),
                }
            }
        }
    } else {
        // Default: reject if volume has files
        let file_count: i64 = db.query_row(
            "SELECT COUNT(*) FROM file_map WHERE volume_id = ?1",
            rusqlite::params![&id], |row| row.get(0),
        ).unwrap_or(0);

        if file_count > 0 {
            return Err((StatusCode::CONFLICT,
                format!("Volume has {} files, remove them first (or use ?force=true)", file_count)));
        }
    }

    db.execute("DELETE FROM volumes WHERE id = ?1", rusqlite::params![&id])
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Delete failed: {}", e)))?;

    // Clean up FUSE mount directory
    if let Some(ref name) = name {
        let fuse_path = state.config.data.fuse_root.join(name);
        // Unmount FUSE first
        std::process::Command::new("fusermount3")
            .args(["-u", &fuse_path.to_string_lossy()])
            .output().ok();
        std::fs::remove_dir(&fuse_path).ok();
        tracing::info!("Deleted volume '{}'", name);
    }

    drop(db);

    // Notify peers to delete this volume too
    let vol_id = id.clone();
    let peers: Vec<String> = state.peers.iter()
        .filter(|p| p.status == crate::state::PeerStatus::Online)
        .map(|p| p.address.clone())
        .collect();
    let secret = state.config.peer.secret.clone();

    tokio::spawn(async move {
        let client = PeerClient::new(&secret);
        for addr in peers {
            client.delete_volume(&addr, &vol_id).await.ok();
        }
    });

    Ok(Json(serde_json::json!({ "success": true, "force": query.force })))
}

/// Receive a volume definition from a peer (sync).
#[derive(Deserialize)]
pub struct SyncVolumeRequest {
    pub id: String,
    pub name: String,
    #[serde(default = "default_ftt")]
    pub ftt: u32,
    #[serde(default = "default_chunk_size")]
    pub chunk_size_bytes: u64,
    #[serde(default = "default_local_raid")]
    pub local_raid: String,
    #[serde(default)]
    pub max_size_bytes: u64,
}

/// POST /api/volumes/sync — receive a volume definition from a peer.
/// Creates the volume locally if it doesn't exist and mounts the FUSE endpoint.
pub async fn sync(
    State(state): State<Arc<CoreSanState>>,
    Json(body): Json<SyncVolumeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let db = state.db.write();

    // Check if volume already exists
    let exists: bool = db.query_row(
        "SELECT COUNT(*) FROM volumes WHERE id = ?1",
        rusqlite::params![&body.id], |row| row.get::<_, i64>(0),
    ).map(|c| c > 0).unwrap_or(false);

    if exists {
        // Already synced
        return Ok(Json(serde_json::json!({ "synced": true, "already_exists": true })));
    }

    // Create the volume locally
    db.execute(
        "INSERT INTO volumes (id, name, ftt, chunk_size_bytes, local_raid, max_size_bytes, status)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'online')",
        rusqlite::params![&body.id, &body.name, body.ftt, body.chunk_size_bytes, &body.local_raid, body.max_size_bytes],
    ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;

    // Create FUSE mount directory
    let fuse_path = state.config.data.fuse_root.join(&body.name);
    std::fs::create_dir_all(&fuse_path).ok();

    // Backends are ONLY claimed disks — no root-FS backend for synced volumes either.

    drop(db);

    // Mount FUSE for this new volume
    let rt = tokio::runtime::Handle::current();
    let state_clone = Arc::clone(&state);
    let vol_id = body.id.clone();
    let vol_name = body.name.clone();

    std::thread::spawn(move || {
        let fuse_path_clone = state_clone.config.data.fuse_root.join(&vol_name);

        let allow_other = std::fs::read_to_string("/etc/fuse.conf")
            .map(|c| c.lines().any(|l| l.trim() == "user_allow_other" && !l.starts_with('#')))
            .unwrap_or(false) || unsafe { libc::getuid() } == 0;

        let fs_name = format!("coresan:{}", vol_name);
        let mut options = vec![
            fuser::MountOption::FSName(fs_name),
        ];
        if allow_other {
            options.push(fuser::MountOption::AllowOther);
            options.push(fuser::MountOption::AutoUnmount);
        }

        match fuser::mount2(
            crate::engine::fuse_mount::CoreSanFS::new(state_clone, vol_id, rt),
            &fuse_path_clone, &options,
        ) {
            Ok(_) => tracing::info!("FUSE unmounted (synced volume): {}", fuse_path_clone.display()),
            Err(e) => tracing::error!("FUSE mount failed for synced volume {}: {}", fuse_path_clone.display(), e),
        }
    });

    // Start disk server for this synced volume (direct VM I/O via UDS)
    crate::engine::disk_server::spawn_volume_listener(
        Arc::clone(&state), body.id.clone(), body.name.clone(),
    );

    tracing::info!("Synced volume '{}' from peer (id={}, ftt={}, raid={})",
        body.name, body.id, body.ftt, body.local_raid);

    Ok(Json(serde_json::json!({ "synced": true, "already_exists": false })))
}

// ── Volume Health Analysis ───────────────────────────────────

#[derive(Serialize)]
pub struct VolumeHealthResponse {
    pub volume_id: String,
    pub overall_status: String, // healthy, degraded, critical
    pub file_protection_summary: FileProtectionSummary,
    pub affected_files: Vec<AffectedFile>,
    pub chunk_statistics: ChunkStatistics,
    pub integrity_failures: Vec<IntegrityFailure>,
}

#[derive(Serialize)]
pub struct FileProtectionSummary {
    pub protected: u64,
    pub degraded: u64,
    pub unprotected: u64,
    pub total: u64,
}

#[derive(Serialize)]
pub struct AffectedFile {
    pub file_id: i64,
    pub rel_path: String,
    pub size_bytes: u64,
    pub protection_status: String,
    pub synced_nodes: u64,
}

#[derive(Serialize)]
pub struct ChunkStatistics {
    pub synced: u64,
    pub syncing: u64,
    pub stale: u64,
    pub error: u64,
    pub total: u64,
}

#[derive(Serialize)]
pub struct IntegrityFailure {
    pub id: i64,
    pub file_id: i64,
    pub rel_path: String,
    pub backend_id: String,
    pub expected_sha256: String,
    pub actual_sha256: String,
    pub checked_at: String,
}

/// GET /api/volumes/{id}/health — volume health analysis.
pub async fn health(
    State(state): State<Arc<CoreSanState>>,
    Path(id): Path<String>,
) -> Result<Json<VolumeHealthResponse>, (StatusCode, String)> {
    let db = state.db.read();

    // Verify volume exists
    let exists: bool = db.query_row(
        "SELECT COUNT(*) FROM volumes WHERE id = ?1",
        rusqlite::params![&id], |row| row.get::<_, i64>(0),
    ).map(|c| c > 0).unwrap_or(false);

    if !exists {
        return Err((StatusCode::NOT_FOUND, "Volume not found".into()));
    }

    // File protection breakdown
    let mut protection = FileProtectionSummary {
        protected: 0, degraded: 0, unprotected: 0, total: 0,
    };
    {
        let mut stmt = db.prepare(
            "SELECT protection_status, COUNT(*) FROM file_map WHERE volume_id = ?1 GROUP BY protection_status"
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
        let rows = stmt.query_map(rusqlite::params![&id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
        }).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
        for row in rows.flatten() {
            match row.0.as_str() {
                "protected" => protection.protected = row.1,
                "degraded" => protection.degraded = row.1,
                _ => protection.unprotected += row.1,
            }
        }
        protection.total = protection.protected + protection.degraded + protection.unprotected;
    }

    // Affected files (degraded or worse)
    let affected_files: Vec<AffectedFile> = {
        let mut stmt = db.prepare(
            "SELECT fm.id, fm.rel_path, fm.size_bytes, fm.protection_status,
                    (SELECT COUNT(DISTINCT cr.node_id) FROM chunk_replicas cr
                     JOIN file_chunks fc ON fc.id = cr.chunk_id
                     WHERE fc.file_id = fm.id AND cr.state = 'synced') as synced_nodes
             FROM file_map fm WHERE fm.volume_id = ?1 AND fm.protection_status != 'protected'"
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
        let rows = stmt.query_map(rusqlite::params![&id], |row| {
            Ok(AffectedFile {
                file_id: row.get(0)?,
                rel_path: row.get(1)?,
                size_bytes: row.get(2)?,
                protection_status: row.get(3)?,
                synced_nodes: row.get(4)?,
            })
        }).unwrap();
        rows.flatten().collect()
    };

    // Chunk state counts
    let mut chunks = ChunkStatistics {
        synced: 0, syncing: 0, stale: 0, error: 0, total: 0,
    };
    {
        let mut stmt = db.prepare(
            "SELECT cr.state, COUNT(*) FROM chunk_replicas cr
             JOIN file_chunks fc ON fc.id = cr.chunk_id
             JOIN file_map fm ON fm.id = fc.file_id
             WHERE fm.volume_id = ?1 GROUP BY cr.state"
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
        let rows = stmt.query_map(rusqlite::params![&id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
        }).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
        for row in rows.flatten() {
            match row.0.as_str() {
                "synced" => chunks.synced = row.1,
                "syncing" => chunks.syncing = row.1,
                "stale" => chunks.stale = row.1,
                "error" => chunks.error = row.1,
                _ => {}
            }
        }
        chunks.total = chunks.synced + chunks.syncing + chunks.stale + chunks.error;
    }

    // Integrity failures (last 50)
    let integrity_failures: Vec<IntegrityFailure> = {
        let mut stmt = db.prepare(
            "SELECT il.id, il.file_id, fm.rel_path, il.backend_id, il.expected_sha256, il.actual_sha256, il.checked_at
             FROM integrity_log il
             JOIN file_map fm ON fm.id = il.file_id
             WHERE fm.volume_id = ?1 AND il.passed = 0
             ORDER BY il.checked_at DESC LIMIT 50"
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
        let rows = stmt.query_map(rusqlite::params![&id], |row| {
            Ok(IntegrityFailure {
                id: row.get(0)?,
                file_id: row.get(1)?,
                rel_path: row.get(2)?,
                backend_id: row.get(3)?,
                expected_sha256: row.get(4)?,
                actual_sha256: row.get(5)?,
                checked_at: row.get(6)?,
            })
        }).unwrap();
        rows.flatten().collect()
    };

    // Determine overall status
    let overall_status = if !integrity_failures.is_empty() || chunks.error > 0 {
        "critical".to_string()
    } else if protection.degraded > 0 || chunks.stale > 0 || protection.unprotected > 0 {
        "degraded".to_string()
    } else {
        "healthy".to_string()
    };

    Ok(Json(VolumeHealthResponse {
        volume_id: id,
        overall_status,
        file_protection_summary: protection,
        affected_files,
        chunk_statistics: chunks,
        integrity_failures,
    }))
}

// ── Feature: Manual Repair Trigger ──────────────────────────────

#[derive(Serialize)]
pub struct RepairResponse {
    pub repaired: u32,
    pub remaining: u32,
    pub errors: Vec<String>,
}

/// POST /api/volumes/{id}/repair — trigger immediate repair for this volume.
/// Finds all under-replicated chunks for this volume and repairs them inline.
pub async fn trigger_repair(
    State(state): State<Arc<CoreSanState>>,
    Path(id): Path<String>,
) -> Result<Json<RepairResponse>, (StatusCode, String)> {
    // Verify volume exists
    {
        let db = state.db.read();
        let exists: bool = db.query_row(
            "SELECT COUNT(*) FROM volumes WHERE id = ?1",
            rusqlite::params![&id], |row| row.get::<_, i64>(0),
        ).map(|c| c > 0).unwrap_or(false);
        if !exists {
            return Err((StatusCode::NOT_FOUND, "Volume not found".into()));
        }
    }

    let client = PeerClient::new(&state.config.peer.secret);
    let mut repaired = 0u32;
    let mut errors: Vec<String> = Vec::new();

    // Query under-replicated chunks for THIS volume specifically
    let under_replicated = {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT fc.id, fc.file_id, fc.chunk_index, fm.volume_id, v.ftt,
                    (SELECT COUNT(DISTINCT cr.node_id) FROM chunk_replicas cr
                     WHERE cr.chunk_id = fc.id AND cr.state = 'synced') AS synced_nodes
             FROM file_chunks fc
             JOIN file_map fm ON fm.id = fc.file_id
             JOIN volumes v ON v.id = fm.volume_id
             WHERE fm.volume_id = ?1
               AND synced_nodes < (v.ftt + 1)
               AND synced_nodes > 0
             LIMIT 1000"
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?;
        let rows: Vec<(i64, i64, u32, String, u32, u32)> = stmt.query_map(rusqlite::params![&id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
        }).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {}", e)))?
          .filter_map(|r| r.ok()).collect();
        rows
    };

    let total_under = under_replicated.len() as u32;

    for (chunk_id, file_id, chunk_index, volume_id, ftt, synced_nodes) in &under_replicated {
        let needed = (ftt + 1).saturating_sub(*synced_nodes);
        for _ in 0..needed {
            match crate::engine::repair::repair_single_chunk(&state, &client, *chunk_id, *file_id, *chunk_index, volume_id).await {
                Ok(true) => repaired += 1,
                Ok(false) => {
                    // No progress but no hard error (e.g., no available peer)
                }
                Err(e) => {
                    errors.push(format!("chunk {} (file {}, idx {}): {}", chunk_id, file_id, chunk_index, e));
                }
            }
        }
    }

    let remaining = total_under.saturating_sub(repaired);

    tracing::info!("Manual repair for volume {}: repaired={}, remaining={}, errors={}",
        id, repaired, remaining, errors.len());

    Ok(Json(RepairResponse { repaired, remaining, errors }))
}

// ── Feature: Remove Host from Volume ────────────────────────────

use vmm_core::san_volume::{RemovalCode, RemovalConflict, RemoveHostRequest, RemoveHostResponse};
type RemovalResult = Result<Json<RemoveHostResponse>, (StatusCode, Json<serde_json::Value>)>;

/// POST /api/volumes/{id}/remove-host — change only this volume's replica metadata.
pub async fn remove_host_from_volume(
    State(state): State<Arc<CoreSanState>>,
    Path(id): Path<String>,
    Json(body): Json<RemoveHostRequest>,
) -> RemovalResult {
    remove_host_replicas(&mut state.db.write(), &id, &body.node_id)
}

fn remove_host_replicas(db: &mut rusqlite::Connection, volume: &str, node: &str) -> RemovalResult {
    use rusqlite::{params, OptionalExtension, TransactionBehavior};

    let error = |status, message: &str| (status, Json(serde_json::json!({"error":message})));
    let db_error = |_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot verify host removal",
        )
    };
    let conflict = |code| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!(RemovalConflict::new(code, volume, node))),
        )
    };
    if node.is_empty() || node.trim() != node {
        return Err(error(StatusCode::BAD_REQUEST, "Invalid node ID"));
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let ftt: u32 = tx
        .query_row("SELECT ftt FROM volumes WHERE id=?1", [volume], |r| {
            r.get(0)
        })
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "Volume not found"))?;
    // The creation and update APIs only accept FTT 0..=2.
    if ftt > 2 {
        return Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid stored FTT",
        ));
    }

    let (expected, synced): (usize, usize) = tx
        .query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN cr.state='synced' THEN 1 END)
         FROM chunk_replicas cr JOIN file_chunks fc ON fc.id=cr.chunk_id
         JOIN file_map f ON f.id=fc.file_id WHERE f.volume_id=?1 AND cr.node_id=?2",
            params![volume, node],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db_error)?;
    let pending: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM repair_intents_v1 i JOIN file_map f ON f.id=i.file_id
                       WHERE f.volume_id=?1 AND i.node_id=?2)
             OR EXISTS(SELECT 1 FROM file_replicas r JOIN file_map f ON f.id=r.file_id
                       JOIN backends b ON b.id=r.backend_id
                       WHERE f.volume_id=?1 AND b.node_id=?2 AND r.state<>'synced')",
            params![volume, node],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if pending || expected != synced {
        return Err(conflict(RemovalCode::ReplicasPending));
    }
    if expected == 0 {
        return Err(conflict(RemovalCode::NoReplicas));
    }

    // Count distinct remaining hosts, never individual mirror copies.
    let violations: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id
         WHERE f.volume_id=?1
           AND EXISTS(SELECT 1 FROM chunk_replicas r WHERE r.chunk_id=fc.id AND r.node_id=?2)
           AND (SELECT COUNT(DISTINCT r.node_id) FROM chunk_replicas r
                WHERE r.chunk_id=fc.id AND r.node_id<>?2 AND r.state='synced'
                  AND typeof(r.node_id)='text' AND trim(r.node_id)<>'' AND trim(r.node_id)=r.node_id) < ?3",
            params![volume, node, ftt + 1],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if violations != 0 {
        return Err(conflict(RemovalCode::FttInsufficient));
    }

    let before = tx.total_changes();
    let removed = tx
        .execute(
            "DELETE FROM chunk_replicas WHERE node_id=?1 AND state='synced' AND chunk_id IN (
            SELECT fc.id FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id
            WHERE f.volume_id=?2)",
            params![node, volume],
        )
        .map_err(db_error)?;
    // SQLite reports direct deletes separately from trigger side effects.
    if removed != expected || tx.total_changes() - before != expected as u64 {
        return Err(conflict(RemovalCode::RemovalIncomplete));
    }
    tx.commit().map_err(db_error)?;
    tracing::info!("Removed host {node} from volume {volume}: {removed} replica records deleted");
    Ok(Json(RemoveHostResponse::confirmed(
        volume,
        node,
        removed as u64,
    )))
}

#[cfg(test)]
mod remove_host_tests {
    use super::*;
    use rusqlite::Connection;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db.execute_batch(
            "INSERT INTO volumes(id,name,ftt) VALUES('v','first',1),('w','second',2);
             INSERT INTO file_map(id,volume_id,rel_path) VALUES(1,'v','disk'),(2,'w','disk');
             INSERT INTO file_chunks(id,file_id,chunk_index,offset_bytes,size_bytes)
                 VALUES(1,1,0,0,8),(2,1,1,8,8),(3,2,0,0,8);
             INSERT INTO backends(id,node_id,path) VALUES('local','a','/unused');
             INSERT INTO chunk_replicas(chunk_id,node_id,backend_id,state) VALUES
                (1,'a','local','synced'),(2,'a','local','synced'),(3,'a','local','stale'),
                (1,'b','b1','synced'),(1,'c','c1','synced'),
                (2,'b','b1','synced'),(2,'b','b2','synced'),(2,'c','c1','synced');",
        )
        .unwrap();
        db
    }

    fn rows(db: &Connection) -> Vec<(i64, String, String, String)> {
        db.prepare(
            "SELECT chunk_id,node_id,backend_id,state FROM main.chunk_replicas ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    #[test]
    fn replies_identify_the_exact_volume_node_and_conflict() {
        let mut db = fixture();
        for (setup,code) in [
            ("UPDATE volumes SET ftt=2 WHERE id='v'", "coresan_ftt_insufficient"),
            ("UPDATE chunk_replicas SET state='stale' WHERE chunk_id=1 AND node_id='a'", "coresan_replicas_pending"),
            ("UPDATE volumes SET ftt=1 WHERE id='v'; UPDATE chunk_replicas SET state='synced' WHERE chunk_id=1 AND node_id='a'; CREATE TRIGGER skip BEFORE DELETE ON chunk_replicas BEGIN SELECT RAISE(IGNORE); END;", "coresan_removal_incomplete"),
        ] {
            db.execute_batch(setup).unwrap();
            let (status, Json(reply)) = remove_host_replicas(&mut db,"v","a").unwrap_err();
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(reply["code"],code);
            assert_eq!(reply["volume_id"],"v");
            assert_eq!(reply["node_id"],"a");
        }
        db.execute_batch("DROP TRIGGER skip").unwrap();
        let reply = remove_host_replicas(&mut db, "v", "a").unwrap().0;
        assert_eq!(
            (
                reply.volume_id.as_str(),
                reply.node_id.as_str(),
                reply.replicas_removed
            ),
            ("v", "a", 2)
        );
        let (_, Json(repeat)) = remove_host_replicas(&mut db, "v", "a").unwrap_err();
        assert_eq!(repeat["code"], "coresan_no_replicas");
    }

    fn denied(db: &mut Connection, code: StatusCode) {
        let before = rows(db);
        assert!(matches!(remove_host_replicas(db, "v", "a"), Err((status, _)) if status == code));
        assert!(db.is_autocommit());
        assert_eq!(rows(db), before);
    }

    #[test]
    fn rejects_failed_counts_and_invalid_policy() {
        for node in ["a", "b"] {
            let mut db = fixture();
            db.execute_batch(&format!(
                "CREATE TEMP VIEW chunk_replicas AS SELECT chunk_id,node_id,backend_id,
                 CASE WHEN node_id='{node}' THEN abs(-9223372036854775808) ELSE state END AS state
                 FROM main.chunk_replicas;
                 CREATE TEMP TRIGGER unexpected INSTEAD OF DELETE ON chunk_replicas BEGIN SELECT RAISE(IGNORE); END;"
            )).unwrap();
            denied(&mut db, StatusCode::INTERNAL_SERVER_ERROR);
        }
        let mut db = fixture();
        db.execute_batch("ALTER TABLE repair_intents_v1 RENAME TO missing_intents")
            .unwrap();
        denied(&mut db, StatusCode::INTERNAL_SERVER_ERROR);
        let mut db = fixture();
        for ftt in ["-1", "3", "4294967295", "invalid"] {
            db.execute("UPDATE volumes SET ftt=?1 WHERE id='v'", [ftt])
                .unwrap();
            denied(&mut db, StatusCode::INTERNAL_SERVER_ERROR);
        }
        db.execute_batch("ALTER TABLE volumes RENAME TO missing")
            .unwrap();
        denied(&mut db, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn rejects_pending_work_and_insufficient_distinct_nodes() {
        let mut db = fixture();
        for status in ["syncing", "stale", "error", "unknown"] {
            db.execute(
                "UPDATE chunk_replicas SET state=?1 WHERE node_id='a' AND chunk_id=2",
                [status],
            )
            .unwrap();
            denied(&mut db, StatusCode::CONFLICT);
        }
        db.execute_batch(
            "UPDATE chunk_replicas SET state='synced' WHERE chunk_id=2;
            UPDATE chunk_replicas SET state='stale' WHERE node_id='c' AND chunk_id=2;",
        )
        .unwrap();
        denied(&mut db, StatusCode::CONFLICT);
        db.execute_batch(
            "UPDATE chunk_replicas SET state='synced' WHERE chunk_id=2;
            INSERT INTO file_replicas(file_id,backend_id,state) VALUES(1,'local','syncing');",
        )
        .unwrap();
        denied(&mut db, StatusCode::CONFLICT);
        db.execute_batch(
            "DELETE FROM file_replicas;
            INSERT INTO repair_intents_v1 VALUES(1,'local','a',1,zeroblob(16),1,'sha','/unused');",
        )
        .unwrap();
        denied(&mut db, StatusCode::CONFLICT);
    }

    #[test]
    fn rollback_incomplete_delete_and_commit_failure() {
        for action in [
            "SELECT RAISE(IGNORE)",
            "SELECT RAISE(FAIL,'fault')",
            "DELETE FROM chunk_replicas WHERE chunk_id=3",
        ] {
            let mut db = fixture();
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER fault BEFORE DELETE ON chunk_replicas
                WHEN OLD.chunk_id=2 BEGIN {action}; END;"
            ))
            .unwrap();
            denied(
                &mut db,
                if action.contains("FAIL") {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    StatusCode::CONFLICT
                },
            );
        }
        let mut db = fixture();
        db.execute_batch(
            "CREATE TABLE fault(chunk INTEGER, backend TEXT, node TEXT,
            FOREIGN KEY(chunk,backend,node) REFERENCES chunk_replicas(chunk_id,backend_id,node_id)
            DEFERRABLE INITIALLY DEFERRED);
            INSERT INTO fault VALUES(2,'local','a');",
        )
        .unwrap();
        denied(&mut db, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn enforces_ftt_zero_and_two_for_every_affected_chunk() {
        let mut db = fixture();
        db.execute_batch("UPDATE volumes SET ftt=2 WHERE id='v'")
            .unwrap();
        denied(&mut db, StatusCode::CONFLICT);
        db.execute_batch(
            "INSERT INTO chunk_replicas(chunk_id,node_id,state)
             VALUES(1,'d','synced'),(2,'d','synced');",
        )
        .unwrap();
        assert_eq!(
            remove_host_replicas(&mut db, "v", "a")
                .unwrap()
                .0
                .replicas_removed,
            2
        );

        let mut db = fixture();
        db.execute_batch(
            "UPDATE volumes SET ftt=0 WHERE id='v';
             DELETE FROM chunk_replicas WHERE chunk_id=2 AND node_id<>'a';",
        )
        .unwrap();
        denied(&mut db, StatusCode::CONFLICT);
        db.execute(
            "INSERT INTO chunk_replicas(chunk_id,node_id,state) VALUES(2,'d','synced')",
            [],
        )
        .unwrap();
        assert_eq!(
            remove_host_replicas(&mut db, "v", "a")
                .unwrap()
                .0
                .replicas_removed,
            2
        );
    }

    #[test]
    fn removes_only_requested_host_and_volume_at_exact_ftt() {
        let mut db = fixture();
        let mut expected = rows(&db);
        expected.retain(|(chunk, node, _, _)| node != "a" || *chunk == 3);
        let response = remove_host_replicas(&mut db, "v", "a").unwrap().0;
        assert_eq!(response.replicas_removed, 2);
        assert_eq!(rows(&db), expected);
        denied(&mut db, StatusCode::CONFLICT);
        assert!(matches!(
            remove_host_replicas(&mut db, "missing", "a"),
            Err((StatusCode::NOT_FOUND, _))
        ));
    }
}

fn format_size(bytes: u64) -> String {
    const GB: u64 = 1024 * 1024 * 1024;
    const MB: u64 = 1024 * 1024;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else {
        format!("{:.0} MB", bytes as f64 / MB as f64)
    }
}

/// Calculate usable capacity based on RAID policy, only from claimed disks.
/// Used by volume create (validation), volume list (display), and allocate-disk (pre-check).
fn usable_capacity_for_raid(db: &rusqlite::Connection, node_id: &str, local_raid: &str) -> (u64, u64) {
    let backends: Vec<(u64, u64)> = {
        let mut stmt = db.prepare(
            "SELECT total_bytes, free_bytes FROM backends
             WHERE node_id = ?1 AND status = 'online' AND claimed_disk_id != ''
             ORDER BY total_bytes"
        ).unwrap();
        stmt.query_map(rusqlite::params![node_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap().filter_map(|r| r.ok()).collect()
    };
    compute_raid_capacity(&backends, local_raid)
}

/// List and detail use the same claimed online disks. Load once per request.
pub(super) fn capacity_backends(db: &rusqlite::Connection) -> rusqlite::Result<Vec<(u64, u64)>> {
    let mut stmt = db.prepare(
        "SELECT total_bytes, free_bytes FROM backends
         WHERE status = 'online' AND claimed_disk_id != ''
         ORDER BY total_bytes"
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

pub(super) fn compute_raid_capacity(backends: &[(u64, u64)], local_raid: &str) -> (u64, u64) {
    if backends.is_empty() {
        return (0, 0);
    }
    match local_raid {
        "mirror" => {
            // Mirror: usable = smallest disk (data mirrored to all)
            let min_total = backends.iter().map(|(t, _)| *t).min().unwrap_or(0);
            let min_free = backends.iter().map(|(_, f)| *f).min().unwrap_or(0);
            (min_total, min_free)
        }
        "stripe_mirror" => {
            // Stripe-mirror: usable = sum / 2
            let sum_total: u64 = backends.iter().map(|(t, _)| *t).sum();
            let sum_free: u64 = backends.iter().map(|(_, f)| *f).sum();
            (sum_total / 2, sum_free / 2)
        }
        _ => {
            // Stripe: usable = sum of all
            let sum_total: u64 = backends.iter().map(|(t, _)| *t).sum();
            let sum_free: u64 = backends.iter().map(|(_, f)| *f).sum();
            (sum_total, sum_free)
        }
    }
}

#[test]
fn volume_list_distinguishes_empty_pool_from_capacity_failure() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch("INSERT INTO volumes(id,name) VALUES('v','volume')")
        .unwrap();
    let rows = list_with_capacity(&db).unwrap().0;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].backend_count,
            rows[0].total_bytes,
            rows[0].free_bytes
        ),
        (0, 0, 0)
    );
    db.execute_batch(
        "INSERT INTO backends(id,node_id,path,total_bytes,free_bytes,claimed_disk_id)
         VALUES('a','local','/a',10,5,'one'),('b','local','/b',20,-1,'two');",
    )
    .unwrap();
    assert!(matches!(
        list_with_capacity(&db),
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    ));
    db.execute_batch("UPDATE backends SET status='offline' WHERE id='b'")
        .unwrap();
    assert_eq!(list_with_capacity(&db).unwrap().0[0].backend_count, 1);
    db.execute_batch("ALTER TABLE backends RENAME TO unavailable")
        .unwrap();
    assert!(matches!(
        list_with_capacity(&db),
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    ));
}
