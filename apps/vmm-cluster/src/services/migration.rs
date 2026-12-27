//! CoreSAN-only cold migration. The old binary transfer had no compatible
//! receiver. A cold_v1 envelope cannot be mistaken for a legacy provision.
use super::{
    event::EventService,
    host::HostService,
    placement::{image_mounts, runtime_proof, ProofProvider},
    task::TaskService,
    vm::VmService,
};
use crate::{
    node_client::NodeClient,
    operations::VmOperation,
    state::{ClusterState, NodeConnection},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use vmm_core::cluster::{
    cold_inventory, ColdAction, ColdCommand, ColdFence, ColdMount, ColdRequest, ColdRuntime,
    ColdSanGrant, ColdStatus,
};

pub struct MigrationService;

pub struct Migration {
    _guard: VmOperation,
    pub task: String,
    id: i64,
    vm: String,
    cluster: String,
    source: NodeConnection,
    target: NodeConnection,
    config: Value,
    roots: Vec<ColdMount>,
    proof_provider: ProofProvider,
    grant: ColdSanGrant,
    drs: Option<i64>,
    review: bool,
}

fn sql(e: rusqlite::Error) -> String {
    e.to_string()
}

// Each action has a committed intent before dispatch and a separate receipt.
// Only these two prefixes are valid. A stopped guest must never get a start.
const RUNNING: &[&str] = &[
    "reserved",
    "target_absent",
    "check_target_intent",
    "target_checked",
    "check_source_intent",
    "source_checked",
    "preflight_running",
    "stop_intent",
    "stop_accepted",
    "source_stopped",
    "fence_intent",
    "source_fenced",
    "install_intent",
    "target_installed",
    "target_assigned",
    "start_intent",
    "start_accepted",
    "target_running",
    "retire_intent",
    "source_retired",
];
const STOPPED: &[&str] = &[
    "reserved",
    "target_absent",
    "check_target_intent",
    "target_checked",
    "check_source_intent",
    "source_checked",
    "preflight_stopped",
    "source_stopped",
    "fence_intent",
    "source_fenced",
    "install_intent",
    "target_installed",
    "target_assigned",
    "target_stopped",
    "retire_intent",
    "source_retired",
];

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Receipt {
    pub seq: usize,
    pub step: &'static str,
    pub recorded_at: String,
}

fn next_step(history: &[Receipt], step: &str) -> Result<&'static str, String> {
    [RUNNING, STOPPED]
        .into_iter()
        .find_map(|path| {
            let expected = *path.get(history.len())?;
            (expected == step && history.iter().zip(path).all(|(r, s)| r.step == *s))
                .then_some(expected)
        })
        .ok_or_else(|| format!("Invalid migration journal transition to {step}"))
}

pub(crate) fn read_journal(
    db: &Connection,
    id: i64,
    vm: &str,
    task: &str,
    source: &str,
    target: &str,
) -> Result<Vec<Receipt>, String> {
    let mut stmt=db.prepare(
        "SELECT seq,step,recorded_at,vm_id=?2 AND task_id=?3 AND source_host_id=?4 AND target_host_id=?5
         FROM migration_ack_journal WHERE migration_id=?1 ORDER BY seq"
    ).map_err(sql)?;
    let mut rows = stmt
        .query(params![id, vm, task, source, target])
        .map_err(sql)?;
    let mut history = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let seq: usize = row.get(0).map_err(sql)?;
        if seq != history.len() + 1 || !row.get::<_, bool>(3).map_err(sql)? {
            return Err("Migration journal identity or sequence mismatch".into());
        }
        let step = next_step(&history, &row.get::<_, String>(1).map_err(sql)?)?;
        history.push(Receipt {
            seq,
            step,
            recorded_at: row.get(2).map_err(sql)?,
        });
    }
    Ok(history)
}

// A WAL commit with synchronous=NORMAL may disappear on power loss even
// after an agent acted on it. Do not silently change the shared connection.
fn require_durable_commits(db: &Connection) -> Result<(), String> {
    let synchronous: i64 = db
        .query_row("PRAGMA main.synchronous", [], |row| row.get(0))
        .map_err(sql)?;
    let mode: String = db
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(sql)?;
    if synchronous < 2
        || mode == "off"
        || (mode == "memory" && db.path().is_some_and(|p| !p.is_empty()))
    {
        return Err(
            "Migration requires durable SQLite journaling and synchronous=FULL or EXTRA".into(),
        );
    }
    Ok(())
}

fn create_journal(db: &Connection) -> Result<(), String> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS migration_ack_journal(
        migration_id INTEGER NOT NULL REFERENCES migrations(id),
        seq INTEGER NOT NULL CHECK(seq>0),
        vm_id TEXT NOT NULL, task_id TEXT NOT NULL,
        source_host_id TEXT NOT NULL, target_host_id TEXT NOT NULL,
        step TEXT NOT NULL, recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
        PRIMARY KEY(migration_id,seq), UNIQUE(migration_id,step)
    )").map_err(sql)
}

fn claim(
    db: &Connection,
    vm: &str,
    name: &str,
    source: &str,
    target: &str,
    reason: &str,
    user: Option<i64>,
) -> Result<i64, String> {
    let changed=db.execute("INSERT INTO migrations(vm_id,vm_name,source_host_id,target_host_id,migration_type,reason,status,initiated_by)
        SELECT ?1,?2,?3,?4,'cold',?5,'in_progress',?6 WHERE NOT EXISTS(
        SELECT 1 FROM migrations WHERE vm_id=?1 AND status IN ('pending','in_progress','needs_review'))",
        params![vm,name,source,target,reason,user]).map_err(sql)?;
    if changed != 1 {
        return Err("Migration active or awaiting review".into());
    }
    Ok(db.last_insert_rowid())
}

impl MigrationService {
    pub fn reserve(
        state: &ClusterState,
        vm_id: &str,
        requested: Option<&str>,
        evacuate: Option<&str>,
        user: Option<i64>,
        drs: Option<i64>,
    ) -> Result<Migration, String> {
        Self::reserve_with_proof(state, vm_id, requested, evacuate, user, drs, runtime_proof)
    }

    fn reserve_with_proof(
        state: &ClusterState,
        vm_id: &str,
        requested: Option<&str>,
        evacuate: Option<&str>,
        user: Option<i64>,
        drs: Option<i64>,
        proof_provider: ProofProvider,
    ) -> Result<Migration, String> {
        let guard = VmOperation::acquire(state, vm_id)?;
        let mut db = state.db.lock().map_err(|_| "DB lock")?;
        let tx = db.transaction().map_err(sql)?;
        let vm = VmService::get(&tx, vm_id)?;
        let ha_active: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE target_type='vm' AND target_id=?1
             AND task_type IN ('vm.ha_restart','vm.ha_restore')
             AND status IN ('queued','pending','running','needs_review'))",
                [vm_id],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if ha_active {
            return Err("HA restart active or unresolved".into());
        }
        let src = vm.host_id.as_deref().ok_or("VM has no source")?;
        let host = HostService::get(&tx, src)?;
        if host.cluster_id != vm.cluster_id
            || !matches!(host.status.as_str(), "online" | "maintenance")
            || evacuate.is_some_and(|id| id != src || !host.maintenance_mode)
        {
            return Err("Source changed or unavailable".into());
        }
        let source = state.nodes.get(src).ok_or("Source disconnected")?.clone();
        if source.address != host.address
            || source.missed_heartbeats != 0
            || !matches!(
                source.status,
                crate::state::NodeStatus::Online | crate::state::NodeStatus::Maintenance
            )
        {
            return Err("Source connection stale".into());
        }
        let config = VmService::get_config(&tx, vm_id)?;
        super::placement::check_disk_assignments(&tx, &vm.cluster_id, vm_id, &config)?;
        let mut hosts = HostService::list(&tx)?;
        hosts.sort_by_key(|h| std::cmp::Reverse(h.free_ram_mb));
        let mut error = "No eligible online target with sufficient RAM and CPU".to_string();
        let (target, roots) = hosts
            .into_iter()
            .find_map(|h| {
                if requested.is_some_and(|id| h.id != id)
                    || h.id == src
                    || h.cluster_id != vm.cluster_id
                    || h.status != "online"
                    || h.maintenance_mode
                    || h.free_ram_mb < i64::from(vm.ram_mb)
                    || i64::from(h.cpu_cores) < i64::from(vm.cpu_cores)
                {
                    return None;
                }
                let node = state.nodes.get(&h.id)?.clone();
                if node.address != h.address
                    || node.missed_heartbeats != 0
                    || node.status != crate::state::NodeStatus::Online
                    || node.node_id != h.id
                    || source.node_id != src
                    || node.address == source.address
                {
                    return None;
                }
                match image_mounts(&tx, &vm.cluster_id, src, &h.id, &config) {
                    Ok(roots) => Some((node, roots)),
                    Err(e) => {
                        error = e;
                        None
                    }
                }
            })
            .ok_or(error)?;
        let reason = if drs.is_some() {
            "drs"
        } else if evacuate.is_some() {
            "maintenance"
        } else {
            "manual"
        };
        if let Some(rec) = drs {
            super::drs_service::DrsService::check_reservation(&tx, rec, vm_id, src, &target.node_id)?;
            let claimed = tx.execute(
                "UPDATE drs_recommendations SET status='applying' WHERE id=?1 AND vm_id=?2
                 AND source_host_id=?3 AND target_host_id=?4 AND cluster_id=?5 AND status='pending'",
                params![rec,vm_id,src,target.node_id,vm.cluster_id]).map_err(sql)?;
            if claimed != 1 {
                return Err("Stale DRS recommendation".into());
            }
        }
        let id = claim(&tx, vm_id, &vm.name, src, &target.node_id, reason, user)?;
        let details = json!({"ack_journal_version":1,"migration_id":id,"vm_name":vm.name,"source_host":src,"target_host":target.node_id,"reason":reason,"migration_type":"cold","drs_id":drs});
        let task = TaskService::create(
            &tx,
            "vm.migrate",
            "vm",
            vm_id,
            user,
            Some(&details.to_string()),
        )?;
        let images = cold_inventory(&config, &roots)?;
        let grant = proof_provider(&task, vm_id, src, &target.node_id, &images)?;
        grant.verify(&task, vm_id, src, &target.node_id, &images)?;
        TaskService::start(&tx, &task)?;
        create_journal(&tx)?;
        let job = Migration {
            _guard: guard,
            task,
            id,
            vm: vm_id.into(),
            cluster: vm.cluster_id,
            source,
            target,
            config,
            roots,
            proof_provider,
            grant,
            drs,
            review: false,
        };
        job.validate(&tx, false, true)?;
        job.append(&tx, "reserved")?;
        tx.commit().map_err(sql)?;
        Ok(job)
    }
}

