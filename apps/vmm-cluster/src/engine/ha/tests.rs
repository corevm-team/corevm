use super::*;
mod close_restart;
mod journal;
mod sequence;

pub(crate) fn fixture() -> (ClusterState, ClusterVm) {
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch(r#"
        INSERT INTO clusters(id,name) VALUES ('c','test-ha'),('d','other-ha');
        INSERT INTO hosts(id,hostname,address,cluster_id,agent_token,status,connection_state,last_heartbeat,free_ram_mb,total_ram_mb)
        VALUES ('a','a','a','c','t','offline','disconnected',datetime('now','-45 seconds'),8000,8000),
               ('b','b','b','c','t','online','connected',datetime('now'),1024,8000),
               ('c','c','c','c','t','online','connected',datetime('now'),2048,8000),
               ('d','d','d','d','t','online','connected',datetime('now'),4096,8000);
        UPDATE hosts SET san_enabled=1,san_node_id=CASE id WHEN 'b' THEN 'c' WHEN 'c' THEN 'b' ELSE id END;
        INSERT INTO datastores(id,name,store_type,mount_source,mount_path,cluster_id,status)
        VALUES ('ds','demo','coresan','coresan://11223344-1122-4334-8112-123456789012','/vmm/san/demo','c','online');
        INSERT INTO datastore_hosts(datastore_id,host_id,san_node_id,mounted,mount_status)
        SELECT 'ds',id,san_node_id,1,'mounted' FROM hosts WHERE cluster_id='c';
        INSERT INTO vms(id,name,cluster_id,host_id,state,config_json)
        VALUES ('vm','guest','c','a','running','{"ram_mb":1024,"disk_images":["/vmm/san/demo/disk-0","/vmm/san/demo/disk-1"]}');
    "#).unwrap();
    let vm = VmService::get(&db, "vm").unwrap();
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
    for id in ["a", "b", "c", "d"] {
        state.nodes.insert(
            id.into(),
            NodeConnection {
                node_id: id.into(),
                hostname: id.into(),
                address: id.into(),
                agent_token: "t".into(),
                status: if id == "a" {
                    NodeStatus::Offline
                } else {
                    NodeStatus::Online
                },
                missed_heartbeats: if id == "a" { 3 } else { 0 },
            },
        );
    }
    (state, vm)
}

#[tokio::test]
async fn ram_review_phase_release_unsent_stays_unmarked() {
    let (state, vm) = fixture();
    state
        .db
        .lock()
        .unwrap()
        .execute_batch("INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror')")
        .unwrap();
    let err = recover_with::<NodeClient>(&state, &vm, "a", |_| panic!("unexpected restart"))
        .await
        .unwrap_err();
    assert!(err.contains("RAM HA blocked"), "{err}");
    state
        .db
        .lock()
        .unwrap()
        .query_row(
            "SELECT 1 FROM tasks WHERE task_type='vm.ha_restore' AND status='failed'
         AND json_type(details_json,'$.ram_review') IS NULL",
            [],
            |_| Ok(()),
        )
        .unwrap();
}

#[tokio::test]
async fn ram_review_phase_release_survives_recent_task_limit() {
    use axum::extract::{Path, State};
    let state = Arc::new(fixture().0);
    let changes = {
        let db = state.db.lock().unwrap();
        let details = r#"{"source_host":"a","target_host":"c"}"#;
        // Keep ordering deterministic even when all tasks are created in one second.
        db.execute(
            "INSERT INTO tasks(id,task_type,target_type,target_id,status,details_json,created_at)
             VALUES('old','vm.ha_restore','vm','vm','running',?1,'2000-01-01 00:00:00')",
            [details],
        )
        .unwrap();
        let request = fencing::Attempt {
            cluster: "c",
            vm: "vm",
            source: "a",
            target: "c",
            source_san: "a",
            target_san: "b",
            operation: "old",
            config: &Value::Null,
            mode: Mode::RamMirror,
        };
        record_ram_review(&db, &request, details, "timeout").unwrap();
        for _ in 0..60 {
            let id = TaskService::create(&db, "vm.ha_restore", "vm", "vm", None, None).unwrap();
            TaskService::start(&db, &id).unwrap();
            TaskService::complete(&db, &id).unwrap();
        }
        db.execute_batch("PRAGMA query_only=ON").unwrap();
        let recent = TaskService::list(&db, 50).unwrap();
        assert_eq!(recent.len(), 50);
        assert!(recent
            .iter()
            .all(|t| t.id != "old" && t.status == "completed"));
        db.total_changes()
    };
    let user = crate::auth::middleware::AuthUser {
        id: 1,
        username: "test".into(),
        role: "admin".into(),
    };
    let result = crate::api::ha::get(State(state.clone()), user, Path("vm".into()))
        .await
        .unwrap_or_else(|e| panic!("{}", e.1))
        .0;
    assert_eq!(result["ram_review_phase"], "activation_sent");
    assert_eq!(result["activation_review"], true);
    assert_eq!(result["recovery_needs_review"], true);
    assert_eq!(state.db.lock().unwrap().total_changes(), changes);
}

#[tokio::test]
async fn ram_review_phase_release_is_atomic_bound_and_nested() {
    use axum::extract::{Path, State};
    let state = Arc::new(fixture().0);
    let details = r#"{"source_host":"a","target_host":"c"}"#;
    let request = fencing::Attempt {
        cluster: "c",
        vm: "vm",
        source: "a",
        target: "c",
        source_san: "a",
        target_san: "b",
        operation: "private-op",
        config: &Value::Null,
        mode: Mode::RamMirror,
    };
    {
        let db = state.db.lock().unwrap();
        db.execute_batch("BEGIN").unwrap();
        db.execute(
            "INSERT INTO tasks(id,task_type,target_type,target_id,status,details_json)
            VALUES('private-op','vm.ha_restore','vm','vm','running',?1)",
            [details],
        )
        .unwrap();
        assert!(record_ram_review(&db, &request, "{}", "changed").is_err());
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_review AFTER UPDATE OF status ON tasks
            WHEN NEW.status='needs_review' BEGIN SELECT RAISE(ABORT,'lost'); END;",
        )
        .unwrap();
        assert!(record_ram_review(&db, &request, details, "lost").is_err());
        db.query_row(
            "SELECT 1 FROM tasks WHERE status='running' AND details_json=?1 AND error IS NULL",
            [details],
            |_| Ok(()),
        )
        .unwrap();
        db.execute_batch("DROP TRIGGER fail_review").unwrap();
        record_ram_review(&db, &request, details, "private-error").unwrap();
    }
    for change in [
        "",
        "UPDATE tasks SET error='Activation on c uncertain; manual reconciliation required: timeout',
            details_json=json_remove(details_json,'$.ram_review')",
        "UPDATE tasks SET details_json=json_remove(details_json,'$.ram_review.target_host')",
        "UPDATE tasks SET task_type='vm.ha_restart'",
        "UPDATE tasks SET details_json=json_set(details_json,'$.ram_review.operation','other')",
        "UPDATE tasks SET details_json=json_set(details_json,'$.ram_review.vm_id','other')",
        "UPDATE tasks SET details_json=json_set(details_json,'$.target_host','other')",
        "UPDATE tasks SET details_json=json_set(details_json,'$.ram_review.phase','before_resume')",
        "INSERT INTO tasks(id,task_type,target_type,target_id,status) VALUES('other','vm.ha_restore','vm','vm','running')",
    ] {
        let count = {
            let db = state.db.lock().unwrap();
            db.execute_batch("SAVEPOINT variant").unwrap();
            db.execute_batch(change).unwrap();
            db.execute_batch("PRAGMA query_only=ON").unwrap();
            db.total_changes()
        };
        let user = crate::auth::middleware::AuthUser {
            id: 1,
            username: "test".into(),
            role: "admin".into(),
        };
        let result = crate::api::ha::get(State(state.clone()), user, Path("vm".into()))
            .await
            .unwrap_or_else(|e| panic!("{}", e.1)).0;
        let expected = json!(change.is_empty().then_some("activation_sent"));
        assert_eq!(result.get("ram_review_phase"), Some(&expected), "{change}");
        assert_eq!(result["recovery_needs_review"], true);
        assert!(!result.to_string().contains("private-"));
        let db = state.db.lock().unwrap();
        assert!(!db.is_autocommit());
        assert_eq!(db.total_changes(), count);
        db.execute_batch("PRAGMA query_only=OFF; ROLLBACK TO variant; RELEASE variant").unwrap();
    }
    state.db.lock().unwrap().execute_batch("ROLLBACK").unwrap();
}

