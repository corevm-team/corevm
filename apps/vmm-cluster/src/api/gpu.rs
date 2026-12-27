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
    let client = admin_client(state, user, &id)?;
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

fn admin_client(state: &ClusterState, user: AuthUser, id: &str) -> Result<NodeClient, AppError> {
    require_admin(&user)?;
    let client = {
        let node = state
            .nodes
            .get(id)
            .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "Host not found".into()))?;
        NodeClient::for_migration(&node.address, &node.agent_token).map_err(|_| {
            AppError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot create agent client".into(),
            )
        })?
    };
    Ok(client)
}

use vmm_core::gpu::{Allocation, AllocationRequest};
type AllocationReply = Result<Json<Allocation>, AppError>;

pub async fn allocation(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path((id, bdf)): Path<(String, String)>,
) -> AllocationReply {
    let reply = change(&state, user, &id, &bdf, None).await?;
    if let Ok(db) = state.db.lock() {
        if let Err(e) = crate::monitoring::gpu(&db, chrono::Utc::now().timestamp(), &id, &bdf, &reply.0) {
            tracing::warn!("Operations GPU sample failed: {e}");
        }
    }
    Ok(reply)
}
pub async fn save(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path((id, bdf)): Path<(String, String)>,
    Json(req): Json<AllocationRequest>,
) -> AllocationReply {
    change(&state, user, &id, &bdf, Some(req)).await
}
async fn change(
    state: &ClusterState,
    user: AuthUser,
    id: &str,
    bdf: &str,
    req: Option<AllocationRequest>,
) -> AllocationReply {
    let client = admin_client(state, user, id)?;
    client
        .gpu_allocation(bdf, req.as_ref())
        .await
        .map(Json)
        .map_err(|status| {
            let msg = match status {
                StatusCode::CONFLICT => "Allocation conflict. Reload the selected host.",
                StatusCode::UNPROCESSABLE_ENTITY => "Invalid VM selection or GPU budgets",
                StatusCode::BAD_REQUEST => "Invalid GPU address",
                StatusCode::NOT_FOUND => "GPU or allocation API not found",
                _ => "Host did not confirm the allocation. Refresh before retrying.",
            };
            AppError(status, msg.into())
        })
}

#[cfg(test)]
#[tokio::test]
async fn dynamic_policy_requires_the_matching_host_reply() {
    use axum::{routing::put, Router};
    use serde_json::{json, Value};
    let address = "0000:01:00.0";
    let agent = Router::new().route(
        "/agent/gpus/{bdf}/allocation",
        put(
            |Path(bdf): Path<String>, Json(mut body): Json<Value>| async move {
                assert_eq!(
                    body["policy"],
                    json!({"mode":"vdrs","vm_ids":["one","two"]})
                );
                let rev = body["revision"].as_u64().unwrap();
                body["revision"] = json!(rev + 1);
                body["bdf"] = json!(bdf);
                body["runtime"] = json!({"state":"pending","sessions":[]});
                body["vms"] = json!([]);
                match rev {
                    1 => body["revision"] = json!(1),
                    2 => body["bdf"] = json!("0000:02:00.0"),
                    3 => body["policy"] = json!({"mode":"off"}),
                    _ => (),
                }
                Json(body)
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = NodeClient::for_migration(
        &format!("http://{}", listener.local_addr().unwrap()),
        "test-only",
    )
    .unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
    for revision in 0..4 {
        let q = AllocationRequest {
            revision,
            policy: vmm_core::gpu::Policy::Vdrs {
                vm_ids: vec!["one".into(), "two".into()],
            },
        };
        let result = client.gpu_allocation(address, Some(&q)).await;
        assert_eq!(result.is_ok(), revision == 0);
    }
    task.abort();
}