fn finish_row(
    db: &Connection,
    id: i64,
    vm: &str,
    status: &str,
    error: Option<&str>,
) -> Result<(), String> {
    let changed = db
        .execute(
            "UPDATE migrations SET status=?3,error=?4,completed_at=datetime('now')
         WHERE id=?1 AND vm_id=?2 AND status='in_progress'",
            params![id, vm, status, error],
        )
        .map_err(sql)?;
    if changed != 1 {
        return Err("Lost migration reservation".into());
    }
    Ok(())
}

impl Migration {
    fn history(&self, db: &Connection) -> Result<Vec<Receipt>, String> {
        read_journal(
            db,
            self.id,
            &self.vm,
            &self.task,
            &self.source.node_id,
            &self.target.node_id,
        )
    }

    fn append(&self, tx: &rusqlite::Transaction<'_>, step: &str) -> Result<(), String> {
        require_durable_commits(tx)?;
        let history = self.history(tx)?;
        let step = next_step(&history, step)?;
        let assigned =
            step == "target_assigned" || history.iter().any(|r| r.step == "target_assigned");
        let owner = if assigned {
            &self.target.node_id
        } else {
            &self.source.node_id
        };
        let changed=tx.execute(
            "INSERT INTO migration_ack_journal(migration_id,seq,vm_id,task_id,source_host_id,target_host_id,step)
             SELECT m.id,?2,m.vm_id,t.id,m.source_host_id,m.target_host_id,?7
             FROM migrations m JOIN tasks t ON t.id=?4 AND t.target_id=m.vm_id
             JOIN vms v ON v.id=m.vm_id AND v.host_id=?8 AND v.cluster_id=?9
             WHERE m.id=?1 AND m.vm_id=?3 AND m.source_host_id=?5 AND m.target_host_id=?6
             AND m.status='in_progress' AND t.task_type='vm.migrate' AND t.target_type='vm' AND t.status='running'",
            params![self.id, history.len()+1,self.vm,self.task,self.source.node_id,self.target.node_id,step,owner,self.cluster]
        ).map_err(sql)?;
        if changed != 1 {
            return Err(format!("Lost reservation or owner at {step}"));
        }
        Ok(())
    }

    fn record(&self, state: &ClusterState, step: &str) -> Result<(), String> {
        let mut db = state.db.lock().map_err(|_| "DB lock")?;
        let tx = db.transaction().map_err(sql)?;
        match step {
            "start_intent" => self.validate(&tx, true, true)?,
            "retire_intent" => self.validate(&tx, true, false)?,
            "check_target_intent"
            | "check_source_intent"
            | "install_intent"
            | "fence_intent"
            | "stop_intent" => self.validate(&tx, false, true)?,
            "preflight_running" | "preflight_stopped" => {
                self.validate(&tx, false, true)?;
                TaskService::update_progress(&tx, &self.task, 20)?;
            }
            "source_stopped" => {
                self.validate(&tx, false, true)?;
                VmService::update_state(&tx, &self.vm, "stopped")?;
                TaskService::update_progress(&tx, &self.task, 45)?;
            }
            "target_assigned" => {
                self.validate(&tx, false, true)?;
                VmService::assign_host(&tx, &self.vm, &self.target.node_id)?;
                TaskService::update_progress(&tx, &self.task, 75)?;
            }
            "target_running" | "target_stopped" => {
                VmService::update_state(
                    &tx,
                    &self.vm,
                    if step == "target_running" {
                        "running"
                    } else {
                        "stopped"
                    },
                )?;
            }
            _ => {}
        }
        self.append(&tx, step)?;
        tx.commit().map_err(sql)
    }

    pub async fn run(mut self, state: Arc<ClusterState>) -> Result<(), String> {
        let result = self.transfer(&state).await;
        self.finalize(&state, result)
    }

    fn finalize(&self, state: &ClusterState, result: Result<(), String>) -> Result<(), String> {
        let status = match &result {
            Ok(()) => "completed",
            Err(_) if self.review => "needs_review",
            Err(_) => "failed",
        };
        let message = format!(
            "Cold migration {} task {} VM {} {} -> {} {}: {}",
            self.id,
            self.task,
            self.vm,
            self.source.node_id,
            self.target.node_id,
            status,
            result
                .as_ref()
                .err()
                .map(String::as_str)
                .unwrap_or("confirmed")
        );
        if result.is_err() {
            tracing::error!("{message}");
        }
        if let Err(e) = self.finish(state, status, &result, &message) {
            tracing::error!("{message}; cannot finalize: {e}");
            return Err(format!("{message}; cannot finalize: {e}"));
        }
        result
    }