#[test]
fn selects_connected_same_cluster_host_with_all_images() {
    let (state, vm) = fixture();
    let db = state.db.lock().unwrap();
    let target = || {
        plan(&state, &db, &vm, "a", Stage::Select)
            .ok()
            .map(|p| p.node.node_id)
    };
    assert_eq!(target().as_deref(), Some("c"));
    for change in [
        "UPDATE hosts SET maintenance_mode=1 WHERE id='c'",
        "UPDATE hosts SET san_enabled=0 WHERE id='c'",
        "UPDATE datastore_hosts SET san_node_id='previous' WHERE host_id='c'",
        "UPDATE datastore_hosts SET mounted=0 WHERE host_id='c'",
        "UPDATE hosts SET san_node_id='a' WHERE id='c'",
        "UPDATE hosts SET free_ram_mb=1023 WHERE id='c'",
        "UPDATE hosts SET status='offline' WHERE id='c'",
        "UPDATE hosts SET last_heartbeat=datetime('now','-31 seconds') WHERE id='c'",
        "UPDATE hosts SET last_heartbeat=NULL WHERE id='c'",
        "UPDATE hosts SET agent_token='changed' WHERE id='c'",
    ] {
        db.execute_batch("SAVEPOINT change").unwrap();
        db.execute_batch(change).unwrap();
        assert_eq!(target().as_deref(), Some("b"), "{change}");
        db.execute_batch("ROLLBACK TO change; RELEASE change")
            .unwrap();
    }
    state.nodes.get_mut("c").unwrap().missed_heartbeats = 1;
    assert_eq!(target().as_deref(), Some("b"));
    state.nodes.remove("b");
    assert_eq!(target(), None);
}

#[tokio::test]
async fn disk_assignments_veto_ha_plan_and_status() {
    use crate::auth::middleware::AuthUser;
    use axum::extract::{Path, State};

    for (owner, path, error) in [
        ("", "", None), // Empty inventory is legitimate.
        ("vm", "disk-1", None),
        (
            "other",
            "disk-1",
            Some("Disk(1): disk assigned to another VM"),
        ),
        (
            "vm",
            "missing",
            Some("Disk inventory: assigned disk missing from the VM slots"),
        ),
    ] {
        let (state, vm) = fixture();
        let state = Arc::new(state);
        {
            let db = state.db.lock().unwrap();
            if !owner.is_empty() {
                db.execute_batch(
                    "INSERT INTO vms(id,name,cluster_id,host_id,state,config_json)
                VALUES('other','other','c','a','stopped','{}')",
                )
                .unwrap();
                db.execute(
                    "INSERT INTO disk_images(id,name,datastore_id,path,vm_id)
                VALUES('disk','disk','ds',?1,?2)",
                    params![path, owner],
                )
                .unwrap();
            }
            db.execute_batch("PRAGMA query_only=ON").unwrap();
            assert_eq!(
                plan(&state, &db, &vm, "a", Stage::Select).err().as_deref(),
                error
            );
        }
        let admin = AuthUser {
            id: 1,
            username: "test".into(),
            role: "admin".into(),
        };
        let status = crate::api::ha::get(State(state), admin, Path("vm".into()))
            .await
            .unwrap_or_else(|e| panic!("{}", e.1))
            .0;
        assert_eq!(status["mode"], "restart");
        for view in [&status, &status["ram_mirror"]] {
            let reasons = view["blockers"].as_array().unwrap();
            if let Some(reason) = error {
                assert!(reasons.contains(&json!(reason)));
            } else {
                assert!(!reasons
                    .iter()
                    .any(|r| r.as_str().unwrap().contains("assigned")));
            }
        }
        assert_eq!(status["ram_mirror"]["available"], false);
    }
}

