//! Agent registration/deregistration handlers.
//!
//! Called by vmm-cluster to register this node as a managed agent.

use axum::{Json, extract::State};
use axum::http::StatusCode;
use std::sync::Arc;
use crate::state::AppState;
use crate::auth::middleware::AppError;
use vmm_core::cluster::{AgentRegisterRequest, AgentRegisterResponse, ManagedNodeConfig, AgentResponse};

/// POST /agent/register — Register this node with a cluster.
/// Does NOT require agent auth (the cluster doesn't have a token yet).
/// The cluster has already verified admin credentials via /api/auth/login.
pub async fn register(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AgentRegisterRequest>,
) -> Result<Json<AgentRegisterResponse>, AppError> {
    // Check if already managed
    {
        let managed = state.managed_config.lock()
            .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "Lock error".into()))?;
        if managed.is_some() {
            return Err(AppError(StatusCode::CONFLICT, "Already managed by a cluster".into()));
        }
    }

    let config = ManagedNodeConfig {
        managed: true,
        cluster_id: req.cluster_id,
        cluster_url: req.cluster_url,
        agent_token: req.agent_token,
        node_id: req.node_id.clone(),
        san_secret: req.san_secret.clone(),
    };

    // Persist to disk
    let config_path = state.config.vms.config_dir.join("cluster.json");
    let json = serde_json::to_string_pretty(&config)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    std::fs::write(&config_path, &json)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Cannot save cluster config: {}", e)))?;
    // cluster.json carries the agent_token + CoreSAN secret — restrict to owner-only (best-effort).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!("Could not restrict permissions on {}: {}", config_path.display(), e);
        }
    }

    tracing::info!("Registered with cluster: node_id={}", req.node_id);

    // Set in-memory state
    {
        let mut managed = state.managed_config.lock()
            .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "Lock error".into()))?;
        *managed = Some(config);
    }

    // Apply the cluster-issued CoreSAN secret to the local vmm-san (best-effort, fail-soft).
    // A failure here must NOT fail enrollment — the secret is already persisted to cluster.json
    // and will be applied on the next vmm-san start.
    if !req.san_secret.is_empty() {
        // (a) Hot-swap the in-memory secret used by this server's own loopback calls.
        state.san_secret.store(std::sync::Arc::new(req.san_secret.clone()));

        // (b) Write the secret (and our UI-JWT secret) into the local vmm-san config so
        //     vmm-san picks it up on reload.
        match apply_san_secret_to_local_config(
            "/etc/vmm/vmm-san.toml",
            &req.san_secret,
            &state.jwt_secret,
        ) {
            Ok(()) => tracing::info!("Applied cluster CoreSAN secret to local vmm-san config"),
            Err(e) => tracing::warn!("Could not update local vmm-san config: {}", e),
        }

        // (c) Signal vmm-san to hot-reload its config (SIGHUP). Best-effort.
        match std::process::Command::new("pkill")
            .args(["-HUP", "-x", "vmm-san"])
            .status()
        {
            Ok(_) => tracing::info!("Signaled vmm-san to reload (SIGHUP)"),
            Err(e) => tracing::warn!("Could not signal vmm-san to reload: {}", e),
        }
    }

    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    Ok(Json(AgentRegisterResponse {
        node_id: req.node_id,
        hostname,
        version: env!("CARGO_PKG_VERSION").to_string(),
    }))
}

/// Write the shared CoreSAN secret and UI-JWT secret into the local vmm-san config file.
///
/// Parses the existing TOML (preserving other settings), sets `[peer].secret` and
/// `[auth].jwt_secret` (creating the tables if absent), and writes it back. vmm-san
/// re-reads this file on SIGHUP. Returns an error (logged by the caller) if the file
/// is missing or cannot be read/parsed/written — enrollment continues regardless.
fn apply_san_secret_to_local_config(
    path: &str,
    san_secret: &str,
    jwt_secret: &str,
) -> std::io::Result<()> {
    // If vmm-san isn't installed/configured on this node, skip without erroring.
    if !std::path::Path::new(path).exists() {
        tracing::info!("vmm-san config {} not present — skipping local secret apply", path);
        return Ok(());
    }

    let content = std::fs::read_to_string(path)?;
    let mut doc: toml::Value = toml::from_str(&content)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

    // Ensure the top-level document is a table.
    let table = doc.as_table_mut().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "vmm-san config is not a TOML table")
    })?;

    // [peer].secret = <san_secret>
    let peer = table
        .entry("peer".to_string())
        .or_insert_with(|| toml::Value::Table(toml::value::Table::new()));
    if let Some(peer_tbl) = peer.as_table_mut() {
        peer_tbl.insert("secret".to_string(), toml::Value::String(san_secret.to_string()));
    }

    // [auth].jwt_secret = <local vmm-server jwt secret>
    let auth = table
        .entry("auth".to_string())
        .or_insert_with(|| toml::Value::Table(toml::value::Table::new()));
    if let Some(auth_tbl) = auth.as_table_mut() {
        auth_tbl.insert("jwt_secret".to_string(), toml::Value::String(jwt_secret.to_string()));
    }

    let serialized = toml::to_string(&doc)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    std::fs::write(path, serialized)?;
    // The file now holds the shared CoreSAN secret — restrict to owner-only (best-effort).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// POST /agent/deregister — Remove this node from cluster management.
pub async fn deregister(
    State(state): State<Arc<AppState>>,
    _agent: crate::agent::auth::AgentAuth,
) -> Result<Json<AgentResponse>, AppError> {
    // Remove persistent config
    let config_path = state.config.vms.config_dir.join("cluster.json");
    let _ = std::fs::remove_file(&config_path);

    // Clear in-memory state
    {
        let mut managed = state.managed_config.lock()
            .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "Lock error".into()))?;
        *managed = None;
    }

    tracing::info!("Deregistered from cluster — returning to standalone mode");
    Ok(Json(AgentResponse::ok()))
}
