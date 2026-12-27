//! Restart HA and checkpoint takeover have distinct admission and execution paths.
//! Missing heartbeats indicate suspected failure. They are never a fencing receipt.

mod close;
mod diagnostics;
pub(crate) mod fencing;
mod inventory;
mod mirror;
pub(crate) mod policy;
use policy::{Mode, Policy};
#[cfg(test)]
pub(crate) mod tests;

use crate::{
    node_client::NodeClient,
    services::{
        event::EventService,
        placement::check_firmware,
        task::TaskService,
        vm::{ClusterVm, VmService},
    },
    state::{ClusterState, NodeConnection, NodeStatus},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::sync::Arc;
use vmm_core::cluster::{HostStatus, ProvisionVmRequest, ProvisionVmResponse};

/// Additional veto for a VM reservation with a missing or inconsistent task.
/// Keep the active task checks as well. A false result grants no authority.
/// Both predicates borrow the caller's connection and transaction snapshot.
pub(crate) fn orphaned_reservation(db: &Connection, vm: &str) -> rusqlite::Result<bool> {
    fencing::orphaned_reservation(db, vm)
}

/// Includes unknown or damaged handoffs, even after a terminal migration row.
pub(crate) fn unresolved_close(db: &Connection, vm: &str) -> rusqlite::Result<bool> {
    close::hold(db, vm).map(|hold| hold.is_some())
}

pub async fn handle_host_failure(state: &Arc<ClusterState>, source: &str) {
    let mut vms = {
        let Ok(db) = state.db.lock() else { return };
        match VmService::list_ha_protected_by_host(&db, source) {
            Ok(vms) => vms,
            Err(e) => {
                tracing::error!("HA inventory failed for {source}: {e}");
                return;
            }
        }
    };
    vms.sort_by_key(|vm| match vm.ha_restart_priority.as_str() {
        "high" => 0,
        "medium" => 1,
        _ => 2,
    });
    for vm in vms {
        if let Err(e) = recover(state, &vm, source).await {
            tracing::error!("HA failed for {}: {e}", vm.id);
            if let Ok(db) = state.db.lock() {
                EventService::log(
                    &db,
                    "error",
                    "ha",
                    &format!("HA '{}' blocked: {e}", vm.name),
                    Some("vm"),
                    Some(&vm.id),
                    Some(source),
                );
            }
        }
    }
}

struct Plan {
    images: Vec<vmm_core::cluster::ColdSanImage>,
    source_san: String,
    target_san: String,
    target_heartbeat: i64,
    source_heartbeat: String,
    missed: u32,
    source_address: String,
    source_token: String,
    node: NodeConnection,
    config: Value,
    mode: Mode,
    ram: u32,
}

#[derive(Clone, Copy)]
enum Stage<'a> {
    Select,
    BeforeStart(&'a Plan, &'a str),
    Confirm(&'a Plan, &'a str),
}