    fn finish(
        &self,
        state: &ClusterState,
        status: &str,
        result: &Result<(), String>,
        message: &str,
    ) -> Result<(), String> {
        let mut db = state.db.lock().map_err(|_| "DB lock")?;
        let tx = db.transaction().map_err(sql)?;
        require_durable_commits(&tx)?;
        let history = self.history(&tx)?;
        let last = history.last().ok_or("Missing migration journal")?.step;
        if status == "completed" {
            self.validate(&tx, true, false)?;
            if last != "source_retired" {
                return Err("Cannot complete without durable retirement ACK".into());
            }
            let valid: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM vms v JOIN tasks t ON t.target_id=v.id
                 JOIN migrations m ON m.vm_id=v.id
                 WHERE v.id=?1 AND v.host_id=?2 AND t.id=?3 AND t.task_type='vm.migrate'
                 AND t.target_type='vm' AND t.status='running' AND m.id=?4
                 AND m.source_host_id=?5 AND m.target_host_id=v.host_id)",
                    params![
                        self.vm,
                        self.target.node_id,
                        self.task,
                        self.id,
                        self.source.node_id
                    ],
                    |r| r.get(0),
                )
                .map_err(sql)?;
            if !valid {
                return Err("Lost migration task or target ownership".into());
            }
        }
        if status == "failed"
            && history
                .iter()
                .any(|r| matches!(r.step, "stop_intent" | "fence_intent"))
        {
            return Err("Cannot release an unresolved migration".into());
        }
        finish_row(
            &tx,
            self.id,
            &self.vm,
            status,
            result.as_ref().err().map(String::as_str),
        )?;
        match result {
            Ok(()) => TaskService::complete(&tx, &self.task)?,
            Err(_) => TaskService::fail(&tx, &self.task, message)?,
        }
        if let Some(rec) = self.drs {
            tx.execute(
                "UPDATE drs_recommendations SET status=?2 WHERE id=?1 AND status='applying'",
                params![
                    rec,
                    if result.is_ok() {
                        "applied"
                    } else if self.review {
                        "failed"
                    } else {
                        "pending"
                    }
                ],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        EventService::log(
            &db,
            if result.is_ok() { "info" } else { "error" },
            "vm",
            message,
            Some("vm"),
            Some(&self.vm),
            Some(&self.target.node_id),
        );
        Ok(())
    }

    fn validate(
        &self,
        db: &Connection,
        assigned: bool,
        check_capacity: bool,
    ) -> Result<(), String> {
        let vm = VmService::get(db, &self.vm)?;
        let target = HostService::get(db, &self.target.node_id)?;
        let source = HostService::get(db, &self.source.node_id)?;
        for node in [&self.source, &self.target] {
            if node.agent_token.is_empty()
                || HostService::get_agent_token(db, &node.node_id)? != node.agent_token
            {
                return Err("Agent registration changed".into());
            }
        }
        if source.address != self.source.address
            || source.cluster_id != self.cluster
            || !matches!(source.status.as_str(), "online" | "maintenance")
            || target.address != self.target.address
            || (check_capacity && target.free_ram_mb < i64::from(vm.ram_mb))
            || i64::from(target.cpu_cores) < i64::from(vm.cpu_cores)
        {
            return Err("Host or capacity changed".into());
        }
        super::placement::check_disk_assignments(db, &self.cluster, &self.vm, &self.config)?;
        let owner = if assigned { &self.target } else { &self.source };
        if vm.host_id.as_deref() != Some(&owner.node_id)
            || vm.cluster_id != self.cluster
            || target.cluster_id != self.cluster
            || target.status != "online"
            || target.maintenance_mode
            || VmService::get_config(db, &self.vm)? != self.config
            || image_mounts(
                db,
                &self.cluster,
                &self.source.node_id,
                &self.target.node_id,
                &self.config,
            )? != self.roots
        {
            return Err("Placement or configuration changed".into());
        }
        if super::placement::host_bindings(
            db,
            &self.cluster,
            &self.source.node_id,
            &self.target.node_id,
        )? != self.grant.san_nodes
        {
            return Err("CoreSAN registration changed during handoff".into());
        }
        let images = cold_inventory(&self.config, &self.roots)?;
        let current = (self.proof_provider)(
            &self.task,
            &self.vm,
            &self.source.node_id,
            &self.target.node_id,
            &images,
        )?;
        current.verify(
            &self.task,
            &self.vm,
            &self.source.node_id,
            &self.target.node_id,
            &images,
        )?;
        if current != self.grant {
            return Err("CoreSAN handoff binding changed".into());
        }
        Ok(())
    }

    // A previous command ACK alone cannot establish that the source is
    // still fenced or that the installed target has the expected state.
    async fn verify_pair(
        &self,
        src: &impl Agent,
        dst: &impl Agent,
        running: bool,
    ) -> Result<(), String> {
        let source = src.inspect(self, true).await?;
        let target = dst.inspect(self, false).await?;
        for (status, node, action, runtime, fence) in [
            (
                source,
                &self.source,
                ColdAction::Fence,
                ColdRuntime::Stopped,
                ColdFence::Held {
                    task: self.task.clone(),
                },
            ),
            (
                target,
                &self.target,
                ColdAction::Install,
                if running {
                    ColdRuntime::Running
                } else {
                    ColdRuntime::Stopped
                },
                ColdFence::Clear,
            ),
        ] {
            if status.node != node.node_id
                || status.vm != self.vm
                || !status.defined
                || status.runtime != runtime
                || status.fence != fence
                || status.writer_handoff_pending != Some(false)
                || status.slot_binding.as_ref() != Some(&self.grant.slot_binding())
                || status.receipt.as_ref().is_none_or(|r| {
                    r.task != self.task
                        || r.cold_v1 != action
                        || r.node != node.node_id
                        || r.vm != self.vm
                })
            {
                return Err(format!("Conflicting migration state on {}", node.node_id));
            }
        }
        Ok(())
    }

    async fn transfer(&mut self, state: &ClusterState) -> Result<(), String> {
        let source = Remote::new(&self.source)?;
        let target = Remote::new(&self.target)?;
        // This protocol cannot bind STOP to the original source generation.
        // Probe before even CheckTarget, which can persist agent state.
        self.review = true;
        let status = source
            .client
            .cold_status(&source.node_id, &self.vm, None)
            .await
            .map_err(|e| format!("Source migration status unavailable: {e}"))?;
        // A confirmed ordinary running VM is a safe rejection. Keep the
        // review hold if the source, fence or writer state was ambiguous.
        if status.runtime == ColdRuntime::Running && Remote::unencumbered(&status) {
            self.review = false;
        }
        Remote::require_stopped(&status)?;
        self.handoff(state, &source, &target).await
    }

    async fn handoff(
        &mut self,
        state: &ClusterState,
        src: &impl Agent,
        dst: &impl Agent,
    ) -> Result<(), String> {
        // A contradictory or missing agent reply must not free the VM for HA.
        self.review = true;
        if dst.observed(self).await?.is_some() {
            return Err("Target already has VM".into());
        }
        self.record(state, "target_absent")?;
        self.record(state, "check_target_intent")?;
        dst.command(self, ColdAction::CheckTarget).await?;
        self.record(state, "target_checked")?;
        self.record(state, "check_source_intent")?;
        src.command(self, ColdAction::CheckSource).await?;
        self.record(state, "source_checked")?;
        let running = match src.observed(self).await?.as_deref() {
            Some("running") => true,
            Some("stopped") => false,
            other => return Err(format!("Unsafe source state: {other:?}")),
        };
        self.record(
            state,
            if running {
                "preflight_running"
            } else {
                "preflight_stopped"
            },
        )?;
        if running {
            self.record(state, "stop_intent")?;
            let stop = src
                .power(&self.vm, false)
                .await
                .map_err(|e| format!("Stop: {e}"))?;
            if !stop.success || stop.error.is_some() {
                return Err(format!("Stop not acknowledged: {:?}", stop.error));
            }
            self.record(state, "stop_accepted")?;
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    match src.observed(self).await?.as_deref() {
                        Some("stopped") => return Ok::<(), String>(()),
                        Some("running" | "stopping") => {
                            tokio::time::sleep(Duration::from_millis(500)).await
                        }
                        other => return Err(format!("Stop not confirmed: {other:?}")),
                    }
                }
            })
            .await
            .map_err(|_| "Source stop timeout")??;
        }
        self.record(state, "source_stopped")?;
        self.record(state, "fence_intent")?;
        src.command(self, ColdAction::Fence).await?;
        self.record(state, "source_fenced")?;
        self.record(state, "install_intent")?;
        dst.command(self, ColdAction::Install).await?;
        self.record(state, "target_installed")?;
        self.verify_pair(src, dst, false).await?;
        self.record(state, "target_assigned")?;
        if running {
            self.record(state, "start_intent")?;
            let start = dst
                .power(&self.vm, true)
                .await
                .map_err(|e| format!("Start: {e}"))?;
            if !start.success || start.error.is_some() {
                return Err(format!("Start not acknowledged: {:?}", start.error));
            }
            self.record(state, "start_accepted")?;
        }
        self.verify_pair(src, dst, running).await?;
        self.record(
            state,
            if running {
                "target_running"
            } else {
                "target_stopped"
            },
        )?;
        self.record(state, "retire_intent")?;
        src.command(self, ColdAction::Retire).await?;
        self.record(state, "source_retired")
    }
}

trait Agent {
    async fn inspect(&self, job: &Migration, source: bool) -> Result<ColdStatus, String>;
    async fn observed(&self, job: &Migration) -> Result<Option<String>, String>;
    async fn command(&self, job: &Migration, action: ColdAction) -> Result<(), String>;
    async fn power(
        &self,
        vm: &str,
        start: bool,
    ) -> Result<vmm_core::cluster::AgentResponse, String>;
}

struct Remote {
    client: NodeClient,
    node_id: String,
}

impl Remote {
    fn unencumbered(status: &ColdStatus) -> bool {
        status.defined
            && status.fence == ColdFence::Clear
            && status.writer_handoff_pending == Some(false)
    }

    fn require_empty_target(status: &ColdStatus) -> Result<(), String> {
        if status.defined || status.runtime != ColdRuntime::Absent {
            return Err("Target VM definition or runtime not confirmed absent".into());
        }
        if status.fence != ColdFence::Clear || status.writer_handoff_pending != Some(false) {
            return Err("Target fence and writer handoff must both be confirmed clear".into());
        }
        Ok(())
    }

    fn require_stopped(status: &ColdStatus) -> Result<(), String> {
        if !status.defined || status.runtime != ColdRuntime::Stopped {
            return Err(format!("Source must be stopped before migration (defined={}, runtime={:?}). Task-bound STOP unavailable", status.defined, status.runtime));
        }
        if !Self::unencumbered(status) {
            return Err("Source fence and writer handoff must both be confirmed clear".into());
        }
        // Only a runtime check. The normal CoreSAN and fence checks still apply.
        Ok(())
    }

    fn new(node: &NodeConnection) -> Result<Self, String> {
        Ok(Self {
            client: NodeClient::for_migration(&node.address, &node.agent_token)?,
            node_id: node.node_id.clone(),
        })
    }
}

impl Agent for Remote {
    async fn inspect(&self, job: &Migration, _source: bool) -> Result<ColdStatus, String> {
        self.client
            .cold_status(&self.node_id, &job.vm, Some(&job.task))
            .await
            .map_err(|e| format!("Migration status {}: {e}", self.node_id))
    }
    async fn power(
        &self,
        _vm: &str,
        _start: bool,
    ) -> Result<vmm_core::cluster::AgentResponse, String> {
        // Never fall back to lifecycle POST, even if the source restarted.
        Err("Unbound migration power operation refused".into())
    }
    async fn command(&self, job: &Migration, action: ColdAction) -> Result<(), String> {
        self.client
            .cold_v1(
                &ColdRequest {
                    cold_v1: ColdCommand {
                        action,
                        task: job.task.clone(),
                        node: self.node_id.clone(),
                        vm: job.vm.clone(),
                        config: &job.config,
                        firmware: None,
                        roots: job.roots.clone(),
                    },
                },
                &job.grant,
            )
            .await
    }