#[test]
fn rechecks_source_policy_storage_and_active_task() {
    let (state, vm) = fixture();
    let db = state.db.lock().unwrap();
    let p = plan(&state, &db, &vm, "a", Stage::Select).unwrap();
    let task = TaskService::create(&db, "vm.ha_restart", "vm", "vm", None, None).unwrap();
    TaskService::start(&db, &task).unwrap();
    assert!(plan(&state, &db, &vm, "a", Stage::Select).is_err());
    let check = || plan(&state, &db, &vm, "a", Stage::BeforeStart(&p, &task));
    assert!(check().is_ok());
    for change in [
        "UPDATE clusters SET ha_enabled=0",
        "UPDATE clusters SET ha_host_monitoring=0",
        "UPDATE hosts SET maintenance_mode=1 WHERE id='a'",
        "UPDATE hosts SET status='online' WHERE id='a'",
        "UPDATE hosts SET san_node_id='other' WHERE id='a'",
        "UPDATE hosts SET san_node_id='other' WHERE id='c'",
        "UPDATE hosts SET last_heartbeat=NULL WHERE id='a'",
        "UPDATE hosts SET last_heartbeat=datetime('now') WHERE id='a'",
        "INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror')",
        "UPDATE hosts SET status='offline' WHERE id='c'",
        "UPDATE vms SET host_id='b'",
        "UPDATE vms SET state='stopped'",
        "UPDATE vms SET ha_protected=0",
        "UPDATE vms SET config_json=json_set(config_json,'$.ram_mb',512)",
        "UPDATE vms SET config_json=json_set(config_json,'$.disk_images[0]','/local/disk')",
        "UPDATE tasks SET status='needs_review'",
    ] {
        db.execute_batch("SAVEPOINT change").unwrap();
        db.execute_batch(change).unwrap();
        assert!(check().is_err(), "{change}");
        db.execute_batch("ROLLBACK TO change; RELEASE change")
            .unwrap();
    }
    state.nodes.get_mut("a").unwrap().status = NodeStatus::Online;
    assert!(check().is_err());
}

#[tokio::test]
async fn busy_or_migrating_vm_never_creates_ha_task() {
    let (state, vm) = fixture();
    let guard = crate::operations::VmOperation::acquire(&state, &vm.id).unwrap();
    assert!(recover(&state, &vm, "a").await.is_err());
    drop(guard);
    for status in ["pending", "in_progress", "needs_review"] {
        state
            .db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO migrations(vm_id,vm_name,source_host_id,target_host_id,status)
            VALUES('vm','guest','a','b',?1)",
                [status],
            )
            .unwrap();
        assert!(recover(&state, &vm, "a").await.is_err());
        state
            .db
            .lock()
            .unwrap()
            .execute("DELETE FROM migrations", [])
            .unwrap();
    }
    assert_eq!(
        TaskService::list(&state.db.lock().unwrap(), 10)
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn flags_and_coresan_mount_never_authorize_or_downgrade_mirror() {
    let (state, vm) = fixture();
    state.db.lock().unwrap().execute_batch("
        UPDATE hosts SET san_enabled=1;
        UPDATE vms SET config_json=json_set(config_json,'$.ha_mode','ram_mirror','$.quorum',1,'$.fenced',1,'$.synced',1)").unwrap();
    assert!(recover(&state, &vm, "a")
        .await
        .unwrap_err()
        .contains("RAM HA blocked"));
    let db = state.db.lock().unwrap();
    let tasks = TaskService::list(&db, 10).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_type, "vm.ha_restore");
    assert_eq!(tasks[0].status, "failed");
    let details: Value = serde_json::from_str(tasks[0].details_json.as_deref().unwrap()).unwrap();
    let snapshot = details["missing_evidence_at_selection"].as_array().unwrap();
    assert!(
        snapshot.contains(&json!({"code":"receipt_verify","role":"target","host_id":"c","slot":1}))
    );
    assert!(snapshot
        .contains(&json!({"code":"coresan_identity","role":"source","host_id":"a","slot":0})));
    assert!(!details.to_string().contains("/vmm/san/"));
    assert!(Policy::load(&db, "vm")
        .unwrap()
        .unwrap()
        .target_host
        .is_none());
    assert_eq!(
        VmService::get(&db, "vm").unwrap().host_id.as_deref(),
        Some("a")
    );
    assert!(state.active_vms.is_empty());
    for raw in ["null", "\"unknown\""] {
        db.execute(
            "UPDATE vms SET config_json=json_set(config_json,'$.ha_mode',json(?1))",
            [raw],
        )
        .unwrap();
        assert!(plan(&state, &db, &vm, "a", Stage::Select).is_err());
    }
}

struct MockAgent<'a> {
    state: &'a ClusterState,
    phase: std::cell::Cell<u8>,
    fault: &'a str,
}

