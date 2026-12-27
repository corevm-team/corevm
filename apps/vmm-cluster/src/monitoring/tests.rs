use super::*;
use crate::services::{alarm::AlarmService, event::EventService};
use serde_json::Value;
use std::collections::BTreeMap;

fn setup() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db
}
fn add(db: &Connection, t: i64, v: f64) {
    link_utilization(db, t, "link", t, v).unwrap()
}
fn series(db: &Connection, t: i64) -> Value {
    api::summary(db, t, true).unwrap()["series"][0].clone()
}
fn feed(db: &Connection, from: i64, to: i64, v: f64) {
    for i in from..to {
        add(db, i * 10, v)
    }
}
fn alarm(db: &Connection) -> crate::services::alarm::AlarmInfo {
    let mut alarms = AlarmService::list(db).unwrap();
    assert_eq!(alarms.len(), 1);
    alarms.pop().unwrap()
}

#[test]
fn flat_noise_outlier_and_minimum() {
    let mut p: Vec<_> = (0..11).map(|i| (10 * i, 50. + (i % 3) as f64)).collect();
    assert_eq!(analyze(&p, true, None).status, "warming");
    p.push((110, 51.));
    let a = analyze(&p, true, None);
    assert_eq!(a.status, "normal");
    assert!(a.forecast.is_none());
    p.push((120, 95.));
    assert_eq!(analyze(&p, true, None).status, "anomaly");
    p.push((130, 50.));
    assert_eq!(analyze(&p, true, None).status, "normal");
    p.push((140, 0.));
    assert_eq!(analyze(&p, true, None).status, "anomaly");
}
#[test]
fn trend_time_units_outlier_robustness_and_uncertainty() {
    let mut p: Vec<_> = (0..25).map(|i| (10 * i, 50. + i as f64)).collect();
    p[8].1 = 99.;
    let a = analyze(&p, true, None);
    assert_eq!(a.status, "forecast");
    let f = json!(a.forecast);
    assert_eq!(f["slope_per_hour"], 360.);
    assert_eq!(f["lead_s"], 260);
    for (i, p) in p.iter_mut().enumerate() {
        p.1 += (i % 4) as f64 * 0.3
    }
    let f = json!(analyze(&p, true, None).forecast);
    assert!(f["earliest_s"].as_i64().unwrap() < f["lead_s"].as_i64().unwrap());
    assert!(f["latest_s"].as_i64().unwrap() > f["lead_s"].as_i64().unwrap());
    for point in &mut p {
        point.1 = 100. - point.1
    }
    assert!(analyze(&p, true, None).forecast.is_none());
    assert!(analyze(&p, false, None).baseline.is_none());
}
#[test]
fn forecast_to_saturation_preserves_opening_cause_without_realerting() {
    let db = setup();
    for i in 0..14 {
        add(&db, i * 10, 50. + i as f64)
    }
    let opening = alarm(&db);
    assert!(opening.name.ends_with("forecast"));
    AlarmService::acknowledge(&db, opening.id).unwrap();
    let check = |t, expected: &str| {
        let s = series(&db, t);
        assert_eq!(s["alarm"]["id"], opening.id);
        assert_eq!(s["alarm"]["reason"], opening.name);
        assert_eq!(s["alarm"]["current_condition"], expected);
        assert_eq!(s["alarm"]["acknowledged"], true);
        assert_eq!(s["alarm"]["triggered"], true);
        assert_eq!(TaskService::list(&db, 10).unwrap().len(), 1);
        assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 1);
    };
    check(130, "forecast");
    add(&db, 140, 95.);
    check(140, "anomaly");
    feed(&db, 15, 56, 100.);
    check(550, "saturation");
    assert!(series(&db, 550)["forecast"].is_null());
    check(590, "stale");
    feed(&db, 60, 71, 55.);
    check(700, "warming");
    feed(&db, 71, 73, 55.);
    check(720, "recovering");
    add(&db, 730, 55.);
    assert!(!alarm(&db).triggered);
    assert!(series(&db, 730)["alarm"]["current_condition"].is_null());
    assert_eq!(TaskService::list(&db, 10).unwrap().len(), 2);
    assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 2);
}

