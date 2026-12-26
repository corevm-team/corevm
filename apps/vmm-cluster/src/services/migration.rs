//! Shared-storage cold migration. The old binary transfer had no compatible
//! receiver. A cold_v1 envelope cannot be mistaken for a legacy provision.
use super::{
    event::EventService, host::HostService, placement::image_mounts, task::TaskService,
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
use vmm_core::cluster::{ColdAction, ColdCommand, ColdMount, ColdRequest};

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
    drs: Option<i64>,
    review: bool,
}

fn sql(e: rusqlite::Error) -> String {
    e.to_string()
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
        SELECT 1 FROM migrations WHERE vm_id=?1 AND status IN ('in_progress','needs_review'))",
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
        let guard = VmOperation::acquire(state, vm_id)?;
        let mut db = state.db.lock().map_err(|_| "DB lock")?;
        let tx = db.transaction().map_err(sql)?;
        let vm = VmService::get(&tx, vm_id)?;
        let ha_active: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE target_type='vm' AND target_id=?1
             AND task_type IN ('vm.ha_restart','vm.ha_restore')
             AND status IN ('pending','running','needs_review'))",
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
                    Ok(roots) if roots.iter().all(|(_, source, _)| !source.is_empty()) => {
                        Some((node, roots))
                    }
                    Ok(_) => {
                        error = "Missing mount source".into();
                        None
                    }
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
            let claimed = tx.execute(
                "UPDATE drs_recommendations SET status='applying' WHERE id=?1 AND vm_id=?2
                 AND source_host_id=?3 AND target_host_id=?4 AND cluster_id=?5 AND status='pending'",
                params![rec,vm_id,src,target.node_id,vm.cluster_id]).map_err(sql)?;
            if claimed != 1 {
                return Err("Stale DRS recommendation".into());
            }
        }
        let id = claim(&tx, vm_id, &vm.name, src, &target.node_id, reason, user)?;
        let details = json!({"migration_id":id,"vm_name":vm.name,"source_host":src,"target_host":target.node_id,"reason":reason,"migration_type":"cold","drs_id":drs});
        let task = TaskService::create(
            &tx,
            "vm.migrate",
            "vm",
            vm_id,
            user,
            Some(&details.to_string()),
        )?;
        TaskService::start(&tx, &task)?;
        tx.commit().map_err(sql)?;
        Ok(Migration {
            _guard: guard,
            task,
            id,
            vm: vm_id.into(),
            cluster: vm.cluster_id,
            source,
            target,
            config,
            roots,
            drs,
            review: false,
        })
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

    fn validate(&self, db: &Connection) -> Result<(), String> {
        let vm = VmService::get(db, &self.vm)?;
        let target = HostService::get(db, &self.target.node_id)?;
        let source = HostService::get(db, &self.source.node_id)?;
        if source.address != self.source.address
            || source.cluster_id != self.cluster
            || !matches!(source.status.as_str(), "online" | "maintenance")
            || target.address != self.target.address
            || target.free_ram_mb < i64::from(vm.ram_mb)
            || i64::from(target.cpu_cores) < i64::from(vm.cpu_cores)
        {
            return Err("Host or capacity changed".into());
        }
        if vm.host_id.as_deref() != Some(&self.source.node_id)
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
        Ok(())
    }

    async fn transfer(&mut self, state: &ClusterState) -> Result<(), String> {
        let source = Remote::new(&self.source)?;
        let target = Remote::new(&self.target)?;
        self.handoff(state, &source, &target).await
    }

    async fn handoff(
        &mut self,
        state: &ClusterState,
        src: &impl Agent,
        dst: &impl Agent,
    ) -> Result<(), String> {
        if dst.observed(self).await?.is_some() {
            return Err("Target already has VM".into());
        }
        dst.command(self, ColdAction::CheckTarget).await?;
        src.command(self, ColdAction::CheckSource).await?;
        let running = match src.observed(self).await?.as_deref() {
            Some("running") => true,
            Some("stopped") => false,
            other => return Err(format!("Unsafe source state: {other:?}")),
        };
        {
            let db = state.db.lock().map_err(|_| "DB lock")?;
            self.validate(&db)?;
            TaskService::update_progress(&db, &self.task, 20)?;
        }
        if running {
            let stop = src
                .power(&self.vm, false)
                .await
                .map_err(|e| format!("Stop: {e}"))?;
            if !stop.success {
                return Err(format!("Stop rejected: {:?}", stop.error));
            }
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
        {
            let db = state.db.lock().map_err(|_| "DB lock")?;
            self.validate(&db)?;
            VmService::update_state(&db, &self.vm, "stopped")?;
            TaskService::update_progress(&db, &self.task, 45)?;
        }
        // From here even a timeout may mean the agent committed the action.
        // Never retry a start, undo ownership or delete an unconfirmed copy.
        self.review = true;
        src.command(self, ColdAction::Fence).await?;
        dst.command(self, ColdAction::Install).await?;
        if dst.observed(self).await?.as_deref() != Some("stopped") {
            return Err("Target installation not confirmed".into());
        }
        {
            let mut db = state.db.lock().map_err(|_| "DB lock")?;
            let tx = db.transaction().map_err(sql)?;
            self.validate(&tx)?;
            VmService::assign_host(&tx, &self.vm, &self.target.node_id)?;
            TaskService::update_progress(&tx, &self.task, 75)?;
            tx.commit().map_err(sql)?;
        }
        if running {
            let start = dst
                .power(&self.vm, true)
                .await
                .map_err(|e| format!("Start: {e}"))?;
            if !start.success {
                return Err(format!("Start rejected: {:?}", start.error));
            }
        }
        let expected = if running { "running" } else { "stopped" };
        if dst.observed(self).await?.as_deref() != Some(expected) {
            return Err(format!("Target did not confirm {expected}"));
        }
        {
            let db = state.db.lock().map_err(|_| "DB lock")?;
            if VmService::get(&db, &self.vm)?.host_id.as_deref() != Some(&self.target.node_id) {
                return Err("Target ownership changed".into());
            }
            VmService::update_state(&db, &self.vm, expected)?;
        }
        src.command(self, ColdAction::Retire).await
    }
}