impl fencing::readback::Authority for &MockAgent<'_> {
    async fn observe(
        &self,
        challenge: &fencing::readback::Challenge<'_>,
    ) -> Result<fencing::readback::Observation, String> {
        if self.fault == "ack_received" && self.phase.get() == 2 {
            // start_once returned its matching receipt and confirmation passed.
            self.phase.set(3);
            std::future::pending::<()>().await;
        }
        let lost = matches!(
            (self.fault, self.phase.get()),
            ("lost_before_provision", 0)
                | ("lost_before_start", 1)
                | ("lost_after_start" | "fresh_lost_after_start", 2)
        );
        Ok(challenge.simulated(if lost { &["b"] } else { &["b", "c"] }))
    }
}

impl RestartAgent for &MockAgent<'_> {
    async fn get_status(&self) -> Result<HostStatus, String> {
        if self.phase.get() == 2 && self.fault == "stalled_running" {
            return std::future::pending().await;
        }
        assert!(self.state.active_vms.contains("vm"));
        let mut vms = vec![];
        let phase = self.phase.get();
        let uptime = match (self.fault, phase) {
            ("old_install", 1) | ("old_running", 2) => 1,
            _ => 120,
        };
        let reported_node = if self.fault == "wrong_agent" && phase == 2 {
            "b"
        } else {
            "c"
        };
        let guest_age = if self.fault == "old_guest" && phase == 2 {
            60
        } else {
            0
        };
        if self.fault == "late_disconnect" && phase == 2 {
            self.state.nodes.get_mut("c").unwrap().missed_heartbeats = 1;
        }
        if self.fault == "rotated" && phase == 2 {
            self.state.nodes.get_mut("c").unwrap().agent_token = "new".into();
        }
        if self.fault == "source_flap" && phase == 2 {
            self.state
                .db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE hosts SET last_heartbeat=datetime('now') WHERE id='a'",
                    [],
                )
                .unwrap();
        }
        if self.fault == "consumed" && phase == 2 {
            self.state
                .db
                .lock()
                .unwrap()
                .execute("UPDATE hosts SET free_ram_mb=0 WHERE id='c'", [])
                .unwrap();
        }
        if self.phase.get() > 0 || self.fault == "duplicate" {
            let state = if self.phase.get() == 2 && self.fault != "unconfirmed" {
                "running"
            } else {
                "stopped"
            };
            vms.push(
                json!({"id":"vm","state":state,"cpu_usage_pct":0,"ram_used_mb":0,"uptime_secs":guest_age}),
            );
        }
        serde_json::from_value(json!({"node_id":reported_node,"hostname":"c","version":"1","uptime_secs":uptime,
            "hardware":{"cpu_model":"test","cpu_cores":2,"cpu_threads":2,"total_ram_mb":4096,"hw_virtualization":true},
            "free_ram_mb":2048,"cpu_usage_pct":0,"vms":vms,
            "datastores":[]}))
            .map_err(|e|e.to_string())
    }
    async fn provision_vm(&self, req: &ProvisionVmRequest) -> Result<ProvisionVmResponse, String> {
        assert_eq!(self.phase.replace(1), 0);
        if self.fault == "reconnected" {
            self.state.nodes.get_mut("a").unwrap().status = NodeStatus::Online
        }
        Ok(ProvisionVmResponse {
            success: true,
            vm_id: req.vm_id.clone(),
            error: None,
        })
    }
    async fn writer_proof<'a>(
        &self,
        request: &fencing::Attempt<'a>,
    ) -> Result<fencing::Proof<'a>, String> {
        let mut original = request.clone();
        if self.fault == "replay" {
            original.operation = "another-task"
        }
        let mut issued = std::time::Instant::now();
        if matches!(self.fault, "stalled_start" | "stalled_running") {
            issued -= std::time::Duration::from_millis(4500);
        }
        let proof = fencing::fixture(&original, issued);
        Ok(
            if matches!(self.fault, "fresh" | "fresh_lost_after_start") {
                fencing::after_new_fence(proof)
            } else {
                proof
            },
        )
    }

    async fn start_once(&self, permit: fencing::Permit<'_>) -> Result<fencing::Receipt, String> {
        permit.check_live(std::time::Instant::now())?;
        assert!(self.state.active_vms.contains("vm"));
        assert_eq!(self.phase.replace(2), 1);
        if self.fault == "race" {
            tokio::task::yield_now().await;
        }
        if self.fault == "late_reconnect" {
            self.state.nodes.get_mut("a").unwrap().status = NodeStatus::Online;
        }
        if matches!(self.fault, "crash" | "stalled_start") {
            std::future::pending::<()>().await;
        }
        let sql = match self.fault {
            "weak_commit" => "PRAGMA synchronous=NORMAL",
            "superseded" => "UPDATE ha_writer_history SET epoch=6,operation='other'",
            "future" => "UPDATE hosts SET last_heartbeat=datetime('now','+1 hour') WHERE id='c'",
            "rollback" => {
                "UPDATE hosts SET last_heartbeat=datetime('now','-15 seconds') WHERE id='c'"
            }
            "reviewed" => "UPDATE tasks SET status='failed',error='resolved'",
            "partition" => {
                self.state.nodes.get_mut("a").unwrap().missed_heartbeats = 3;
                ""
            }
            _ => "",
        };
        self.state.db.lock().unwrap().execute_batch(sql).unwrap();
        if self.fault == "timeout" {
            return Err("Timeout".into());
        }
        let mut permit = permit;
        if self.fault == "wrong_receipt" {
            permit.bind_checkpoint(fencing::Checkpoint {
                manifest: "unrelated".into(),
                generation: 1,
                disks: Default::default(),
            });
        }
        Ok(permit.pending().simulated_reply())
    }
}