#[test]
fn forecast_warning_and_clear() {
    let db = setup();
    for i in 0..14 {
        add(&db, i * 10, 50. + i as f64)
    }
    assert!(alarm(&db).triggered);
    assert!(alarm(&db).name.ends_with("forecast"));
    feed(&db, 14, 55, 63.);
    assert!(!alarm(&db).triggered);
    assert_eq!(EventService::recent(&db, 20, None).unwrap().len(), 2);
}
#[test]
fn gap_late_duplicate_invalid_and_future_do_not_forge_points() {
    let db = setup();
    for i in 0..12 {
        add(&db, i * 10, 50. + i as f64)
    }
    for (ts, v) in [
        (100, 99.),
        (110, 40.),
        (151, 50.),
        (115, 90.),
        (150, f64::NAN),
        (149, -1.),
        (148, 101.),
    ] {
        link_utilization(&db, 150, "link", ts, v).unwrap();
    }
    let s = series(&db, 150);
    assert_eq!(s["age_s"], 40);
    assert_eq!(s["status"], "stale");
    assert!(s["forecast"].is_null());
    assert_eq!(s["samples"], 12);
    add(&db, 160, 50.);
    let s = series(&db, 160);
    assert_eq!(s["samples"], 1);
    assert_eq!(s["missing"], 4);
    assert_eq!(s["status"], "warming");
    assert!(s["forecast"].is_null());
}
#[test]
fn reboot_debounce_ack_recovery_retrigger_and_no_dispatch() {
    let file = std::env::temp_dir().join(format!("ops-{}.db", uuid::Uuid::new_v4()));
    let db = Connection::open(&file).unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch(
        "INSERT INTO notification_channels(name,channel_type) VALUES('local','log');
 INSERT INTO notification_rules(name,channel_id) VALUES('all',1);",
    )
    .unwrap();
    feed(&db, 0, 20, 40.);
    add(&db, 200, 90.);
    add(&db, 210, 40.);
    feed(&db, 22, 24, 90.);
    assert!(AlarmService::list(&db).unwrap().is_empty());
    drop(db);
    let db = Connection::open(&file).unwrap();
    crate::db::init(&db).unwrap();
    add(&db, 240, 90.);
    let id = alarm(&db).id;
    AlarmService::acknowledge(&db, id).unwrap();
    drop(db);
    let db = Connection::open(&file).unwrap();
    crate::db::init(&db).unwrap();
    feed(&db, 25, 72, 90.);
    assert!(alarm(&db).acknowledged && alarm(&db).triggered);
    feed(&db, 72, 74, 40.);
    assert!(alarm(&db).triggered);
    feed(&db, 74, 116, 40.);
    assert!(!alarm(&db).triggered);
    feed(&db, 116, 119, 90.);
    assert_eq!(alarm(&db).id, id);
    assert!(alarm(&db).triggered && !alarm(&db).acknowledged);
    assert_eq!(EventService::recent(&db, 20, None).unwrap().len(), 3);
    let tasks = TaskService::list(&db, 20).unwrap();
    assert_eq!(tasks.len(), 3);
    assert!(tasks.iter().all(|t| t.status == "completed"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM notification_log", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(db);
    std::fs::remove_file(file).unwrap();
}
#[test]
fn failed_task_rolls_back_transition_and_sample() {
    let db = setup();
    feed(&db, 0, 20, 40.);
    feed(&db, 20, 22, 90.);
    db.execute_batch("DROP TABLE tasks").unwrap();
    assert!(link_utilization(&db, 220, "link", 220, 90.).is_err());
    assert_eq!(series(&db, 220)["last_ts"], 210);
    assert!(AlarmService::list(&db).unwrap().is_empty());
    assert!(EventService::recent(&db, 20, None).unwrap().is_empty());
}
#[test]
fn bounded_raw_aggregates_and_ranges() {
    let db = setup();
    for i in 0..726 {
        add(&db, i * 10, (i % 6) as f64)
    }
    let read = |id, bucket_s, limit| {
        api::read(
            &db,
            api::History {
                id,
                bucket_s: Some(bucket_s),
                limit: Some(limit),
            },
            true,
        )
    };
    let points = read(1, 0, 720).ok().unwrap().0;
    assert_eq!(points["points"].as_array().unwrap().len(), 720);
    assert_eq!(points["points"][0]["ts"], 60);
    let p = read(1, 60, 2).ok().unwrap().0;
    assert_eq!(
        p["points"][1],
        json!({"ts":7200,"count":6,"min":0.0,"max":5.0,"avg":2.5})
    );
    for (id, b, l, code) in [
        (2, 0, 20, 404),
        (1, 30, 1, 400),
        (1, 300, 721, 400),
        (1, 3600, 0, 400),
    ] {
        assert_eq!(read(id, b, l).err().unwrap().0.as_u16(), code)
    }
}

fn report(host: &str, total: u64, free: u64) -> vmm_core::cluster::HostStatus {
    serde_json::from_value(json!({
 "node_id":host,"hostname":host,"version":"test","uptime_secs":100,
 "hardware":{"cpu_model":"","cpu_cores":1,"cpu_threads":1,"total_ram_mb":total,"hw_virtualization":false},
 "free_ram_mb":free,"cpu_usage_pct":0,"datastores":[],
 "vms":[{"id":"vm","state":"running","cpu_usage_pct":0,"ram_used_mb":256,"uptime_secs":42}],
 "san":{"node_id":"san","running":true,"address":"","volumes":[{"volume_name":"store",
 "volume_id":"11111111-2222-4333-8444-555555555555","total_bytes":1000,"free_bytes":300,"status":"online"}]}
 })).unwrap()
}
fn inventory() -> Connection {
    let db = setup();
    db.execute_batch("INSERT INTO clusters(id,name) VALUES('c','test');
 INSERT INTO hosts(id,hostname,address,cluster_id,agent_token) VALUES ('a','a','a','c',''),('b','b','b','c','');
 INSERT INTO vms(id,name,cluster_id,host_id,config_json) VALUES('vm','vm','c','a','{}');
 INSERT INTO datastores(id,name,store_type,mount_source,mount_path,cluster_id) VALUES('s','store','coresan','coresan://11111111-2222-4333-8444-555555555555','/vmm/san/store','c');
 INSERT INTO datastore_hosts(datastore_id,host_id,san_node_id) VALUES('s','a','san');").unwrap();
    db
}
fn metric(db: &Connection, t: i64, target: &str, name: &str) -> Value {
    api::summary(db, t, true).unwrap()["series"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["target_id"] == target && s["metric"] == name)
        .unwrap()
        .clone()
}
#[test]
fn complete_cluster_weighting_missing_owner_and_partial_poll() {
    let db = inventory();
    let mut reports = BTreeMap::new();
    cycle(&db, 90, &reports).unwrap();
    assert_eq!(metric(&db, 90, "vm", "running")["status"], "missing");
    reports.insert("b".into(), (100, report("b", 300, 75)));
    cycle(&db, 100, &reports).unwrap();
    assert_eq!(metric(&db, 100, "c", "ram_used_pct")["status"], "missing");
    assert!(metric(&db, 100, "vm", "uptime_s")["value"].is_null());
    reports.insert("a".into(), (110, report("a", 100, 25)));
    reports.get_mut("b").unwrap().1.free_ram_mb = 175;
    reports.get_mut("b").unwrap().0 = 112;
    cycle(&db, 112, &reports).unwrap();
    assert_eq!(metric(&db, 112, "c", "ram_used_pct")["value"], 50.);
    assert_eq!(metric(&db, 112, "a", "ram_used_pct")["value"], 75.);
    assert_eq!(metric(&db, 112, "vm", "uptime_s")["value"], 42.);
    assert_eq!(metric(&db, 112, "vm", "running")["value"], 1.);
    assert_eq!(
        api::summary(&db, 112, true).unwrap()["series"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    reports.insert("a".into(), (150, report("other", 100, 0)));
    cycle(&db, 150, &reports).unwrap();
    assert_eq!(metric(&db, 150, "c", "ram_used_pct")["status"], "stale");
    assert_eq!(metric(&db, 150, "a", "ram_used_pct")["last_ts"], 110);
}
#[test]
fn coresan_requires_identity_and_every_bound_member() {
    let db = inventory();
    let mut reports = BTreeMap::from([("a".into(), (100, report("a", 100, 10)))]);
    cycle(&db, 100, &reports).unwrap();
    assert_eq!(metric(&db, 100, "s", "used_pct")["value"], 70.);
    db.execute(
        "INSERT INTO datastore_hosts(datastore_id,host_id,san_node_id) VALUES('s','b','other')",
        [],
    )
    .unwrap();
    cycle(&db, 110, &reports).unwrap();
    reports.insert("b".into(), (120, report("b", 100, 50)));
    reports.get_mut("a").unwrap().0 = 120;
    cycle(&db, 120, &reports).unwrap();
    assert_eq!(metric(&db, 120, "s", "used_pct")["samples"], 1);
    let san = reports.get_mut("b").unwrap().1.san.as_mut().unwrap();
    san.node_id = "other".into();
    san.volumes[0].free_bytes = 100;
    cycle(&db, 120, &reports).unwrap();
    assert_eq!(metric(&db, 120, "s", "used_pct")["value"], 90.);
    reports
        .get_mut("b")
        .unwrap()
        .1
        .san
        .as_mut()
        .unwrap()
        .volumes[0]
        .volume_id = "foreign".into();
    for (t, _) in reports.values_mut() {
        *t = 130
    }
    cycle(&db, 130, &reports).unwrap();
    assert_eq!(metric(&db, 130, "s", "used_pct")["last_ts"], 120);
}
#[test]
fn gpu_runtime_only_and_admin_visibility() {
    use vmm_core::gpu::*;
    let db = setup();
    let bdf = "0000:01:00.0";
    let mut a = Allocation {
        bdf: bdf.into(),
        revision: 1,
        policy: Policy::Vdrs {
            vm_ids: vec!["v".into()],
        },
        vms: vec![],
        runtime: Runtime::Pending { sessions: [] },
    };
    gpu(&db, 100, "a", bdf, &a).unwrap();
    assert_eq!(api::summary(&db, 100, true).unwrap()["series"], json!([]));
    a.runtime = Runtime::Active {
        sessions: vec![Session {
            vm_id: "v".into(),
            time_percent: 0,
            vram_bytes: 64,
            used_bytes: 0,
        }],
    };
    gpu(&db, 110, "a", bdf, &a).unwrap();
    assert_eq!(series(&db, 110)["value"], 1.);
    assert_eq!(api::summary(&db, 110, false).unwrap()["series"], json!([]));
    assert_eq!(
        api::read(
            &db,
            api::History {
                id: 1,
                bucket_s: None,
                limit: None
            },
            false
        )
        .err()
        .unwrap()
        .0
        .as_u16(),
        404
    );
}
#[tokio::test]
async fn router_contract_and_operator_ack() {
    use axum::{body::Body, http::Request};
    use std::sync::Arc;
    use tower::ServiceExt;
    let db = setup();
    // Keep the entire fixture in one completed UTC hour, across a
    // five-minute boundary. A status-only assertion misses empty histories.
    let start = chrono::Utc::now().timestamp().div_euclid(3600) * 3600 - 3600;
    for i in 0..23 {
        add(&db, start + 100 + i * 10, if i < 20 { 40. } else { 90. });
    }
    let state = Arc::new(crate::state::ClusterState {
        active_vms: Default::default(),
        nodes: Default::default(),
        db: std::sync::Mutex::new(db),
        config: Default::default(),
        jwt_secret: "operations-route-test".into(),
        started_at: std::time::Instant::now(),
        discovery: Arc::new(crate::engine::discovery::DiscoveryStore::new()),
        san_health: Default::default(),
    });
    let app = crate::api::router().with_state(state.clone());
    for (role, path, code) in [
        ("", "/api/operations", 401),
        ("viewer", "/api/operations", 200),
        ("viewer", "/api/operations/history?id=1", 200),
        (
            "viewer",
            "/api/operations/history?id=1&bucket_s=300&limit=144",
            200,
        ),
        (
            "viewer",
            "/api/operations/history?id=1&bucket_s=3600&limit=24",
            200,
        ),
        (
            "viewer",
            "/api/operations/history?id=1&bucket_s=3600&limit=168",
            200,
        ),
        (
            "viewer",
            "/api/operations/history?id=1&bucket_s=3600&limit=720",
            200,
        ),
        ("viewer", "/api/operations/history?id=0", 400),
        ("viewer", "/api/operations/history?id=2", 404),
        ("viewer", "/api/alarms/1/acknowledge", 403),
        ("operator", "/api/alarms/1/acknowledge", 200),
    ] {
        let mut req = if path.contains("acknowledge") {
            Request::post(path)
        } else {
            Request::get(path)
        };
        if !role.is_empty() {
            let token =
                crate::auth::jwt::create_access_token(1, role, role, &state.jwt_secret, 1).unwrap();
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), code, "{path} {role}");
        if code == 200 && path.contains("bucket_s=") {
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let points = body["points"].as_array().unwrap();
            assert_eq!(body["id"], 1);
            if path.contains("bucket_s=300") {
                assert_eq!(body["bucket_s"], 300);
                assert_eq!(points.len(), 2);
                assert_eq!(points[0]["ts"], start);
                assert_eq!(points[0]["count"], 20);
                assert_eq!(points[1]["ts"], start + 300);
                assert_eq!(points[1]["count"], 3);
            } else {
                assert_eq!(body["bucket_s"], 3600);
                assert_eq!(points.len(), 1);
                assert_eq!(points[0]["ts"], start);
                assert_eq!(points[0]["count"], 23);
                assert_eq!(points[0]["min"], 40.);
                assert_eq!(points[0]["max"], 90.);
                assert!((points[0]["avg"].as_f64().unwrap() - 1070. / 23.).abs() < 1e-10);
            }
        }
    }
    assert!(alarm(&state.db.lock().unwrap()).acknowledged);
}

#[test]
fn no_confirmation_through_missing_intervals_or_stale_recovery() {
    let db = setup();
    feed(&db, 0, 20, 45.);
    feed(&db, 20, 22, 82.);
    add(&db, 230, 82.);
    assert!(AlarmService::list(&db).unwrap().is_empty());
    feed(&db, 24, 26, 82.);
    assert!(alarm(&db).triggered);
    feed(&db, 26, 28, 45.);
    assert_eq!(series(&db, 320)["status"], "stale");
    assert!(alarm(&db).triggered);
    feed(&db, 32, 49, 82.);
    assert!(alarm(&db).triggered);
    feed(&db, 49, 52, 45.);
    assert!(!alarm(&db).triggered);
}
#[test]
fn expired_series_removed_without_losing_active_incident() {
    let db = setup();
    crate::db::configure_connection(&db).unwrap();
    feed(&db, 0, 20, 45.);
    feed(&db, 20, 23, 82.);
    link_utilization(&db, 220, "retired", 220, 40.).unwrap();
    cycle(&db, 90000, &BTreeMap::new()).unwrap();
    assert_eq!(
        api::summary(&db, 90000, true).unwrap()["series"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    cycle(&db, 30 * 86400, &BTreeMap::new()).unwrap();
    let s = api::summary(&db, 30 * 86400, true).unwrap();
    assert_eq!(s["series"].as_array().unwrap().len(), 1);
    assert_eq!(s["series"][0]["alarm"]["triggered"], true);
    assert_eq!(
        db.query_row("SELECT count(*) FROM ops_points", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        23
    );
}
#[test]
fn short_bursts_sparse_noise_and_distant_horizons() {
    let mut p: Vec<_> = (0..20).map(|i| (i, 40. + i as f64)).collect();
    assert!(analyze(&p, true, None).forecast.is_none());
    for (i, point) in p.iter_mut().enumerate() {
        *point = (i as i64 * 10, 50. + i as f64 / 10000.)
    }
    assert!(analyze(&p, true, None).forecast.is_none());
    for (i, point) in p.iter_mut().enumerate() {
        point.1 = 40. + i as f64 / 10.
    }
    let a = analyze(&p, true, None);
    assert!(a.forecast.unwrap().lead_s > 3600);
    assert_eq!(a.status, "normal");
    for (i, point) in p.iter_mut().enumerate() {
        point.1 = 40. + (i % 2) as f64
    }
    assert!(analyze(&p, true, None).forecast.is_none());
}

#[test]
fn interrupted_forecast_reopens_without_false_clear_or_old_eta() {
    struct File(std::path::PathBuf);
    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let file = File(std::env::temp_dir().join(format!("ops-loss-{}.db", uuid::Uuid::new_v4())));
    let reopen = || {
        let db = Connection::open(&file.0).unwrap();
        crate::db::configure_connection(&db).unwrap();
        crate::db::init(&db).unwrap();
        db
    };
    let db = reopen();
    for i in 0..14 {
        add(&db, 10 * i, 50. + i as f64)
    }
    let key = alarm(&db).id;
    AlarmService::acknowledge(&db, key).unwrap();
    assert_eq!(series(&db, 130)["forecast"]["lead_s"], 370);
    drop(db);

    let db = reopen();
    for t in [161, 170, 200, 400] {
        let s = series(&db, t);
        assert_eq!(s["status"], "stale");
        assert_eq!(s["last_ts"], 130);
        assert_eq!(s["age_s"], t - 130);
        assert!(s["forecast"].is_null());
        assert_eq!(s["alarm"]["triggered"], true);
        assert_eq!(s["alarm"]["acknowledged"], true);
    }
    link_utilization(&db, 161, "link", 140, 64.).unwrap();
    assert_eq!(series(&db, 161)["last_ts"], 130);
    // A buffered sample must not revive the pre-outage forecast.
    link_utilization(&db, 400, "link", 370, 65.).unwrap();
    assert_eq!(series(&db, 400)["last_ts"], 130);
    feed(&db, 41, 52, 55.);
    assert_eq!(series(&db, 510)["samples"], 11);
    assert_eq!(series(&db, 510)["status"], "warming");
    assert!(series(&db, 510)["forecast"].is_null());
    feed(&db, 52, 54, 55.);
    assert!(alarm(&db).triggered);
    drop(db);

    let db = reopen();
    assert_eq!(alarm(&db).id, key);
    assert!(alarm(&db).acknowledged);
    assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 1);
    add(&db, 540, 55.);
    assert!(!alarm(&db).triggered);
    assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 2);
    assert_eq!(TaskService::list(&db, 10).unwrap().len(), 2);
}

#[test]
fn two_missed_ticks_suspend_eta_and_break_regression_at_exact_age_limit() {
    let db = setup();
    for i in 0..14 {
        add(&db, 10 * i, 50. + i as f64)
    }
    for t in [155, 159, 160] {
        let s = series(&db, t);
        assert!(s["forecast"].is_null(), "obsolete forecast at {t}");
        assert_eq!(s["status"], "missing");
        assert_eq!(s["missing"], 2);
        assert_eq!(s["alarm"]["triggered"], true);
    }
    add(&db, 160, 66.);
    let s = series(&db, 160);
    assert_eq!(s["samples"], 1);
    assert_eq!(s["status"], "warming");
    assert!(s["forecast"].is_null());
    for i in 1..12 {
        add(&db, 160 + i * 10, 66. + i as f64)
    }
    let s = series(&db, 270);
    assert_eq!(s["forecast"]["lead_s"], 230);
    assert_eq!(s["samples"], 12);
    assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 1);
}

#[test]
fn growing_inventory_bounds_each_scope_and_preserves_partial_utc_buckets() {
    let db = setup();
    let tx = db.unchecked_transaction().unwrap();
    // Identical target and metric, distinct scopes. Add more targets mid-stream.
    let mut expected = BTreeMap::new();
    for i in 0..733i64 {
        let t = 10 * i + 3;
        for (scope, offset) in [("host", 0), ("vm", 1000)] {
            let value = (offset + (i * 7) % 23) as f64;
            Series::new(scope, "same", "counter", "count")
                .record(&tx, t, Some((t, value)))
                .unwrap();
            expected
                .entry(scope)
                .or_insert_with(Vec::new)
                .push((t, value));
            if i >= 605 {
                let target = format!("additional-{}", i - 605);
                Series::new(scope, &target, "counter", "count")
                    .record(&tx, t, Some((t, 9999.)))
                    .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    let info = api::summary(&db, 7323, true).unwrap();
    let rows = info["series"].as_array().unwrap();
    assert_eq!(rows.len(), 258);
    let total: i64 = db
        .query_row("SELECT count(*) FROM ops_points", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total, 2 * 720 + 256);
    for (scope, points) in expected {
        let id = rows
            .iter()
            .find(|r| r["scope"] == scope && r["target_id"] == "same")
            .unwrap()["id"]
            .as_i64()
            .unwrap();
        for bucket in [0, 60, 300, 3600] {
            let mut buckets = BTreeMap::new();
            for &(t, v) in &points[if bucket == 3600 { 0 } else { 13 }..] {
                let ts = t / bucket.max(1) * bucket.max(1);
                buckets.entry(ts).or_insert_with(Vec::new).push(v);
            }
            let reference: Vec<_> = buckets
                .into_iter()
                .map(|(ts, values)| {
                    let min = values.iter().copied().reduce(f64::min).unwrap();
                    let max = values.iter().copied().reduce(f64::max).unwrap();
                    json!({"ts":ts,"count":values.len(),"min":min,"max":max,
                    "avg":values.iter().sum::<f64>()/values.len() as f64})
                })
                .collect();
            for limit in [1, 2, 720] {
                let q = api::History {
                    id,
                    bucket_s: Some(bucket),
                    limit: Some(limit),
                };
                let actual = api::read_at(&db, q, false, 7323).ok().unwrap().0;
                let suffix = &reference[reference.len().saturating_sub(limit as usize)..];
                assert_eq!(actual["points"], json!(suffix), "{scope} {bucket} {limit}");
            }
        }
    }
}

#[test]
fn post_outage_burst_is_not_a_full_recovery_window() {
    let db = setup();
    for i in 0..14 {
        add(&db, 10 * i, 50. + i as f64)
    }
    for t in 200..214 {
        add(&db, t, 40.)
    }
    assert!(alarm(&db).triggered);
    assert_eq!(series(&db, 213)["status"], "warming");
    assert!(series(&db, 213)["forecast"].is_null());
    for i in 1..=12 {
        add(&db, 213 + i * 10, 40.)
    }
    assert!(!alarm(&db).triggered);
}

fn fleet(
    n: usize,
) -> (
    Connection,
    BTreeMap<String, (i64, vmm_core::cluster::HostStatus)>,
) {
    let db = setup();
    crate::db::configure_connection(&db).unwrap();
    db.execute_batch(
        "INSERT INTO clusters(id,name) VALUES('c','test');
    INSERT INTO hosts(id,hostname,address,cluster_id,agent_token) VALUES('a','a','a','c','');
    INSERT INTO vms(id,name,cluster_id,host_id,config_json)
    WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM seq WHERE i+1 < 500)
    SELECT 'vm'||i,'vm'||i,'c','a','{}' FROM seq",
    )
    .unwrap();
    db.execute("DELETE FROM vms WHERE rowid>?", [n]).unwrap();
    let mut h = report("a", 4096, 1024);
    h.cpu_usage_valid = true;
    h.cpu_usage_pct = 42.;
    let vm = h.vms.pop().unwrap();
    for i in 0..n {
        let mut v = vm.clone();
        v.id = format!("vm{i}");
        h.vms.push(v)
    }
    (db, BTreeMap::from([("a".into(), (100, h))]))
}

#[test]
#[ignore = "short local SQLite timing, run serially"]
fn fleet_timing() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    for n in [100, 500] {
        let (db, mut reports) = fleet(n);
        cycle(&db, 100, &reports).unwrap();
        // Pre-fill a complete analysis window without running dozens of polls.
        db.execute_batch(
            "WITH RECURSIVE ticks(t) AS (SELECT 110 UNION ALL SELECT t+10 FROM ticks WHERE t<450)
        INSERT INTO ops_points SELECT id,t,value FROM ops_series CROSS JOIN ticks;
        UPDATE ops_series SET last_ts=450, analysis=json_set(analysis,'$.samples',36);",
        )
        .unwrap();
        let mut times = vec![];
        for i in 0..6 {
            let t = 460 + i * 10;
            reports.get_mut("a").unwrap().0 = t;
            if i == 5 {
                COUNT.store(0, Ordering::Relaxed);
                db.trace_v2(
                    rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
                    Some(|_| {
                        COUNT.fetch_add(1, Ordering::Relaxed);
                    }),
                );
            }
            let start = Instant::now();
            cycle(&db, t, &reports).unwrap();
            let elapsed = start.elapsed().as_micros();
            if i < 5 {
                times.push(elapsed)
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let count = COUNT.load(Ordering::Relaxed);
        times.sort();
        println!(
            "fleet {n} sql={count} cycle_us={times:?} median_us={}",
            times[2]
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM ops_points", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            (2 * n + 3) * 42
        );
    }
}

#[test]
fn fleet_late_batch_failure_rolls_back_host_vm_history_and_alarm() {
    let (db, mut reports) = fleet(150);
    for i in 0..13 {
        let (t, h) = reports.get_mut("a").unwrap();
        *t = 100 + i * 10;
        h.cpu_usage_pct = 50. + i as f32;
        cycle(&db, 100 + i * 10, &reports).unwrap();
    }
    let before = api::summary(&db, 220, true).unwrap();
    let count = || {
        db.query_row("SELECT count(*) FROM ops_points", [], |r| {
            r.get::<_, usize>(0)
        })
        .unwrap()
    };
    let rollups = || {
        db.query_row("SELECT sum(n) FROM ops_hourly", [], |r| {
            r.get::<_, usize>(0)
        })
        .unwrap()
    };
    let prior = count();
    assert_eq!(rollups(), prior);
    db.execute_batch(
        "CREATE TEMP TRIGGER fail_late BEFORE UPDATE OF last_ts ON ops_series
      WHEN NEW.scope='vm' AND NEW.id=(SELECT max(id) FROM ops_series)
      BEGIN SELECT RAISE(ABORT,'last VM update'); END;",
    )
    .unwrap();
    let (t, h) = reports.get_mut("a").unwrap();
    *t = 230;
    h.cpu_usage_pct = 63.;
    assert!(cycle(&db, 230, &reports)
        .unwrap_err()
        .to_string()
        .contains("last VM update"));
    assert_eq!(api::summary(&db, 220, true).unwrap(), before);
    assert_eq!(count(), prior);
    assert_eq!(rollups(), prior);
    assert!(AlarmService::list(&db).unwrap().is_empty());
    assert!(EventService::recent(&db, 20, None).unwrap().is_empty());
    assert!(TaskService::list(&db, 20).unwrap().is_empty());
    db.execute_batch("DROP TRIGGER fail_late").unwrap();
    cycle(&db, 230, &reports).unwrap();
    assert_eq!(count(), prior + 303);
    assert_eq!(rollups(), prior + 303);
    assert!(alarm(&db).triggered);
}

#[test]
fn batch_matches_scalar_after_dropouts_duplicates_and_eviction() {
    let (db, mut reports) = fleet(1);
    let scalar = setup();
    let mut time = 100;
    for i in 0..730 {
        time += match i {
            3 | 729 => 40,
            6 => 20,
            7 => 0,
            _ => 10,
        };
        let (t, h) = reports.get_mut("a").unwrap();
        *t = time;
        let running = i != 5;
        h.vms[0].state = if running { "running" } else { "stopped" }.into();
        h.vms[0].uptime_secs = i;
        let tx = scalar.unchecked_transaction().unwrap();
        Series::new("vm", "vm0", "running", "bool")
            .record(&tx, time, Some((time, if running { 1. } else { 0. })))
            .unwrap();
        Series::new("vm", "vm0", "uptime_s", "s")
            .record(&tx, time, running.then_some((time, i as f64)))
            .unwrap();
        tx.commit().unwrap();
        cycle(&db, time, &reports).unwrap();
        if i < 48 || i >= 725 {
            for name in ["running", "uptime_s"] {
                let mut a = metric(&db, time, "vm0", name);
                let mut b = metric(&scalar, time, "vm0", name);
                let history = |db: &Connection, s: &Value| {
                    api::read(
                        db,
                        api::History {
                            id: s["id"].as_i64().unwrap(),
                            bucket_s: Some(0),
                            limit: Some(720),
                        },
                        false,
                    )
                    .ok()
                    .unwrap()
                    .0
                };
                let x = history(&db, &a);
                let y = history(&scalar, &b);
                assert_eq!(x["points"], y["points"]);
                a["id"] = Value::Null;
                b["id"] = Value::Null;
                assert_eq!(a, b, "{name} tick {i}");
            }
        }
    }
}

fn hours(db: &Connection, id: i64, now: i64, limit: i64) -> Value {
    api::read_at(
        db,
        api::History {
            id,
            bucket_s: Some(3600),
            limit: Some(limit),
        },
        false,
        now,
    )
    .ok()
    .unwrap()
    .0["points"]
        .clone()
}

#[test]
fn hourly_utc_bounds_sparse_expiry_and_invalid_input() {
    let db = setup();
    let base = 1_735_689_600; // 2025-01-01 00:00 UTC
    add(&db, base + 3599, 1.);
    add(&db, base + 3600, 10.);
    add(&db, base + 3610, 40.);
    add(&db, base + 3620, 40.);
    for (ts, v) in [
        (3620, 0.),
        (3619, 88.),
        (3630, -1.),
        (3631, 101.),
        (3632, f64::NAN),
        (3633, f64::INFINITY),
        (3650, 2.),
    ] {
        link_utilization(&db, base + 3640, "link", base + ts, v).unwrap();
    }
    add(&db, base + 10801, 0.);
    assert_eq!(
        hours(&db, 1, base + 10801, 720),
        json!([
            {"ts":base,"min":1.0,"max":1.0,"avg":1.0,"count":1},
            {"ts":base+3600,"min":10.0,"max":40.0,"avg":30.0,"count":3},
            {"ts":base+10800,"min":0.0,"max":0.0,"avg":0.0,"count":1}
        ])
    );
    assert_eq!(
        hours(&db, 1, base + 720 * 3600 - 1, 720)
            .as_array()
            .unwrap()
            .len(),
        3
    );
    // Expiry applies on reads even before the next heartbeat cleans up.
    assert_eq!(
        hours(&db, 1, base + 720 * 3600, 720)
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(hours(&db, 1, base + 724 * 3600, 720), json!([]));
    cycle(&db, base + 724 * 3600, &BTreeMap::new()).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM ops_hourly", [], |r| r
            .get::<_, usize>(0))
            .unwrap(),
        0
    );
}

#[test]
fn hourly_storage_capped_even_across_more_than_thirty_days() {
    let db = setup();
    for h in 0..723 {
        add(&db, h * 3600 + 10, (h % 100) as f64)
    }
    let data = hours(&db, 1, 722 * 3600 + 10, 720);
    assert_eq!(data.as_array().unwrap().len(), 720);
    assert_eq!(data[0]["ts"], 10800);
    assert_eq!(data[719]["ts"], 722 * 3600);
    assert_eq!(hours(&db, 1, 722 * 3600 + 10, 2)[0]["ts"], 721 * 3600);
    assert_eq!(
        db.query_row("SELECT count(*) FROM ops_hourly", [], |r| r
            .get::<_, usize>(0))
            .unwrap(),
        720
    );
}

#[test]
fn hourly_migration_restart_and_raw_eviction_preserve_weighted_mean() {
    struct File(std::path::PathBuf);
    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let file = File(std::env::temp_dir().join(format!("ops-hourly-{}.db", uuid::Uuid::new_v4())));
    let open = || {
        let db = Connection::open(&file.0).unwrap();
        crate::db::configure_connection(&db).unwrap();
        crate::db::init(&db).unwrap();
        db
    };
    let db = open();
    let base = 1_735_689_600;
    add(&db, base + 1, 100.);
    add(&db, base + 2, 0.);
    db.execute_batch("DROP TABLE ops_hourly").unwrap();
    hourly::install(&db, base + 2).unwrap();
    assert_eq!(hours(&db, 1, base + 2, 1)[0]["count"], 2);
    drop(db);
    let db = open();
    for i in 3..=802 {
        add(&db, base + i, 25.);
    }
    drop(db);
    let db = open();
    assert_eq!(
        db.query_row("SELECT count(*) FROM ops_points", [], |r| r
            .get::<_, usize>(0))
            .unwrap(),
        720
    );
    assert_eq!(
        hours(&db, 1, base + 803, 1),
        json!([{"ts":base,"count":802,
        "min":0.0,"max":100.0,"avg":20100./802.}])
    );
    add(&db, base + 803, 50.);
    assert_eq!(hours(&db, 1, base + 803, 1)[0]["avg"], 20150. / 803.);
}

#[test]
fn hourly_vm_batch_uses_receipt_hour_and_rejects_replayed_samples() {
    let (db, mut reports) = fleet(2);
    for (t, u) in [(3599, 9), (3599, 99), (3600, 10), (3610, 30)] {
        let (ts, host) = reports.get_mut("a").unwrap();
        *ts = t;
        host.vms[0].uptime_secs = u;
        cycle(&db, t + 2, &reports).unwrap();
    }
    let id = metric(&db, 3612, "vm0", "uptime_s")["id"].as_i64().unwrap();
    assert_eq!(
        hours(&db, id, 3612, 720),
        json!([
            {"ts":0,"min":9.0,"max":9.0,"avg":9.0,"count":1},
            {"ts":3600,"min":10.0,"max":30.0,"avg":20.0,"count":2}
        ])
    );
    let cpu = metric(&db, 3612, "a", "cpu_usage_pct")["id"]
        .as_i64()
        .unwrap();
    assert_eq!(hours(&db, cpu, 3612, 1)[0]["count"], 2);
}

#[test]
fn hourly_midnight_gap_uses_measurement_time_and_rejects_stale_backfill() {
    let db = setup();
    let midnight = 1_735_689_600;
    // A genuine observation received after midnight still belongs to yesterday.
    link_utilization(&db, midnight + 2, "link", midnight - 1, 15.).unwrap();
    add(&db, midnight + 7205, 35.);
    link_utilization(&db, midnight + 7206, "link", midnight + 3599, 99.).unwrap();
    assert_eq!(
        hours(&db, 1, midnight + 7206, 720),
        json!([
            {"ts":midnight-3600,"min":15.0,"max":15.0,"avg":15.0,"count":1},
            {"ts":midnight+7200,"min":35.0,"max":35.0,"avg":35.0,"count":1}
        ])
    );
}

#[test]
#[ignore = "short overview measurement, run serially"]
fn overview_timing() {
    use std::time::{Duration, Instant};
    for n in [100, 500] {
        let (db, reports) = fleet(n);
        cycle(&db, 100, &reports).unwrap();
        let db = std::sync::Mutex::new(db);
        let mut locked = vec![];
        let mut total = vec![];
        let mut size = 0;
        for _ in 0..5 {
            let guard = db.lock().unwrap();
            let start = Instant::now();
            let snapshot = api::snapshot(&guard, false).unwrap();
            drop(guard);
            locked.push(start.elapsed().as_micros());
            let result = api::render(snapshot, 102, false).unwrap();
            let bytes = serde_json::to_vec(&result).unwrap();
            total.push(start.elapsed().as_micros());
            assert_eq!(result["series"].as_array().unwrap().len(), 2 * n + 3);
            size = bytes.len();
            std::thread::sleep(Duration::from_millis(50));
        }
        total.sort();
        locked.sort();
        println!("overview n={n} bytes={size} lock_us={locked:?} total_us={total:?}");
    }
}

#[test]
fn overview_snapshot_is_independent_of_later_alarm_and_sample_changes() {
    let db = setup();
    feed(&db, 0, 20, 40.);
    feed(&db, 20, 23, 90.);
    let snapshot = api::snapshot(&db, false).unwrap();
    let expected = api::summary(&db, 220, false).unwrap();
    AlarmService::acknowledge(&db, alarm(&db).id).unwrap();
    add(&db, 230, 45.);
    let updated = api::summary(&db, 230, false).unwrap();
    drop(db);
    let response = api::render(snapshot, 220, false).unwrap();
    assert_eq!(response, expected);
    assert_eq!(response["series"][0]["alarm"]["acknowledged"], false);
    assert_eq!(updated["series"][0]["alarm"]["acknowledged"], true);
    assert_eq!(updated["series"][0]["last_ts"], 230);
}

fn assignment_report(
    host: &str,
    t: i64,
    state: &str,
    uptime: u64,
) -> (i64, vmm_core::cluster::HostStatus) {
    let mut h = report(host, 100, 50);
    h.san = None;
    h.vms[0].state = state.into();
    h.vms[0].uptime_secs = uptime;
    (t, h)
}

#[test]
fn owner_change_never_splits_a_vm_observation() {
    let db = inventory();
    // An unrelated confirmed alarm must survive the change unchanged.
    feed(&db, 0, 20, 45.);
    feed(&db, 20, 23, 85.);
    let key = alarm(&db).id;
    AlarmService::acknowledge(&db, key).unwrap();
    let poll = |now, host: &str, t, state: &str, up| {
        cycle(
            &db,
            now,
            &BTreeMap::from([(host.into(), assignment_report(host, t, state, up))]),
        )
        .unwrap()
    };
    poll(3580, "a", 3580, "running", 900);
    poll(3599, "a", 3599, "stopped", 0);
    let running = metric(&db, 3599, "vm", "running")["id"].as_i64().unwrap();
    let uptime = metric(&db, 3599, "vm", "uptime_s")["id"].as_i64().unwrap();
    db.execute("UPDATE vms SET host_id='b' WHERE id='vm'", [])
        .unwrap();
    // Neither a later receipt from the old host nor a delayed or tied
    // running report from the new host may change the preceding hour.
    poll(3600, "a", 3600, "running", 920);
    poll(3601, "b", 3595, "running", 12);
    poll(3601, "b", 3599, "running", 16);
    assert_eq!(metric(&db, 3601, "vm", "running")["value"], 0.);
    assert_eq!(metric(&db, 3601, "vm", "uptime_s")["last_ts"], 3580);
    assert_eq!(
        hours(&db, uptime, 3601, 2),
        json!([{"ts":0,"min":900.,"max":900.,"avg":900.,"count":1}])
    );
    // In one poll both hosts report the same timestamp. Only B is authoritative.
    cycle(
        &db,
        3610,
        &BTreeMap::from([
            ("a".into(), assignment_report("a", 3610, "stopped", 0)),
            ("b".into(), assignment_report("b", 3610, "running", 2)),
        ]),
    )
    .unwrap();
    poll(3611, "b", 3610, "stopped", 0);
    poll(3612, "a", 3612, "running", 999);
    for (name, id, value) in [("running", running, 1.), ("uptime_s", uptime, 2.)] {
        let s = metric(&db, 3612, "vm", name);
        assert_eq!(s["id"], id);
        assert_eq!(s["last_ts"], 3610);
        assert_eq!(s["value"], value);
        assert!(s["alarm"].is_null() && s["forecast"].is_null());
        let points = hours(&db, id, 3612, 2);
        assert_eq!(
            points[1],
            json!({"ts":3600,"min":value,"max":value,"avg":value,"count":1})
        );
    }
    assert_eq!(
        hours(&db, running, 3612, 2)[0],
        json!({"ts":0,"min":0.,"max":1.,"avg":0.5,"count":2})
    );
    assert_eq!(alarm(&db).id, key);
    assert!(alarm(&db).triggered && alarm(&db).acknowledged);
    assert_eq!(TaskService::list(&db, 10).unwrap().len(), 1);
    assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 1);
}

#[test]
fn destination_report_collected_before_assignment_is_not_current_evidence() {
    let db = inventory();
    let mut reports = BTreeMap::from([("a".into(), assignment_report("a", 90, "running", 700))]);
    cycle(&db, 90, &reports).unwrap();
    let owners = PollOwners::capture(&db).unwrap();
    // B replies before assignment, then A replies after losing assignment.
    reports.insert("b".into(), assignment_report("b", 100, "running", 999));
    db.execute("UPDATE vms SET host_id='b' WHERE id='vm'", [])
        .unwrap();
    reports.insert("a".into(), assignment_report("a", 110, "stopped", 0));
    owners.filter(&mut reports);
    cycle(&db, 110, &reports).unwrap();
    assert_eq!(metric(&db, 110, "vm", "uptime_s")["last_ts"], 90);
    assert_eq!(metric(&db, 110, "vm", "running")["last_ts"], 90);
    assert_eq!(metric(&db, 110, "b", "ram_used_pct")["last_ts"], 100);
    let mut next = BTreeMap::from([("b".into(), assignment_report("b", 120, "running", 3))]);
    PollOwners::capture(&db).unwrap().filter(&mut next);
    cycle(&db, 120, &next).unwrap();
    let uptime = metric(&db, 120, "vm", "uptime_s");
    assert_eq!(uptime["value"], 3.);
    assert_eq!(
        hours(&db, uptime["id"].as_i64().unwrap(), 120, 1)[0]["count"],
        2
    );
}

#[test]
fn raw_upgrade_across_dst_keeps_distinct_utc_hours_and_rejects_late_gap_fill() {
    // Europe/Berlin spring forward and fall back. The two local 02:00
    // hours in October must have different UTC keys.
    for boundary in [1_743_296_400, 1_761_440_400] {
        let db = setup();
        db.execute_batch("DROP TABLE ops_hourly").unwrap();
        db.execute(
            "INSERT INTO ops_series(scope,target,metric,unit,seen)
            VALUES('corenet','link','link_used_pct','%',?)",
            [boundary],
        )
        .unwrap();
        for (dt, value) in [(-720 * 3600, 77.), (-1, 15.), (0, 20.), (10, 30.)] {
            db.execute(
                "INSERT INTO ops_points VALUES(1,?,?)",
                params![boundary + dt, value],
            )
            .unwrap();
        }
        // The last timestamp and analysis are populated as in an existing raw database.
        let a = analyze(
            &[(boundary - 1, 15.), (boundary, 20.), (boundary + 10, 30.)],
            true,
            None,
        );
        db.execute(
            "UPDATE ops_series SET last_ts=?,value=30,analysis=?",
            params![boundary + 10, serde_json::to_string(&a).unwrap()],
        )
        .unwrap();
        hourly::install(&db, boundary + 20).unwrap();
        let now = boundary + 7205;
        link_utilization(&db, now, "link", boundary + 3601, 99.).unwrap();
        add(&db, now, 40.);
        hourly::install(&db, now).unwrap();
        assert_eq!(
            hours(&db, 1, now, 720),
            json!([
                {"ts":boundary-3600,"min":15.,"max":15.,"avg":15.,"count":1},
                {"ts":boundary,"min":20.,"max":30.,"avg":25.,"count":2},
                {"ts":boundary+7200,"min":40.,"max":40.,"avg":40.,"count":1}
            ])
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM ops_hourly", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            3
        );
    }
}

#[test]
fn ram_release_separates_old_forecast_from_recovery_and_new_growth() {
    for scope in ["host", "cluster"] {
        let db = setup();
        let put = |i: i64, pct: f64| {
            let tx = db.unchecked_transaction().unwrap();
            Series::new(scope, "r", "ram_used_pct", "%")
                .record(&tx, i * 10, Some((i * 10, pct)))
                .unwrap();
            tx.commit().unwrap();
            series(&db, i * 10)
        };
        for i in 0..20 {
            put(i, 60. + i as f64);
        }
        let opening = alarm(&db);
        assert!(opening.triggered);
        assert_eq!(series(&db, 190)["forecast"]["lead_s"], 210);
        AlarmService::acknowledge(&db, opening.id).unwrap();
        for i in 20..32 {
            let s = put(i, 55.);
            assert!(s["forecast"].is_null(), "obsolete ETA at {i}");
            assert_eq!(s["alarm"]["triggered"], i < 22);
            if i < 22 {
                assert_eq!(s["alarm"]["current_condition"], "recovering");
                assert_eq!(s["alarm"]["acknowledged"], true);
            }
        }
        for i in 32..72 {
            let s = put(i, 10.);
            assert_eq!(
                s["alarm"]["triggered"], false,
                "false alarm after release at {i}"
            );
            assert!(s["forecast"].is_null());
        }
        assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 2);
        // Renewed sustained growth still warns once it has its own evidence.
        for i in 72..108 {
            put(i, 10. + (i - 72) as f64 * 0.3);
        }
        assert!(alarm(&db).triggered);
        assert_eq!(alarm(&db).id, opening.id);
        assert!(!alarm(&db).acknowledged);
        assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 3);
    }
}

#[test]
fn lower_ram_plateau_after_confirmed_clear_does_not_open_an_incident() {
    let db = setup();
    let put = |i: i64, pct: f64| {
        let tx = db.unchecked_transaction().unwrap();
        Series::new("host", "r", "ram_used_pct", "%")
            .record(&tx, i * 10, Some((i * 10, pct)))
            .unwrap();
        tx.commit().unwrap();
    };
    for i in 0..14 {
        put(i, 60. + i as f64)
    }
    for i in 14..55 {
        put(i, 73.)
    }
    assert!(!alarm(&db).triggered);
    for i in 55..59 {
        put(i, 22.)
    }
    assert!(!alarm(&db).triggered, "RAM release reopened an incident");
    assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 2);
}

#[test]
fn single_ram_dip_does_not_clear_a_continuing_growth_alarm() {
    let db = setup();
    for i in 0..20 {
        let tx = db.unchecked_transaction().unwrap();
        let pct = if i == 14 { 20. } else { 60. + i as f64 };
        Series::new("host", "r", "ram_used_pct", "%")
            .record(&tx, i * 10, Some((i * 10, pct)))
            .unwrap();
        tx.commit().unwrap();
        if i >= 13 {
            assert!(alarm(&db).triggered)
        }
    }
    assert_eq!(series(&db, 190)["status"], "forecast");
    assert_eq!(EventService::recent(&db, 10, None).unwrap().len(), 1);
}

#[test]
fn memory_relief_keeps_the_statistical_lower_bound_visible() {
    let mut points: Vec<_> = (0..20).map(|i| (i * 10, 70.)).collect();
    points.push((200, 15.));
    let ram = analyze_metric(&points, true, None, true);
    let cpu = analyze(&points, true, None);
    assert_eq!(ram.status, "normal");
    assert_eq!(cpu.status, "anomaly");
    assert_eq!(json!(ram.baseline)["lower"], 67.);
    assert_eq!(json!(ram.baseline), json!(cpu.baseline));
}
