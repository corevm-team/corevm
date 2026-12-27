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
    let db = state.db.write();

    // Check if backend has files that need to be replicated elsewhere
    let replica_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM chunk_replicas WHERE backend_id = ?1 AND state = 'synced'",
        rusqlite::params![&backend_id], |row| row.get(0),
    ).unwrap_or(0);

    if replica_count > 0 {
        // Mark as draining — the repair engine will move data to other backends
        db.execute(
            "UPDATE backends SET status = 'draining' WHERE id = ?1",
            rusqlite::params![&backend_id],
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

        tracing::info!("Backend {} marked as draining ({} replicas to relocate)",
            backend_id, replica_count);

        return Ok(Json(serde_json::json!({
            "success": true,
            "draining": true,
            "replicas_to_relocate": replica_count
        })));
    }

    db.execute(
        "DELETE FROM backends WHERE id = ?1",
        rusqlite::params![&backend_id],
    ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

    tracing::info!("Removed backend {} from volume {}", backend_id, volume_id);

    Ok(Json(serde_json::json!({ "success": true, "draining": false })))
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
}