#[tokio::test]
async fn cancelled_fence_observation_invalidates_all_acks_of_that_attempt() {
    use std::time::{Duration, Instant};
    let (state, _) = fixture();
    let config = json!({"disk_images":["/vmm/san/demo/disk-0"]});
    let request = fencing::Attempt {
        cluster: "c",
        vm: "vm",
        source: "a",
        target: "c",
        source_san: "a",
        target_san: "b",
        operation: "waiting",
        config: &config,
        mode: Mode::Restart,
    };
    for timeout in [false, true] {
        let now = Instant::now();
        let permit = fencing::authorize(&request, fencing::fixture(&request, now), now).unwrap();
        let pending = permit.pending();
        let sibling = permit.pending();
        let delayed = permit.pending().simulated_reply();
        let waiting = MockAgent {
            state: &state,
            phase: 2.into(),
            fault: "ack_received",
        };
        let agent = &waiting;
        let mut observation = Box::pin(pending.revalidate(&agent));
        // Poll into observe before dropping or timing out the owned future.
        assert!(futures::poll!(&mut observation).is_pending());
        assert_eq!(waiting.phase.get(), 3);
        if timeout {
            // Keep the existing observation suspended on its original await.
            assert!(tokio::time::timeout(Duration::ZERO, observation)
                .await
                .is_err());
        } else {
            drop(observation);
        }
        assert_eq!(
            sibling.confirm(delayed, Instant::now()).err().as_deref(),
            Some("Fencing attempt already invalidated")
        );
        assert!(permit.check_live(Instant::now()).is_err());
        waiting.phase.set(0);
        assert!(pending.revalidate(&agent).await.is_err());

        // Only this attempt was invalidated. A completed readback disarms
        // its guard and leaves an independently authorized attempt usable.
        let next = fencing::Attempt {
            operation: "next",
            ..request.clone()
        };
        let now = Instant::now();
        let fresh = fencing::authorize(&next, fencing::fixture(&next, now), now).unwrap();
        fresh.pending().revalidate(&agent).await.unwrap();
        fresh.check_live(Instant::now()).unwrap();
    }
}

#[tokio::test]
async fn stalled_activation_never_releases_the_review_hold() {
    for fault in ["stalled_start", "stalled_running"] {
        let (state, vm) = fixture();
        let agent = MockAgent {
            state: &state,
            phase: 0.into(),
            fault,
        };
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            recover_with(&state, &vm, "a", |_| Ok(&agent)),
        )
        .await
        .expect("activation outlived its writer lease")
        .unwrap_err();
        assert!(error.contains("expired"), "{fault}: {error}");
        assert_eq!(agent.phase.get(), 2);
        assert!(state.active_vms.is_empty());
        assert!(recover_with(&state, &vm, "a", |_| Ok(&agent))
            .await
            .is_err());
        let db = state.db.lock().unwrap();
        let tasks = TaskService::list(&db, 10).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, "needs_review");
        assert_eq!(VmService::get(&db, "vm").unwrap().host_id.as_deref(), Some("a"));
    }
}

#[tokio::test]
async fn restart_requires_running_confirmation_and_reserves_uncertain_start() {
    for (fault, phase, status) in [
        ("", 2, "completed"),
        ("unconfirmed", 2, "needs_review"),
        ("timeout", 2, "needs_review"),
        ("lost_before_provision", 0, "failed"),
        ("lost_before_start", 1, "failed"),
        ("lost_after_start", 2, "needs_review"),
        ("superseded", 2, "needs_review"),
        ("weak_commit", 2, "needs_review"),
        ("future", 2, "needs_review"),
        ("rollback", 2, "needs_review"),
        ("partition", 2, "needs_review"),
        ("reviewed", 2, "failed"),
        ("late_reconnect", 2, "needs_review"),
        ("old_install", 1, "failed"),
        ("old_running", 2, "needs_review"),
        ("old_guest", 2, "needs_review"),
        ("wrong_agent", 2, "needs_review"),
        ("wrong_receipt", 2, "needs_review"),
        ("late_disconnect", 2, "needs_review"),
        ("rotated", 2, "needs_review"),
        ("source_flap", 2, "needs_review"),
        ("consumed", 2, "completed"),
        ("reconnected", 1, "failed"),
        ("replay", 0, "failed"),
        ("duplicate", 0, "failed"),
    ] {
        let (state, vm) = fixture();
        if fault == "partition" {
            state.nodes.get_mut("a").unwrap().missed_heartbeats = 7;
        }
        let agent = MockAgent {
            state: &state,
            phase: 0.into(),
            fault,
        };
        let result = recover_with(&state, &vm, "a", |_| Ok(&agent)).await;
        assert_eq!(result.is_ok(), status == "completed", "{fault}: {result:?}");
        assert!(state.active_vms.is_empty());
        if phase == 2 && fault != "reviewed" {
            assert!(recover_with(&state, &vm, "a", |_| Ok(&agent))
                .await
                .is_err());
        }
        assert_eq!(agent.phase.get(), phase);
        let db = state.db.lock().unwrap();
        assert_eq!(
            VmService::get(&db, "vm").unwrap().host_id.as_deref(),
            Some(if status == "completed" { "c" } else { "a" })
        );
        let tasks = TaskService::list(&db, 10).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, status);
    }
}

#[test]
fn persisted_policy_is_authoritative_and_never_defaults_on_errors() {
    let (state, vm) = fixture();
    let db = state.db.lock().unwrap();
    let select = || plan(&state, &db, &vm, "a", Stage::Select);
    db.execute_batch("INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror')")
        .unwrap();
    assert_eq!(select().unwrap().mode, Mode::RamMirror);
    db.execute_batch("UPDATE vms SET config_json=json_set(config_json,'$.ha_mode','restart')")
        .unwrap();
    assert_eq!(select().unwrap().mode, Mode::RamMirror);
    db.execute_batch("UPDATE vm_ha_policy SET mode='off'")
        .unwrap();
    assert!(select().is_err());
    db.execute_batch("PRAGMA ignore_check_constraints=ON; UPDATE vm_ha_policy SET mode='invalid'")
        .unwrap();
    assert!(select().is_err());
    db.execute_batch("DROP TABLE vm_ha_policy").unwrap();
    assert!(select().is_err());
}

