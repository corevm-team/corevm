//! Agent API handlers — executed on behalf of the cluster.
//!
//! These handlers are thin wrappers that delegate to existing services.
//! All require AgentAuth (X-Agent-Token validation).

use axum::{Json, extract::{State, Path}};
use axum::http::StatusCode;
use std::sync::Arc;
use crate::state::AppState;
use crate::auth::middleware::AppError;
use crate::agent::auth::AgentAuth;
use vmm_core::cluster::*;

// A failed start may exit before the watcher has joined the VM thread.
// Neither that interval nor a missing runtime is a running confirmation.
fn reported_state(vm: &crate::state::VmInstance) -> String {
    if vm.state == crate::state::VmState::Running {
        if vm.vm_thread.as_ref().is_none_or(|t| t.is_finished())
            || vm.control.as_ref().is_none_or(|c| c.is_exited())
        {
            return "stopping".into();
        }
    }
    format!("{:?}", vm.state).to_lowercase()
}

/// GET /agent/status — Full host status (heartbeat payload).
pub async fn status(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
) -> Result<Json<HostStatus>, AppError> {
    let node_id = {
        let managed = state.managed_config.lock()
            .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "Lock error".into()))?;
        managed.as_ref().map(|c| c.node_id.clone()).unwrap_or_default()
    };

    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    let (total_ram, free_ram) = get_memory_mb();
    let cpu_usage = get_cpu_usage();

    // Collect VM states with uptime
    let vms: Vec<AgentVmStatus> = state.vms.iter().map(|entry| {
        let vm = entry.value();
        AgentVmStatus {
            id: vm.id.clone(),
            state: reported_state(vm),
            cpu_usage_pct: 0.0, // Per-VM CPU tracking not yet available from libcorevm
            ram_used_mb: vm.config.ram_mb,
            uptime_secs: vm.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        }
    }).collect();

    // Collect datastore mount status from managed config
    let datastores = collect_datastore_status(&state);

    Ok(Json(HostStatus {
        node_id,
        hostname,
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        hardware: HostHardwareInfo {
            cpu_model: get_cpu_model(),
            cpu_cores: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1),
            cpu_threads: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1),
            total_ram_mb: total_ram,
            hw_virtualization: libcorevm::ffi::corevm_has_hw_support() != 0,
        },
        free_ram_mb: free_ram,
        cpu_usage_pct: cpu_usage,
        vms,
        datastores,
        san: query_coresan_status().await,
    }))
}

/// Query local CoreSAN daemon for status (if running).
async fn query_coresan_status() -> Option<vmm_core::cluster::CoreSanNodeStatus> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build().ok()?;

    let resp = client.get("http://127.0.0.1:7443/api/status")
        .send().await.ok()?;

    if !resp.status().is_success() {
        return None;
    }

    resp.json().await.ok()
}

/// GET /agent/hardware — Static hardware info.
pub async fn hardware(
    _agent: AgentAuth,
) -> Json<HostHardwareInfo> {
    let (total_ram, _) = get_memory_mb();
    Json(HostHardwareInfo {
        cpu_model: get_cpu_model(),
        cpu_cores: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1),
        cpu_threads: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1),
        total_ram_mb: total_ram,
        hw_virtualization: libcorevm::ffi::corevm_has_hw_support() != 0,
    })
}

/// GET /agent/vms — List all VMs on this host.
pub async fn list_vms(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
) -> Json<Vec<AgentVmStatus>> {
    let vms: Vec<AgentVmStatus> = state.vms.iter().map(|entry| {
        let vm = entry.value();
        AgentVmStatus {
            id: vm.id.clone(),
            state: reported_state(vm),
            cpu_usage_pct: 0.0,
            ram_used_mb: vm.config.ram_mb,
            uptime_secs: 0,
        }
    }).collect();
    Json(vms)
}

/// GET /agent/vms/{id}/screenshot — Framebuffer screenshot.
pub async fn screenshot(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Path(id): Path<String>,
) -> Result<axum::response::Response, AppError> {
    use axum::response::IntoResponse;

    let vm = state.vms.get(&id)
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "VM not found".into()))?;
    let fb = vm.framebuffer.as_ref()
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "No framebuffer".into()))?
        .clone();
    drop(vm);

    let fb_lock = fb.lock().map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "FB lock".into()))?;
    if fb_lock.width == 0 || fb_lock.height == 0 || fb_lock.pixels.is_empty() {
        return Err(AppError(StatusCode::NOT_FOUND, "No framebuffer data".into()));
    }

    let mut png_buf: Vec<u8> = Vec::new();
    {
        use image::ImageEncoder;
        let encoder = image::codecs::png::PngEncoder::new(&mut png_buf);
        encoder.write_image(&fb_lock.pixels, fb_lock.width, fb_lock.height, image::ExtendedColorType::Rgba8)
            .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("PNG encode: {}", e)))?;
    }

    Ok(([(axum::http::header::CONTENT_TYPE, "image/png")], png_buf).into_response())
}

/// GET /agent/storage/pools — List storage pools.
pub async fn list_storage_pools(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
) -> Result<Json<serde_json::Value>, AppError> {
    let db = state.db.lock().map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    let pools = crate::services::storage::StorageService::list_pools(&db)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::to_value(pools).unwrap()))
}

/// POST /agent/vms/provision — Create/provision a VM on this host.
pub async fn provision_vm(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Json(req): Json<ProvisionVmRequest>,
) -> Result<Json<ProvisionVmResponse>, AppError> {
    let config: vmm_core::config::VmConfig = serde_json::from_value(req.config)
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, format!("Invalid VM config: {}", e)))?;

    install_vm(&state, &req.vm_id, config)?;
    Ok(Json(ProvisionVmResponse {
        vm_id: req.vm_id,
        success: true,
        error: None,
    }))
}

fn install_vm(
    state: &AppState,
    id: &str,
    config: vmm_core::config::VmConfig,
) -> Result<(), AppError> {
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    check_unfenced(&db, id)?;
    if state.vms.contains_key(id) {
        return Err(conflict("VM already exists"));
    }
    insert_definition(&db, id, &config)?;
    publish_stopped(state, id, config);
    Ok(())
}

fn insert_definition(
    db: &rusqlite::Connection,
    id: &str,
    config: &vmm_core::config::VmConfig,
) -> Result<(), AppError> {
    let config_json = serde_json::to_string(&config)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if db
        .execute(
            "INSERT INTO vms (id, name, config_json, owner_id) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, &config.name, &config_json, 1],
        )
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        != 1
    {
        return Err(conflict("VM definition not inserted"));
    }
    Ok(())
}

fn publish_stopped(state: &AppState, id: &str, config: vmm_core::config::VmConfig) {
    // Add to in-memory state
    state.vms.insert(
        id.to_owned(),
        crate::state::VmInstance {
            id: id.to_owned(),
            config,
            state: crate::state::VmState::Stopped,
            vm_handle: None,
            control: None,
            framebuffer: None,
            serial_tx: None,
            vm_thread: None,
            started_at: None,
        },
    );
}

/// POST /agent/vms/{id}/start — Start a VM.
pub async fn start_vm(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Path(id): Path<String>,
) -> Result<Json<AgentResponse>, AppError> {
    use crate::state::VmState;

    // Keep the reservation through publication even if the HTTP caller times out.
    tokio::task::spawn_blocking(move || {
        let db = state.db.lock().map_err(|_| conflict("DB lock"))?;
        check_unfenced(&db, &id)?;
        let mut vm = state
            .vms
            .get_mut(&id)
            .ok_or_else(|| conflict("VM not found"))?;
        ensure_stopped(&vm)?;
        crate::vm::manager::check_managed_images(&vm.config)
            .map_err(|e| AppError(StatusCode::CONFLICT, e))?;
        #[cfg(all(feature = "linux", target_os = "linux"))]
        let gpu = crate::vm::allocation::reserve(&db, &id).map_err(|e| conflict(&e))?;
        drop(db);
        #[cfg(all(feature = "linux", target_os = "linux"))]
        let running = crate::vm::allocation::start_assigned(&vm.config, &state.config.vms.bios_search_paths, gpu)
            .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        #[cfg(not(all(feature = "linux", target_os = "linux")))]
        let running = crate::vm::manager::start_vm(&vm.config, &state.config.vms.bios_search_paths)
            .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        vm.state = VmState::Running;
        vm.vm_handle = Some(running.handle);
        vm.control = Some(running.control);
        vm.framebuffer = Some(running.framebuffer);
        vm.serial_tx = Some(running.serial_tx);
        vm.vm_thread = Some(running.thread);
        vm.started_at = Some(std::time::Instant::now());
        drop(vm);

        // A control exit notification precedes the final cache flush and destroy.
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let Some(mut vm) = state.vms.get_mut(&id) else {
                    return;
                };
                let Some(thread) = vm.vm_thread.as_ref() else {
                    return;
                };
                if !thread.is_finished() {
                    continue;
                }
                if vm.vm_thread.take().unwrap().join().is_err() {
                    tracing::error!("VM {id} thread panicked during shutdown");
                    vm.state = VmState::Stopping;
                    return;
                }
                vm.state = VmState::Stopped;
                vm.vm_handle = None;
                vm.control = None;
                vm.framebuffer = None;
                vm.serial_tx = None;
                vm.started_at = None;
                return;
            }
        });
        Ok(Json(AgentResponse::ok()))
    })
    .await
    .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

/// POST /agent/vms/{id}/stop — Graceful stop.
pub async fn stop_vm(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Path(id): Path<String>,
) -> Result<Json<AgentResponse>, AppError> {
    use crate::state::VmState;

    let mut vm = state
        .vms
        .get_mut(&id)
        .ok_or_else(|| conflict("VM not found"))?;
    if vm.state != VmState::Running {
        return Err(conflict("VM is not running"));
    }
    vm.control
        .as_ref()
        .ok_or_else(|| conflict("Missing VM control"))?
        .request_stop();
    vm.state = VmState::Stopping;
    Ok(Json(AgentResponse::ok()))
}

/// POST /agent/vms/{id}/force-stop — Hard stop.
pub async fn force_stop_vm(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Path(id): Path<String>,
) -> Result<Json<AgentResponse>, AppError> {
    use crate::state::VmState;

    if let Some(mut vm) = state.vms.get_mut(&id) {
        if let Some(ref control) = vm.control {
            control.set_exit_reason("Force stopped by cluster".into());
            control.set_exited();
        }
        if vm.state != VmState::Stopped {
            vm.state = VmState::Stopping;
        }
    }
    Ok(Json(AgentResponse::ok()))
}

