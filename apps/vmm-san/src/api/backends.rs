//! Backend (mountpoint) management endpoints.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;
use crate::state::CoreSanState;

#[derive(Deserialize)]
pub struct AddBackendRequest {
    pub path: String,
}

#[derive(Serialize)]
pub struct BackendResponse {
    pub id: String,
    pub node_id: String,
    pub path: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub status: String,
    pub last_check: Option<String>,
    pub claimed_disk_id: String,
}

/// POST /api/volumes/{id}/backends — add a local mountpoint as backend.
pub async fn add(
    State(state): State<Arc<CoreSanState>>,
    Path(volume_id): Path<String>,
    Json(body): Json<AddBackendRequest>,
) -> Result<(StatusCode, Json<BackendResponse>), (StatusCode, String)> {
    let path = std::path::Path::new(&body.path);

    // Create the directory if it doesn't exist
    if !path.exists() {
        std::fs::create_dir_all(path)
            .map_err(|e| (StatusCode::BAD_REQUEST,
                format!("Cannot create directory {}: {}", body.path, e)))?;
        tracing::info!("Created backend directory: {}", body.path);
    }
    if !path.is_dir() {
        return Err((StatusCode::BAD_REQUEST,
            format!("Path is not a directory: {}", body.path)));
    }

    // Get filesystem stats
    let (total_bytes, free_bytes) = get_fs_stats(&body.path);

    let id = Uuid::new_v4().to_string();
    let db = state.db.write();

    // Verify volume exists
    let exists: bool = db.query_row(
        "SELECT COUNT(*) FROM volumes WHERE id = ?1",
        rusqlite::params![&volume_id], |row| row.get::<_, i64>(0),
    ).map(|c| c > 0).unwrap_or(false);

    if !exists {
        return Err((StatusCode::NOT_FOUND, "Volume not found".into()));
    }

    let now = chrono::Utc::now().to_rfc3339();
    db.execute(
        "INSERT INTO backends (id, node_id, path, total_bytes, free_bytes, status, last_check)
         VALUES (?1, ?2, ?3, ?4, ?5, 'online', ?6)",
        rusqlite::params![&id, &state.node_id, &body.path,
                          total_bytes, free_bytes, &now],
    ).map_err(|e| (StatusCode::CONFLICT, format!("Failed to add backend: {}", e)))?;

    tracing::info!("Added backend '{}' ({}B total, {}B free)",
        body.path, total_bytes, free_bytes);

    Ok((StatusCode::CREATED, Json(BackendResponse {
        id,
        node_id: state.node_id.clone(),
        path: body.path,
        total_bytes,
        free_bytes,
        status: "online".into(),
        last_check: Some(now),
        claimed_disk_id: String::new(),
    })))
}

/// GET /api/volumes/{id}/backends — list all backends (node pool).
/// Backends belong to the node, not a specific volume. All volumes share all backends.
pub async fn list(
    State(state): State<Arc<CoreSanState>>,
    Path(_volume_id): Path<String>,
) -> Result<Json<Vec<BackendResponse>>, StatusCode> {
    list_pool(&state.db.read())
}

fn list_pool(db: &rusqlite::Connection) -> Result<Json<Vec<BackendResponse>>, StatusCode> {
    let db_error = |_| StatusCode::INTERNAL_SERVER_ERROR;

    let mut stmt = db.prepare(
        "SELECT id, node_id, path, total_bytes, free_bytes, status, last_check, claimed_disk_id
         FROM backends ORDER BY path"
    ).map_err(db_error)?;

    let backends = stmt.query_map([], |row| {
        Ok(BackendResponse {
            id: row.get(0)?,
            node_id: row.get(1)?,
            path: row.get(2)?,
            total_bytes: row.get(3)?,
            free_bytes: row.get(4)?,
            status: row.get(5)?,
            last_check: row.get(6)?,
            claimed_disk_id: row.get(7)?,
        })
    }).map_err(db_error)?
      .collect::<rusqlite::Result<Vec<_>>>()
      .map_err(db_error)?;

    Ok(Json(backends))
}