// Called under the DB mutex. Heartbeat can take the locks in the opposite order,
// so never wait for a DashMap guard here.
fn plan(
    state: &ClusterState,
    db: &Connection,
    vm: &ClusterVm,
    source: &str,
    stage: Stage<'_>,
) -> Result<Plan, String> {
    let expected = match stage {
        Stage::Select => None,
        Stage::BeforeStart(p, t) | Stage::Confirm(p, t) => Some((p, t)),
    };
    let source_node = state
        .nodes
        .try_get(source)
        .try_unwrap()
        .ok_or("Source status unavailable")?
        .clone();
    if source_node.status != NodeStatus::Offline
        || source_node.node_id != source
        || source_node.missed_heartbeats < 3
    {
        return Err("Source no longer offline".into());
    }
    let task = expected.map(|(_, id)| id);
    let (source_heartbeat,source_san): (String,String) = db.query_row(
        "SELECT h.last_heartbeat,h.san_node_id FROM vms v JOIN clusters c ON c.id=v.cluster_id
         JOIN hosts h ON h.id=v.host_id AND h.cluster_id=c.id
         WHERE v.id=?1 AND v.host_id=?2 AND c.id=?3 AND v.state='running'
         AND v.ha_protected=1 AND c.ha_enabled=1 AND c.ha_host_monitoring=1
         AND h.status='offline' AND h.maintenance_mode=0 AND h.connection_state='disconnected'
         AND h.san_enabled=1 AND trim(h.san_node_id)<>''
         AND h.address=?5 AND h.agent_token=?6
         AND unixepoch(h.last_heartbeat)<=unixepoch('now')
         AND NOT EXISTS(SELECT 1 FROM migrations WHERE vm_id=v.id AND status IN ('pending','in_progress','needs_review'))
         AND NOT EXISTS(SELECT 1 FROM tasks WHERE target_type='vm' AND target_id=v.id
             AND status IN ('queued','pending','running','needs_review') AND id IS NOT ?4)
         AND (?4 IS NULL OR EXISTS(SELECT 1 FROM tasks WHERE id=?4 AND status='running'
             AND target_type='vm' AND target_id=v.id))",
        params![vm.id, source, vm.cluster_id, task, source_node.address, source_node.agent_token],
        |row| Ok((row.get(0)?,row.get(1)?)),
    ).map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => "HA disabled, source changed or VM busy".into(),
        other => other.to_string(),
    })?;
    if expected.is_some_and(|(p, _)| {
        p.source_san != source_san
            || p.source_heartbeat != source_heartbeat
            || source_node.missed_heartbeats < p.missed
            || p.source_address != source_node.address
            || p.source_token != source_node.agent_token
    }) {
        return Err("Source reconnected or registration changed during HA".into());
    }
    let policy = Policy::load(db, &vm.id)
        .map_err(|e| e.to_string())?
        .ok_or("Missing VM")?;
    if policy.recovery_needs_review {
        return Err("Unresolved HA writer transition requires manual review".into());
    }
    if policy.close_hold.is_some() {
        return Err(close::BLOCKER.into());
    }
    if !policy.durable {
        return Err(policy::DURABILITY_REQUIRED.into());
    }
    let mode = policy.mode.ok_or("Unknown HA policy")?;
    if expected.is_some_and(|(p, _)| p.mode != mode) {
        return Err("HA disabled or policy changed".into());
    }
    if let Some((slot, reason)) = policy.source_inventory.blocked.first_key_value() {
        return Err(format!("Disk slot {slot}: {reason}"));
    }
    if let Some(error) = policy.assignment_error {
        return Err(error);
    }
    let images = policy.source_inventory.images;
    if expected.is_some_and(|(p, _)| p.images != images) {
        return Err("CoreSAN inventory changed".into());
    }
    let config = policy.config;
    let ram = config["ram_mb"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or("Invalid VM RAM")?;
    if expected.is_some_and(|(p, _)| p.config != config) {
        return Err("VM configuration changed".into());
    }

    if mode == Mode::Off {
        return Err("HA disabled".into());
    }
    check_firmware(&config)?;
    fencing::disks(&config)?;
    let mut stmt = db
        .prepare(
            "SELECT id,address,agent_token,unixepoch(last_heartbeat),san_node_id FROM hosts WHERE cluster_id=?1 AND id<>?2
         AND san_enabled=1 AND trim(san_node_id)<>'' AND san_node_id<>?4
         AND status='online' AND maintenance_mode=0 AND connection_state='connected'
         AND unixepoch('now')-unixepoch(last_heartbeat) BETWEEN 0 AND 30
         AND free_ram_mb BETWEEN ?3 AND total_ram_mb
         ORDER BY free_ram_mb DESC,id",
        )
        .map_err(|e| e.to_string())?;
    // After start the guest itself consumes the reserved RAM.
    let minimum_free = if matches!(stage, Stage::Confirm(..)) {
        0
    } else {
        ram
    };
    let mut rows = stmt
        .query(params![vm.cluster_id, source, minimum_free, source_san])
        .map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: String = row.get(0).map_err(|e| e.to_string())?;
        let Some(node) = state.nodes.try_get(&id).try_unwrap().map(|n| n.clone()) else {
            continue;
        };
        let target_san: String = row.get(4).map_err(|e| e.to_string())?;
        let target_heartbeat: i64 = row.get(3).map_err(|e| e.to_string())?;
        if node.status != NodeStatus::Online
            || node.missed_heartbeats != 0
            || node.node_id != id
            || node.agent_token.is_empty()
            || node.address.is_empty()
            || row.get::<_, String>(1).as_ref() != Ok(&node.address)
            || row.get::<_, String>(2).as_ref() != Ok(&node.agent_token)
            || expected.is_some_and(|(p, _)| {
                target_san != p.target_san
                    || target_heartbeat < p.target_heartbeat
                    || p.node.node_id != id
                    || p.node.address != node.address
                    || p.node.agent_token != node.agent_token
            })
        {
            continue;
        }
        let inventory =
            inventory::Inventory::load(db, &config, Some(&id)).map_err(|e| e.to_string())?;
        if !inventory.blocked.is_empty() || inventory.images != images {
            continue;
        }
        return Ok(Plan {
            images,
            source_san,
            target_san,
            target_heartbeat,
            source_heartbeat,
            missed: source_node.missed_heartbeats,
            source_address: source_node.address,
            source_token: source_node.agent_token,
            node,
            config,
            mode,
            ram,
        });
    }
    Err("No eligible HA target with current heartbeat and capacity".into())
}