/// POST /agent/vms/{id}/destroy — Remove VM completely.
pub async fn destroy_vm(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Path(id): Path<String>,
) -> Result<Json<AgentResponse>, AppError> {
    let db = state.db.lock().map_err(|_| conflict("DB lock"))?;
    check_unfenced(&db, &id)?;
    if let Some(vm) = state.vms.get(&id) {
        ensure_stopped(&vm)?;
    }
    db.execute("DELETE FROM vms WHERE id = ?1", [&id])
        .map_err(db_error)?;
    state.vms.remove(&id);
    Ok(Json(AgentResponse::ok()))
}

/// PUT /agent/vms/{id}/config — Update VM configuration.
pub async fn update_vm_config(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Path(id): Path<String>,
    Json(config): Json<serde_json::Value>,
) -> Result<Json<AgentResponse>, AppError> {
    let vm_config: vmm_core::config::VmConfig = serde_json::from_value(config.clone())
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, format!("Invalid config: {}", e)))?;

    // Update in local DB
    let config_json = serde_json::to_string(&vm_config)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let db = state.db.lock().map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    check_unfenced(&db, &id)?;
    db.execute(
        "UPDATE vms SET config_json = ?1, name = ?2 WHERE id = ?3",
        rusqlite::params![&config_json, &vm_config.name, &id],
    ).map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Update in memory
    if let Some(mut vm) = state.vms.get_mut(&id) {
        vm.config = vm_config;
    }

    Ok(Json(AgentResponse::ok()))
}

/// Old controllers must never be able to mount a foreign datastore on a CoreSAN node.
pub async fn legacy_storage_mount(_agent: AgentAuth) -> Result<Json<AgentResponse>, AppError> {
    Err(AppError(StatusCode::GONE, "CoreSAN uses the native disk service. Filesystem mount operations are disabled.".into()))
}

/// POST /agent/storage/create-disk — Create a disk image.
pub async fn create_disk(
    _agent: AgentAuth,
    Json(req): Json<CreateDiskRequest>,
) -> Result<Json<AgentResponse>, AppError> {
    // Create parent directory if needed
    if let Some(parent) = std::path::Path::new(&req.path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Create raw disk image (sparse file)
    let f = std::fs::File::create(&req.path)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Cannot create disk: {}", e)))?;
    f.set_len(req.size_bytes)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Cannot set disk size: {}", e)))?;

    Ok(Json(AgentResponse::ok()))
}

/// DELETE /agent/storage/delete-disk — Delete a disk image.
pub async fn delete_disk(
    _agent: AgentAuth,
    Json(path): Json<String>,
) -> Result<Json<AgentResponse>, AppError> {
    std::fs::remove_file(&path)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Cannot delete disk: {}", e)))?;
    Ok(Json(AgentResponse::ok()))
}

// ── Network / Bridge Management ─────────────────────────────────────────

/// POST /agent/network/bridge/setup — Create a bridge (+ optional VXLAN).
pub async fn setup_bridge(
    _agent: AgentAuth,
    Json(req): Json<vmm_core::cluster::SetupBridgeRequest>,
) -> Result<Json<AgentResponse>, AppError> {
    crate::api::network::setup_bridge(&req)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(AgentResponse::ok()))
}

/// POST /agent/network/bridge/teardown — Remove a bridge.
pub async fn teardown_bridge(
    _agent: AgentAuth,
    Json(req): Json<vmm_core::cluster::TeardownBridgeRequest>,
) -> Result<Json<AgentResponse>, AppError> {
    crate::api::network::teardown_bridge(&req.bridge_name)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(AgentResponse::ok()))
}

// ── viSwitch Management ────────────────────────────────────────────────

/// POST /agent/network/viswitch/setup — Create a viSwitch (bridge + bond + uplinks).
pub async fn setup_viswitch(
    _agent: AgentAuth,
    Json(req): Json<vmm_core::cluster::SetupViSwitchRequest>,
) -> Result<Json<AgentResponse>, AppError> {
    crate::api::network::setup_viswitch(&req)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(AgentResponse::ok()))
}

/// POST /agent/network/viswitch/teardown — Remove a viSwitch.
pub async fn teardown_viswitch(
    _agent: AgentAuth,
    Json(req): Json<vmm_core::cluster::TeardownViSwitchRequest>,
) -> Result<Json<AgentResponse>, AppError> {
    crate::api::network::teardown_viswitch(&req.bridge_name)
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(AgentResponse::ok()))
}

/// GET /agent/network/interfaces — list host network interfaces.
pub async fn network_interfaces(
    _agent: AgentAuth,
) -> Result<Json<serde_json::Value>, AppError> {
    let ifaces = crate::api::network::list_interfaces_raw()
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::to_value(ifaces).unwrap()))
}

/// POST /agent/network/configure-ip — Set static IP or enable DHCP on a NIC.
pub async fn configure_nic_ip(
    _agent: AgentAuth,
    Json(req): Json<crate::api::network::NicIpConfigRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let result = crate::api::network::configure_nic_ip(&req)
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(serde_json::to_value(result).unwrap()))
}

// ── Direct Host-to-Host Migration ───────────────────────────────────────

// The previous sender posted raw bytes to an authenticated JSON endpoint.
// Never stop a VM or accept a partial disk using that protocol.
pub async fn migration_send(_agent: AgentAuth) -> Result<Json<AgentResponse>, AppError> {
    Err(AppError(
        StatusCode::NOT_IMPLEMENTED,
        "Direct disk transfer unsupported".into(),
    ))
}

fn conflict(message: &str) -> AppError {
    AppError(StatusCode::CONFLICT, message.to_owned())
}

fn db_error(e: rusqlite::Error) -> AppError {
    AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn ensure_stopped(vm: &crate::state::VmInstance) -> Result<(), AppError> {
    if vm.state != crate::state::VmState::Stopped
        || vm.vm_thread.is_some()
        || vm.control.is_some()
        || vm.vm_handle.is_some()
    {
        return Err(conflict("VM has not fully stopped"));
    }
    Ok(())
}

// Local start interlock survives agent restarts. This is not a storage lease.
pub(crate) fn check_unfenced(db: &rusqlite::Connection, id: &str) -> Result<(), AppError> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS migration_fences(vm_id TEXT PRIMARY KEY, task TEXT NOT NULL)",
    )
    .map_err(db_error)?;
    if local_fence(db, id)? != ColdFence::Clear {
        return Err(conflict("Source fenced or migration state inconsistent"));
    }
    Ok(())
}

// A missing lock row must not silently undo an acknowledged fence.
fn local_fence(db: &rusqlite::Connection, id: &str) -> Result<ColdFence, AppError> {
    use rusqlite::OptionalExtension;
    let exists = |name: &str| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=?1)",
            [name],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db_error)
    };
    if !exists("migration_fences")? {
        return Ok(ColdFence::Unknown);
    }
    let fence = db
        .query_row(
            "SELECT task FROM main.migration_fences WHERE vm_id=?1",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(db_error)?;
    if exists("migration_receipts")? {
        let receipt = db
            .query_row(
                "SELECT task FROM main.migration_receipts WHERE vm_id=?1 AND phase IN ('fenced','close_intent','closed')",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(db_error)?;
        if receipt.is_some() && receipt != fence {
            return Ok(ColdFence::Unknown);
        }
    }
    Ok(match fence {
        Some(task) if !task.trim().is_empty() => ColdFence::Held { task },
        Some(_) => ColdFence::Unknown,
        None => ColdFence::Clear,
    })
}

#[derive(serde::Deserialize)]
pub struct MigrationStatusQuery {
    slots: Option<String>,
    receipt: Option<String>,
    task: Option<String>,
}

fn local_receipt(
    db: &rusqlite::Connection,
    cluster: &str,
    node: &str,
    id: &str,
) -> Result<Option<ColdAck>, AppError> {
    use rusqlite::OptionalExtension;
    let exists:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='migration_receipts')",[],|r|r.get(0)).map_err(db_error)?;
    if !exists {
        return Ok(None);
    }
    let mut stmt=db.prepare("SELECT task,phase,binding FROM main.migration_receipts WHERE vm_id=?1 AND phase!='obsolete'").map_err(db_error)?;
    let row = stmt
        .query_row([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .optional()
        .map_err(db_error)?;
    let Some((task, phase, binding)) = row else {
        return Ok(None);
    };
    let identity: serde_json::Value =
        serde_json::from_str(&binding).map_err(|_| conflict("Invalid migration receipt"))?;
    if identity[0] != cluster
        || identity[1] != node
        || identity[2] != id
        || cluster.trim().is_empty()
    {
        return Err(conflict("Migration receipt registration mismatch"));
    }
    let cold_v1 = match phase.as_str() {
        "source_checked" | "live_checked" | "source_pending" | "close_intent" | "closed"
        | "target_pending" | "target_bound" | "target_checked" | "target_start_intent" => return Ok(None),
        "installed" | "installed_bound" => ColdAction::Install,
        "retired" => ColdAction::Retire,
        "fenced" => ColdAction::Fence,
        _ => return Err(conflict("Invalid migration phase")),
    };
    Ok(Some(ColdAck {
        task,
        cold_v1,
        vm: id.to_owned(),
        node: node.to_owned(),
    }))
}

fn checkpoint_pending(db: &rusqlite::Connection, id: &str) -> Result<bool, AppError> {
    let exists = |name: &str| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=?1)",
            [name],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db_error)
    };
    if !exists("migration_receipts")? {
        return Ok(false);
    }
    let pending = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM migration_receipts WHERE vm_id=?1
         AND phase IN ('source_pending','target_pending','target_bound','installed_bound','target_start_intent'))",
            [id],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db_error)?;
    let legacy = exists("migration_stop_bindings")? && db.query_row(
        "SELECT EXISTS(SELECT 1 FROM migration_receipts r JOIN migration_stop_bindings b ON b.task=r.task
         WHERE r.vm_id=?1 AND r.phase='installed')",
        [id], |r| r.get::<_,bool>(0)).map_err(db_error)?;
    Ok(pending || legacy)
}

