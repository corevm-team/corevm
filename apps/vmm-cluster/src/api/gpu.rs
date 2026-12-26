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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::post, Router};
    use serde_json::{json, Value};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn cluster_plan_preserves_separate_budgets_and_host_response() {
        let request = json!({"mode":"corevm_vgpu", "bdf":"0000:01:00.0", "assignments":[
            {"vm_id":"a","time_percent":15,"vram_bytes":4294967296u64},
            {"vm_id":"b","time_percent":86,"vram_bytes":1073741824u64}
        ]});
        let response = json!({"planning_only":true,"total_time_percent":101,
            "total_vram_bytes":5368709120u64,"blockers":["TimeOverbooked"]});
        let expected = request.clone();
        let reply = response.clone();
        let agent = Router::new().route(
            "/agent/gpus/check",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(headers["x-agent-token"], "test-agent");
                    assert_eq!(body, expected);
                    Json(reply)
                },
            ),
        );
        let (state, _) = crate::engine::ha::tests::fixture();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        {
            let mut node = state.nodes.get_mut("b").unwrap();
            node.address = format!("http://{}", listener.local_addr().unwrap());
            node.agent_token = "test-agent".into();
        }
        let agent = tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
        let token = crate::auth::jwt::create_access_token(1, "test", "admin", &state.jwt_secret, 1)
            .unwrap();
        let cluster = crate::api::router().with_state(Arc::new(state));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/api/hosts/b/gpus/check",
            listener.local_addr().unwrap()
        );
        let cluster = tokio::spawn(async move { axum::serve(listener, cluster).await.unwrap() });
        let actual = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url)
            .bearer_auth(token)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(actual.status(), StatusCode::OK);
        assert_eq!(actual.json::<Value>().await.unwrap(), response);
        cluster.abort();
        agent.abort();
    }
}
