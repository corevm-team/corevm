//! Guided registration uses the same CoreSAN checks as the direct API.
use crate::auth::middleware::{require_admin, AppError, AuthUser};
use crate::services::storage_wizard::{require_coresan, Registration};
use crate::state::ClusterState;
use axum::{extract::State, http::StatusCode, Json};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Deserialize)]
pub struct CheckHostsRequest {
    pub cluster_id: String,
    pub fs_type: String,
}

pub async fn check_hosts(
    State(state): State<Arc<ClusterState>>,
    _user: AuthUser,
    Json(body): Json<CheckHostsRequest>,
) -> Result<Json<Value>, AppError> {
    require_coresan(&body.fs_type).map_err(invalid)?;
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    let hosts = crate::services::host::HostService::list(&db)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let rows = hosts
        .into_iter()
        .filter(|h| h.cluster_id == body.cluster_id)
        .map(|h| {
            let ready = h.status == "online" && h.san_enabled && !h.san_node_id.is_empty();
            json!({"host_id":h.id,"hostname":h.hostname,"ready":ready,"san_node_id":h.san_node_id,
            "installed":if ready { vec!["CoreSAN"] } else {vec![]},
            "missing":if ready {vec![]} else {vec!["CoreSAN"]}})
        })
        .collect();
    Ok(Json(Value::Array(rows)))
}

fn invalid(message: String) -> AppError {
    AppError(StatusCode::BAD_REQUEST, message)
}

pub async fn install_packages(user: AuthUser) -> Result<Json<Value>, AppError> {
    require_admin(&user)?;
    Err(AppError(
        StatusCode::GONE,
        "Use the appliance to enable CoreSAN. Registration never installs host packages.".into(),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WizardConfig {
    pub fs_type: String,
    pub cluster_id: String,
    pub datastore_name: String,
    pub host_ids: Vec<String>,
    pub mount_path: String,
    pub coresan_volume_id: String,
    pub coresan_volume_name: String,
}

pub async fn setup(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Json(config): Json<WizardConfig>,
) -> Result<Json<Value>, AppError> {
    require_admin(&user)?;
    if config.mount_path != format!("/vmm/san/{}", config.coresan_volume_name) {
        return Err(invalid("CoreSAN volume name and path do not match".into()));
    }
    let request = Registration {
        name: config.datastore_name,
        store_type: config.fs_type,
        mount_source: format!("coresan://{}", config.coresan_volume_id),
        mount_path: config.mount_path,
        mount_opts: String::new(),
        host_ids: Some(config.host_ids),
        cluster_id: config.cluster_id,
    };
    let id = request.register(&state, user.id).await.map_err(invalid)?;
    Ok(Json(json!({"ok":true,"id":id,"steps":[
        {"label":"Verified CoreSAN volume on selected hosts","status":"done"},
        {"label":"Registered datastore","status":"done"}
    ]})))
}