// Only an observed journal can report an explicit negative. Older agents
// and incomplete slot evidence must not appear clear to a reader.
fn observed_handoff(
    db: &rusqlite::Connection,
    id: &str,
    incomplete: bool,
) -> Result<Option<bool>, AppError> {
    if checkpoint_pending(db, id)? {
        return Ok(Some(true));
    }
    let complete: bool = db
        .query_row(
            "SELECT count(*)=2 FROM main.sqlite_schema WHERE type='table'
             AND name IN ('migration_receipts','migration_stop_bindings')",
            [],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !complete || incomplete {
        return Ok(None);
    }
    // Neither an intent nor a local CLOSE confirms source fencing. Even
    // with an intact schema a lost lock row cannot establish a clear writer.
    let closing: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.migration_receipts
             WHERE vm_id=?1 AND phase IN ('close_intent','closed'))",
            [id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    Ok(Some(closing))
}

// A receipt survives restart, but by itself does not prove that the loaded
// definition and the durable stop checkpoint still describe the same disks.
fn observed_slots(
    state: &AppState,
    db: &rusqlite::Connection,
    ack: &ColdAck,
) -> Result<ColdSlotBinding, AppError> {
    let invalid = || conflict("CoreSAN checkpoint or disk slot order requires review");
    let (phase, raw): (String, String) = db
        .query_row(
            "SELECT phase,binding FROM migration_receipts WHERE task=?1 AND vm_id=?2",
            [&ack.task, &ack.vm],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| invalid())?;
    let fields: serde_json::Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
    let grant = &fields[5];
    let role = if ack.cold_v1 == ColdAction::Install {
        "target"
    } else {
        "source"
    };
    if fields.as_array().is_none_or(|v| v.len() != 6) || grant[role] != ack.node {
        return Err(invalid());
    }
    let slots = ColdSlotBinding::from_journal_for(&fields[3], grant, &ack.task, &ack.vm)
        .ok_or_else(invalid)?;
    let cmd: ColdCommand = serde_json::from_value(serde_json::json!({
        "vm": ack.vm, "task": ack.task, "node": ack.node, "action": ack.cold_v1,
        "config": fields[3], "roots": fields[4]
    }))
    .map_err(|_| invalid())?;
    let images = cmd.storage_inventory().map_err(|_| invalid())?;
    if images
        .iter()
        .enumerate()
        .any(|(i, image)| grant["slots"][i]["pinned"]["volume_id"] != image.volume_id)
    {
        return Err(invalid());
    }
    if ack.cold_v1 != ColdAction::Retire {
        verify_local_definition(state, db, &cmd, false)?;
        check_local_dependencies(db, &cmd.vm)?;
    }
    let has_bindings: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='migration_stop_bindings')",
        [], |r| r.get(0)).map_err(db_error)?;
    if !has_bindings {
        return if phase == "installed_bound" {
            Err(invalid())
        } else {
            Ok(slots)
        };
    }
    let bound: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM migration_stop_bindings WHERE task=?1)",
            [&ack.task],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if bound || phase == "installed_bound" {
        let matches:bool=db.query_row(
            "SELECT EXISTS(SELECT 1 FROM migration_stop_bindings WHERE task=?1 AND checkpoint=?2
             AND final_binding=?3 AND json_extract(intent,'$.checkpoint')=?2
             AND json_extract(intent,'$.task')=?1 AND json_extract(intent,'$.vm')=?4)",
             rusqlite::params![ack.task,slots.checkpoint_id,raw,ack.vm],|r|r.get(0)).map_err(db_error)?;
        if !matches {
            return Err(invalid());
        }
    }
    Ok(slots)
}

/// GET /agent/vms/{id}/migration/status. Do not call check_unfenced here:
/// it creates the fence table even when there has never been a migration.
pub async fn migration_status(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<MigrationStatusQuery>,
) -> Result<impl axum::response::IntoResponse, AppError> {
    use crate::state::VmState;

    let (node, cluster) = state
        .managed_config
        .lock()
        .map_err(|_| conflict("Managed config lock"))?
        .as_ref()
        .filter(|m| m.managed && !m.node_id.trim().is_empty())
        .map(|m| (m.node_id.clone(), m.cluster_id.clone()))
        .ok_or_else(|| conflict("Missing managed node"))?;
    let db = state.db.lock().map_err(|_| conflict("DB lock"))?;
    check_migration_gpu(&db, &id)?;
    let defined: bool = db
        .query_row("SELECT EXISTS(SELECT 1 FROM vms WHERE id=?1)", [&id], |r| {
            r.get(0)
        })
        .map_err(db_error)?;
    let fence = local_fence(&db, &id)?;
    let runtime = match state.vms.get(&id) {
        None => ColdRuntime::Absent,
        Some(vm) if vm.id != id => ColdRuntime::Unknown,
        Some(vm) => match vm.state {
            VmState::Stopped if ensure_stopped(&vm).is_ok() => ColdRuntime::Stopped,
            VmState::Running if reported_state(&vm) == "running" => ColdRuntime::Running,
            VmState::Paused => ColdRuntime::Paused,
            VmState::Stopping => ColdRuntime::Stopping,
            _ => ColdRuntime::Unknown,
        },
    };
    let want_slots = query.slots.as_deref() == Some("v1");
    let want_receipt = query.receipt.as_deref() == Some("v1");
    let receipt = if want_receipt || (want_slots && query.task.is_none()) {
        local_receipt(&db, &cluster, &node, &id)?
    } else {
        None
    };
    let slot_binding = if want_slots || query.task.is_some() {
        match receipt
            .as_ref()
            .map(|ack| observed_slots(&state, &db, ack))
            .transpose()
        {
            Ok(binding) => binding,
            Err(e) if query.task.is_some() => return Err(e),
            // Preserve the historical observation for read-only diagnosis.
            Err(_) => None,
        }
    } else {
        None
    };
    // During handoff an invalidated definition cannot be mistaken for an
    // older agent which has no receipt extension. Diagnosis omits task.
    if let Some(task) = query.task {
        if task.is_empty() || receipt.as_ref().is_none_or(|r| r.task != task) {
            return Err(conflict("No current receipt for this migration task"));
        }
    }
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(ColdStatus {
            writer_handoff_pending: if want_slots {
                observed_handoff(&db, &id, receipt.is_some() && slot_binding.is_none())?
            } else {
                None
            },
            checkpoint_formats: None,
            slot_binding: if want_slots { slot_binding } else { None },
            receipt: if want_receipt { receipt } else { None },
            node,
            vm: id,
            defined,
            runtime,
            fence,
        }),
    ))
}

// A saved policy binds the VM even without an active worker session.
// No migration path currently reserves matching capacity on the target.
fn check_migration_gpu(db: &rusqlite::Connection, id: &str) -> Result<(), AppError> {
    if crate::vm::allocation::assigned(db, id)? {
        return Err(conflict("Host-local vGPU assignment blocks migration"));
    }
    Ok(())
}

// These records are host-local and cascade on definition deletion. Check
// again in the retire transaction even after a successful source preflight.
fn check_local_dependencies(db: &rusqlite::Connection, id: &str) -> Result<(), AppError> {
    for (sql, reason) in [
        (
            "SELECT EXISTS(SELECT 1 FROM snapshots WHERE vm_id=?1)",
            "Snapshot chain: migration cannot transfer host-local snapshot metadata",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM port_forwards WHERE vm_id=?1)",
            "Port forwarding: host-local rules have no verified target binding",
        ),
    ] {
        if db
            .query_row(sql, [id], |r| r.get::<_, bool>(0))
            .map_err(db_error)?
        {
            return Err(conflict(reason));
        }
    }
    Ok(())
}