async fn recover(state: &ClusterState, vm: &ClusterVm, source: &str) -> Result<(), String> {
    recover_with(state, vm, source, |node| {
        NodeClient::new(&node.address, &node.agent_token)
    })
    .await
}

async fn recover_with<A: RestartAgent>(
    state: &ClusterState,
    vm: &ClusterVm,
    source: &str,
    connect: impl FnOnce(&NodeConnection) -> Result<A, String>,
) -> Result<(), String> {
    let _operation = crate::operations::VmOperation::acquire(state, &vm.id)?;
    let (p, task, details) = {
        let db = state.db.lock().map_err(|_| "DB unavailable")?;
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let p = plan(state, &tx, vm, source, Stage::Select)?;
        let kind = match p.mode {
            Mode::Off => return Err("HA disabled".into()),
            Mode::Restart => "vm.ha_restart",
            Mode::RamMirror => "vm.ha_restore",
        };
        // Retain the selected hosts for diagnosis after the task has ended.
        // This snapshot never selects a future destination or grants authority.
        let details = json!({"vm_name":vm.name,"source_host":source,"target_host":p.node.node_id,
            "missing_evidence_at_selection":diagnostics::gaps(p.mode,&p.config,Some(source),Some(&p.node.node_id),&Default::default())});
        let details = details.to_string();
        let task = TaskService::create(&tx, kind, "vm", &vm.id, None, Some(&details))?;
        TaskService::start(&tx, &task)?;
        tx.commit().map_err(|e| e.to_string())?;
        (p, task, details)
    };
    let reserve = |permit: &fencing::Permit<'_>| {
        let db = state.db.lock().map_err(|_| "DB unavailable")?;
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        plan(state, &tx, vm, source, Stage::BeforeStart(&p, &task))?;
        permit.require_inventory(&p.images)?;
        permit.reserve(&tx)?;
        permit.check_live(std::time::Instant::now())?;
        tx.commit().map_err(|e| e.to_string())
    };
    let recheck = |pending: &fencing::Pending| {
        let db = state.db.lock().map_err(|_| "DB unavailable")?;
        plan(state, &db, vm, source, Stage::BeforeStart(&p, &task))?;
        pending.check_current(&db)
    };
    let request = fencing::Attempt {
        source_san: &p.source_san,
        target_san: &p.target_san,
        cluster: &vm.cluster_id,
        vm: &vm.id,
        source,
        target: &p.node.node_id,
        operation: &task,
        config: &p.config,
        mode: p.mode,
    };
    let mut activation_sent = false;
    let result = match p.mode {
        Mode::Off => Err("HA disabled".into()),
        Mode::Restart => {
            restart(
                &request,
                &p,
                connect(&p.node),
                reserve,
                recheck,
                &mut activation_sent,
            )
            .await
        }
        Mode::RamMirror => mirror::takeover(&request, reserve, recheck, &mut activation_sent).await,
    };
    let db = state.db.lock().map_err(|_| "DB unavailable")?;
    let result = result.and_then(|pending| {
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        plan(state, &tx, vm, source, Stage::Confirm(&p, &task))?;
        let changed = tx
            .execute(
                "UPDATE vms SET host_id=?1,state='running',updated_at=datetime('now')
                 WHERE id=?2 AND host_id=?3 AND cluster_id=?4 AND state='running'",
                params![p.node.node_id, vm.id, source, vm.cluster_id],
            )
            .map_err(|e| e.to_string())?;
        if changed != 1 {
            return Err("VM ownership changed during activation".into());
        }
        TaskService::complete(&tx, &task)?;
        EventService::log(
            &tx,
            "warning",
            "ha",
            &format!("HA {:?} '{}' on '{}'", p.mode, vm.name, p.node.hostname),
            Some("vm"),
            Some(&vm.id),
            Some(&p.node.node_id),
        );
        pending.finish(&tx)?;
        tx.commit().map_err(|e| e.to_string())
    });
    if let Err(e) = result {
        // A lost response may mean a running guest. Keep the reservation until
        // reconciled, even if a heartbeat overwrites the VM state.
        if activation_sent {
            let reason = format!(
                "Activation on {} uncertain; manual reconciliation required: {e}",
                p.node.node_id
            );
            if p.mode == Mode::RamMirror {
                record_ram_review(&db, &request, &details, &reason)?;
                return Err(reason);
            }
            db.execute(
                "UPDATE tasks SET status='needs_review',error=?1 WHERE id=?2 AND status='running' AND target_type='vm' AND target_id=?3",
                params![reason, task, vm.id],
            )
            .map_err(|e| e.to_string())?;
            return Err(reason);
        }
        db.execute(
            "UPDATE tasks SET status='failed',error=?1,completed_at=datetime('now')
                 WHERE id=?2 AND status='running' AND target_type='vm' AND target_id=?3",
            params![e, task, vm.id],
        )
        .map_err(|e| e.to_string())?;
        return Err(e);
    }
    Ok(())
}

