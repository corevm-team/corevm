//! Storage/Datastore API handlers — cluster-wide datastore management.
//!
//! Registration records CoreSAN identity. It never mounts a filesystem.

use crate::auth::middleware::{require_operator, AppError, AuthUser};
use crate::services::audit::AuditService;
use crate::services::datastore::DatastoreService;
use crate::services::storage_wizard::Registration;
use crate::state::ClusterState;
use axum::http::StatusCode;
use axum::{
    extract::{Path, State},
    Json,
};
use std::sync::Arc;

pub async fn list_datastores(
    State(state): State<Arc<ClusterState>>,
    _user: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    let datastores =
        DatastoreService::list(&db).map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::to_value(datastores).unwrap()))
}

pub async fn get_datastore(
    State(state): State<Arc<ClusterState>>,
    _user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    let ds = DatastoreService::get(&db, &id).map_err(|e| AppError(StatusCode::NOT_FOUND, e))?;
    Ok(Json(serde_json::to_value(ds).unwrap()))
}

pub async fn create_datastore(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Json(body): Json<Registration>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_operator(&user)?;

    let ds_id = body
        .register(&state, user.id)
        .await
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(serde_json::json!({"id": ds_id})))
}

pub async fn delete_datastore(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_operator(&user)?;

    // Removing an inventory entry never unmounts or deletes a volume.
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    DatastoreService::delete(&db, &id).map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
    AuditService::log(&db, user.id, "datastore.delete", "datastore", &id, None);
    Ok(Json(serde_json::json!({"ok": true})))
}