// Keep a tombstone for every consumed task. Changing the definition outside
// migration must invalidate even an identical-looking later incarnation.
fn receipt_schema(db: &rusqlite::Connection) -> Result<(), AppError> {
    db.execute_batch("
        CREATE TABLE IF NOT EXISTS migration_fences(vm_id TEXT PRIMARY KEY, task TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS migration_receipts(
            task TEXT PRIMARY KEY NOT NULL, vm_id TEXT NOT NULL,
            binding TEXT NOT NULL, phase TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS migration_current
            ON migration_receipts(vm_id) WHERE phase!='obsolete';
        CREATE TRIGGER IF NOT EXISTS migration_after_insert AFTER INSERT ON vms BEGIN
            UPDATE migration_receipts SET phase='obsolete',binding=''
            WHERE vm_id=NEW.id AND phase!='obsolete';
        END;
        CREATE TRIGGER IF NOT EXISTS migration_after_delete AFTER DELETE ON vms BEGIN
            UPDATE migration_receipts SET phase='obsolete',binding=''
            WHERE vm_id=OLD.id AND phase!='obsolete';
        END;
        CREATE TRIGGER IF NOT EXISTS migration_after_update AFTER UPDATE OF config_json,id ON vms BEGIN
            UPDATE migration_receipts SET phase='obsolete',binding=''
            WHERE vm_id IN (OLD.id,NEW.id) AND phase!='obsolete';
        END;
    ").map_err(db_error)
}

fn verify_local_definition(
    state: &AppState,
    db: &rusqlite::Connection,
    cmd: &ColdCommand,
    stopped: bool,
) -> Result<(), AppError> {
    let vm = state
        .vms
        .get(&cmd.vm)
        .ok_or_else(|| conflict("Missing local VM"))?;
    if stopped {
        ensure_stopped(&vm)?;
    }
    let stored: String = db
        .query_row("SELECT config_json FROM vms WHERE id=?1", [&cmd.vm], |r| {
            r.get(0)
        })
        .map_err(|_| conflict("Missing persistent VM definition"))?;
    let config: vmm_core::config::VmConfig =
        serde_json::from_str(&stored).map_err(|_| conflict("Invalid stored config"))?;
    let encode = |c: &vmm_core::config::VmConfig| {
        serde_json::to_value(c).map_err(|_| conflict("Invalid VM configuration"))
    };
    let expected = encode(&cmd.config)?;
    if vm.id != cmd.vm || encode(&config)? != expected || encode(&vm.config)? != expected {
        return Err(conflict("Local VM configuration mismatch"));
    }
    Ok(())
}

fn verify_absent(state: &AppState, db: &rusqlite::Connection, id: &str) -> Result<(), AppError> {
    let exists: bool = db
        .query_row("SELECT EXISTS(SELECT 1 FROM vms WHERE id=?1)", [id], |r| {
            r.get(0)
        })
        .map_err(db_error)?;
    if exists || state.vms.contains_key(id) {
        return Err(conflict("VM definition already exists"));
    }
    Ok(())
}

// The caller owns the database mutex until the committed state is published.
// Nothing is added to or removed from the runtime map before COMMIT.
fn commit_migration(
    state: &AppState,
    db: &mut rusqlite::Connection,
    cmd: &ColdCommand,
    cluster: &str,
    grant: &ColdSanGrant,
) -> Result<(), AppError> {
    use rusqlite::{params, OptionalExtension, TransactionBehavior};
    use ColdAction::*;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    check_migration_gpu(&tx, &cmd.vm)?;
    check_local_dependencies(&tx, &cmd.vm)?;
    receipt_schema(&tx)?;
    let binding =
        serde_json::to_string(&(cluster, &cmd.node, &cmd.vm, &cmd.config, &cmd.roots, grant))
            .map_err(|_| conflict("Invalid migration identity"))?;
    let previous = tx
        .query_row(
            "SELECT phase,vm_id=?2 AND binding=?3 FROM migration_receipts WHERE task=?1",
            params![cmd.task, cmd.vm, binding],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let phase = match &previous {
        Some((_, false)) => return Err(conflict("Stale or mismatched migration task")),
        Some((p, true)) => Some(p.as_str()),
        None => None,
    };
    let own_fence = match local_fence(&tx, &cmd.vm)? {
        ColdFence::Clear => false,
        ColdFence::Held { task } if task == cmd.task && matches!(cmd.action, Fence | Retire) => {
            true
        }
        _ => return Err(conflict("VM fenced or migration state inconsistent")),
    };
    let mut publish = false;
    let mut remove = false;
    let next = match (cmd.action, phase) {
        (CheckTarget, None | Some("target_checked")) => {
            verify_absent(state, &tx, &cmd.vm)?;
            "target_checked"
        }
        (CheckSource, None | Some("source_checked")) => {
            verify_local_definition(state, &tx, cmd, false)?;
            "source_checked"
        }
        (Fence, Some("source_checked")) if !own_fence => {
            verify_local_definition(state, &tx, cmd, true)?;
            if tx
                .execute(
                    "INSERT INTO migration_fences(vm_id,task) VALUES(?1,?2)",
                    [&cmd.vm, &cmd.task],
                )
                .map_err(db_error)?
                != 1
            {
                return Err(conflict("Missing fence"));
            }
            "fenced"
        }
        (Fence, Some("fenced")) if own_fence => {
            verify_local_definition(state, &tx, cmd, true)?;
            "fenced"
        }
        (Install, Some("target_checked")) => {
            verify_absent(state, &tx, &cmd.vm)?;
            insert_definition(&tx, &cmd.vm, &cmd.config)?;
            publish = true;
            "installed"
        }
        (Install, Some("installed")) => {
            verify_local_definition(state, &tx, cmd, true)?;
            "installed"
        }
        (Retire, Some("fenced")) if own_fence => {
            verify_local_definition(state, &tx, cmd, true)?;
            if tx
                .execute(
                    "DELETE FROM migration_fences WHERE vm_id=?1 AND task=?2",
                    [&cmd.vm, &cmd.task],
                )
                .map_err(db_error)?
                != 1
                || tx
                    .execute("DELETE FROM vms WHERE id=?1", [&cmd.vm])
                    .map_err(db_error)?
                    != 1
            {
                return Err(conflict("Source reservation mismatch"));
            }
            remove = true;
            "retired"
        }
        (Retire, Some("retired")) if !own_fence => {
            verify_absent(state, &tx, &cmd.vm)?;
            "retired"
        }
        _ => {
            return Err(conflict(
                "Missing preflight or out-of-order migration command",
            ))
        }
    };
    if phase.is_none() {
        // Only a successful preflight establishes a new local task. Never
        // supersede a fenced task even if its fence row is missing.
        tx.execute(
            "UPDATE migration_receipts SET phase='obsolete',binding=''
                    WHERE vm_id=?1 AND phase NOT IN ('fenced','obsolete')",
            [&cmd.vm],
        )
        .map_err(db_error)?;
        if tx
            .execute(
                "INSERT INTO migration_receipts(task,vm_id,binding,phase) VALUES(?1,?2,?3,?4)",
                params![cmd.task, cmd.vm, binding, next],
            )
            .map_err(db_error)?
            != 1
        {
            return Err(conflict("Missing receipt"));
        }
    } else if phase != Some(next) {
        // An INSERT/DELETE trigger invalidates the old phase. Rebind this
        // task only inside the same transaction that verified it above.
        if tx
            .execute(
                "UPDATE migration_receipts SET binding=?1,phase=?2 WHERE task=?3 AND vm_id=?4",
                params![binding, next, cmd.task, cmd.vm],
            )
            .map_err(db_error)?
            != 1
        {
            return Err(conflict("Lost migration receipt"));
        }
    }
    tx.commit().map_err(db_error)?;
    if publish {
        publish_stopped(state, &cmd.vm, cmd.config.clone());
    }
    if remove {
        state.vms.remove(&cmd.vm);
    }
    Ok(())
}

fn apply_with_proof(
    state: &AppState,
    cmd: &ColdCommand,
    proof: Option<&ColdSanGrant>,
) -> Result<ColdAck, AppError> {
    cmd.verify_storage(proof).map_err(|e| conflict(&e))?;
    let grant = proof.ok_or_else(|| conflict("Missing CoreSAN handoff grant"))?;
    let managed = state
        .managed_config
        .lock()
        .map_err(|_| conflict("Managed config lock"))?;
    let registration = managed
        .as_ref()
        .filter(|m| m.managed && m.node_id == cmd.node && !m.cluster_id.trim().is_empty())
        .ok_or_else(|| conflict("Wrong migration node"))?;
    let mut db = state.db.lock().map_err(|_| conflict("DB lock"))?;
    // The server normally uses NORMAL. Only raise durability for the
    // migration transaction and restore it before releasing this connection.
    let mode: String = db
        .query_row("PRAGMA main.journal_mode", [], |r| r.get(0))
        .map_err(db_error)?;
    if mode == "off" || (mode == "memory" && db.path().is_some_and(|p| !p.is_empty())) {
        return Err(conflict("Agent database lacks durable journaling"));
    }
    let old: i64 = db
        .query_row("PRAGMA main.synchronous", [], |r| r.get(0))
        .map_err(db_error)?;
    if old < 2 {
        db.execute_batch("PRAGMA main.synchronous=FULL")
            .map_err(db_error)?;
    }
    let result = commit_migration(state, &mut db, cmd, &registration.cluster_id, grant);
    if old < 2 {
        db.pragma_update(None, "synchronous", old)
            .map_err(db_error)?;
    }
    result?;
    Ok(cmd.acknowledgement())
}

pub async fn migration_receive(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    Json(req): Json<ColdRequest>,
) -> Result<Json<ColdAck>, AppError> {
    let cmd = req.cold_v1;
    // No JSON field, datastore registration or filesystem mount can supply
    // an authenticated per-slot grant. Never open another UDS writer here.
    tokio::task::spawn_blocking(move || apply_with_proof(&state, &cmd, None).map(Json))
        .await
        .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

// ── Package Management ──────────────────────────────────────────────────

#[derive(serde::Deserialize)]
pub struct PackageCheckRequest {
    pub packages: Vec<String>,
    /// Optional sudo password for privilege escalation.
    pub sudo_password: Option<String>,
}

#[derive(serde::Serialize)]
pub struct PackageCheckResponse {
    pub installed: Vec<String>,
    pub missing: Vec<String>,
    pub distro: String,
    pub is_root: bool,
}

/// POST /agent/packages/check — Check if packages are installed + whether agent runs as root.
pub async fn check_packages(
    _agent: AgentAuth,
    Json(req): Json<PackageCheckRequest>,
) -> Json<PackageCheckResponse> {
    let mut installed = Vec::new();
    let mut missing = Vec::new();
    let distro = detect_distro();
    let is_root = is_running_as_root();

    for pkg in &req.packages {
        if is_package_installed(pkg, &distro) {
            installed.push(pkg.clone());
        } else {
            missing.push(pkg.clone());
        }
    }

    Json(PackageCheckResponse { installed, missing, distro, is_root })
}

/// POST /agent/packages/install — Install packages with optional sudo.
pub async fn install_packages(
    _agent: AgentAuth,
    Json(req): Json<PackageCheckRequest>,
) -> Result<Json<AgentResponse>, AppError> {
    let distro = detect_distro();
    let is_root = is_running_as_root();

    for pkg in &req.packages {
        if is_package_installed(pkg, &distro) { continue; }

        let (program, args) = match distro.as_str() {
            "debian" | "ubuntu" => ("apt-get", vec!["install", "-y", pkg.as_str()]),
            "rhel" | "centos" | "fedora" | "rocky" | "almalinux" => ("yum", vec!["install", "-y", pkg.as_str()]),
            _ => return Err(AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Unsupported distribution: {}", distro))),
        };

        let result = if is_root {
            std::process::Command::new(program).args(&args).output()
        } else if let Some(ref sudo_pass) = req.sudo_password {
            // Use sudo -S (read password from stdin)
            let full_cmd = format!("{} {}", program, args.join(" "));
            let mut child = std::process::Command::new("sudo")
                .args(&["-S", "sh", "-c", &full_cmd])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Cannot run sudo: {}", e)))?;

            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = writeln!(stdin, "{}", sudo_pass);
            }
            child.wait_with_output()
        } else {
            return Err(AppError(StatusCode::FORBIDDEN,
                "Agent is not running as root. Provide sudo_password for privilege escalation.".into()));
        };

        match result {
            Ok(output) if output.status.success() => {
                tracing::info!("Package '{}' installed successfully", pkg);
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AppError(StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to install '{}': {}", pkg, stderr.trim())));
            }
            Err(e) => {
                return Err(AppError(StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Cannot run package manager: {}", e)));
            }
        }
    }

    Ok(Json(AgentResponse::ok()))
}

/// POST /agent/exec — Execute a shell command with optional sudo.
pub async fn exec_command(
    _agent: AgentAuth,
    Json(req): Json<ExecRequest>,
) -> Result<Json<ExecResponse>, AppError> {
    if req.command.trim().is_empty() {
        return Err(AppError(StatusCode::BAD_REQUEST, "Empty command".into()));
    }

    let is_root = is_running_as_root();

    let output = if is_root || req.sudo_password.is_none() {
        // Run directly (as root or without sudo)
        std::process::Command::new("sh")
            .args(&["-c", &req.command])
            .output()
    } else {
        // Run via sudo -S
        let mut child = std::process::Command::new("sudo")
            .args(&["-S", "sh", "-c", &req.command])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Cannot spawn sudo: {}", e)))?;

        if let Some(ref pass) = req.sudo_password {
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = writeln!(stdin, "{}", pass);
            }
        }
        child.wait_with_output()
    };

    match output {
        Ok(out) => {
            let exit_code = out.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            tracing::info!("Exec '{}' → exit={}", req.command, exit_code);
            Ok(Json(ExecResponse { exit_code, stdout, stderr }))
        }
        Err(e) => Err(AppError(StatusCode::INTERNAL_SERVER_ERROR, format!("Command failed: {}", e))),
    }
}

#[derive(serde::Deserialize)]
pub struct ExecRequest {
    pub command: String,
    pub timeout_secs: Option<u32>,
    /// Optional sudo password for privilege escalation.
    pub sudo_password: Option<String>,
}

#[derive(serde::Serialize)]
pub struct ExecResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn is_running_as_root() -> bool {
    #[cfg(target_os = "linux")]
    { unsafe { libc::geteuid() == 0 } }
    #[cfg(not(target_os = "linux"))]
    { false }
}

fn detect_distro() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
            for line in content.lines() {
                if let Some(id) = line.strip_prefix("ID=") {
                    return id.trim_matches('"').to_lowercase();
                }
            }
        }
    }
    "unknown".into()
}

fn is_package_installed(package: &str, distro: &str) -> bool {
    match distro {
        "debian" | "ubuntu" => {
            std::process::Command::new("dpkg")
                .args(&["-l", package])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }
        "rhel" | "centos" | "fedora" => {
            std::process::Command::new("rpm")
                .args(&["-q", package])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }
        _ => false,
    }
}

// ── System info helpers ─────────────────────────────────────────────────

fn get_memory_mb() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
            let mut total = 0u64;
            let mut avail = 0u64;
            for line in content.lines() {
                if line.starts_with("MemTotal:") {
                    total = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                } else if line.starts_with("MemAvailable:") {
                    avail = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                }
            }
            return (total / 1024, avail / 1024);
        }
    }
    (0, 0)
}

fn get_cpu_usage() -> f32 {
    // Simplified — return 0.0, real implementation would read /proc/stat
    0.0
}

/// Collect mounted datastore status by checking if known mount paths are actually mounted.
fn collect_datastore_status(state: &AppState) -> Vec<AgentDatastoreStatus> {
    // Read mount points the cluster told us about from the local DB
    let db = match state.db.lock() { Ok(db) => db, Err(_) => return Vec::new() };

    // Check storage_pools table for shared pools (these are cluster datastores)
    let mut stmt = match db.prepare(
        "SELECT id, name, path, pool_type FROM storage_pools WHERE shared = 1"
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let pools: Vec<(String, String)> = match stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(2)?))
    }) {
        Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
        Err(_) => return Vec::new(),
    };

    let mut result = Vec::new();
    for (pool_id, mount_path) in &pools {
        let path = std::path::Path::new(mount_path);
        let mounted = path.exists() && is_mountpoint(mount_path);
        let (total, free) = if mounted { get_fs_stats(mount_path) } else { (0, 0) };

        result.push(AgentDatastoreStatus {
            datastore_id: pool_id.clone(),
            mount_path: mount_path.clone(),
            mounted,
            total_bytes: total,
            free_bytes: free,
        });
    }
    result
}

