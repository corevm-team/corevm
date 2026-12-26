//! Maintenance engine — VM evacuation when a host enters maintenance mode.
//!
//! Stops VMs on the maintenance host and migrates them (cold migration)
//! to other available hosts in the same cluster.

use crate::node_client::NodeClient;
use crate::services::event::EventService;
use crate::services::vm::VmService;
use crate::state::ClusterState;
use std::sync::Arc;

/// Evacuate all VMs from a host entering maintenance mode.
pub async fn evacuate_host(state: &Arc<ClusterState>, host_id: &str) {
    tracing::info!("Maintenance: Starting evacuation of host {}", host_id);

    let vms = {
        let db = match state.db.lock() {
            Ok(db) => db,
            Err(_) => return,
        };
        match VmService::list_by_host(&db, host_id) {
            Ok(vms) => vms,
            Err(error) => {
                tracing::error!("Maintenance inventory {host_id}: {error}");
                return;
            }
        }
    };

    if vms.is_empty() {
        tracing::info!("Maintenance: No VMs to evacuate");
        return;
    }

    let mut migrated = 0;
    let mut failed = 0;

    for vm in &vms {
        match migrate_vm_from_host(state, vm, host_id).await {
            Ok(()) => migrated += 1,
            Err(e) => {
                tracing::error!("Maintenance: Failed to migrate VM '{}': {}", vm.name, e);
                if let Ok(db) = state.db.lock() {
                    EventService::log(
                        &db,
                        "error",
                        "vm",
                        &format!("Evacuation of {} failed: {e}", vm.id),
                        Some("vm"),
                        Some(&vm.id),
                        Some(host_id),
                    );
                }
                failed += 1;
            }
        }
    }

    if let Ok(db) = state.db.lock() {
        EventService::log(
            &db,
            "info",
            "host",
            &format!(
                "Evacuation complete: {} migrated, {} failed",
                migrated, failed
            ),
            Some("host"),
            Some(host_id),
            Some(host_id),
        );
    }

    tracing::info!(
        "Maintenance: Evacuation done — {} migrated, {} failed",
        migrated,
        failed
    );
}

async fn migrate_vm_from_host(
    state: &Arc<ClusterState>,
    vm: &crate::services::vm::ClusterVm,
    source_host_id: &str,
) -> Result<(), String> {
    let job = crate::services::migration::MigrationService::reserve(
        state,
        &vm.id,
        None,
        Some(source_host_id),
        None,
        None,
    )?;
    job.run(state.clone()).await
}

/// Shutdown mode: gracefully stop all running VMs on the host without migrating.
pub async fn shutdown_host_vms(state: &Arc<ClusterState>, host_id: &str) {
    tracing::info!("Maintenance: Shutting down all VMs on host {}", host_id);

    let vms = {
        let db = match state.db.lock() {
            Ok(db) => db,
            Err(_) => return,
        };
        VmService::list_by_host(&db, host_id).unwrap_or_default()
    };

    let running: Vec<_> = vms.iter().filter(|v| v.state == "running").collect();
    if running.is_empty() {
        tracing::info!("Maintenance: No running VMs to shut down");
        return;
    }

    let node = match state.nodes.get(host_id) {
        Some(n) => n.clone(),
        None => return,
    };

    let client = match NodeClient::new(&node.address, &node.agent_token) {
        Ok(c) => c,
        Err(_) => return,
    };

    let mut stopped = 0;
    for vm in &running {
        let _guard = match crate::operations::VmOperation::acquire(state, &vm.id) {
            Ok(guard) => guard,
            Err(error) => {
                tracing::warn!("Skipping shutdown of {}: {error}", vm.id);
                continue;
            }
        };
        let still_owned = state
            .db
            .lock()
            .ok()
            .and_then(|db| VmService::get(&db, &vm.id).ok())
            .is_some_and(|v| v.host_id.as_deref() == Some(host_id) && v.state == "running");
        if !still_owned {
            continue;
        }
        tracing::info!("Maintenance: Stopping VM '{}'", vm.name);
        match client.stop_vm(&vm.id).await {
            Ok(resp) if resp.success => {
                if let Ok(db) = state.db.lock() {
                    VmService::update_state(&db, &vm.id, "stopping").ok();
                }
                stopped += 1;
            }
            Ok(resp) => tracing::error!("Shutdown of {} rejected: {:?}", vm.id, resp.error),
            Err(error) => tracing::error!("Shutdown of {} unconfirmed: {error}", vm.id),
        }
    }

    if let Ok(db) = state.db.lock() {
        EventService::log(
            &db,
            "info",
            "host",
            &format!(
                "Maintenance shutdown: {} shutdown requests accepted",
                stopped
            ),
            Some("host"),
            Some(host_id),
            Some(host_id),
        );
    }

    tracing::info!(
        "Maintenance: {} shutdown requests accepted on host {}",
        stopped,
        host_id
    );
}