/// DELETE /api/volumes/{volume_id}/backends/{backend_id} — remove backend (drains first).
pub async fn remove(
    State(state): State<Arc<CoreSanState>>,
    Path((volume_id, backend_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    remove_from_pool(&state.db.write(), &volume_id, &backend_id)
}

fn remove_from_pool(
    db: &rusqlite::Connection,
    volume_id: &str,
    backend_id: &str,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Check if backend has files that need to be replicated elsewhere
    let replica_count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM chunk_replicas WHERE backend_id = ?1 AND state = 'synced'",
            rusqlite::params![backend_id],
            |row| row.get(0),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to count backend replicas".to_owned(),
            )
        })?;

    if replica_count > 0 {
        // A stale local replica needs an online backend to finish repair.
        // Do not change its status even if another replica is already synced.
        let changed = db.execute(
            "UPDATE backends SET status = 'draining' WHERE id = ?1
             AND status IN ('online', 'draining')
             AND (SELECT COUNT(*) FROM chunk_replicas WHERE backend_id = ?1) = ?2
             AND NOT EXISTS (SELECT 1 FROM chunk_replicas WHERE backend_id = ?1 AND state != 'synced')
             AND NOT EXISTS (SELECT 1 FROM file_replicas WHERE backend_id = ?1 AND state != 'synced')
             AND NOT EXISTS (SELECT 1 FROM repair_intents_v1 WHERE backend_id = ?1)",
            rusqlite::params![backend_id, replica_count],
        ).map_err(|_| (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to verify backend before draining".to_owned(),
        ))?;
        if changed != 1 {
            return Err((
                StatusCode::CONFLICT,
                "Backend unavailable or repair pending. Check replica health before draining."
                    .to_owned(),
            ));
        }

        tracing::info!(
            "Backend {} marked as draining ({} replicas to relocate)",
            backend_id,
            replica_count
        );

        return Ok(Json(serde_json::json!({
            "success": true,
            "draining": true,
            "replicas_to_relocate": replica_count
        })));
    }

    // A missing synced replica does not mean the backend is empty. Check
    // references in the DELETE itself, before any foreign-key cascades run.
    let removed = db
        .execute(
            "DELETE FROM backends WHERE id = ?1 AND claimed_disk_id = ''
         AND NOT EXISTS (SELECT 1 FROM claimed_disks WHERE backend_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM chunk_replicas WHERE backend_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM file_replicas WHERE backend_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM repair_intents_v1 WHERE backend_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM dedup_store WHERE backend_id = ?1)",
            [backend_id],
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to verify and remove backend".to_owned(),
            )
        })?;
    if removed != 1 {
        return Err((
            StatusCode::CONFLICT,
            "Backend unavailable, claimed or still referenced. Refresh the node pool.".to_owned(),
        ));
    }

    tracing::info!("Removed backend {} from volume {}", backend_id, volume_id);

    Ok(Json(
        serde_json::json!({ "success": true, "draining": false }),
    ))
}