    async fn observed(&self, job: &Migration) -> Result<Option<String>, String> {
        let status = self
            .client
            .get_status()
            .await
            .map_err(|e| format!("Status {}: {e}", self.node_id))?;
        if status.node_id != self.node_id {
            return Err("Agent identity mismatch".into());
        }
        let mut matches = status.vms.into_iter().filter(|v| v.id == job.vm);
        let value = matches.next().map(|v| v.state);
        if matches.next().is_some() {
            return Err("Duplicate VM in agent status".into());
        }
        if self.node_id == job.source.node_id && value.as_deref() != Some("stopped") {
            return Err("Source no longer confirmed stopped after preflight".into());
        }
        if self.node_id == job.target.node_id && value.is_none() {
            // An empty host list cannot establish absence of a persistent
            // definition or a writer hold. Keep review set on any ambiguity.
            let target = self
                .client
                .cold_status(&self.node_id, &job.vm, None)
                .await
                .map_err(|e| format!("Target migration status unavailable: {e}"))?;
            Self::require_empty_target(&target)?;
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque};
    use vmm_core::cluster::AgentResponse;

    fn test_proof(
        task: &str,
        vm: &str,
        source: &str,
        target: &str,
        images: &[vmm_core::cluster::ColdSanImage],
    ) -> Result<ColdSanGrant, String> {
        use vmm_core::cluster::{ColdSanIdentity, ColdSanProof};
        let checkpoint = uuid::Uuid::from_u128(5).to_string();
        let slots = images
            .iter()
            .enumerate()
            .map(|(i, image)| {
                let id = ColdSanIdentity {
                    slot: image.slot,
                    volume_id: image.volume_id.clone(),
                    rel_path: image.slot.split(&image.path).unwrap().1.into(),
                    file_id: 123 + i as i64,
                    size_bytes: 4096,
                    uds_socket: Some(format!("/run/vmm-san/{}.sock", image.volume_id)),
                };
                let uuid=|n|uuid::Uuid::from_u128((i as u128 + 1)*10+n).to_string();
                let open=serde_json::from_value(serde_json::json!({
                    "format":1,"transport":"coresan-uds","node_id":format!("san-{source}"),
                    "volume_id":id.volume_id,"rel_path":id.rel_path,"file_id":id.file_id.to_string(),
                    "local_instance_id":uuid(1),"session_id":uuid(2),"client_pid":42,
                    "version":3,"writer_epoch":4,"flush_id":uuid(3)
                })).unwrap();
                let confirmed: vmm_core::cluster::ColdSanReceipt = serde_json::from_value(serde_json::json!({
                    "manifest":{"format":1,"request":{"checkpoint_id":checkpoint,"source_node":format!("san-{source}"),
                        "target_node":format!("san-{target}"),"volume_id":id.volume_id,"rel_path":id.rel_path,"file_id":id.file_id},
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
        Ok(ColdSanGrant {
            checkpoint_id: checkpoint,
            san_nodes: (format!("san-{source}"), format!("san-{target}")),
            task: task.into(),
            vm: vm.into(),
            source: source.into(),
            target: target.into(),
            slots,
        })
    }

    fn reserve_test(
        state: &ClusterState,
        vm: &str,
        requested: Option<&str>,
        evacuate: Option<&str>,
        user: Option<i64>,
        drs: Option<i64>,
    ) -> Result<Migration, String> {
        MigrationService::reserve_with_proof(state, vm, requested, evacuate, user, drs, test_proof)
    }

    #[test]
    fn disk_assignments_cannot_hide_local_or_unmapped_devices() {
        let state = fixture();
        let db = state.db.lock().unwrap();
        let config = VmService::get_config(&db, "v").unwrap();
        let check = || super::super::placement::check_disk_assignments(&db, "c", "v", &config);
        db.execute_batch("INSERT INTO disk_images(id,name,datastore_id,path,vm_id) VALUES('disk','test','d','1','v');").unwrap();
        assert!(check().is_ok());
        for (change, reason) in [
            ("UPDATE disk_images SET path='extra'", "missing"),
            ("UPDATE disk_images SET path='boot'", "Iso"),
            ("UPDATE disk_images SET path='2',format='qcow2'", "Disk(1)"),
            (
                "UPDATE disk_images SET format='raw'; UPDATE datastores SET store_type='local'",
                "CoreSAN",
            ),
        ] {
            db.execute_batch(change).unwrap();
            assert!(check().unwrap_err().contains(reason));
        }
    }

    #[tokio::test]
    async fn late_unmapped_disk_preserves_ownership_and_stops_before_retirement() {
        let state = fixture();
        let mut job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
        state.db.lock().unwrap().execute_batch("CREATE TEMP TRIGGER attach_disk AFTER INSERT ON migration_ack_journal WHEN NEW.step='target_installed' BEGIN INSERT INTO disk_images(id,name,datastore_id,path,vm_id) VALUES('extra','late','d','additional','v'); END;").unwrap();
        let script = Script(RefCell::new(
            "absent check_target check_source stopped fence install fenced stopped"
                .split_whitespace()
                .collect(),
        ));
        let result = job.handoff(&state, &script, &script).await;
        assert!(result
            .as_ref()
            .unwrap_err()
            .contains("assigned disk missing"));
        assert!(job.finalize(&state, result).is_err());
        let db = state.db.lock().unwrap();
        assert_eq!(
            VmService::get(&db, "v").unwrap().host_id.as_deref(),
            Some("a")
        );
        assert_eq!(
            job.history(&db).unwrap().last().unwrap().step,
            "target_installed"
        );
    }

    #[test]
    fn assignment_conflict_blocks_every_entry_point_before_creating_a_task() {
        for (requested, evacuate, drs) in [
            (Some("b"), None, None),
            (None, Some("a"), None),
            (Some("b"), None, Some(1)),
        ] {
            let state = fixture();
            if evacuate.is_some() {
                state
                    .db
                    .lock()
                    .unwrap()
                    .execute_batch("UPDATE hosts SET maintenance_mode=1 WHERE id='a'")
                    .unwrap();
            }
            state.db.lock().unwrap().execute_batch(
                "INSERT INTO vms(id,name,cluster_id,host_id,config_json) VALUES('w','other','c','a','{}');
                 INSERT INTO disk_images(id,name,datastore_id,path,vm_id) VALUES('disk','test','d','1','w');",
            ).unwrap();
            let error = reserve_test(&state, "v", requested, evacuate, None, drs)
                .err()
                .unwrap();
            assert!(error.contains("disk assigned to another VM"), "{error}");
            let db = state.db.lock().unwrap();
            assert_eq!(
                db.query_row(
                    "SELECT (SELECT COUNT(*) FROM tasks) + (SELECT COUNT(*) FROM migrations)",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
                0
            );
        }
    }

    #[test]
    fn remote_requires_defined_stopped_source() {
        let mut status: ColdStatus = serde_json::from_value(json!({
            "node":"a","vm":"v","defined":true,"runtime":"stopped","fence":{"state":"unknown"}
        }))
        .unwrap();
        assert_eq!(status.writer_handoff_pending, None);
        assert!(Remote::require_stopped(&status).is_err());
        status.writer_handoff_pending = Some(false);
        assert!(Remote::require_stopped(&status).is_err());
        status.fence = ColdFence::Clear;
        status.writer_handoff_pending = None;
        assert!(Remote::require_stopped(&status).is_err());
        status.writer_handoff_pending = Some(false);
        Remote::require_stopped(&status).unwrap();
        status.defined = false;
        assert!(Remote::require_stopped(&status).is_err());
        status.defined = true;
        for runtime in [
            ColdRuntime::Running,
            ColdRuntime::Paused,
            ColdRuntime::Stopping,
            ColdRuntime::Absent,
            ColdRuntime::Unknown,
        ] {
            status.runtime = runtime;
            assert!(Remote::require_stopped(&status).is_err());
        }
        status.runtime = ColdRuntime::Stopped;
        status.writer_handoff_pending = Some(true);
        assert!(Remote::require_stopped(&status).is_err());
        status.writer_handoff_pending = Some(false);
        status.fence = ColdFence::Held { task: "old".into() };
        assert!(Remote::require_stopped(&status).is_err());
    }

    fn remote_fixture(base: &str) -> ClusterState {
        let state = fixture();
        for id in ["a", "b"] {
            let address = format!("{base}/{id}");
            state.nodes.get_mut(id).unwrap().address = address.clone();
            state
                .db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE hosts SET address=?1 WHERE id=?2",
                    params![address, id],
                )
                .unwrap();
        }
        state
    }

    #[test]
    fn remote_requires_explicitly_empty_clear_target() {
        let mut status: ColdStatus = serde_json::from_value(json!({
            "node":"b","vm":"v","defined":false,"runtime":"absent","fence":{"state":"clear"}
        }))
        .unwrap();
        assert!(Remote::require_empty_target(&status).is_err());
        status.writer_handoff_pending = Some(false);
        Remote::require_empty_target(&status).unwrap();
        status.defined = true;
        assert!(Remote::require_empty_target(&status).is_err());
        status.defined = false;
        for runtime in [
            ColdRuntime::Stopped,
            ColdRuntime::Running,
            ColdRuntime::Paused,
            ColdRuntime::Stopping,
            ColdRuntime::Unknown,
        ] {
            status.runtime = runtime;
            assert!(Remote::require_empty_target(&status).is_err());
        }
        status.runtime = ColdRuntime::Absent;
        status.writer_handoff_pending = Some(true);
        assert!(Remote::require_empty_target(&status).is_err());
        status.writer_handoff_pending = Some(false);
        for fence in [ColdFence::Unknown, ColdFence::Held { task: "old".into() }] {
            status.fence = fence;
            assert!(Remote::require_empty_target(&status).is_err());
        }
    }

    #[tokio::test]
    async fn remote_unclear_target_keeps_review_before_check_target() {
        use axum::{extract::Request, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = Router::new().fallback(move |req: Request| {
            seen.lock()
                .unwrap()
                .push(format!("{} {}", req.method(), req.uri()));
            async move {
                axum::Json(match req.uri().path() {
                    "/a/agent/vms/v/migration/status" => json!({
                        "node":"a","vm":"v","defined":true,"runtime":"stopped",
                        "fence":{"state":"clear"},"writer_handoff_pending":false
                    }),
                    "/b/agent/status" => json!({
                        "node_id":"b","hostname":"b","version":"test","uptime_secs":1,
                        "hardware":{"cpu_model":"test","cpu_cores":4,"cpu_threads":4,
                            "total_ram_mb":8000,"hw_virtualization":true},
                        "free_ram_mb":4000,"cpu_usage_pct":0.0,"vms":[],"datastores":[]
                    }),
                    "/b/agent/vms/v/migration/status" => json!({
                        "node":"b","vm":"v","defined":false,"runtime":"absent",
                        "fence":{"state":"clear"}
                    }),
                    _ => json!(null),
                })
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = remote_fixture(&base);
        let mut job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
        let result = job.transfer(&state).await;
        server.abort();
        assert!(result
            .as_ref()
            .unwrap_err()
            .contains("Target fence and writer handoff"));
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "GET /a/agent/vms/v/migration/status?receipt=v1&slots=v1",
                "GET /b/agent/status",
                "GET /b/agent/vms/v/migration/status?receipt=v1&slots=v1",
            ]
        );
        assert!(job.finalize(&state, result).is_err());
        let db = state.db.lock().unwrap();
        let history = job.history(&db).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].step, "reserved");
        assert_eq!(
            db.query_row("SELECT status FROM migrations WHERE id=?1", [job.id], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "needs_review"
        );
        assert_eq!(
            VmService::get(&db, "v").unwrap().host_id.as_deref(),
            Some("a")
        );
        drop(db);
        drop(job);
        assert!(VmOperation::acquire(&state, "v").is_err());
    }

    #[tokio::test]
    async fn remote_running_source_only_receives_read_only_probe() {
        use axum::{extract::Request, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = Router::new().fallback(move |req: Request| {
            seen.lock()
                .unwrap()
                .push(format!("{} {}", req.method(), req.uri()));
            async {
                (
                    [("x-corevm-cold-stop", "v1"), ("x-corevm-cold-start", "v1")],
                    axum::Json(json!({
                        "vm":"v","node":"a","defined":true,"runtime":"running",
                        "fence":{"state":"clear"},"writer_handoff_pending":false
                    })),
                )
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = remote_fixture(&base);
        let mut job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
        state
            .db
            .lock()
            .unwrap()
            .execute_batch("PRAGMA query_only=ON")
            .unwrap();
        let err = job.transfer(&state).await.unwrap_err();
        assert!(
            err.contains("Running") && err.contains("Task-bound STOP unavailable"),
            "{err}"
        );
        let source = Remote::new(&job.source).unwrap();
        assert!(source.power(&job.vm, false).await.is_err());
        server.abort();
        assert_eq!(
            *calls.lock().unwrap(),
            ["GET /a/agent/vms/v/migration/status?receipt=v1&slots=v1"]
        );
        assert_eq!(job.history(&state.db.lock().unwrap()).unwrap().len(), 1);
        state
            .db
            .lock()
            .unwrap()
            .execute_batch("PRAGMA query_only=OFF")
            .unwrap();
        assert_eq!(job.finalize(&state, Err(err.clone())), Err(err));
        drop(job);
        let db = state.db.lock().unwrap();
        let value = |sql| db.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(value("SELECT status FROM migrations"), "failed");
        assert_eq!(value("SELECT host_id FROM vms WHERE id='v'"), "a");
        drop(db);
        assert!(VmOperation::acquire(&state, "v").is_ok());
    }

    #[tokio::test]
    async fn manual_cold_conflict_binds_vm_and_target_only_after_admission_checks() {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
            routing::post,
            Router,
        };
        use tower::ServiceExt;
        let mut fixture = fixture();
        fixture.jwt_secret = "migration-test-only".into();
        let state = Arc::new(fixture);
        let app = Router::new()
            .route(
                "/api/vms/{id}/migrate",
                post(crate::api::migration::migrate),
            )
            .with_state(state.clone());
        let cold = r#"{"target_host_id":"b","migration_type":"cold"}"#;
        for (role, payload, expected) in [
            (None, cold, StatusCode::UNAUTHORIZED),
            (Some("viewer"), cold, StatusCode::FORBIDDEN),
            (Some("operator"), "{", StatusCode::BAD_REQUEST),
            (Some("operator"), "{}", StatusCode::UNPROCESSABLE_ENTITY),
            (
                Some("operator"),
                r#"{"target_host_id":"b","migration_type":"live"}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Some("operator"),
                r#"{"target_host_id":"b","live":true}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (Some("operator"), cold, StatusCode::CONFLICT),
            (
                Some("operator"),
                r#"{"target_host_id":"b"}"#,
                StatusCode::CONFLICT,
            ),
        ] {
            let mut request =
                Request::post("/api/vms/v/migrate").header("Content-Type", "application/json");
            if let Some(role) = role {
                let token =
                    crate::auth::jwt::create_access_token(1, role, role, &state.jwt_secret, 1)
                        .unwrap();
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::from(payload)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{role:?} {payload}");
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            if expected == StatusCode::CONFLICT {
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    body,
                    json!({
                        "error":super::super::placement::MISSING_PROOF,
                        "code":"coresan_slot_proof_required",
                        "vm_id":"v","target_host_id":"b"
                    })
                );
            } else if matches!(expected, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body.as_object().unwrap().len(), 1);
                assert!(body["error"].is_string());
            }
            let db = state.db.lock().unwrap();
            assert_eq!(
                VmService::get(&db, "v").unwrap().host_id.as_deref(),
                Some("a")
            );
            let empty: bool = db.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM migrations) AND NOT EXISTS(SELECT 1 FROM tasks)",
                [], |r|r.get(0)).unwrap();
            assert!(empty && state.active_vms.is_empty());
        }
    }

    #[tokio::test]
    async fn drs_apply_missing_coresan_proof_identifies_rejected_vm_and_target() {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
            routing::post,
            Router,
        };
        use tower::ServiceExt;
        let mut fixture = fixture();
        fixture.jwt_secret = "drs-test-only".into();
        let state = Arc::new(fixture);
        let app = Router::new()
            .route("/api/drs/{id}/apply", post(crate::api::drs::apply))
            .with_state(state.clone());
        let apply = |role: &str, id: i64| {
            let token =
                crate::auth::jwt::create_access_token(1, role, role, &state.jwt_secret, 1).unwrap();
            app.clone().oneshot(
                Request::post(format!("/api/drs/{id}/apply"))
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        for (role, id, status, expected) in [
            (
                "operator",
                1,
                StatusCode::FORBIDDEN,
                json!({"error":"Admin access required"}),
            ),
            (
                "admin",
                99,
                StatusCode::NOT_FOUND,
                json!({"error":"Recommendation not found"}),
            ),
            (
                "admin",
                1,
                StatusCode::CONFLICT,
                json!({
                    "error":super::super::placement::MISSING_PROOF,
                    "code":"coresan_slot_proof_required",
                    "vm_id":"v","target_host_id":"b"
                }),
            ),
        ] {
            let response = apply(role, id).await.unwrap();
            assert_eq!(response.status(), status);
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        }
        state.nodes.remove("a");
        let response = apply("admin", 1).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"error":"Source disconnected","vm_id":"v","target_host_id":"b"})
        );
        let db = state.db.lock().unwrap();
        let unchanged: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM drs_recommendations WHERE id=1 AND status='pending')
             AND EXISTS(SELECT 1 FROM vms WHERE id='v' AND host_id='a')
             AND NOT EXISTS(SELECT 1 FROM migrations) AND NOT EXISTS(SELECT 1 FROM tasks)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(unchanged);
    }

    #[test]
    fn production_never_accepts_mounts_or_client_evidence_for_any_entry_point() {
        for mode in ["manual", "drs", "maintenance"] {
            let state = fixture();
            if mode == "maintenance" {
                state
                    .db
                    .lock()
                    .unwrap()
                    .execute_batch("UPDATE hosts SET maintenance_mode=1 WHERE id='a'")
                    .unwrap();
            }
            for kind in ["coresan", "nfs", "cephfs", "glusterfs", "local"] {
                let db = state.db.lock().unwrap();
                db.execute("UPDATE datastores SET store_type=?1", [kind])
                    .unwrap();
                db.execute_batch("UPDATE vms SET config_json=json_set(config_json,'$.verified',1,'$.coresan_proof','forged')").unwrap();
                drop(db);
                let error = MigrationService::reserve(
                    &state,
                    "v",
                    (mode != "maintenance").then_some("b"),
                    (mode == "maintenance").then_some("a"),
                    None,
                    (mode == "drs").then_some(1),
                )
                .err()
                .unwrap();
                assert!(error.contains("CoreSAN"), "{mode} {kind}: {error}");
                if kind == "coresan" {
                    assert!(error.contains("UDS proof"));
                }
                let db = state.db.lock().unwrap();
                assert_eq!(
                    db.query_row(
                        "SELECT (SELECT count(*) FROM tasks)+(SELECT count(*) FROM migrations)",
                        [],
                        |r| r.get::<_, usize>(0)
                    )
                    .unwrap(),
                    0
                );
                assert_eq!(
                    db.query_row(
                        "SELECT status FROM drs_recommendations WHERE id=1",
                        [],
                        |r| r.get::<_, String>(0)
                    )
                    .unwrap(),
                    "pending"
                );
            }
        }
    }

    fn fixture() -> ClusterState {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db.execute_batch(r#"
            INSERT INTO clusters(id,name) VALUES('c','cold-test');
            INSERT INTO hosts(id,hostname,address,cluster_id,agent_token,status,cpu_cores,free_ram_mb)
            VALUES('a','a','a','c','t','online',4,8000),('b','b','b','c','t','online',4,4000),
                  ('x','x','x','c','t','online',4,16000);
            UPDATE hosts SET san_enabled=1,san_node_id='san-'||id;
            INSERT INTO vms(id,name,cluster_id,host_id,config_json) VALUES
                ('v','vm','c','a','{"disk_images":["/vmm/san/demo/1","/vmm/san/demo/2"],"iso_image":"/vmm/san/demo/boot"}');
            INSERT INTO datastores(id,name,store_type,mount_source,mount_path,cluster_id,status)
                VALUES('d','testds','coresan','coresan://11223344-1122-4334-8112-123456789012','/vmm/san/demo','c','online');
            INSERT INTO datastore_hosts(datastore_id,host_id,san_node_id,mounted,mount_status) VALUES('d','a','san-a',1,'mounted'),('d','b','san-b',1,'mounted');
            INSERT INTO drs_recommendations(id,cluster_id,vm_id,source_host_id,target_host_id,reason)
                VALUES(1,'c','v','a','b','test');
        "#).unwrap();
        let state = ClusterState {
            active_vms: Default::default(),
            nodes: Default::default(),
            db: std::sync::Mutex::new(db),
            config: Default::default(),
            jwt_secret: String::new(),
            started_at: std::time::Instant::now(),
            discovery: Arc::new(crate::engine::discovery::DiscoveryStore::new()),
            san_health: Default::default(),
        };
        for id in ["a", "b", "x"] {
            state.nodes.insert(
                id.into(),
                NodeConnection {
                    node_id: id.into(),
                    hostname: id.into(),
                    address: id.into(),
                    agent_token: "t".into(),
                    status: crate::state::NodeStatus::Online,
                    missed_heartbeats: 0,
                },
            );
        }
        state
    }

    struct Script(RefCell<VecDeque<&'static str>>);
    impl Script {
        fn next(&self) -> &'static str {
            self.0
                .borrow_mut()
                .pop_front()
                .expect("unexpected agent call")
        }
    }
    impl Agent for Script {
        async fn inspect(&self, job: &Migration, source: bool) -> Result<ColdStatus, String> {
            let next = self.next();
            let node = if source { &job.source } else { &job.target };
            let mut receipt = vmm_core::cluster::ColdAck {
                node: node.node_id.clone(),
                vm: job.vm.clone(),
                task: job.task.clone(),
                cold_v1: if source {
                    ColdAction::Fence
                } else {
                    ColdAction::Install
                },
            };
            if next == "stale" {
                receipt.task = "previous".into();
            }
            let runtime = match next {
                "running" => ColdRuntime::Running,
                "fenced" | "stopped" | "stale" | "swapped" | "missing" | "pending"
                | "unreported" => ColdRuntime::Stopped,
                "unknown" => return Err("Lost status".into()),
                other => panic!("Unexpected inspection: {other}"),
            };
            Ok(ColdStatus {
                writer_handoff_pending: (next != "unreported").then_some(next == "pending"),
                checkpoint_formats: None,
                node: node.node_id.clone(),
                vm: job.vm.clone(),
                defined: true,
                runtime,
                fence: if next == "fenced" {
                    ColdFence::Held {
                        task: job.task.clone(),
                    }
                } else {
                    ColdFence::Clear
                },
                receipt: (next != "missing").then_some(receipt),
                slot_binding: Some({
                    let mut binding = job.grant.slot_binding();
                    if next == "swapped" {
                        binding.receipt_ids.swap(0, 1);
                    }
                    binding
                }),
            })
        }

        async fn observed(&self, _: &Migration) -> Result<Option<String>, String> {
            match self.next() {
                "yield_absent" => {
                    tokio::task::yield_now().await;
                    Ok(None)
                }
                "absent" => Ok(None),
                "unknown" => Err("lost status".into()),
                s => Ok(Some(s.into())),
            }
        }
        async fn command(&self, _: &Migration, action: ColdAction) -> Result<(), String> {
            let next = self.next();
            assert_eq!(json!(action), next.trim_start_matches('!'));
            if next.starts_with('!') {
                Err(format!("lost {action:?}"))
            } else {
                Ok(())
            }
        }
        async fn power(&self, _: &str, start: bool) -> Result<AgentResponse, String> {
            let next = self.next();
            assert_eq!(
                next.trim_start_matches(['!', '?', '~']),
                if start { "start" } else { "stop" }
            );
            if next.starts_with('~') {
                return Err("agent timeout".into());
            }
            Ok(if next.starts_with('?') {
                AgentResponse {
                    success: true,
                    error: Some("ambiguous response".into()),
                }
            } else if next.starts_with('!') {
                AgentResponse::err("rejected")
            } else {
                AgentResponse::ok()
            })
        }
    }

    #[test]
    fn firmware_is_checked_before_reservation_for_all_cold_paths() {
        for (bios, uuid, reason) in [
            ("seabios", "", None),
            ("corevm", "", None),
            ("uefi", "", Some("configuration UUID")),
            ("uefi", "../wrong", Some("configuration UUID")),
            ("uefi", "guest-1", Some("copy may be stale")),
        ] {
            for mode in ["manual", "drs", "maintenance"] {
                let state = fixture();
                {
                    let db = state.db.lock().unwrap();
                    db.execute("UPDATE vms SET config_json=json_set(config_json,'$.bios_type',?1,'$.uuid',?2,'$.nvram_verified',1) WHERE id='v'",[bios,uuid]).unwrap();
                    if mode == "maintenance" {
                        db.execute_batch("UPDATE hosts SET maintenance_mode=1 WHERE id='a'")
                            .unwrap();
                    }
                }
                let result = reserve_test(
                    &state,
                    "v",
                    (mode != "maintenance").then_some("b"),
                    (mode == "maintenance").then_some("a"),
                    None,
                    (mode == "drs").then_some(1),
                );
                if let Some(reason) = reason {
                    let error = result.err().unwrap();
                    assert!(error.contains(reason), "{mode} {error}");
                    assert!(state.active_vms.is_empty());
                    let db = state.db.lock().unwrap();
                    assert_eq!(
                        db.query_row(
                            "SELECT (SELECT count(*) FROM tasks)+(SELECT count(*) FROM migrations)",
                            [],
                            |r| r.get::<_, i64>(0)
                        )
                        .unwrap(),
                        0
                    );
                    assert_eq!(
                        VmService::get(&db, "v").unwrap().host_id.as_deref(),
                        Some("a")
                    );
                } else {
                    result.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn cold_paths_preserve_power_and_require_confirmation() {
        let cases = [
            ("absent check_target check_source stopped fence install fenced stopped fenced stopped retire","completed","b"),
            ("absent check_target check_source running stop stopped fence install fenced stopped start fenced running retire","completed","b"),
            ("absent check_target check_source stopped fence install stopped stopped","needs_review","a"),
            ("absent check_target check_source stopped fence install fenced stale","needs_review","a"),
            ("absent check_target check_source stopped fence install fenced unreported","needs_review","a"),
            ("absent check_target check_source stopped fence install fenced pending","needs_review","a"),
            ("absent check_target check_source stopped fence install fenced missing","needs_review","a"),
            ("absent check_target check_source stopped fence install fenced swapped","needs_review","a"),
            ("absent check_target check_source running stop stopped fence install fenced stopped start stopped running","needs_review","b"),
            ("absent check_target check_source stopped fence install fenced stopped fenced running","needs_review","b"),
            ("running","needs_review","a"),
            ("absent !check_target","needs_review","a"),
            ("absent check_target check_source running !stop","needs_review","a"),
            ("absent check_target check_source running stop absent","needs_review","a"),
            ("absent check_target check_source stopped !fence","needs_review","a"),
            ("absent check_target check_source stopped fence !install","needs_review","a"),
            ("absent check_target check_source running stop stopped fence install fenced stopped !start","needs_review","b"),
            ("absent check_target check_source running stop stopped fence install fenced stopped start fenced unknown","needs_review","b"),
            ("absent check_target check_source stopped fence install fenced stopped fenced stopped !retire","needs_review","b"),
        ];
        for (steps, expected, owner) in cases {
            let state = fixture();
            let reserve = || reserve_test(&state, "v", Some("b"), None, None, Some(1));
            let mut job = reserve().unwrap();
            assert!(reserve().is_err());
            assert_eq!(job.roots.len(), 3);
            let script = Script(RefCell::new(steps.split_whitespace().collect()));
            let outcome = job.handoff(&state, &script, &script).await;
            assert!(script.0.borrow().is_empty(), "{steps}: {outcome:?}");
            assert_eq!(
                job.finalize(&state, outcome).is_ok(),
                expected == "completed"
            );
            drop(job);
            // The legacy script can finish after a stop, but has no typed
            // CoreSAN CLOSE receipt. Completion alone cannot release a writer.
            let unverified_stop =
                expected == "completed" && steps.split_whitespace().any(|s| s == "stop");
            assert_eq!(
                VmOperation::acquire(&state, "v").is_err(),
                expected == "needs_review" || unverified_stop,
                "{steps}"
            );
            let db = state.db.lock().unwrap();
            let status = |sql| db.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
            assert_eq!(status("SELECT status FROM migrations"), expected, "{steps}");
            assert_eq!(status("SELECT host_id FROM vms WHERE id='v'"), owner);
            assert_eq!(
                status("SELECT status FROM drs_recommendations WHERE id=1") == "applied",
                expected == "completed"
            );
            assert_eq!(
                status("SELECT status FROM tasks WHERE target_id='v'"),
                if expected == "completed" {
                    "completed"
                } else {
                    "failed"
                }
            );
        }
    }

    #[tokio::test]
    async fn late_registration_or_storage_change_prevents_start_or_retirement() {
        for (boundary,change,steps) in [
            ("source_fenced","UPDATE hosts SET san_node_id='new' WHERE id='a'","absent check_target check_source stopped fence"),
            ("target_assigned","UPDATE hosts SET san_node_id='new' WHERE id='b'; UPDATE datastore_hosts SET san_node_id='new' WHERE host_id='b'","absent check_target check_source running stop stopped fence install fenced stopped"),
            ("source_fenced","DELETE FROM datastore_hosts WHERE host_id='a'","absent check_target check_source stopped fence"),
            ("target_assigned","UPDATE hosts SET agent_token='replacement' WHERE id='b'","absent check_target check_source running stop stopped fence install fenced stopped"),
            ("target_stopped","UPDATE datastores SET status='offline'","absent check_target check_source stopped fence install fenced stopped fenced stopped"),
            ("target_running","UPDATE vms SET config_json='{}' WHERE id='v'","absent check_target check_source running stop stopped fence install fenced stopped start fenced running")
        ] {
            let state=fixture();
            let mut job=reserve_test(&state,"v",Some("b"),None,None,None).unwrap();
            state.db.lock().unwrap().execute_batch(&format!(
                "CREATE TEMP TRIGGER changed AFTER INSERT ON migration_ack_journal WHEN NEW.step='{boundary}' BEGIN {change}; END;"
            )).unwrap();
            let script=Script(RefCell::new(steps.split_whitespace().collect()));
            let outcome=job.handoff(&state,&script,&script).await;
            assert!(outcome.is_err(),"{boundary}");
            assert!(script.0.borrow().is_empty());
            assert!(job.finalize(&state,outcome).is_err());
            assert_eq!(job.history(&state.db.lock().unwrap()).unwrap().last().unwrap().step,boundary);
            drop(job);
            assert!(VmOperation::acquire(&state,"v").is_err());
        }
    }

    #[tokio::test]
    async fn lost_migration_response_blocks_second_controller_before_first_agent_ack() {
        use axum::{
            extract::{Path, State},
            http::StatusCode,
            response::IntoResponse,
            Json,
        };

        let file =
            std::env::temp_dir().join(format!("corevm-retry-{}.sqlite", uuid::Uuid::new_v4()));
        let mut first = fixture();
        first
            .db
            .get_mut()
            .unwrap()
            .execute("VACUUM INTO ?1", [file.to_str().unwrap()])
            .unwrap();
        let mut retry = fixture();
        for controller in [&mut first, &mut retry] {
            let db = Connection::open(&file).unwrap();
            crate::db::configure_connection(&db).unwrap();
            *controller.db.get_mut().unwrap() = db;
        }
        let retry = Arc::new(retry);
        // Model the lost POST response: the first controller has committed
        // its reservation, but the caller has never received the task ID.
        let mut job = reserve_test(&first, "v", Some("b"), None, None, None).unwrap();
        let task = job.task.clone();
        let script = Script(RefCell::new(
            "yield_absent check_target check_source running stop stopped fence install fenced stopped start fenced running retire"
                .split_whitespace().collect(),
        ));
        let outcome = {
            let handoff = job.handoff(&first, &script, &script);
            tokio::pin!(handoff);
            tokio::select! {
                biased;
                result = &mut handoff => panic!("expected pending target observation: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(script.0.borrow().front(), Some(&"check_target"));
            assert!(first.active_vms.contains("v"));
            assert!(retry.active_vms.is_empty());
            let writes = {
                let db = retry.db.lock().unwrap();
                assert_eq!(
                    TaskService::get(&db, &task).unwrap().unwrap().status,
                    "running"
                );
                db.total_changes()
            };
            let operator = || crate::auth::middleware::AuthUser {
                id: 1,
                username: "test".into(),
                role: "operator".into(),
            };
            let request =
                serde_json::from_value(json!({"target_host_id":"b","migration_type":"cold"}))
                    .unwrap();
            let conflict = crate::api::migration::migrate(
                State(retry.clone()),
                operator(),
                Path("v".into()),
                Json(request),
            )
            .await
            .into_response();
            assert_eq!(conflict.status(), StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(conflict.into_body(), 4096)
                .await
                .unwrap();
            let conflict: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(conflict["vm_id"], "v");
            assert_eq!(conflict["target_host_id"], "b");
            assert!(conflict.get("code").is_none());
            let reason = conflict["error"].as_str().unwrap();
            // A missing runtime provider also maps to 409. Require the durable
            // operation guard to reject the request before reaching it.
            assert!(reason.contains("VM migration or HA recovery"), "{}", reason);
            let start = crate::api::vms::start(State(retry.clone()), operator(), Path("v".into()))
                .await
                .unwrap_err();
            assert_eq!(start.0, StatusCode::CONFLICT);
            assert_eq!(start.1, reason);
            assert!(retry.active_vms.is_empty());
            {
                let db = retry.db.lock().unwrap();
                assert_eq!(db.total_changes(), writes);
                assert_eq!(
                    VmService::get(&db, "v").unwrap().host_id.as_deref(),
                    Some("a")
                );
                let counts: (i64, i64, i64, String) = db
                    .query_row(
                        "SELECT (SELECT count(*) FROM migrations), (SELECT count(*) FROM tasks),
                            count(*), min(step) FROM migration_ack_journal",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .unwrap();
                assert_eq!(counts, (1, 1, 1, "reserved".into()));
            }
            handoff.await
        };
        job.finalize(&first, outcome).unwrap();
        assert!(script.0.borrow().is_empty());
        {
            let db = retry.db.lock().unwrap();
            assert_eq!(
                TaskService::get(&db, &task).unwrap().unwrap().status,
                "completed"
            );
            // The complete journal includes exactly one start intent and ACK.
            let history = job.history(&db).unwrap();
            assert_eq!(history.iter().map(|r| r.step).collect::<Vec<_>>(), RUNNING);
        }
        drop(job);
        drop(retry);
        drop(first);
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test]
    async fn interrupted_journal_reopens_at_every_committed_boundary() {
        let mut state = fixture();
        let base = state.db.get_mut().unwrap();
        let template =
            std::env::temp_dir().join(format!("corevm-migration-{}.db", uuid::Uuid::new_v4()));
        base.execute("VACUUM INTO ?1", [template.to_str().unwrap()])
            .unwrap();
        let routes=[
            (RUNNING,"absent check_target check_source running stop stopped fence install fenced stopped start fenced running retire"),
            (STOPPED,"absent check_target check_source stopped fence install fenced stopped fenced stopped retire")
        ];
        for (path, steps) in routes {
            for cut in 1..=path.len() {
                let file = template.with_extension(format!("{cut}.sqlite"));
                std::fs::copy(&template, &file).unwrap();
                let db = Connection::open(&file).unwrap();
                db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
                    .unwrap();
                *state.db.get_mut().unwrap() = db;
                let mut job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
                // Simulate process loss during the next commit. Even if the RPC
                // succeeded, its ACK and any associated DB updates must roll back.
                state
                    .db
                    .lock()
                    .unwrap()
                    .execute_batch(&format!(
                        "CREATE TEMP TRIGGER crash BEFORE INSERT ON migration_ack_journal
                     WHEN NEW.seq>{cut} BEGIN SELECT RAISE(ABORT,'simulated crash'); END;"
                    ))
                    .unwrap();
                let script = Script(RefCell::new(steps.split_whitespace().collect()));
                let result = job.handoff(&state, &script, &script).await;
                if cut < path.len() {
                    assert!(result.unwrap_err().contains("simulated crash"));
                } else {
                    result.unwrap();
                }
                let task = job.task.clone();
                let id = job.id;
                drop(job); // no finalizer, as with a lost controller
                *state.db.get_mut().unwrap() = Connection::open_in_memory().unwrap();
                *state.db.get_mut().unwrap() = Connection::open(&file).unwrap();
                assert!(state.active_vms.is_empty());
                crate::api::migration::diagnosis_tests::assert_reopened(&state, "v", &path[..cut]);
                assert!(VmOperation::acquire(&state, "v").is_err());
                assert!(reserve_test(&state, "v", Some("b"), None, None, None).is_err());
                let db = state.db.get_mut().unwrap();
                assert!(
                    crate::engine::ha::policy::Policy::load(db, "v")
                        .unwrap()
                        .unwrap()
                        .busy
                );
                let history = read_journal(db, id, "v", &task, "a", "b").unwrap();
                assert_eq!(
                    history.iter().map(|e| e.step).collect::<Vec<_>>(),
                    path[..cut]
                );
                let owner = if path[..cut].contains(&"target_assigned") {
                    "b"
                } else {
                    "a"
                };
                assert_eq!(
                    VmService::get(db, "v").unwrap().host_id.as_deref(),
                    Some(owner)
                );
                assert_eq!(
                    db.query_row("SELECT status FROM migrations WHERE id=?1", [id], |r| {
                        r.get::<_, String>(0)
                    })
                    .unwrap(),
                    "in_progress"
                );
                assert_eq!(
                    db.query_row("SELECT status FROM tasks WHERE id=?1", [&task], |r| r
                        .get::<_, String>(0))
                        .unwrap(),
                    "running"
                );
                *db = Connection::open_in_memory().unwrap();
                std::fs::remove_file(file).unwrap();
            }
        }
        std::fs::remove_file(template).unwrap();
    }

    #[tokio::test]
    async fn contradictory_or_lost_reply_never_becomes_an_ack() {
        let replies = [
            ("absent check_target check_source running ?stop","stop"),
            ("absent check_target check_source running ~stop","stop"),
            ("absent check_target check_source stopped !fence","fence"),
            ("absent check_target check_source stopped fence !install","install"),
            ("absent check_target check_source running stop stopped fence install fenced stopped ?start","start"),
            ("absent check_target check_source running stop stopped fence install fenced stopped ~start","start"),
            ("absent check_target check_source stopped fence install fenced stopped fenced stopped !retire","retire"),
        ];
        for (steps, pending) in replies {
            let state = fixture();
            let mut job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
            let script = Script(RefCell::new(steps.split_whitespace().collect()));
            let outcome = job.handoff(&state, &script, &script).await;
            assert!(outcome.is_err());
            assert!(job.finalize(&state, outcome).is_err());
            let db = state.db.lock().unwrap();
            assert!(
                crate::engine::ha::policy::Policy::load(&db, "v")
                    .unwrap()
                    .unwrap()
                    .busy
            );
            let history = job.history(&db).unwrap();
            assert_eq!(history.last().unwrap().step, format!("{pending}_intent"));
            assert_eq!(
                db.query_row("SELECT status FROM migrations", [], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "needs_review"
            );
            drop(db);
            drop(job);
            assert!(VmOperation::acquire(&state, "v").is_err());
        }
    }

    #[tokio::test]
    async fn diagnosis_uses_receipts_and_never_promotes_an_intent() {
        use axum::{
            extract::{Path, State},
            response::IntoResponse,
        };
        let state = Arc::new(fixture());
        let mut job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
        let script = Script(RefCell::new(
            "absent check_target check_source stopped fence !install"
                .split_whitespace()
                .collect(),
        ));
        let outcome = job.handoff(&state, &script, &script).await;
        assert!(job.finalize(&state, outcome).is_err());
        drop(job);
        state.nodes.clear();
        for intact in [true, false] {
            if !intact {
                state
                    .db
                    .lock()
                    .unwrap()
                    .execute("DELETE FROM migration_ack_journal WHERE seq=2", [])
                    .unwrap();
            }
            let user = crate::auth::middleware::AuthUser {
                id: 1,
                username: "test".into(),
                role: "operator".into(),
            };
            let response =
                crate::api::migration::status(State(state.clone()), user, Path("v".into()))
                    .await
                    .unwrap_or_else(|e| panic!("{}", e.1))
                    .into_response();
            let body = axum::body::to_bytes(response.into_body(), 16384)
                .await
                .unwrap();
            let data: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(data["migration_blocked"], true);
            assert_eq!(data["task"]["progress_pct"], 45);
            if intact {
                assert_eq!(data["last_confirmed_step"], "source_fenced");
                assert_eq!(data["pending_step"], "install");
                assert_eq!(data["ack_journal"]["format"], "v1");
            } else {
                assert!(data["last_confirmed_step"].is_null());
                assert_eq!(data["ack_journal"]["format"], "unavailable");
            }
        }
    }

    #[test]
    fn weak_sqlite_durability_rolls_back_reservation() {
        let state = fixture();
        state
            .db
            .lock()
            .unwrap()
            .execute_batch("PRAGMA synchronous=NORMAL")
            .unwrap();
        let err = reserve_test(&state, "v", Some("b"), None, None, Some(1))
            .err()
            .unwrap();
        assert!(err.contains("synchronous"));
        let db = state.db.lock().unwrap();
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM migrations", [], |row| row
                .get::<_, usize>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            db.query_row(
                "SELECT status FROM drs_recommendations WHERE id=1",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "pending"
        );
    }

    #[tokio::test]
    async fn stale_owner_after_retire_blocks_finalization() {
        let state = fixture();
        let mut job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
        let script = Script(RefCell::new(
            "absent check_target check_source stopped fence install fenced stopped fenced stopped retire"
                .split_whitespace()
                .collect(),
        ));
        job.handoff(&state, &script, &script).await.unwrap();
        state
            .db
            .lock()
            .unwrap()
            .execute("UPDATE vms SET host_id='x' WHERE id='v'", [])
            .unwrap();
        assert!(job.finalize(&state, Ok(())).is_err());
        drop(job);
        assert!(VmOperation::acquire(&state, "v").is_err());
    }

    #[test]
    fn inconsistent_or_incomplete_journal_never_unlocks() {
        let state = fixture();
        let job = reserve_test(&state, "v", Some("b"), None, None, None).unwrap();
        assert!(job.record(&state, "source_retired").is_err());
        assert!(job.finalize(&state, Ok(())).is_err());
        job.record(&state, "target_absent").unwrap();
        assert!(job.record(&state, "target_absent").is_err());
        let db = state.db.lock().unwrap();
        db.execute(
            "UPDATE migration_ack_journal SET task_id='foreign' WHERE seq=2",
            [],
        )
        .unwrap();
        assert!(job.history(&db).is_err());
        db.execute("DELETE FROM migration_ack_journal WHERE seq=1", [])
            .unwrap();
        assert!(job.history(&db).is_err());
        drop(db);
        assert!(job.finalize(&state, Err("broken".into())).is_err());
        drop(job);
        assert!(VmOperation::acquire(&state, "v").is_err());
    }

    #[test]
    fn stale_recommendation_and_pending_ha_do_not_reserve_or_create_tasks() {
        let state = fixture();
        let db_change = |query| state.db.lock().unwrap().execute_batch(query).unwrap();
        db_change("UPDATE drs_recommendations SET source_host_id='x'");
        assert!(reserve_test(&state, "v", Some("b"), None, None, Some(1)).is_err());
        assert!(reserve_test(&state, "v", Some("x"), None, None, None).is_err());
        db_change(
            "INSERT INTO tasks(id,task_type,target_type,target_id,status)
            VALUES('ha','vm.ha_restore','vm','v','needs_review')",
        );
        assert!(reserve_test(&state, "v", Some("b"), None, None, None).is_err());
        let db = state.db.lock().unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM migrations", [], |row| row
                .get::<_, usize>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM tasks", [], |row| row
                .get::<_, usize>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn maintenance_skips_unshared_hosts_and_failures_are_isolated() {
        let state = fixture();
        {
            let db = state.db.lock().unwrap();
            db.execute(
                "UPDATE hosts SET maintenance_mode=1,status='maintenance' WHERE id='a'",
                [],
            )
            .unwrap();
            claim(&db, "other", "other", "a", "b", "manual", None).unwrap();
        }
        let job = reserve_test(&state, "v", None, Some("a"), None, None).unwrap();
        assert_eq!(job.target.node_id, "b");
        assert!(job.finalize(&state, Err("unavailable".into())).is_err());
        let db = state.db.lock().unwrap();
        assert_eq!(
            db.query_row(
                "SELECT status FROM migrations WHERE vm_id='other'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "in_progress"
        );
        assert!(claim(&db, "other", "other", "a", "b", "manual", None).is_err());
        assert!(finish_row(&db, job.id, "other", "failed", None).is_err());
    }
}