// Only called after activation_sent. A changed selection keeps its running
// interlock and must never inherit a different operation's review phase.
fn record_ram_review(
    db: &Connection,
    request: &fencing::Attempt<'_>,
    details: &str,
    reason: &str,
) -> Result<(), String> {
    let marked = db
        .execute(
            "UPDATE tasks SET status='needs_review',error=?1,
           details_json=json_set(details_json,'$.ram_review',json_object(
             'phase','activation_sent','operation',id,'vm_id',target_id,'target_host',?4))
         WHERE id=?2 AND target_type='vm' AND target_id=?3 AND task_type='vm.ha_restore'
           AND status='running' AND details_json=?5",
            params![
                reason,
                request.operation,
                request.vm,
                request.target,
                details
            ],
        )
        .map_err(|e| e.to_string())?;
    if marked != 1 {
        return Err(format!("{reason}. HA task or selection changed"));
    }
    Ok(())
}

fn verify_target(
    p: &Plan,
    vm: &str,
    status: &HostStatus,
    expected: Option<&str>,
) -> Result<(), String> {
    let mut matches = status.vms.iter().filter(|v| v.id == vm);
    if status.node_id != p.node.node_id
        || matches.next().map(|v| v.state.as_str()) != expected
        || matches.next().is_some()
    {
        return Err("Unexpected target identity or VM state".into());
    }
    if expected != Some("running")
        && (status.free_ram_mb < u64::from(p.ram)
            || status.free_ram_mb > status.hardware.total_ram_mb)
    {
        return Err("Insufficient or invalid live RAM".into());
    }
    Ok(())
}