/// Check if a path is a mount point using `mountpoint -q`.
fn is_mountpoint(path: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("mountpoint")
            .arg("-q")
            .arg(path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    { let _ = path; false }
}

/// Get filesystem total/free bytes for a path.
fn get_fs_stats(path: &str) -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            let mut stat: libc::statvfs = std::mem::zeroed();
            let c_path = std::ffi::CString::new(path).unwrap();
            if libc::statvfs(c_path.as_ptr(), &mut stat) == 0 {
                let total = stat.f_blocks as u64 * stat.f_frsize as u64;
                let free = stat.f_bavail as u64 * stat.f_frsize as u64;
                return (total, free);
            }
        }
    }
    let _ = path;
    (0, 0)
}

fn get_cpu_model() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/cpuinfo") {
            for line in content.lines() {
                if line.starts_with("model name") {
                    if let Some(name) = line.split(':').nth(1) {
                        return name.trim().to_string();
                    }
                }
            }
        }
    }
    "Unknown CPU".to_string()
}

// ── Log retrieval ────────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
pub struct LogQuery {
    pub service: Option<String>,
    pub lines: Option<usize>,
}

#[derive(serde::Serialize)]
pub struct ServiceLogEntry {
    pub service: String,
    pub lines: Vec<String>,
    pub log_file: String,
    pub available: bool,
}

#[derive(serde::Serialize)]
pub struct HostLogsResponse {
    pub hostname: String,
    pub services: Vec<ServiceLogEntry>,
}

/// GET /agent/logs — return log file contents for requested services.
///
/// Query params:
///   service  — comma-separated list (vmm-server,vmm-san,vmm-cluster) or omit for all
///   lines    — number of tail lines (default 200)
pub async fn logs(
    State(state): State<Arc<AppState>>,
    _agent: AgentAuth,
    axum::extract::Query(q): axum::extract::Query<LogQuery>,
) -> Result<Json<HostLogsResponse>, AppError> {
    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    let tail = q.lines.unwrap_or(200);

    let requested: Vec<&str> = match &q.service {
        Some(s) => s.split(',').map(|s| s.trim()).collect(),
        None => vec!["vmm-server", "vmm-san", "vmm-cluster"],
    };

    // Standard log file locations (match what the installer/build-iso configures)
    let log_paths: &[(&str, &[&str])] = &[
        ("vmm-server", &["/var/log/vmm/vmm-server.log", "/var/log/vmm-server.log"]),
        ("vmm-san",    &["/var/log/vmm/vmm-san.log", "/var/log/vmm-san.log"]),
        ("vmm-cluster",&["/var/log/vmm/vmm-cluster.log", "/var/log/vmm-cluster.log"]),
    ];

    let mut services = Vec::new();

    for (name, paths) in log_paths {
        if !requested.contains(name) {
            continue;
        }

        // Also check configured path for vmm-server
        let extra_path: Option<String> = if *name == "vmm-server" {
            state.config.logging.log_file.as_ref().map(|p| p.to_string_lossy().to_string())
        } else {
            None
        };

        let found = extra_path.as_deref()
            .into_iter()
            .chain(paths.iter().copied())
            .find(|p| std::path::Path::new(p).exists());

        if let Some(path) = found {
            let lines = read_tail_lines(path, tail);
            services.push(ServiceLogEntry {
                service: name.to_string(),
                lines,
                log_file: path.to_string(),
                available: true,
            });
        } else {
            services.push(ServiceLogEntry {
                service: name.to_string(),
                lines: vec![],
                log_file: paths[0].to_string(),
                available: false,
            });
        }
    }

    Ok(Json(HostLogsResponse { hostname, services }))
}