fn return_source(state: &ClusterState) {
    let report: HostStatus = serde_json::from_value(json!({
        "node_id":"a","hostname":"a","version":"1","uptime_secs":180,
        "hardware":{"cpu_model":"test","cpu_cores":2,"cpu_threads":2,"total_ram_mb":8192,"hw_virtualization":true},
        "free_ram_mb":4096,"cpu_usage_pct":0,"vms":[],"datastores":[]
    })).unwrap();
    crate::services::host::HostService::update_heartbeat(&state.db.lock().unwrap(), "a", &report)
        .unwrap();
    let mut node = state.nodes.get_mut("a").unwrap();
    node.status = NodeStatus::Online;
    node.missed_heartbeats = 0;
}

fn heartbeat(state: &ClusterState, host: &str, status: &str) -> usize {
    crate::operations::record_heartbeat(
        &state.db.lock().unwrap(),
        &state.active_vms,
        host,
        "vm",
        status,
    )
    .unwrap()
}

#[tokio::test]
async fn concurrent_failures_start_once_and_old_owner_cannot_overwrite_target() {
    let (state, vm) = fixture();
    let agent = MockAgent {
        state: &state,
        phase: 0.into(),
        fault: "race",
    };
    let first = recover_with(&state, &vm, "a", |_| Ok(&agent));
    let competing = async {
        // The first recovery has sent start and is still awaiting its reply.
        assert_eq!(agent.phase.get(), 2);
        assert_eq!(heartbeat(&state, "a", "stopped"), 0);
        assert_eq!(heartbeat(&state, "c", "running"), 0);
        recover_with(&state, &vm, "a", |_| Ok(&agent)).await
    };
    let (winner, other) = tokio::join!(biased;first,competing);
    winner.unwrap();
    assert!(other.is_err());
    return_source(&state);
    assert_eq!(heartbeat(&state, "a", "stopped"), 0);
    assert!(recover_with(&state, &vm, "a", |_| Ok(&agent))
        .await
        .is_err());
    let owner = VmService::get(&state.db.lock().unwrap(), "vm").unwrap();
    assert_eq!(owner.host_id.as_deref(), Some("c"));
    assert_eq!(owner.state, "running");
    assert_eq!(heartbeat(&state, "c", "stopped"), 1);
    assert_eq!(heartbeat(&state, "a", "running"), 0);
    let tasks = TaskService::list(&state.db.lock().unwrap(), 10).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, "completed");
}

#[tokio::test]
async fn uncertain_activation_survives_reconnect_and_controller_guard_release() {
    let (state, vm) = fixture();
    let agent = MockAgent {
        state: &state,
        phase: 0.into(),
        fault: "timeout",
    };
    assert!(recover_with(&state, &vm, "a", |_| Ok(&agent))
        .await
        .is_err());
    assert!(state.active_vms.is_empty());
    return_source(&state);
    for host in ["a", "c"] {
        assert_eq!(heartbeat(&state, host, "stopped"), 0);
    }
    assert!(crate::operations::VmOperation::acquire(&state, &vm.id).is_err());
    let state = Arc::new(state);
    let status = crate::api::ha::get(
        axum::extract::State(state.clone()),
        crate::auth::middleware::AuthUser {
            id: 1,
            username: "admin".into(),
            role: "admin".into(),
        },
        axum::extract::Path("vm".into()),
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.1))
    .0;
    assert_eq!(status["recovery_needs_review"], true);
    assert!(status["blockers"].to_string().contains("both hosts"));
    let db = state.db.lock().unwrap();
    assert_eq!(
        VmService::get(&db, "vm").unwrap().host_id.as_deref(),
        Some("a")
    );
    assert_eq!(
        TaskService::list(&db, 10).unwrap()[0].status,
        "needs_review"
    );
}

#[tokio::test]
async fn editing_a_mirrored_guest_then_losing_and_reconnecting_its_agent_never_restarts_it() {
    use crate::{api, auth::middleware::AuthUser, services::host::HostService};
    use axum::{
        extract::{Path, State},
        Json,
    };
    let (state, _) = fixture();
    let state = Arc::new(state);
    return_source(&state);
    assert_eq!(heartbeat(&state, "a", "stopped"), 1);
    state
        .db
        .lock()
        .unwrap()
        .execute_batch("INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror')")
        .unwrap();
    let admin = AuthUser {
        id: 1,
        username: "admin".into(),
        role: "admin".into(),
    };
    let body = json!({"name":"edited","ram_mb":1536,"disk_images":["/vmm/san/demo/changed"]});
    let _ = api::vms::update(
        State(state.clone()),
        admin.clone(),
        Path("vm".into()),
        Json(body),
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.1));
    assert_eq!(heartbeat(&state, "a", "running"), 1);
    HostService::mark_offline(&state.db.lock().unwrap(), "a").unwrap();
    {
        let mut node = state.nodes.get_mut("a").unwrap();
        node.status = NodeStatus::Offline;
        node.missed_heartbeats = 3;
    }
    handle_host_failure(&state, "a").await;
    return_source(&state);
    assert_eq!(heartbeat(&state, "c", "stopped"), 0);
    assert_eq!(heartbeat(&state, "a", "stopped"), 1);
    handle_host_failure(&state, "a").await;
    let Json(status) = api::ha::get(State(state.clone()), admin, Path("vm".into()))
        .await
        .unwrap_or_else(|e| panic!("{}", e.1));
    assert_eq!(status["mode"], "ram_mirror");
    assert_eq!(status["ram_mirror"]["available"], false);
    let db = state.db.lock().unwrap();
    let vm = VmService::get(&db, "vm").unwrap();
    assert_eq!(vm.ram_mb, 1536);
    assert_eq!(vm.host_id.as_deref(), Some("a"));
    assert_eq!(vm.state, "stopped");
    let tasks = TaskService::list(&db, 10).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_type, "vm.ha_restore");
    assert_eq!(tasks[0].status, "failed");
}