trait RestartAgent: fencing::readback::Authority {
    async fn get_status(&self) -> Result<HostStatus, String>;
    async fn provision_vm(&self, req: &ProvisionVmRequest) -> Result<ProvisionVmResponse, String>;
    // No production issuer exists. Never substitute GET status, cold_v1
    // fence, a local lease or a successful flush for this authorization.
    async fn writer_proof<'a>(
        &self,
        _request: &fencing::Attempt<'a>,
    ) -> Result<fencing::Proof<'a>, String> {
        Err(fencing::UNAVAILABLE.into())
    }

    // Only an atomic, idempotent activation bound to these grants may succeed.
    // The existing agent start_vm endpoint cannot enforce this contract.
    async fn start_once(&self, _permit: fencing::Permit<'_>) -> Result<fencing::Receipt, String> {
        Err("Fenced start unavailable".into())
    }
}

impl fencing::readback::Authority for NodeClient {}

impl RestartAgent for NodeClient {
    async fn get_status(&self) -> Result<HostStatus, String> {
        NodeClient::get_status(self).await
    }
    async fn provision_vm(&self, req: &ProvisionVmRequest) -> Result<ProvisionVmResponse, String> {
        NodeClient::provision_vm(self, req).await
    }
}

async fn restart(
    request: &fencing::Attempt<'_>,
    p: &Plan,
    client: Result<impl RestartAgent, String>,
    reserve: impl FnOnce(&fencing::Permit<'_>) -> Result<(), String>,
    recheck: impl Fn(&fencing::Pending) -> Result<(), String>,
    sent: &mut bool,
) -> Result<fencing::Confirmed, String> {
    let client = client?;
    let proof = client.writer_proof(request).await?;
    let permit = fencing::authorize(request, proof, std::time::Instant::now())?;
    reserve(&permit)?;
    let pending = permit.pending();
    let initial = pending.until_expiry(client.get_status()).await?;
    verify_target(p, request.vm, &initial, None)?;
    pending.revalidate(&client).await?;
    recheck(&pending)?;
    permit.check_live(std::time::Instant::now())?;
    let reply = pending
        .until_expiry(client.provision_vm(&ProvisionVmRequest {
            vm_id: request.vm.to_owned(),
            config: p.config.clone(),
        }))
        .await?;
    if !reply.success || reply.vm_id != request.vm || reply.error.is_some() {
        return Err(reply
            .error
            .unwrap_or_else(|| "Provision not confirmed".into()));
    }
    let installed = pending.until_expiry(client.get_status()).await?;
    verify_target(p, request.vm, &installed, Some("stopped"))?;
    if installed.uptime_secs < initial.uptime_secs {
        return Err("Target agent restarted or returned an older status".into());
    }
    pending.revalidate(&client).await?;
    recheck(&pending)?;
    permit.check_live(std::time::Instant::now())?;
    let start_time = std::time::Instant::now();
    *sent = true;
    // Expiry after dispatch leaves activation uncertain. Never retry a
    // dropped start request or infer that the remote guest stopped.
    let receipt = pending.until_expiry(client.start_once(permit)).await?;
    let running = pending.until_expiry(client.get_status()).await?;
    verify_target(p, request.vm, &running, Some("running"))?;
    // Uptime can disprove a reply, but cannot prove an operation identity.
    if running.uptime_secs < installed.uptime_secs
        || running
            .vms
            .iter()
            .any(|v| v.id == request.vm && v.uptime_secs > start_time.elapsed().as_secs())
    {
        return Err("Running status predates this activation or agent restarted".into());
    }
    pending.confirm_activation(receipt, &client).await
}