fn read_tail_lines(path: &str, n: usize) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let all: Vec<String> = content.lines().map(|l| l.to_string()).collect();
            let skip = all.len().saturating_sub(n);
            all.into_iter().skip(skip).collect()
        }
        Err(_) => vec![],
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn root() -> ColdMount {
        (
            "/vmm/san/demo".into(),
            "coresan://11223344-1122-4334-8112-123456789012".into(),
            "coresan".into(),
        )
    }

    fn command() -> ColdCommand {
        ColdCommand {
            action: ColdAction::Fence,
            task: "task".into(),
            vm: "vm".into(),
            node: "source".into(),
            config: vmm_core::config::VmConfig {
                disk_images: vec!["/vmm/san/demo/system".into()],
                ..Default::default()
            },
            firmware: None,
            roots: vec![root()],
        }
    }

    fn test_grant(cmd: &ColdCommand) -> ColdSanGrant {
        let slots = cmd
            .storage_inventory()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, image)| {
                let id = ColdSanIdentity {
                    slot: image.slot,
                    rel_path: image.slot.split(&image.path).unwrap().1.into(),
                    file_id: 123 + i as i64,
                    size_bytes: 4096,
                    uds_socket: Some(format!("/run/vmm-san/{}.sock", image.volume_id)),
                    volume_id: image.volume_id,
                };
                let uuid=|n|uuid::Uuid::from_u128((i as u128 + 1)*10+n).to_string();
                let open=serde_json::from_value(serde_json::json!({
                    "format":1,"transport":"coresan-uds","node_id":"san-a",
                    "volume_id":id.volume_id,"rel_path":id.rel_path,"file_id":id.file_id.to_string(),
                    "local_instance_id":uuid(1),"session_id":uuid(2),"client_pid":42,
                    "version":3,"writer_epoch":4,"flush_id":uuid(3)
                })).unwrap();
                let confirmed: vmm_core::cluster::ColdSanReceipt = serde_json::from_value(serde_json::json!({
                    "manifest":{"format":1,"request":{"checkpoint_id":uuid::Uuid::from_u128(5).to_string(),"source_node":"san-a",
                        "target_node":"san-b","volume_id":id.volume_id,"rel_path":id.rel_path,"file_id":id.file_id},
                        "version":3,"writer_epoch":4,"flush_id":uuid(3),"size_bytes":4096,
                        "chunk_size":4096,"chunk_count":1,"manifest_sha256":"ab".repeat(32)},
                    "receipt_id":uuid(4),"target_epoch":1,"target_tick":0
                })).unwrap();
                ColdSanProof {
                    source_open:open,source_pid:42,
                    verified: confirmed.clone(), confirmed,
                    pinned: id.clone(),
                    source: id.clone(),
                    target: id,
                }
            })
            .collect();
        let target = matches!(cmd.action, ColdAction::CheckTarget | ColdAction::Install);
        ColdSanGrant {
            checkpoint_id: uuid::Uuid::from_u128(5).to_string(),
            san_nodes: ("san-a".into(), "san-b".into()),
            task: cmd.task.clone(),
            vm: cmd.vm.clone(),
            source: if target { "other" } else { "source" }.into(),
            target: if target { "source" } else { "other" }.into(),
            slots,
        }
    }

    fn apply_checked(state: &AppState, cmd: &ColdCommand) -> Result<ColdAck, AppError> {
        apply_with_proof(state, cmd, Some(&test_grant(cmd)))
    }

    fn prepare_source(state: &AppState, cmd: &ColdCommand) {
        let mut check = cmd.clone();
        check.action = ColdAction::CheckSource;
        assert!(apply_checked(state, &check).is_ok());
    }

    fn db_fixture() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE vms(id TEXT PRIMARY KEY,name,config_json,owner_id);
             CREATE TABLE snapshots(vm_id);
             CREATE TABLE port_forwards(vm_id);
             CREATE TABLE gpu_allocations(
                 bdf TEXT PRIMARY KEY,
                 revision INTEGER NOT NULL CHECK (revision > 0),
                 policy TEXT NOT NULL
             );",
        )
        .unwrap();
        db
    }

    fn test_source() -> Arc<AppState> {
        state_with_db(db_fixture())
    }

    fn state_with_db(db: rusqlite::Connection) -> Arc<AppState> {
        Arc::new(AppState {
            vms: Default::default(),
            db: std::sync::Mutex::new(db),
            config: Default::default(),
            jwt_secret: String::new(),
            started_at: std::time::Instant::now(),
            managed_config: std::sync::Mutex::new(Some(ManagedNodeConfig {
                managed: true,
                cluster_id: "c".into(),
                cluster_url: String::new(),
                agent_token: String::new(),
                node_id: "source".into(),
            })),
        })
    }

    // Use the production schema, WAL settings and VM loader. Only the
    // trusted CoreSAN grant is supplied by a typed test double.
    struct AgentDb(std::path::PathBuf);

    impl AgentDb {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("corevm-cold-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn reopen(&self) -> Arc<AppState> {
            let db = rusqlite::Connection::open(self.0.join("agent.db")).unwrap();
            db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
                .unwrap();
            crate::db::init(&db).unwrap();
            let records = crate::services::vm::VmService::list(&db).unwrap();
            let state = state_with_db(db);
            for vm in records {
                publish_stopped(&state, &vm.id, vm.config);
            }
            state
        }
    }

    impl Drop for AgentDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn accepted(state: &AppState, cmd: &ColdCommand) {
        let ack = apply_checked(state, cmd).unwrap_or_else(|e| panic!("{}", e.1));
        cmd.verify_ack(&ack).unwrap();
    }

    fn unchanged_replay(state: &AppState, cmd: &ColdCommand) {
        let before = state.db.lock().unwrap().total_changes();
        accepted(state, cmd);
        let db = state.db.lock().unwrap();
        assert_eq!(db.total_changes(), before);
        assert!(
            matches!(local_receipt(&db,"c",&cmd.node,&cmd.vm),Ok(Some(ack)) if ack==cmd.acknowledgement())
        );
        assert!(local_receipt(&db, "different", &cmd.node, &cmd.vm).is_err());
        assert_eq!(
            db.query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn direct_agent_rejects_all_unproven_actions_and_mixed_storage() {
        let state = test_source();
        let before = state.db.lock().unwrap().total_changes();
        for action in [
            ColdAction::CheckSource,
            ColdAction::CheckTarget,
            ColdAction::Install,
            ColdAction::Fence,
            ColdAction::Retire,
        ] {
            for kind in ["local", "nfs", "cephfs", "glusterfs", "coresan"] {
                let mut cmd = command();
                cmd.action = action;
                cmd.roots[0].2 = kind.into();
                let result = migration_receive(
                    State(state.clone()),
                    AgentAuth,
                    Json(ColdRequest { cold_v1: cmd }),
                )
                .await;
                assert!(
                    matches!(result,Err(AppError(StatusCode::CONFLICT,reason)) if reason.contains("CoreSAN"))
                );
            }
        }
        let mut cmd = command();
        let mut proof = test_grant(&cmd);
        proof.slots[0].target.file_id += 1;
        assert!(apply_with_proof(&state, &cmd, Some(&proof)).is_err());
        cmd.config
            .disk_images
            .extend([String::new(), "/tmp/local".into()]);
        cmd.roots.push(root());
        assert!(cmd.storage_inventory().unwrap_err().contains("Disk(2)"));
        cmd.config.disk_images.pop();
        cmd.config.iso_image = "/tmp/setup.iso".into();
        assert!(cmd.storage_inventory().unwrap_err().contains("Iso"));
        assert!(state.vms.is_empty());
        assert_eq!(state.db.lock().unwrap().total_changes(), before);
    }

    #[test]
    fn typed_grant_is_pinned_across_actions_and_rejects_replaced_proofs() {
        let state = test_source();
        let mut cmd = command();
        cmd.action = ColdAction::CheckTarget;
        let grant = test_grant(&cmd);
        for (field, value) in [
            ("/target_tick", serde_json::json!(1)),
            (
                "/manifest/manifest_sha256",
                serde_json::json!("cd".repeat(32)),
            ),
            ("/manifest/request/file_id", serde_json::json!(456)),
            ("/manifest/request/target_node", serde_json::json!("other")),
            (
                "/manifest/request/checkpoint_id",
                serde_json::json!(uuid::Uuid::new_v4().to_string()),
            ),
            (
                "/manifest/flush_id",
                serde_json::json!(uuid::Uuid::new_v4().to_string()),
            ),
            ("/manifest/chunk_count", serde_json::json!(2)),
            ("/manifest/version", serde_json::json!(2)),
            ("/manifest/writer_epoch", serde_json::json!(3)),
        ] {
            let mut wrong = grant.clone();
            let mut receipt = serde_json::to_value(&wrong.slots[0].confirmed).unwrap();
            *receipt.pointer_mut(field).unwrap() = value;
            wrong.slots[0].verified = serde_json::from_value(receipt).unwrap();
            assert!(cmd.verify_storage(Some(&wrong)).is_err(), "{field}");
            if !matches!(field, "/target_tick" | "/manifest/manifest_sha256") {
                wrong.slots[0].confirmed = wrong.slots[0].verified.clone();
                assert!(cmd.verify_storage(Some(&wrong)).is_err(), "{field}");
            }
        }
        assert!(apply_with_proof(&state, &cmd, Some(&grant)).is_ok());
        cmd.action = ColdAction::Install;
        let mut wrong = grant.clone();
        let mut receipt = serde_json::to_value(&grant.slots[0].confirmed).unwrap();
        receipt["receipt_id"] = uuid::Uuid::new_v4().to_string().into();
        wrong.slots[0].confirmed = serde_json::from_value(receipt).unwrap();
        wrong.slots[0].verified = wrong.slots[0].confirmed.clone();
        assert!(apply_with_proof(&state, &cmd, Some(&wrong)).is_err());
        let mut wrong = grant.clone();
        wrong.san_nodes.1 = "new-registration".into();
        assert!(apply_with_proof(&state, &cmd, Some(&wrong)).is_err());
        let mut wrong = grant.clone();
        wrong.slots[0].source_pid += 1;
        assert!(apply_with_proof(&state, &cmd, Some(&wrong)).is_err());
        let mut wrong = grant.clone();
        wrong.slots.clear();
        assert!(apply_with_proof(&state, &cmd, Some(&wrong)).is_err());
        assert!(state.vms.is_empty());
        assert!(apply_with_proof(&state, &cmd, Some(&grant)).is_ok());
        assert!(apply_with_proof(&state, &cmd, None).is_err());
    }

    #[tokio::test]
    async fn legacy_install_or_retire_replay_after_restart_preserves_definition_and_fence() {
        for installed in [true, false] {
            let disk = AgentDb::new();
            let state = disk.reopen();
            let mut cmd = command();
            cmd.config.disk_images = vec!["/old/private.raw".into()];
            cmd.roots = vec![("/old".into(), "legacy:/export".into(), "nfs".into())];
            cmd.action = if installed {
                ColdAction::Install
            } else {
                ColdAction::Retire
            };
            let binding =
                serde_json::to_string(&("c", &cmd.node, &cmd.vm, &cmd.config, &cmd.roots)).unwrap();
            install_vm(&state, &cmd.vm, cmd.config.clone()).unwrap_or_else(|e| panic!("{}", e.1));
            {
                let db = state.db.lock().unwrap();
                receipt_schema(&db).unwrap_or_else(|e| panic!("{}", e.1));
                db.execute(
                    "INSERT INTO migration_receipts VALUES('task','vm',?1,?2)",
                    [
                        binding.as_str(),
                        if installed { "installed" } else { "fenced" },
                    ],
                )
                .unwrap();
                if !installed {
                    db.execute("INSERT INTO migration_fences VALUES('vm','task')", [])
                        .unwrap();
                }
            }
            drop(state);
            let state = disk.reopen();
            let before = state.db.lock().unwrap().total_changes();
            let result = migration_receive(
                State(state.clone()),
                AgentAuth,
                Json(ColdRequest {
                    cold_v1: cmd.clone(),
                }),
            )
            .await;
            assert!(
                matches!(result,Err(AppError(StatusCode::CONFLICT,reason)) if reason.contains("CoreSAN"))
            );
            let db = state.db.lock().unwrap();
            assert!(verify_local_definition(&state, &db, &cmd, true).is_ok());
            assert_eq!(
                db.query_row(
                    "SELECT binding FROM migration_receipts WHERE task='task'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                binding
            );
            assert!(
                matches!(local_receipt(&db,"c","source","vm"),Ok(Some(ack)) if ack.task=="task")
            );
            let fence = local_fence(&db, "vm").unwrap_or_else(|e| panic!("{}", e.1));
            assert_eq!(
                fence,
                if installed {
                    ColdFence::Clear
                } else {
                    ColdFence::Held {
                        task: "task".into(),
                    }
                }
            );
            assert_eq!(db.total_changes(), before);
        }
    }

    #[test]
    fn local_dependencies_block_preflight_and_late_retirement_without_cascade() {
        for table in ["snapshots", "port_forwards"] {
            let state = test_source();
            let mut cmd = command();
            install_vm(&state, &cmd.vm, cmd.config.clone()).unwrap_or_else(|e| panic!("{}", e.1));
            let insert = || {
                state
                    .db
                    .lock()
                    .unwrap()
                    .execute(&format!("INSERT INTO {table} VALUES('vm')"), [])
                    .unwrap()
            };
            insert();
            cmd.action = ColdAction::CheckSource;
            assert!(apply_checked(&state, &cmd).is_err());
            state
                .db
                .lock()
                .unwrap()
                .execute(&format!("DELETE FROM {table}"), [])
                .unwrap();
            accepted(&state, &cmd);
            cmd.action = ColdAction::Fence;
            accepted(&state, &cmd);
            insert();
            cmd.action = ColdAction::Retire;
            assert!(apply_checked(&state, &cmd).is_err());
            assert!(state.vms.contains_key("vm"));
            assert!(matches!(
                local_fence(&state.db.lock().unwrap(), "vm"),
                Ok(ColdFence::Held { .. })
            ));
        }
    }

    #[tokio::test]
    async fn windows_uefi_never_accepts_an_unidentified_or_stale_local_copy() {
        use vmm_core::config::{BiosType, GuestOs};
        let disk = AgentDb::new();
        let state = disk.reopen();
        let mut cmd = command();
        cmd.config.guest_os = GuestOs::Windows11;
        cmd.config.bios_type = BiosType::Uefi;
        cmd.config.uuid.clear();
        cmd.action = ColdAction::CheckTarget;
        assert!(
            matches!(apply_checked(&state,&cmd),Err(AppError(StatusCode::CONFLICT,reason)) if reason.contains("configuration UUID"))
        );
        cmd.config.uuid = uuid::Uuid::new_v4().to_string();
        let path = std::env::temp_dir().join(format!("{}_ovmf.fd", cmd.config.uuid));
        struct CopyGuard(std::path::PathBuf);
        impl Drop for CopyGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let mut file = std::fs::File::create_new(&path).unwrap();
        let stale = CopyGuard(path);
        use std::io::Write;
        file.write_all(b"old variables").unwrap();
        drop(file);
        for action in [
            ColdAction::CheckTarget,
            ColdAction::CheckSource,
            ColdAction::Fence,
            ColdAction::Install,
            ColdAction::Retire,
        ] {
            cmd.action = action;
            let response = migration_receive(
                State(state.clone()),
                AgentAuth,
                Json(ColdRequest {
                    cold_v1: cmd.clone(),
                }),
            )
            .await;
            assert!(
                matches!(response,Err(AppError(StatusCode::CONFLICT,reason)) if reason.contains("copy may be stale"))
            );
            assert!(apply_checked(&state, &cmd).is_err());
        }
        assert_eq!(std::fs::read(&stale.0).unwrap(), b"old variables");
        assert!(state.vms.is_empty());
        assert!(verify_absent(&state, &state.db.lock().unwrap(), "vm").is_ok());
    }

    #[test]
    fn bios_profiles_keep_disk_slots_after_restart() {
        use vmm_core::config::{BiosType, GuestOs};
        for (os, bios) in [
            (GuestOs::Debian, BiosType::SeaBios),
            (GuestOs::Debian, BiosType::CoreVm),
        ] {
            let disk = AgentDb::new();
            let state = disk.reopen();
            let mut cmd = command();
            cmd.config.guest_os = os;
            cmd.config.bios_type = bios;
            cmd.config.disk_images = vec![
                "/vmm/san/demo/system.raw".into(),
                String::new(),
                "/vmm/san/demo/data.raw".into(),
            ];
            cmd.config.iso_image = "/vmm/san/demo/setup.iso".into();
            cmd.roots = vec![root(); 3];
            cmd.action = ColdAction::CheckTarget;
            accepted(&state, &cmd);
            cmd.action = ColdAction::Install;
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    scope.spawn(|| accepted(&state, &cmd));
                }
            });
            drop(state);
            let state = disk.reopen();
            unchanged_replay(&state, &cmd);
            let vm = state.vms.get("vm").unwrap();
            assert_eq!(
                serde_json::to_value(&vm.config).unwrap(),
                serde_json::to_value(&cmd.config).unwrap()
            );
            drop(vm);
            cmd.config.disk_images.swap(0, 2);
            assert!(apply_checked(&state, &cmd).is_err());
        }
    }

    #[test]
    fn lost_install_ack_survives_restart_without_overwriting_or_recreating_vm() {
        let disk = AgentDb::new();
        let mut cmd = command();
        let state = disk.reopen();
        cmd.action = ColdAction::Install;
        assert!(apply_checked(&state, &cmd).is_err());
        cmd.action = ColdAction::CheckTarget;
        accepted(&state, &cmd);
        cmd.action = ColdAction::Install;
        drop(apply_checked(&state, &cmd).ok().unwrap()); // lose the reply
        drop(state);
        let state = disk.reopen();
        unchanged_replay(&state, &cmd);
        assert_eq!(state.vms.len(), 1);
        assert!(ensure_stopped(&state.vms.get("vm").unwrap()).is_ok());
        let mut other = cmd.clone();
        other.config.ram_mb += 1;
        assert!(apply_checked(&state, &other).is_err());
        other = cmd.clone();
        other
            .roots
            .push(("/other".into(), "host:/share".into(), "nfs".into()));
        assert!(apply_checked(&state, &other).is_err());
        other = cmd.clone();
        other.task = "unrelated".into();
        assert!(apply_checked(&state, &other).is_err());
        state.vms.get_mut("vm").unwrap().state = crate::state::VmState::Stopping;
        assert!(apply_checked(&state, &cmd).is_err());
        state.vms.get_mut("vm").unwrap().state = crate::state::VmState::Stopped;
        // A later move away must consume the old target receipt for good.
        prepare_source(&state, &other);
        other.action = ColdAction::Fence;
        accepted(&state, &other);
        other.action = ColdAction::Retire;
        accepted(&state, &other);
        drop(state);
        let state = disk.reopen();
        assert!(apply_checked(&state, &cmd).is_err());
        cmd.action = ColdAction::CheckTarget;
        assert!(apply_checked(&state, &cmd).is_err());
        assert!(!state.vms.contains_key("vm"));
    }

    #[tokio::test]
    async fn lost_retire_ack_survives_restart_but_never_unlocks_another_task() {
        let disk = AgentDb::new();
        let state = disk.reopen();
        let mut cmd = command();
        assert!(install_vm(&state, &cmd.vm, cmd.config.clone()).is_ok());
        prepare_source(&state, &cmd);
        accepted(&state, &cmd);
        drop(state);
        let state = disk.reopen();
        unchanged_replay(&state, &cmd);
        cmd.action = ColdAction::Retire;
        let lost = apply_checked(&state, &cmd);
        assert!(lost.is_ok());
        drop(lost);
        drop(state);
        let state = disk.reopen();
        unchanged_replay(&state, &cmd);
        assert!(!state.vms.contains_key("vm"));
        let mut other = cmd.clone();
        other.task = "later".into();
        assert!(apply_checked(&state, &other).is_err());
        assert!(install_vm(&state, &cmd.vm, cmd.config.clone()).is_ok());
        assert!(apply_checked(&state, &cmd).is_err());
        prepare_source(&state, &other);
        other.action = ColdAction::Fence;
        accepted(&state, &other);
        drop(state);
        let state = disk.reopen();
        for action in [
            ColdAction::CheckSource,
            ColdAction::Fence,
            ColdAction::Retire,
        ] {
            cmd.action = action;
            assert!(apply_checked(&state, &cmd).is_err());
        }
        let db = state.db.lock().unwrap();
        assert!(matches!(local_fence(&db,"vm"),Ok(ColdFence::Held{task}) if task=="later"));
        assert!(check_unfenced(&db, "vm").is_err());
        assert!(state.vms.contains_key("vm"));
    }

    #[test]
    fn receipt_failure_rolls_back_install_and_retire_and_keeps_source_fenced() {
        let disk = AgentDb::new();
        let mut cmd = command();
        let state = disk.reopen();
        cmd.action = ColdAction::CheckTarget;
        accepted(&state, &cmd);
        let fail_receipt = |state: &AppState| {
            state.db.lock().unwrap().execute_batch(
            "CREATE TEMP TRIGGER interrupt_receipt BEFORE UPDATE ON migration_receipts
             WHEN NEW.phase IN ('installed','retired') BEGIN SELECT RAISE(ABORT,'lost commit'); END;").unwrap()
        };
        fail_receipt(&state);
        cmd.action = ColdAction::Install;
        assert!(apply_checked(&state, &cmd).is_err());
        assert!(!state.vms.contains_key("vm"));
        drop(state);
        let state = disk.reopen();
        assert!(!state.vms.contains_key("vm"));
        accepted(&state, &cmd);
        cmd.task = "return".into();
        prepare_source(&state, &cmd);
        cmd.action = ColdAction::Fence;
        accepted(&state, &cmd);
        fail_receipt(&state);
        cmd.action = ColdAction::Retire;
        assert!(apply_checked(&state, &cmd).is_err());
        assert!(state.vms.contains_key("vm"));
        drop(state);
        let state = disk.reopen();
        assert!(state.vms.contains_key("vm"));
        {
            let db = state.db.lock().unwrap();
            assert!(matches!(local_fence(&db,"vm"),Ok(ColdFence::Held{task}) if task=="return"));
            db.execute("DELETE FROM migration_fences", []).unwrap();
            assert!(check_unfenced(&db, "vm").is_err());
        }
        assert!(apply_checked(&state, &cmd).is_err());
        assert!(state.vms.contains_key("vm"));
    }

    #[test]
    fn closing_source_never_reports_a_clear_writer_even_after_lock_loss() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE migration_receipts(task,vm_id,phase);
             CREATE TABLE migration_fences(task,vm_id);
             CREATE TABLE migration_stop_bindings(task);
             INSERT INTO migration_receipts VALUES('move','vm','close_intent');",
        )
        .unwrap();
        for phase in ["close_intent", "closed"] {
            db.execute("UPDATE migration_receipts SET phase=?1", [phase])
                .unwrap();
            assert!(matches!(observed_handoff(&db, "vm", false), Ok(Some(true))));
            assert!(matches!(local_fence(&db, "vm"), Ok(ColdFence::Unknown)));
            assert!(matches!(observed_handoff(&db, "other", false), Ok(Some(false))));
            assert!(matches!(observed_handoff(&db, "other", true), Ok(None)));
        }
    }

    #[tokio::test]
    async fn taskless_diagnosis_hides_slots_for_foreign_task_or_vm() {
        use axum::response::IntoResponse;
        let disk = AgentDb::new();
        let state = disk.reopen();
        let mut cmd = command();
        cmd.action = ColdAction::CheckTarget;
        accepted(&state, &cmd);
        cmd.action = ColdAction::Install;
        accepted(&state, &cmd);
        drop(state);
        let state = disk.reopen();
        // Keep the outer receipt, VM definition and all disk proofs intact.
        // An unbound installation has no final_binding comparison to mask the error.
        let original: String = state
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT binding FROM migration_receipts WHERE task=?1 AND phase='installed'",
                [&cmd.task],
                |row| row.get(0),
            )
            .unwrap();
        for field in [None, Some("task"), Some("vm")] {
            if let Some(key) = field {
                let mut binding: serde_json::Value = serde_json::from_str(&original).unwrap();
                binding[5][key] = "foreign".into();
                assert_eq!(
                    state
                        .db
                        .lock()
                        .unwrap()
                        .execute(
                            "UPDATE migration_receipts SET binding=?1 WHERE task=?2",
                            rusqlite::params![binding.to_string(), cmd.task],
                        )
                        .unwrap(),
                    1
                );
            }
            let writes = state.db.lock().unwrap().total_changes();
            let response = migration_status(
                State(state.clone()),
                AgentAuth,
                Path(cmd.vm.clone()),
                axum::extract::Query(MigrationStatusQuery {
                    task: None,
                    receipt: Some("v1".into()),
                    slots: Some("v1".into()),
                }),
            )
            .await
            .unwrap_or_else(|e| panic!("{}", e.1))
            .into_response();
            let bytes = axum::body::to_bytes(response.into_body(), 16384)
                .await
                .unwrap();
            let observed: ColdStatus = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(observed.receipt, Some(cmd.acknowledgement()));
            if field.is_some() {
                assert_eq!(observed.writer_handoff_pending, None);
            }
            assert_eq!(
                observed.slot_binding,
                field.is_none().then(|| test_grant(&cmd).slot_binding()),
                "{field:?}"
            );
            assert_eq!(state.db.lock().unwrap().total_changes(), writes);
        }
    }

    #[tokio::test]
    async fn local_gpu_allocation_vetoes_migration_and_readiness() {
        use ColdAction::*;
        for policy in [
            Some(
                r#"{"mode":"fixed","assignments":[{"vm_id":"vm","time_percent":25,"vram_bytes":2147483648}]}"#,
            ),
            Some(r#"{"mode":"vdrs","vm_ids":["vm"]}"#),
            Some("invalid"),
            None,
        ] {
            for action in [CheckSource, CheckTarget, Fence, Install, Retire] {
                let state = test_source();
                let mut cmd = command();
                if matches!(action, CheckSource | Fence | Retire) {
                    install_vm(&state, &cmd.vm, cmd.config.clone())
                        .unwrap_or_else(|e| panic!("{}", e.1));
                }
                if matches!(action, Fence | Retire) {
                    prepare_source(&state, &cmd);
                }
                if action == Retire {
                    accepted(&state, &cmd);
                }
                if action == Install {
                    cmd.action = CheckTarget;
                    accepted(&state, &cmd);
                }
                cmd.action = action;
                let writes = {
                    let db = state.db.lock().unwrap();
                    if let Some(raw) = policy {
                        db.execute(
                            "INSERT INTO gpu_allocations VALUES('0000:01:00.0',1,?1)",
                            [raw],
                        )
                        .unwrap();
                    } else {
                        db.execute_batch("DROP TABLE gpu_allocations").unwrap();
                    }
                    db.execute_batch("PRAGMA query_only=ON").unwrap();
                    db.total_changes()
                };
                let expected = match policy {
                    None | Some("invalid") => {
                        crate::vm::allocation::assigned(&state.db.lock().unwrap(), &cmd.vm)
                            .expect_err("unreadable GPU allocation")
                            .0
                    }
                    _ => StatusCode::CONFLICT,
                };
                for (extended, task) in
                    [(false, None), (true, None), (true, Some(cmd.task.clone()))]
                {
                    let query = MigrationStatusQuery {
                        task,
                        receipt: extended.then(|| "v1".into()),
                        slots: extended.then(|| "v1".into()),
                    };
                    let result = migration_status(
                        State(state.clone()),
                        AgentAuth,
                        Path(cmd.vm.clone()),
                        axum::extract::Query(query),
                    )
                    .await;
                    assert_eq!(
                        result.err().map(|e| e.0),
                        Some(expected),
                        "status before {action:?}"
                    );
                }
                state
                    .db
                    .lock()
                    .unwrap()
                    .execute_batch("PRAGMA query_only=OFF")
                    .unwrap();
                assert_eq!(
                    apply_checked(&state, &cmd).err().map(|e| e.0),
                    Some(expected),
                    "{action:?}"
                );
                let db = state.db.lock().unwrap();
                assert_eq!(db.total_changes(), writes);
                if action == Retire {
                    assert!(
                        matches!(local_fence(&db,&cmd.vm),Ok(ColdFence::Held{task}) if task==cmd.task)
                    );
                    assert!(state.vms.contains_key(&cmd.vm));
                }
            }
        }
    }

    #[tokio::test]
    async fn unrelated_gpu_policy_does_not_block_cold_check() {
        let state = test_source();
        let mut cmd = command();
        cmd.action = ColdAction::CheckSource;
        install_vm(&state, &cmd.vm, cmd.config.clone()).unwrap_or_else(|e| panic!("{}", e.1));
        let mut other = cmd.config.clone();
        other.disk_images = vec!["/vmm/san/demo/other".into()];
        install_vm(&state, "other", other).unwrap_or_else(|e| panic!("{}", e.1));
        state
            .db
            .lock()
            .unwrap()
            .execute_batch(
                r#"
        INSERT INTO gpu_allocations VALUES('0000:01:00.0',1,'{"mode":"off"}');
        INSERT INTO gpu_allocations VALUES('0000:02:00.0',1,'{"mode":"vdrs","vm_ids":["other"]}');
    "#,
            )
            .unwrap();
        let query = MigrationStatusQuery {
            task: None,
            receipt: Some("v1".into()),
            slots: Some("v1".into()),
        };
        assert!(migration_status(
            State(state.clone()),
            AgentAuth,
            Path(cmd.vm.clone()),
            axum::extract::Query(query)
        )
        .await
        .is_ok());
        accepted(&state, &cmd);
    }

    #[tokio::test]
    async fn migration_status_is_authenticated_and_never_creates_or_removes_fences() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
            routing::get,
            Router,
        };
        use tower::ServiceExt;
        let state = test_source();
        state
            .managed_config
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .agent_token = "private-token".into();
        let app = Router::new()
            .route("/agent/vms/{id}/migration/status", get(migration_status))
            .with_state(state.clone());
        let path = "/agent/vms/vm/migration/status";
        let anonymous = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

        let cmd = command();
        for (stage, expected) in [
            (0, ColdFence::Unknown),
            (1, ColdFence::Clear),
            (
                2,
                ColdFence::Held {
                    task: "task".into(),
                },
            ),
        ] {
            match stage {
                1 => assert!(install_vm(&state, &cmd.vm, cmd.config.clone()).is_ok()),
                2 => {
                    prepare_source(&state, &cmd);
                    assert!(apply_checked(&state, &cmd).is_ok());
                }
                _ => {}
            }
            state
                .db
                .lock()
                .unwrap()
                .execute_batch("PRAGMA query_only=ON")
                .unwrap();
            let req = Request::get(format!("{path}?receipt=v1"))
                .header("X-Agent-Token", "private-token")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "no-store");
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            let result: ColdStatus = serde_json::from_slice(&body).unwrap();
            assert_eq!(result.node, "source");
            assert_eq!(result.vm, "vm");
            assert_eq!(result.defined, stage != 0);
            assert_eq!(
                result.runtime,
                if stage == 0 {
                    ColdRuntime::Absent
                } else {
                    ColdRuntime::Stopped
                }
            );
            assert_eq!(result.fence, expected);
            assert_eq!(result.receipt, (stage == 2).then(|| cmd.acknowledgement()));
            assert_eq!(result.writer_handoff_pending, None);
            assert_eq!(result.slot_binding, None);
            let request = Request::get(format!("{path}?receipt=v1&slots=v1"))
                .header("X-Agent-Token", "private-token")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            let extended: ColdStatus = serde_json::from_slice(&body).unwrap();
            assert_eq!(extended.receipt, result.receipt);
            assert_eq!(extended.slot_binding.is_some(), stage == 2);
            if stage == 0 {
                assert_eq!(extended.writer_handoff_pending, None);
            }
            for task in ["task", "stale"] {
                let request = Request::get(format!("{path}?receipt=v1&task={task}"))
                    .header("X-Agent-Token", "private-token")
                    .body(Body::empty())
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                let expected = if stage == 2 && task == "task" {
                    StatusCode::OK
                } else {
                    StatusCode::CONFLICT
                };
                assert_eq!(response.status(), expected);
            }
            let request = Request::get(path)
                .header("X-Agent-Token", "private-token")
                .body(Body::empty())
                .unwrap();
            let legacy = app.clone().oneshot(request).await.unwrap();
            let raw: serde_json::Value =
                serde_json::from_slice(&to_bytes(legacy.into_body(), 8192).await.unwrap()).unwrap();
            assert_eq!(raw["node"], "source");
            assert!(raw.get("receipt").is_none());
            state
                .db
                .lock()
                .unwrap()
                .execute_batch("PRAGMA query_only=OFF")
                .unwrap();
        }
        let db = state.db.lock().unwrap();
        assert_eq!(
            db.query_row(
                "SELECT task FROM migration_fences WHERE vm_id='vm'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "task"
        );
        assert!(ensure_stopped(&state.vms.get("vm").unwrap()).is_ok());
    }

    #[tokio::test]
    async fn cold_v1_rejects_wrong_node_before_retiring_source() {
        let state = test_source();
        let mut cmd = command();
        assert!(install_vm(&state, &cmd.vm, cmd.config.clone()).is_ok());
        prepare_source(&state, &cmd);
        assert!(apply_checked(&state, &cmd).is_ok());
        cmd.action = ColdAction::Retire;
        cmd.node = "other".into();
        let result = migration_receive(
            State(state.clone()),
            AgentAuth,
            Json(ColdRequest {
                cold_v1: cmd.clone(),
            }),
        )
        .await;
        assert!(matches!(result, Err(AppError(StatusCode::CONFLICT, _))));
        assert!(state.vms.contains_key(&cmd.vm));
        cmd.node = "source".into();
        let result = migration_receive(
            State(state.clone()),
            AgentAuth,
            Json(ColdRequest {
                cold_v1: cmd.clone(),
            }),
        )
        .await;
        assert!(matches!(result, Err(AppError(StatusCode::CONFLICT, _))));
        assert!(state.vms.contains_key(&cmd.vm));
        accepted(&state, &cmd);
        assert!(!state.vms.contains_key(&cmd.vm));
    }

    #[tokio::test]
    async fn fenced_source_cannot_restart_or_be_replaced_or_retired_by_another_task() {
        let state = test_source();
        let mut cmd = command();
        assert!(install_vm(&state, &cmd.vm, cmd.config.clone()).is_ok());
        assert!(install_vm(&state, &cmd.vm, cmd.config.clone()).is_err());
        prepare_source(&state, &cmd);
        state.vms.get_mut(&cmd.vm).unwrap().state = crate::state::VmState::Stopping;
        assert!(apply_checked(&state, &cmd).is_err());
        state.vms.get_mut(&cmd.vm).unwrap().state = crate::state::VmState::Stopped;
        assert!(apply_checked(&state, &cmd).is_ok());
        assert!(check_unfenced(&state.db.lock().unwrap(), &cmd.vm).is_err());
        assert!(
            destroy_vm(State(state.clone()), AgentAuth, Path(cmd.vm.clone()))
                .await
                .is_err()
        );
        cmd.action = ColdAction::Retire;
        cmd.task = "wrong".into();
        assert!(apply_checked(&state, &cmd).is_err());
        assert!(state.vms.contains_key(&cmd.vm));
        cmd.task = "task".into();
        assert!(apply_checked(&state, &cmd).is_ok());
        assert!(!state.vms.contains_key(&cmd.vm));
        assert_eq!(
            state
                .db
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM vms", [], |r| r.get::<_, usize>(0))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn incompatible_transfer_and_missing_images_are_rejected() {
        assert!(matches!(
            migration_send(AgentAuth).await,
            Err(AppError(StatusCode::NOT_IMPLEMENTED, _))
        ));
        assert!(serde_json::from_value::<ColdRequest>(
            serde_json::json!({"vm_id":"v","config":{}})
        )
        .is_err());
        let mut cmd = command();
        cmd.config
            .disk_images
            .push("/missing/corevm-test.img".into());
        cmd.config.iso_image = "/missing/boot.iso".into();
        cmd.roots
            .push(("/missing".into(), "server:/export".into(), "nfs".into()));
        assert!(cmd.storage_inventory().is_err());
        cmd.roots.push(cmd.roots[0].clone());
        assert!(cmd.storage_inventory().is_err());
    }
}
