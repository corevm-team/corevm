//! Live, host-local diagnostic only. Never substitutes for a durable,
//! start-bound source witness, a transfer fence or a reservation.
use super::auth::AgentAuth;
use crate::{
    auth::middleware::AppError,
    state::AppState,
    vm::allocation::{snapshot, unavailable},
};
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/agent/vms/{id}/gpu-assignment", get(show))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Source,
    Target,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    cluster_id: String,
    host_id: String,
    role: Role,
}

#[derive(Serialize)]
struct Reply {
    version: u8,
    vm_id: String,
    #[serde(flatten)]
    binding: Binding,
    #[serde(flatten)]
    snapshot: snapshot::Snapshot,
}

async fn show(
    _: AgentAuth,
    State(state): State<Arc<AppState>>,
    Path(vm_id): Path<String>,
    Query(binding): Query<Binding>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, AppError> {
    for id in [&vm_id, &binding.cluster_id, &binding.host_id] {
        if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) || id.contains('/')
        {
            return Err(AppError(StatusCode::BAD_REQUEST, "Invalid identity".into()));
        }
    }
    let reply = tokio::task::spawn_blocking(move || {
        let mut db = state.db.lock().map_err(|_| unavailable())?;
        // AgentAuth ran before waiting for SQLite. Recheck under the current
        // registration and keep it stable until the read transaction ends.
        let guard = state.managed_config.try_lock().map_err(|_| unavailable())?;
        let current = guard.as_ref().ok_or_else(unavailable)?;
        let mut tokens = headers.get_all("x-agent-token").iter();
        if !current.managed
            || current.agent_token.is_empty()
            || tokens.next().and_then(|v| v.to_str().ok()) != Some(current.agent_token.as_str())
            || tokens.next().is_some()
        {
            return Err(AppError(
                StatusCode::FORBIDDEN,
                "Invalid registration".into(),
            ));
        }
        if current.cluster_id != binding.cluster_id || current.node_id != binding.host_id {
            return Err(AppError(
                StatusCode::CONFLICT,
                "Registration mismatch".into(),
            ));
        }
        let snapshot = snapshot::read(&mut db, &vm_id)?;
        if matches!(binding.role, Role::Source) && !snapshot.defined {
            return Err(AppError(StatusCode::CONFLICT, "Unknown source VM".into()));
        }
        Ok(Reply {
            version: 1,
            vm_id,
            binding,
            snapshot,
        })
    })
    .await
    .map_err(|_| unavailable())??;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(reply)))
}

#[cfg(test)]
mod tests;
