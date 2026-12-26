//! State reconciler — syncs cluster DB with node reality after reconnect.

use crate::node_client::NodeClient;
use crate::services::event::EventService;
use crate::services::vm::VmService;
use crate::state::ClusterState;
use std::sync::Arc;

/// Reconcile state when a host reconnects after being offline.
pub async fn reconcile_host(state: &Arc<ClusterState>, host_id: &str) {
    tracing::info!(
        "Reconciler: Starting state reconciliation for host {}",
        host_id
    );

    let node = match state.nodes.get(host_id) {
        Some(n) => n.clone(),
        None => return,
    };

    let client = match NodeClient::new(&node.address, &node.agent_token) {
        Ok(c) => c,
        Err(_) => return,
    };

    let agent_status = match client.get_status().await {
        Ok(s) => s,
        Err(_) => return,
    };

    let mut stopped = 0;
    let mut reclaimed = 0;
    for vm in agent_status.vms.iter().filter(|v| v.state == "running") {
        let Ok(_guard) = crate::operations::VmOperation::acquire(state, &vm.id) else {
            continue;
        };
        // Decide under the same reservation as the remote command. Never
        // interpret a failed database lookup as authority to stop a guest.
        let should_stop = {
            let Ok(db) = state.db.lock() else { return };
            let Ok(record) = VmService::get(&db, &vm.id) else {
                tracing::warn!(
                    "Unknown running VM {} on {}, review required",
                    vm.id,
                    host_id
                );
                continue;
            };
            match record.host_id.as_deref() {
                Some(owner) if owner != host_id => true,
                _ if record.state == "orphaned" => {
                    match db.execute(
                        "UPDATE vms SET host_id=?1, state='running', updated_at=datetime('now')
                         WHERE id=?2 AND state='orphaned' AND (host_id IS NULL OR host_id=?1)",
                        [host_id, &vm.id],
                    ) {
                        Ok(1) => reclaimed += 1,
                        _ => tracing::warn!("Could not reclaim VM {}", vm.id),
                    }
                    false
                }
                _ => false,
            }
        };
        if should_stop {
            match client.force_stop_vm(&vm.id).await {
                Ok(response) if response.success => stopped += 1,
                _ => tracing::warn!(
                    "Unable to confirm stale VM {} stopped on {}",
                    vm.id,
                    host_id
                ),
            }
        }
    }

    if stopped > 0 || reclaimed > 0 {
        if let Ok(db) = state.db.lock() {
            EventService::log(
                &db,
                "info",
                "host",
                &format!(
                    "Reconciliation: {} stopped, {} reclaimed",
                    stopped, reclaimed
                ),
                Some("host"),
                Some(host_id),
                Some(host_id),
            );
        }
        tracing::info!(
            "Reconciler: Host {} — {} stopped, {} reclaimed",
            host_id,
            stopped,
            reclaimed
        );
    }
}