#[test]
fn legacy_policy_is_frozen_before_config_replacement() {
    let (state, _) = fixture();
    let _guard = crate::operations::VmOperation::acquire(&state, "vm").unwrap();
    let db = state.db.lock().unwrap();
    db.execute_batch("UPDATE vms SET config_json=json_set(config_json,'$.ha_mode','unknown')")
        .unwrap();
    assert!(policy::preserve_legacy(&db, "vm").is_err());
    db.execute_batch("UPDATE vms SET config_json=json_set(config_json,'$.ha_mode','ram_mirror')")
        .unwrap();
    policy::preserve_legacy(&db, "vm").unwrap();
    VmService::update_config(
        &db,
        "vm",
        r#"{"ram_mb":512,"disk_images":["/vmm/san/demo/disk-0"]}"#,
    )
    .unwrap();
    policy::preserve_legacy(&db, "vm").unwrap();
    assert_eq!(
        Policy::load(&db, "vm").unwrap().unwrap().mode,
        Some(Mode::RamMirror)
    );
}

#[tokio::test]
async fn heartbeat_loss_with_coresan_path_and_local_fence_never_grants_write_access() {
    let (state, vm) = fixture();
    {
        let db = state.db.lock().unwrap();
        db.execute_batch("
            UPDATE hosts SET san_enabled=1;
            INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','restart');
            UPDATE vms SET config_json=json_set(config_json,'$.fenced',1,'$.writer_epoch',9,'$.quorum',1);
            INSERT INTO migrations(vm_id,vm_name,source_host_id,target_host_id,status)
            VALUES('vm','guest','c','a','completed')").unwrap();
    }
    // Production adapter fails before even asking the target for its status.
    assert_eq!(
        recover(&state, &vm, "a").await.unwrap_err(),
        fencing::UNAVAILABLE
    );
    let db = state.db.lock().unwrap();
    let tasks = TaskService::list(&db, 10).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, "failed");
    assert_eq!(tasks[0].error.as_deref(), Some(fencing::UNAVAILABLE));
    assert_eq!(
        VmService::get(&db, "vm").unwrap().host_id.as_deref(),
        Some("a")
    );
}

#[tokio::test]
async fn restarted_controller_blocks_before_provider_after_restart_task_cleanup() {
    let (state, vm) = fixture();
    let agent = MockAgent {
        state: &state,
        phase: 0.into(),
        fault: "duplicate",
    };
    assert!(recover_with(&state, &vm, "a", |_| Ok(&agent))
        .await
        .unwrap_err()
        .contains("Unexpected target"));
    state
        .db
        .lock()
        .unwrap()
        .execute_batch("DELETE FROM tasks")
        .unwrap();
    let (mut fresh, _) = fixture();
    fresh.db = state.db;
    let error =
        recover_with::<NodeClient>(&fresh, &vm, "a", |_| panic!("unexpected provider contact"))
            .await
            .unwrap_err();
    assert!(error.contains("requires manual review"), "{error}");
}

