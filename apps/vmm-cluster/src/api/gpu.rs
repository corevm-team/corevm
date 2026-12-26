use crate::{
    auth::middleware::{require_admin, AppError, AuthUser},
    node_client::NodeClient,
    state::ClusterState,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use std::sync::Arc;
use vmm_core::gpu::GpuCheck;

type Reply = Result<Json<serde_json::Value>, AppError>;

async fn forward(
    state: &ClusterState,
    user: AuthUser,
    id: String,
    check: Option<GpuCheck>,
) -> Reply {
    require_admin(&user)?;
    let client = {
        let node = state
            .nodes
            .get(&id)
            .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "Host not found".into()))?;
        NodeClient::for_migration(&node.address, &node.agent_token).map_err(|_| {
            AppError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot create agent client".into(),
            )
        })?
    };
    client.gpu_probe(check).await.map(Json).map_err(|_| {
        AppError(
            StatusCode::BAD_GATEWAY,
            "Host GPU diagnostics unavailable".into(),
        )
    })
}

pub async fn list(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Reply {
    forward(&state, user, id, None).await
}
pub async fn check(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(q): Json<GpuCheck>,
) -> Reply {
    forward(&state, user, id, Some(q)).await
}
