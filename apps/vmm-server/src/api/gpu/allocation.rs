use super::*;
use crate::{state::AppState, vm::allocation};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::get,
    Router,
};
use std::sync::Arc;
use vmm_core::gpu::{valid_bdf, Allocation, AllocationRequest, Policy};
type Response = Result<Json<Allocation>, AppError>;

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/system/gpus/{bdf}/allocation", get(show).put(save))
        .route(
            "/agent/gpus/{bdf}/allocation",
            get(agent_show).put(agent_save),
        )
}

async fn show(
    user: AuthUser,
    State(state): State<Arc<AppState>>,
    Path(bdf): Path<String>,
) -> Response {
    require_admin(&user)?;
    apply(state, bdf, None).await
}
async fn save(
    user: AuthUser,
    State(state): State<Arc<AppState>>,
    Path(bdf): Path<String>,
    Json(req): Json<AllocationRequest>,
) -> Response {
    require_admin(&user)?;
    apply(state, bdf, Some(req)).await
}
async fn agent_show(
    _: AgentAuth,
    State(state): State<Arc<AppState>>,
    Path(bdf): Path<String>,
) -> Response {
    apply(state, bdf, None).await
}
async fn agent_save(
    _: AgentAuth,
    State(state): State<Arc<AppState>>,
    Path(bdf): Path<String>,
    Json(req): Json<AllocationRequest>,
) -> Response {
    apply(state, bdf, Some(req)).await
}

async fn apply(state: Arc<AppState>, bdf: String, req: Option<AllocationRequest>) -> Response {
    if !valid_bdf(&bdf) {
        return Err(AppError(
            StatusCode::BAD_REQUEST,
            "Invalid PCI address".into(),
        ));
    }
    // Reads and removal must remain available when the card has disappeared.
    let capacity = match req.as_ref().map(|r| &r.policy) {
        None | Some(Policy::Off {}) => None,
        Some(_) => {
            let host = inventory::discover().await?;
            let mut cards = host.devices.iter().filter(|d| d.bdf == bdf);
            let card = cards
                .next()
                .ok_or(AppError(StatusCode::NOT_FOUND, "DeviceNotFound".into()))?;
            if cards.next().is_some() {
                return Err(AppError(StatusCode::CONFLICT, "AmbiguousDevice".into()));
            }
            card.vram_bytes
        }
    };
    tokio::task::spawn_blocking(move || {
        let mut db = state.db.lock().map_err(|_| allocation::unavailable())?;
        allocation::access(&mut db, &bdf, req, capacity).map(Json)
    })
    .await
    .map_err(|_| allocation::unavailable())?
}

#[cfg(test)]
#[tokio::test]
#[ignore = "read the PCI inventory and exercise policy storage in a private in-memory DB"]
async fn live_inventory_and_private_policy_round_trip() {
    use std::sync::Mutex;
    use vmm_core::cluster::ManagedNodeConfig;
    let db = rusqlite::Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch("INSERT INTO vms(id,name,config_json,owner_id) VALUES('a','Debian','{}',1),('b','Windows','{}',1)").unwrap();
    let state = Arc::new(AppState {
        db: Mutex::new(db),
        vms: Default::default(),
        config: Default::default(),
        jwt_secret: "fixture".into(),
        started_at: std::time::Instant::now(),
        managed_config: Mutex::new(None),
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = crate::api::router().with_state(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let admin =
        crate::auth::jwt::create_access_token(1, "test", "admin", &state.jwt_secret, 1).unwrap();
    let operator =
        crate::auth::jwt::create_access_token(1, "test", "operator", &state.jwt_secret, 1).unwrap();
    let bdf = std::env::var("COREVM_TEST_GPU_BDF").unwrap();
    let url = format!("{base}/api/system/gpus/{bdf}/allocation");
    let policy = json!({"mode":"vdrs","vm_ids":["a","b"]});
    let body = json!({"revision":0,"policy":policy});
    let save = |token: &str| client.put(&url).bearer_auth(token).json(&body);
    assert_eq!(save(&operator).send().await.unwrap().status(), 403);
    let response = save(&admin)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response["policy"], policy);
    assert_eq!(response["runtime"]["state"], "pending");
    assert_eq!(response["revision"], 1);
    assert_eq!(save(&admin).send().await.unwrap().status(), 409);
    *state.managed_config.lock().unwrap() = Some(ManagedNodeConfig {
        managed: true,
        cluster_id: "test".into(),
        cluster_url: String::new(),
        agent_token: "test-only".into(),
        node_id: "b".into(),
    });
    let agent = format!("{base}/agent/gpus/{bdf}/allocation");
    let read = client
        .get(&agent)
        .header("X-Agent-Token", "test-only")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(read, response);
    let fixed = json!({"mode":"fixed","assignments":[{"vm_id":"a","time_percent":30,"vram_bytes":8388608},{"vm_id":"b","time_percent":65,"vram_bytes":16777216}]});
    let actual = client
        .put(&agent)
        .header("X-Agent-Token", "test-only")
        .json(&json!({"revision":1,"policy":fixed}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(actual["revision"], 2);
    assert_eq!(actual["policy"], fixed);
    server.abort();
}
