use super::*;

fn fixture(mode: Mode) -> ClusterState {
    let (state, _) = ha::tests::fixture();
    {
        let db = state.db.lock().unwrap();
        db.execute_batch(
            "UPDATE hosts SET cpu_usage_valid=1; UPDATE hosts SET cpu_cores=8,free_ram_mb=7800,cpu_usage_pct=8 WHERE id='b';
        UPDATE hosts SET cpu_cores=8,cpu_usage_pct=93,free_ram_mb=3000 WHERE id='c';
        UPDATE vms SET host_id='c',ha_protected=0",
        )
        .unwrap();
        policy::init(&db).unwrap();
        let mut p = policy::read(&db, "vm").unwrap().unwrap().policy;
        p.mode = mode;
        p.save(&db, "vm").unwrap();
    }
    state
}

fn evaluate(state: &ClusterState, sql: &str, expected: usize) -> policy::View {
    state.db.lock().unwrap().execute_batch(sql).unwrap();
    tick(state).unwrap();
    let db = state.db.lock().unwrap();
    let v = policy::read(&db, "vm").unwrap().unwrap();
    let count: usize = db
        .query_row(
            "SELECT count(*) FROM drs_recommendations WHERE status='pending'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, expected, "{sql} {:?}", v.last_blocker);
    assert!(db
        .query_row(
            "SELECT host_id='c' AND NOT EXISTS(SELECT 1 FROM tasks WHERE task_type='vm.migrate')
        AND NOT EXISTS(SELECT 1 FROM migrations WHERE reason='drs') FROM vms WHERE id='vm'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    v
}

#[test]
fn automatic_never_uses_cold_or_changes_placement() {
    let s = fixture(Mode::Automatic);
    for _ in 0..2 {
        let v = evaluate(&s, "", 0);
        assert!(v.last_reason.unwrap().contains("c -> b"));
        assert_eq!(v.last_blocker.as_deref(), Some(policy::LIVE_BLOCK));
        chrono::DateTime::parse_from_rfc3339(&v.last_evaluated_at.unwrap()).unwrap();
    }
    let db = s.db.lock().unwrap();
    assert!(db
        .query_row(
            "SELECT state='running' AND NOT EXISTS(SELECT 1 FROM migrations)
        AND NOT EXISTS(SELECT 1 FROM tasks) FROM vms",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
}

#[test]
fn manual_cpu_ram_cluster_and_allowed_hosts() {
    for (sql,reason) in [
        ("","VM thresholds"),
        ("UPDATE hosts SET cpu_usage_pct=20,free_ram_mb=500 WHERE id='c'","VM thresholds"),
        ("UPDATE hosts SET cpu_usage_pct=70 WHERE id='c';INSERT INTO drs_rules(cluster_id,name,threshold,priority) VALUES('c','peak',65,'high')","peak"),
        ("UPDATE hosts SET cpu_usage_pct=30 WHERE id='c';UPDATE drs_vm_policy SET policy=json_set(policy,'$.allowed_host_ids',json_array('b'))","host policy"),
    ]{
        let s=fixture(Mode::Manual);
        assert!(evaluate(&s,sql,1).last_reason.unwrap().contains(reason));
        assert!(evaluate(&s,"",1).last_blocker.unwrap().contains("Cooldown"));
    }
}

#[test]
fn admission_vetoes() {
    for (sql,why) in [
        ("UPDATE clusters SET drs_enabled=0","disabled"),
        ("UPDATE vms SET state='stopped'","running"),
        ("UPDATE vms SET ha_protected=1","HA"),
        ("INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror')","HA"),
        ("UPDATE hosts SET maintenance_mode=1 WHERE id='b'","target"),
        ("UPDATE hosts SET last_heartbeat=datetime('now','-31 seconds') WHERE id='c'","Source"),
        ("UPDATE hosts SET last_heartbeat=datetime('now','+1 hour') WHERE id='b'","target"),
        ("UPDATE hosts SET cpu_usage_valid=0 WHERE id='c'","Source"),
        ("UPDATE hosts SET cpu_usage_valid=0 WHERE id='b'","target"),
        ("UPDATE hosts SET cpu_usage_pct=74 WHERE id='b'","headroom"),
        ("UPDATE hosts SET free_ram_mb=100 WHERE id='b'","target"),
        ("UPDATE drs_vm_policy SET policy=json_set(policy,'$.allowed_host_ids',json_array('c'))","target"),
        ("UPDATE vms SET config_json=json_set(config_json,'$.vgpu',1)","vGPU"),
        ("UPDATE vms SET config_json=json_set(config_json,'$.disk_images[0]','/local/a')","CoreSAN"),
        ("UPDATE datastore_hosts SET mounted=0 WHERE host_id='b'","CoreSAN"),
        ("UPDATE vms SET drs_excluded=1","excluded"),
        ("INSERT INTO resource_groups(id,name,drs_excluded) VALUES(99,'group',1); UPDATE vms SET resource_group_id=99","excluded"),
        ("INSERT INTO resource_groups(id,name) VALUES(99,'group'); UPDATE vms SET resource_group_id=99; INSERT INTO drs_exclusions(cluster_id,exclusion_type,target_id) VALUES('c','resource_group','99')","excluded"),
        ("INSERT INTO drs_exclusions(cluster_id,exclusion_type,target_id) VALUES('c','vm','vm')","excluded"),
        ("INSERT INTO tasks(id,task_type,target_type,target_id) VALUES('x','vm.start','vm','vm')","operation"),
        ("INSERT INTO migrations(vm_id,vm_name,source_host_id,target_host_id,status) VALUES('vm','guest','c','b','needs_review')","operation"),
        ("INSERT INTO migrations(vm_id,vm_name,source_host_id,target_host_id,status,completed_at) VALUES('vm','guest','b','c','completed',datetime('now','-20 minutes'))","reverse"),
    ]{
        let s=fixture(Mode::Automatic);
        let b=evaluate(&s,sql,0).last_blocker.unwrap();
        assert!(b.contains(why),"{sql}: {b}");
    }
    let s = fixture(Mode::Manual);
    let _guard = crate::operations::VmOperation::acquire(&s, "vm").unwrap();
    assert!(evaluate(&s, "", 0)
        .last_blocker
        .unwrap()
        .contains("operation"));
    assert!(evaluate(&fixture(Mode::Excluded), "", 0)
        .last_blocker
        .unwrap()
        .contains("excluded"));
}

#[test]
fn cluster_actions_and_cooldown_survive_reopen() {
    let state = fixture(Mode::Automatic);
    let result=evaluate(&state,"INSERT INTO drs_rules(cluster_id,name,threshold,action,cooldown_secs,priority)
        VALUES('c','manual review',75,'recommend',3600,'high'),('c','automatic',85,'auto_migrate',120,'low')",1);
    assert!(result.last_blocker.unwrap().contains("manual approval"));
    let file = std::env::temp_dir().join(format!("drs-{}.sqlite", uuid::Uuid::new_v4()));
    state
        .db
        .lock()
        .unwrap()
        .execute("VACUUM INTO ?1", [file.to_str().unwrap()])
        .unwrap();
    let db = Connection::open(&file).unwrap();
    let view = policy::read(&db, "vm").unwrap().unwrap();
    assert_eq!(view.policy.mode, Mode::Automatic);
    assert_eq!(view.last_reason, result.last_reason);
    assert_eq!(
        db.query_row("SELECT priority FROM drs_recommendations", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "high"
    );
    // Run the next tick on a fresh connection, beyond VM cooldown but inside rule cooldown.
    *state.db.lock().unwrap() = db;
    assert!(evaluate(
        &state,
        "UPDATE drs_vm_policy SET last_recommendation=unixepoch()-1200",
        1
    )
    .last_blocker
    .unwrap()
    .contains("Cooldown"));
    drop(state);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn count_rule_and_target_selection() {
    let s = fixture(Mode::Manual);
    let v=evaluate(&s,"UPDATE hosts SET cpu_usage_pct=40 WHERE id='c';
        INSERT INTO vms(id,name,cluster_id,host_id,state,config_json) VALUES('second','second','c','c','running','{}');
        INSERT INTO drs_rules(cluster_id,name,metric,threshold) VALUES('c','balance','vm_count_imbalance',2)",1);
    assert!(v.last_reason.unwrap().contains("balance"));
}

#[test]
fn no_recommendation_for_low_load_or_unknown_telemetry() {
    let s = fixture(Mode::Manual);
    assert!(
        evaluate(&s, "UPDATE hosts SET cpu_usage_pct=50 WHERE id='c'", 0)
            .last_blocker
            .unwrap()
            .contains("Below")
    );
    s.nodes.remove("b");
    assert!(
        evaluate(&s, "UPDATE hosts SET cpu_usage_pct=99 WHERE id='c'", 0)
            .last_blocker
            .unwrap()
            .contains("target")
    );
}

#[test]
fn two_candidates_one_target_across_intervals() {
    let state = fixture(Mode::Manual);
    let first = evaluate(
        &state,
        r#"INSERT INTO vms(id,name,cluster_id,host_id,state,config_json,ha_protected)
        VALUES('larger','second','c','c','running','{"ram_mb":2048,"cpu_cores":1,"disk_images":["/vmm/san/demo/other"]}',0)"#,
        1,
    );
    assert!(first.last_reason.unwrap().contains("c -> b"));
    let step = |sql: &str, expected: &str| {
        let v = evaluate(&state, sql, 1);
        assert!(v.last_blocker.unwrap().contains(expected));
        let db = state.db.lock().unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM drs_recommendations", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            1
        );
    };
    step("UPDATE hosts SET cpu_usage_pct=42 WHERE id='c'", "Below");
    step(
        "UPDATE hosts SET cpu_usage_pct=97,last_heartbeat=NULL WHERE id='c'",
        "Source",
    );
    step(
        "UPDATE hosts SET last_heartbeat=datetime('now','-90 seconds') WHERE id='c'",
        "Source",
    );
    step(
        "UPDATE hosts SET last_heartbeat=datetime('now') WHERE id='c';
          UPDATE drs_vm_policy SET last_recommendation=unixepoch()-300 WHERE vm_id='vm'",
        "Cooldown",
    );
    assert!(policy::read(&state.db.lock().unwrap(), "larger")
        .unwrap()
        .unwrap()
        .last_blocker
        .unwrap()
        .contains("reserved"));
    // Historical fixture only. No migration or host update by the engine.
    step(
        "INSERT INTO migrations(vm_id,vm_name,source_host_id,target_host_id,status,completed_at)
          VALUES('vm','guest','b','c','completed',datetime('now','-10 minutes'));
          UPDATE drs_vm_policy SET last_recommendation=unixepoch()-600 WHERE vm_id='vm'",
        "reverse",
    );
}

#[test]
fn reservation_rechecks_after_policy_commit_and_reopen() {
    for change in ["exclude", "retarget", "group", "flag"] {
        let state = fixture(Mode::Manual);
        evaluate(&state, "", 1);
        let path = std::env::temp_dir().join(format!("drs-{}.sqlite", uuid::Uuid::new_v4()));
        state
            .db
            .lock()
            .unwrap()
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        *state.db.lock().unwrap() = Connection::open(&path).unwrap();
        let _guard = crate::operations::VmOperation::acquire(&state, "vm").unwrap();
        let check = |db: &Connection| DrsService::check_reservation(db, 1, "vm", "c", "b");
        {
            let mut db = state.db.lock().unwrap();
            assert!(check(&db).is_err());
            let tx = db.transaction().unwrap();
            check(&tx).unwrap();
            assert!(DrsService::check_reservation(&tx, 1, "vm", "c", "a").is_err());
            tx.commit().unwrap();
        }
        // Independent writer while the VM guard remains held across observation.
        {
            let mut db = Connection::open(&path).unwrap();
            let tx = db.transaction().unwrap();
            let mut p = policy::read(&tx, "vm").unwrap().unwrap().policy;
            match change{
                "group"=>tx.execute_batch("INSERT INTO resource_groups(id,name,drs_excluded) VALUES(88,'excluded',1);UPDATE vms SET resource_group_id=88").unwrap(),
                "flag"=>tx.execute_batch("UPDATE vms SET drs_excluded=1").unwrap(),
                _=>{
                    if change=="exclude"{p.mode=Mode::Excluded}else{p.allowed_host_ids=vec!["a".into()]}
                    p.save(&tx,"vm").unwrap();
                }
            }
            tx.commit().unwrap();
        }
        for reopen in [false, true] {
            let mut db = state.db.lock().unwrap();
            if reopen {
                *db = Connection::open(&path).unwrap()
            }
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            assert!(check(&tx).is_err());
            if matches!(change, "exclude" | "retarget") {
                assert_eq!(
                    tx.query_row(
                        "SELECT status FROM drs_recommendations WHERE id=1",
                        [],
                        |r| r.get::<_, String>(0)
                    )
                    .unwrap(),
                    "expired"
                );
                // Even an erroneously restored pending flag must not bypass policy.
                tx.execute("UPDATE drs_recommendations SET status='pending'", [])
                    .unwrap();
                let denial = check(&tx).unwrap_err();
                assert_eq!(
                    denial,
                    if change == "exclude" {
                        "VM or resource group excluded"
                    } else {
                        "DRS policy excludes this placement"
                    }
                );
            }
            assert!(tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM tasks) AND NOT EXISTS(SELECT 1 FROM migrations)",[],|r|r.get::<_,bool>(0)).unwrap());
            tx.rollback().unwrap();
        }
        drop(state);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn immediate_recheck_serializes_policy_writers_until_rollback() {
    let state = fixture(Mode::Manual);
    evaluate(&state, "", 1);
    let path = std::env::temp_dir().join(format!("drs-{}.sqlite", uuid::Uuid::new_v4()));
    state
        .db
        .lock()
        .unwrap()
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    *state.db.lock().unwrap() = Connection::open(&path).unwrap();
    let _guard = crate::operations::VmOperation::acquire(&state, "vm").unwrap();
    assert!(crate::operations::VmOperation::acquire(&state, "vm").is_err());
    let writer = Connection::open(&path).unwrap();
    writer.busy_timeout(std::time::Duration::ZERO).unwrap();
    let change = || writer.execute("UPDATE vms SET drs_excluded=1 WHERE id='vm'", []);
    {
        let mut db = state.db.lock().unwrap();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        DrsService::check_reservation(&tx, 1, "vm", "c", "b").unwrap();
        assert_eq!(
            change().unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert_eq!(
            tx.execute(
                "UPDATE drs_recommendations SET status='applying' WHERE id=1 AND status='pending'",
                []
            )
            .unwrap(),
            1
        );
        tx.rollback().unwrap();
        assert_eq!(change().unwrap(), 1);
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(
            DrsService::check_reservation(&tx, 1, "vm", "c", "b").unwrap_err(),
            "VM or resource group excluded"
        );
        assert_eq!(
            tx.query_row(
                "SELECT status FROM drs_recommendations WHERE id=1",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "pending"
        );
        tx.rollback().unwrap();
    }
    drop(writer);
    drop(state);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn stored_cluster_rule_rejects_unknown_or_removed_targets() {
    for change in [
        "UPDATE drs_vm_policy SET policy=json_set(policy,'$.allowed_host_ids',json_array('b','unknown'))",
        "DELETE FROM hosts WHERE id='a'",
        "UPDATE hosts SET cluster_id='d' WHERE id='b'",
    ] {
        let state=fixture(Mode::Manual);
        {
            let db=state.db.lock().unwrap();
            let mut p=policy::read(&db,"vm").unwrap().unwrap().policy;
            p.allowed_host_ids=vec!["a".into(),"b".into(),"c".into()];
            assert!(p.valid(&db,"vm").unwrap());
            p.save(&db,"vm").unwrap();
        }
        let v=evaluate(&state,"UPDATE hosts SET cpu_usage_pct=60 WHERE id='c';
            INSERT INTO drs_rules(cluster_id,name,metric,threshold,action)
            VALUES('c','persisted cluster trigger','cpu_usage',55,'recommend')",1);
        assert!(v.last_reason.unwrap().contains("persisted cluster trigger"));
        {
            let mut db=state.db.lock().unwrap();
            assert_eq!(DrsService::list_pending(&db).unwrap().len(),1);
            let tx=db.transaction().unwrap();
            DrsService::check_reservation(&tx,1,"vm","c","b").unwrap();
            tx.commit().unwrap();
            db.execute_batch(change).unwrap();
            let tx=db.transaction().unwrap();
            assert!(DrsService::check_reservation(&tx,1,"vm","c","b").is_err());
            tx.commit().unwrap();
        }
        let v=evaluate(&state,"UPDATE drs_vm_policy SET last_recommendation=NULL",1);
        assert!(v.last_blocker.unwrap().contains("removed target"));
        let db=state.db.lock().unwrap();
        assert_eq!(db.query_row("SELECT count(*) FROM drs_recommendations",[],|r|r.get::<_,usize>(0)).unwrap(),1);
        assert!(DrsService::list_pending(&db).unwrap().is_empty(),"{change}");
    }
}

#[tokio::test]
async fn maintenance_after_recommendation_never_retargets_or_revives_pending() {
    use axum::extract::{Path, State};
    use std::sync::Arc;
    let state = Arc::new(fixture(Mode::Manual));
    state.nodes.get_mut("a").unwrap().status = NodeStatus::Online;
    state.nodes.get_mut("a").unwrap().missed_heartbeats = 0;
    evaluate(
        &state,
        "UPDATE hosts SET status='online',connection_state='connected',
       last_heartbeat=datetime('now'),cpu_cores=8,cpu_usage_pct=97 WHERE id='a'",
        1,
    );
    let list = || DrsService::list_pending(&state.db.lock().unwrap()).unwrap();
    let before = list();
    assert_eq!(before[0].target_host_id, "b");
    let id = before[0].id;
    for maintenance in [true, false] {
        HostService::set_maintenance(&state.db.lock().unwrap(), "b", maintenance).unwrap();
        assert!(list().is_empty(), "maintenance={maintenance}");
        let admin = crate::auth::middleware::AuthUser {
            id: 1,
            username: "admin".into(),
            role: "admin".into(),
        };
        let result = crate::api::drs::apply(State(state.clone()), admin, Path(id)).await;
        assert_eq!(axum::response::IntoResponse::into_response(result).status(), axum::http::StatusCode::CONFLICT);
        let mut db = state.db.lock().unwrap();
        let tx = db.transaction().unwrap();
        assert!(DrsService::check_reservation(&tx, id, "vm", "c", "b").is_err());
        assert!(tx
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM tasks) AND NOT EXISTS(SELECT 1 FROM migrations)
            AND NOT EXISTS(SELECT 1 FROM drs_recommendations WHERE target_host_id='a')",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap());
        tx.commit().unwrap();
        drop(db);
        if maintenance {
            evaluate(
                &state,
                "UPDATE drs_vm_policy SET last_recommendation=NULL",
                0,
            );
        }
    }
    evaluate(&state, "UPDATE hosts SET cpu_usage_valid=0 WHERE id='b'", 0);
    evaluate(&state, "UPDATE hosts SET cpu_usage_valid=1 WHERE id='b'", 1);
    let next = list();
    assert_eq!(next[0].target_host_id, "b");
    assert_ne!(next[0].id, id);
}

#[test]
fn restarted_agent_never_mixes_prior_cpu_with_new_ram() {
    let heartbeat = |s: &ClusterState, id: &str, uptime: u64, cpu: f32, valid: bool, free: i64| {
        let status: vmm_core::cluster::HostStatus = serde_json::from_value(serde_json::json!({
            "node_id":id,"hostname":id,"version":"test","uptime_secs":uptime,
            "hardware":{"cpu_model":"test","cpu_cores":8,"cpu_threads":8,
                        "total_ram_mb":8000,"hw_virtualization":true},
            "free_ram_mb":free,"cpu_usage_pct":cpu,"cpu_usage_valid":valid,"vms":[],"datastores":[]
        }))
        .unwrap();
        HostService::update_heartbeat(&s.db.lock().unwrap(), id, &status).unwrap();
    };
    let s = fixture(Mode::Manual);
    heartbeat(&s, "c", 600, 99., true, 7800);
    heartbeat(&s, "c", 1, 99., false, 7800);
    evaluate(
        &s,
        "INSERT INTO drs_rules(cluster_id,name,metric,threshold) VALUES
        ('c','cpu-peak','cpu_usage',50),('c','ram-peak','ram_usage',70)",
        0,
    );
    heartbeat(&s, "c", 2, 99., false, 2000);
    heartbeat(&s, "b", 1, 0., false, 7800);
    evaluate(&s, "", 0);
    heartbeat(&s, "b", 2, 5., true, 7800);
    let reason = evaluate(&s, "", 1).last_reason.unwrap();
    assert!(reason.contains("ram-peak") && !reason.contains("cpu-peak"));
    assert!(reason.contains("CPU unavailable") && reason.contains("RAM 75.0%"));
    heartbeat(&s, "c", 3, 65., true, 7800);
    let reason = evaluate(&s, "UPDATE drs_vm_policy SET last_recommendation=NULL", 1)
        .last_reason
        .unwrap();
    assert!(reason.contains("cpu-peak") && !reason.contains("ram-peak"));
    assert!(reason.contains("CPU 65.0%"));
}