#[tokio::test]
async fn lost_controller_during_start_blocks_rejoining_source_and_retry() {
    let (state, vm) = fixture();
    let agent = MockAgent {
        state: &state,
        phase: 0.into(),
        fault: "crash",
    };
    tokio::select! {
        biased;
        _ = recover_with(&state,&vm,"a", |_| Ok(&agent)) => panic!("expected pending ACK"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(agent.phase.get(), 2);
    let (mut fresh, _) = fixture();
    fresh.db = state.db;
    assert!(fresh.active_vms.is_empty());
    assert!(recover(&fresh, &vm, "a").await.is_err());
    return_source(&fresh);
    for host in ["a", "c"] {
        assert_eq!(heartbeat(&fresh, host, "running"), 0);
    }
    assert!(crate::operations::VmOperation::acquire(&fresh, "vm").is_err());
    let db = fresh.db.lock().unwrap();
    let tasks = TaskService::list(&db, 10).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, "running");
}

#[tokio::test]
async fn unsafe_journaling_blocks_before_requesting_a_writer() {
    for sql in ["PRAGMA synchronous=NORMAL", "PRAGMA journal_mode=OFF"] {
        let (state, vm) = fixture();
        state.db.lock().unwrap().execute_batch(sql).unwrap();
        let err = recover_with::<NodeClient>(&state, &vm, "a", |_| panic!("contacted target"))
            .await
            .unwrap_err();
        assert_eq!(err, policy::DURABILITY_REQUIRED);
        let db = state.db.lock().unwrap();
        assert!(TaskService::list(&db, 10).unwrap().is_empty());
        assert!(Policy::load(&db, "vm")
            .unwrap()
            .unwrap()
            .blockers(Mode::Restart)
            .iter()
            .any(|e| e == policy::DURABILITY_REQUIRED));
    }
}

#[tokio::test]
async fn stopped_mirror_edits_invalidate_old_proofs_and_explain_each_disk() {
    use crate::{api, auth::middleware::AuthUser};
    use axum::{
        extract::{Path, State},
        Json,
    };
    let (state, vm) = fixture();
    let state = Arc::new(state);
    state
        .db
        .lock()
        .unwrap()
        .execute_batch(
            "
        INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror');
        UPDATE vms SET state='stopped' WHERE id='vm'",
        )
        .unwrap();
    let admin = AuthUser {
        id: 1,
        username: "admin".into(),
        role: "admin".into(),
    };
    let old_config = Policy::load(&state.db.lock().unwrap(), "vm")
        .unwrap()
        .unwrap()
        .config;
    let original = fencing::Attempt {
        cluster: "c",
        vm: "vm",
        source: "a",
        target: "c",
        source_san: "a",
        target_san: "b",
        operation: "prior",
        config: &old_config,
        mode: Mode::RamMirror,
    };
    let san = "/vmm/san/demo/disk-0";
    for (images, invalid) in [
        (json!(["/local/a", "/local/b"]), vec![0, 1]),
        (json!([san, "", "/local/b"]), vec![2]),
        (json!([san, "/vmm/san/unregistered/disk-1"]), vec![1]),
        (json!([san, "/vmm/san/demo/../foreign"]), vec![1]),
    ] {
        let config = json!({"ram_mb":1024,"disk_images":images,"verified":true,"writer_epoch":9,"ha_mode":"restart"});
        let _ = api::vms::update(
            State(state.clone()),
            admin.clone(),
            Path("vm".into()),
            Json(config.clone()),
        )
        .await
        .unwrap_or_else(|e| panic!("{}", e.1));
        let Json(status) = api::ha::get(State(state.clone()), admin.clone(), Path("vm".into()))
            .await
            .unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(status["mode"], "ram_mirror");
        assert_eq!(status["ram_mirror"]["available"], false);
        let gaps = status["missing_evidence"].as_array().unwrap();
        let blocked: Vec<_> = gaps
            .iter()
            .filter(|g| g["code"] == "disk_inventory" && g["host_id"] == "a")
            .map(|g| g["slot"].as_u64().unwrap())
            .collect();
        assert_eq!(blocked, invalid);
        for slot in invalid {
            assert!(status["blockers"]
                .to_string()
                .contains(&format!("Disk slot {slot}: CoreSAN")));
        }
        let current = fencing::Attempt {
            config: &config,
            ..original.clone()
        };
        let now = std::time::Instant::now();
        assert!(fencing::authorize(&current, fencing::fixture(&original, now), now).is_err());
        let db = state.db.lock().unwrap();
        db.execute_batch("UPDATE vms SET state='running'").unwrap();
        assert!(plan(&state, &db, &vm, "a", Stage::Select).is_err());
        db.execute_batch("UPDATE vms SET state='stopped'").unwrap();
        assert!(TaskService::list(&db, 10).unwrap().is_empty());
    }
}

#[tokio::test]
async fn volume_replacement_with_same_display_name_rejects_the_original_grant() {
    let (state, vm) = fixture();
    state
        .db
        .lock()
        .unwrap()
        .execute_batch(
            "UPDATE datastores SET mount_source='coresan://aaaaaaaa-1111-4111-8111-111111111111'",
        )
        .unwrap();
    let agent = MockAgent {
        state: &state,
        phase: 0.into(),
        fault: "",
    };
    let reason = recover_with(&state, &vm, "a", |_| Ok(&agent))
        .await
        .unwrap_err();
    assert!(reason.contains("authorized UDS binding"), "{reason}");
    assert_eq!(agent.phase.get(), 0);
    let db = state.db.lock().unwrap();
    assert_eq!(TaskService::list(&db, 10).unwrap()[0].status, "failed");
    assert_eq!(
        VmService::get(&db, "vm").unwrap().host_id.as_deref(),
        Some("a")
    );
}

#[tokio::test]
async fn restart_assignment_and_binding_commit_together() {
    let (state, _) = fixture();
    let agent = MockAgent {
        state: &state,
        phase: 2.into(),
        fault: "",
    };
    let config = json!({"disk_images":["/vmm/san/demo/disk-0"]});
    let request = fencing::Attempt {
        cluster: "c",
        vm: "vm",
        source: "a",
        target: "c",
        source_san: "a",
        target_san: "b",
        operation: "restart",
        config: &config,
        mode: Mode::Restart,
    };
    let now = std::time::Instant::now();
    let permit = fencing::authorize(&request, fencing::fixture(&request, now), now).unwrap();
    {
        let db = state.db.lock().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON; INSERT INTO tasks(id,task_type,target_type,target_id,status)
           VALUES('restart','vm.ha_restart','vm','vm','running')",
        )
        .unwrap();
        let tx = db.unchecked_transaction().unwrap();
        permit.reserve(&tx).unwrap();
        tx.commit().unwrap();
    }
    for phase in ["wrong_target", "commit_error", "commit"] {
        let confirmed = permit
            .pending()
            .confirm_activation(permit.pending().simulated_reply(), &&agent)
            .await
            .unwrap();
        let db = state.db.lock().unwrap();
        let tx = db.unchecked_transaction().unwrap();
        tx.execute_batch("UPDATE tasks SET status='completed',progress_pct=100")
            .unwrap();
        if phase == "wrong_target" {
            assert!(confirmed.finish(&tx).is_err());
            tx.rollback().unwrap();
            continue;
        }
        tx.execute_batch("UPDATE vms SET host_id='c' WHERE id='vm'")
            .unwrap();
        confirmed.finish(&tx).unwrap();
        if phase == "commit_error" {
            // Deferred foreign-key failure occurs at COMMIT, after finish.
            tx.execute_batch(
                "PRAGMA defer_foreign_keys=ON;
                INSERT INTO vm_ha_policy(vm_id,mode) VALUES('missing-vm','off')",
            )
            .unwrap();
            assert_eq!(
                tx.commit().unwrap_err().sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation)
            );
            permit.pending().check_current(&db).unwrap();
            assert_eq!(
                VmService::get(&db, "vm").unwrap().host_id.as_deref(),
                Some("a")
            );
        } else {
            tx.commit().unwrap();
            assert!(permit.pending().check_current(&db).is_err());
            db.execute_batch("DELETE FROM tasks").unwrap();
            assert!(!fencing::orphaned_reservation(&db, "vm").unwrap());
            assert_eq!(
                db.query_row(
                    "SELECT completed FROM ha_restart_reservations WHERE operation='restart'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                1
            );
        }
    }
}
