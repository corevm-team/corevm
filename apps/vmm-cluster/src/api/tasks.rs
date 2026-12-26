//! Tasks API — view long-running operations (migrations, HA restarts, etc.).

use crate::auth::middleware::{AppError, AuthUser};
use crate::services::task::TaskService;
use crate::state::ClusterState;
use axum::http::StatusCode;
use axum::{
    extract::{Query, State},
    Json,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
pub struct TaskQuery {
    #[serde(default = "default_limit")]
    pub limit: u32,
}
fn default_limit() -> u32 {
    50
}

pub async fn list(
    State(state): State<Arc<ClusterState>>,
    _user: AuthUser,
    Query(q): Query<TaskQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    let tasks = TaskService::list(&db, q.limit)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::to_value(tasks).unwrap()))
}

pub async fn get(
    State(state): State<Arc<ClusterState>>,
    _user: AuthUser,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<crate::services::task::TaskInfo>, AppError> {
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    TaskService::get(&db, &id)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(Json)
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "Task not found".into()))
}