trait Agent {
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
    fn new(node: &NodeConnection) -> Result<Self, String> {
        Ok(Self {
            client: NodeClient::for_migration(&node.address, &node.agent_token)?,
            node_id: node.node_id.clone(),
        })
    }
}

impl Agent for Remote {
    async fn power(
        &self,
        vm: &str,
        start: bool,
    ) -> Result<vmm_core::cluster::AgentResponse, String> {
        if start {
            self.client.start_vm(vm).await
        } else {
            self.client.stop_vm(vm).await
        }
    }
    async fn command(&self, job: &Migration, action: ColdAction) -> Result<(), String> {
        self.client
            .cold_v1(&ColdRequest {
                cold_v1: ColdCommand {
                    action,
                    task: job.task.clone(),
                    node: self.node_id.clone(),
                    vm: job.vm.clone(),
                    config: &job.config,
                    roots: job.roots.clone(),
                },
            })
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
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque};
    use vmm_core::cluster::AgentResponse;

    fn fixture() -> ClusterState {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db.execute_batch(r#"
            INSERT INTO clusters(id,name) VALUES('c','cold-test');
            INSERT INTO hosts(id,hostname,address,cluster_id,agent_token,status,cpu_cores,free_ram_mb)
            VALUES('a','a','a','c','t','online',4,8000),('b','b','b','c','t','online',4,4000),
                  ('x','x','x','c','t','online',4,16000);
            INSERT INTO vms(id,name,cluster_id,host_id,config_json) VALUES
                ('v','vm','c','a','{"disk_images":["/shared/1","/shared/2"],"iso_image":"/shared/boot"}');
            INSERT INTO datastores(id,name,store_type,mount_source,mount_path,cluster_id,status)
                VALUES('d','testds','nfs','server:/export','/shared','c','online');
            INSERT INTO datastore_hosts(datastore_id,host_id,mounted) VALUES('d','a',1),('d','b',1);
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
        async fn observed(&self, _: &Migration) -> Result<Option<String>, String> {
            match self.next() {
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
                next.trim_start_matches('!'),
                if start { "start" } else { "stop" }
            );
            Ok(if next.starts_with('!') {
                AgentResponse::err("rejected")
            } else {
                AgentResponse::ok()
            })
        }
    }

    #[tokio::test]
    async fn cold_paths_preserve_power_and_require_confirmation() {
        let cases = [
            ("absent check_target check_source stopped fence install stopped stopped retire","completed","b"),
            ("absent check_target check_source running stop stopped fence install stopped start running retire","completed","b"),
            ("running","failed","a"),
            ("absent !check_target","failed","a"),
            ("absent check_target check_source running !stop","failed","a"),
            ("absent check_target check_source running stop absent","failed","a"),
            ("absent check_target check_source stopped !fence","needs_review","a"),
            ("absent check_target check_source stopped fence !install","needs_review","a"),
            ("absent check_target check_source running stop stopped fence install stopped !start","needs_review","b"),
            ("absent check_target check_source running stop stopped fence install stopped start unknown","needs_review","b"),
            ("absent check_target check_source stopped fence install stopped stopped !retire","needs_review","b"),
        ];
        for (steps, expected, owner) in cases {
            let state = fixture();
            let reserve = || MigrationService::reserve(&state, "v", Some("b"), None, None, Some(1));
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
            assert_eq!(
                VmOperation::acquire(&state, "v").is_err(),
                expected == "needs_review"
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

    #[test]
    fn stale_recommendation_and_pending_ha_do_not_reserve_or_create_tasks() {
        let state = fixture();
        let db_change = |query| state.db.lock().unwrap().execute_batch(query).unwrap();
        db_change("UPDATE drs_recommendations SET source_host_id='x'");
        assert!(MigrationService::reserve(&state, "v", Some("b"), None, None, Some(1)).is_err());
        assert!(MigrationService::reserve(&state, "v", Some("x"), None, None, None).is_err());
        db_change(
            "INSERT INTO tasks(id,task_type,target_type,target_id,status)
            VALUES('ha','vm.ha_restore','vm','v','needs_review')",
        );
        assert!(MigrationService::reserve(&state, "v", Some("b"), None, None, None).is_err());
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
        let job = MigrationService::reserve(&state, "v", None, Some("a"), None, None).unwrap();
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