/// Get filesystem stats (total, free) for a path using statvfs.
pub fn get_fs_stats(path: &str) -> (u64, u64) {
    use std::ffi::CString;
    let c_path = match CString::new(path) {
        Ok(p) => p,
        Err(_) => return (0, 0),
    };

    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stat) == 0 {
            let total = stat.f_blocks as u64 * stat.f_frsize as u64;
            let free = stat.f_bavail as u64 * stat.f_frsize as u64;
            (total, free)
        } else {
            (0, 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;

    fn pool() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db
    }

    #[test]
    fn backend_list_empty_is_success() {
        let db = pool();
        assert!(list_pool(&db).unwrap().0.is_empty());
    }

    #[test]
    fn backend_list_preserves_complete_pool_in_path_order() {
        let db = pool();
        db.execute_batch(
            "INSERT INTO backends(id,node_id,path,total_bytes,free_bytes,status,last_check,claimed_disk_id)
             VALUES ('b','other','/z',90,20,'offline','2026-01-02','disk-b'),
                    ('a','local','/a',80,70,'online',NULL,'');"
        ).unwrap();
        let rows = list_pool(&db).unwrap().0;
        assert_eq!(
            serde_json::to_value(rows).unwrap(),
            json!([
                {"id":"a","node_id":"local","path":"/a","total_bytes":80,"free_bytes":70,
                 "status":"online","last_check":null,"claimed_disk_id":""},
                {"id":"b","node_id":"other","path":"/z","total_bytes":90,"free_bytes":20,
                 "status":"offline","last_check":"2026-01-02","claimed_disk_id":"disk-b"}
            ])
        );
    }

    #[test]
    fn backend_list_rejects_bad_second_row() {
        let db = pool();
        db.execute_batch(
            "INSERT INTO backends(id,node_id,path,free_bytes)
             VALUES ('a','local','/a',10), ('b','local','/b',-1);",
        )
        .unwrap();
        assert!(matches!(
            list_pool(&db),
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        ));
    }

    #[test]
    fn backend_list_rejects_sql_errors() {
        let db = Connection::open_in_memory().unwrap();
        assert!(matches!(
            list_pool(&db),
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        ));
        // A valid query that fails during sqlite3_step, after preparation.
        db.execute_batch(
            "CREATE VIEW backends AS SELECT 'a' AS id,'local' AS node_id,'/a' AS path,
             abs(-9223372036854775808) AS total_bytes,0 AS free_bytes,'online' AS status,
             NULL AS last_check,'' AS claimed_disk_id;",
        )
        .unwrap();
        assert!(matches!(
            list_pool(&db),
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        ));
    }

    fn removal_pool() -> Connection {
        let db = pool();
        db.execute_batch(
            "INSERT INTO backends(id,node_id,path) VALUES('b','local','/b');
             INSERT INTO volumes(id,name) VALUES('v','volume');
             INSERT INTO file_map(id,volume_id,rel_path) VALUES(1,'v','disk');
             INSERT INTO file_chunks(id,file_id,chunk_index,offset_bytes,size_bytes)
                 VALUES(2,1,0,0,8);
             INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state)
                 VALUES(2,'b','local','synced');
             INSERT INTO file_replicas(file_id,backend_id,state) VALUES(1,'b','synced');
             INSERT INTO repair_intents_v1(chunk_id,backend_id,node_id,file_id,content_tag,version,sha256,root)
                 VALUES(2,'b','local',1,zeroblob(16),1,'test','/b');"
        ).unwrap();
        db
    }

    #[test]
    fn backend_remove_count_error_preserves_backend_and_references() {
        let db = removal_pool();
        // Shadow the replica table for this connection only. Evaluating the
        // state predicate fails, while the real rows and DELETE remain usable.
        db.execute_batch(
            "CREATE TEMP VIEW chunk_replicas AS
             SELECT backend_id, abs(-9223372036854775808) AS state
             FROM main.chunk_replicas;",
        )
        .unwrap();
        let before = db.total_changes();
        let result = remove_from_pool(&db, "v", "b");
        assert!(matches!(
            result,
            Err((StatusCode::INTERNAL_SERVER_ERROR, _))
        ));
        assert_eq!(db.total_changes(), before);
        let intact: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM backends b
             JOIN main.chunk_replicas c ON c.backend_id=b.id
             JOIN file_replicas f ON f.backend_id=b.id
             JOIN repair_intents_v1 i ON i.backend_id=b.id
             WHERE b.id='b' AND b.status='online' AND c.state='synced')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(intact);
    }

    #[test]
    fn backend_remove_preserves_each_remaining_reference_independently() {
        for reference in [
            "INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state) VALUES(2,'spare','local','stale')",
            "INSERT INTO file_replicas(file_id,backend_id,state) VALUES(1,'spare','stale')",
            "INSERT INTO repair_intents_v1 SELECT chunk_id,'spare',node_id,file_id,content_tag,version,sha256,root FROM repair_intents_v1 WHERE backend_id='b'",
            "INSERT INTO dedup_store(sha256,volume_id,backend_id,size_bytes) VALUES('test','v','spare',8)",
            "UPDATE backends SET claimed_disk_id='claim' WHERE id='spare'",
            "INSERT INTO claimed_disks(id,device_path,mount_path,backend_id) VALUES('claim','test','/fixture','spare')",
        ] {
            let db = removal_pool();
            db.execute("INSERT INTO backends(id,node_id,path) VALUES('spare','local','/spare')", []).unwrap();
            db.execute(reference, []).unwrap();
            let before = db.total_changes();
            assert!(matches!(
                remove_from_pool(&db, "v", "spare"),
                Err((StatusCode::CONFLICT, _))
            ), "{reference}");
            assert_eq!(db.total_changes(), before, "{reference}");
        }
    }

    #[test]
    fn backend_remove_rejects_pending_repair_and_mixed_replicas_before_drain() {
        for update in [
            "SELECT 1",
            "DELETE FROM repair_intents_v1; UPDATE file_replicas SET state='syncing'",
            "DELETE FROM repair_intents_v1; UPDATE backends SET status='offline'",
            "DELETE FROM repair_intents_v1; INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state) VALUES(2,'b','peer','stale')",
            "DELETE FROM repair_intents_v1; INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state) VALUES(2,'b','peer','error')",
            "DELETE FROM repair_intents_v1; INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state) VALUES(2,'b','peer','unknown')",
        ] {
            let db = removal_pool();
            db.execute_batch(update).unwrap();
            let before = db.total_changes();
            assert!(matches!(
                remove_from_pool(&db, "v", "b"),
                Err((StatusCode::CONFLICT, _))
            ), "{update}");
            assert_eq!(db.total_changes(), before, "{update}");
        }
    }

    #[test]
    fn backend_remove_drains_synced_and_deletes_empty_backend() {
        let db = removal_pool();
        db.execute("DELETE FROM repair_intents_v1", []).unwrap();
        let reply = remove_from_pool(&db, "v", "b").unwrap().0;
        assert_eq!(
            reply,
            json!({"success":true,"draining":true,"replicas_to_relocate":1})
        );
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES('empty','local','/e')",
            [],
        )
        .unwrap();
        let reply = remove_from_pool(&db, "v", "empty").unwrap().0;
        assert_eq!(reply, json!({"success":true,"draining":false}));
        let rows = list_pool(&db).unwrap().0;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "b");
        assert_eq!(rows[0].status, "draining");
    }
}
