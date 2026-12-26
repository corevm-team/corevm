use super::*;
use crate::{
    api::{storage, storage_wizard},
    auth::middleware::AuthUser,
};
use axum::{extract::State, routing::get, Json, Router};
use serde_json::json;
use std::sync::Arc;

const ID: &str = "32a99161-6ad6-4f4b-9694-a7010395e224";

fn request() -> Registration {
    Registration {
        name: "test-volume".into(),
        cluster_id: "c".into(),
        store_type: "coresan".into(),
        mount_source: format!("coresan://{ID}"),
        mount_opts: String::new(),
        mount_path: "/vmm/san/shared".into(),
        host_ids: Some(vec!["b".into(), "c".into()]),
    }
}
fn user() -> AuthUser {
    AuthUser {
        id: 1,
        username: "admin".into(),
        role: "admin".into(),
    }
}
fn report(host: &str, id: &str) -> serde_json::Value {
    json!({"node_id":host,"hostname":host,"version":"test","uptime_secs":10,"hardware":{
        "cpu_model":"test","cpu_cores":1,"cpu_threads":1,"total_ram_mb":1024,"hw_virtualization":true},
        "free_ram_mb":128,"cpu_usage_pct":1,"vms":[],"datastores":[],
        "san":{"node_id":format!("san-{host}"),"running":true,"address":"local",
            "volumes":[{"volume_name":"shared","volume_id":id,"status":"online","total_bytes":2048,
            "free_bytes":if host=="b"{512}else{1024}}]}})
}

// Loopback fixtures exercise the controller's actual agent client, without a guest or storage access.
async fn state(second: serde_json::Value) -> Arc<ClusterState> {
    let (state, _) = crate::engine::ha::tests::fixture();
    for (host, reply) in [("b", report("b", ID)), ("c", second)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/agent/status", get(move || async move { Json(reply) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        state
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE hosts SET san_node_id='san-'||id,san_enabled=1,address=?1 WHERE id=?2",
                [&addr, host],
            )
            .unwrap();
    }
    Arc::new(state)
}

#[tokio::test]
async fn verifies_each_host_then_tracks_loss_replacement_and_recovery() {
    let state = state(report("c", ID)).await;
    let Ok(result) = storage::create_datastore(State(state.clone()), user(), Json(request())).await
    else {
        panic!("matching reports should register")
    };
    let id = result["id"].as_str().unwrap();
    assert!(request().register(&state, 1).await.is_err());
    let db = state.db.lock().unwrap();
    let ds = DatastoreService::get(&db, id).unwrap();
    assert_eq!(
        (
            ds.status.as_str(),
            ds.host_mounts.len(),
            ds.total_bytes,
            ds.free_bytes
        ),
        ("online", 2, 2048, 512)
    );
    assert!(DatastoreService::update(&db, id, Some("renamed"), Some("other"), None, None).is_err());
    assert_eq!(DatastoreService::get(&db, id).unwrap().name, "test-volume");
    let observe = |host: &str, r: Option<serde_json::Value>| {
        let san = r.map(|v| serde_json::from_value(v["san"].clone()).unwrap());
        DatastoreService::observe(&db, host, san.as_ref()).unwrap();
        DatastoreService::get(&db, id).unwrap().status
    };
    assert_eq!(observe("b", None), "degraded");
    assert_eq!(observe("c", Some(report("c", "other"))), "offline");
    assert_eq!(observe("c", Some(report("b", ID))), "offline");
    assert_eq!(observe("b", Some(report("b", ID))), "degraded");
    assert_eq!(observe("c", Some(report("c", ID))), "online");
}

#[tokio::test]
async fn missing_or_ambiguous_evidence_never_leaves_a_partial_datastore() {
    let mut ambiguous = report("c", ID);
    let extra = report("c", "replacement")["san"]["volumes"][0].clone();
    ambiguous["san"]["volumes"]
        .as_array_mut()
        .unwrap()
        .push(extra);
    for reply in [report("c", "other"), report("b", ID), json!({}), ambiguous] {
        let s = state(reply).await;
        assert!(request().register(&s, 1).await.is_err());
        assert_eq!(
            s.db.lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM datastores WHERE name='test-volume'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
}

#[tokio::test]
async fn wizard_requires_exact_host_and_volume_binding() {
    let s = state(report("c", ID)).await;
    let setup = |kind: &str| {
        let config = storage_wizard::WizardConfig {
            fs_type: kind.into(),
            cluster_id: "c".into(),
            datastore_name: "wizard".into(),
            mount_path: "/vmm/san/shared".into(),
            coresan_volume_id: ID.into(),
            coresan_volume_name: "shared".into(),
            host_ids: vec!["b".into(), "c".into()],
        };
        storage_wizard::setup(State(s.clone()), user(), Json(config))
    };
    for kind in ["nfs", "glusterfs", "cephfs", "vsan", "local", ""] {
        assert!(setup(kind).await.is_err());
        let mut r = request();
        r.store_type = kind.into();
        assert!(storage::create_datastore(State(s.clone()), user(), Json(r))
            .await
            .is_err());
    }
    for ids in [vec![], vec!["b", "d"], vec!["b", "b"]] {
        let mut r = request();
        r.host_ids = Some(ids.into_iter().map(String::from).collect());
        assert!(r.register(&s, 1).await.is_err());
    }
    assert!(setup("coresan").await.is_ok());
}

#[test]
fn rejects_aliases_and_preserves_legacy_inventory() {
    for source in [
        "",
        "coresan://localhost:7443",
        "server:/disk",
        "coresan://00000000-0000-0000-0000-000000000000",
    ] {
        assert!(identity(source, "/vmm/san/shared").is_err());
    }
    for path in [
        "/tmp/shared",
        "/vmm/san/..",
        "/vmm/san/shared/",
        "/vmm/san/a/b",
    ] {
        assert!(identity(&request().mount_source, path).is_err());
    }
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch("INSERT INTO clusters(id,name) VALUES ('old','old');
        INSERT INTO datastores(id,name,store_type,mount_path,cluster_id) VALUES('legacy','legacy','nfs','/shared','old');").unwrap();
    assert!(DatastoreService::delete(&db, "legacy").is_err());
    assert!(DatastoreService::update(&db, "legacy", Some("new"), None, None, None).is_err());
    assert_eq!(DatastoreService::get(&db, "legacy").unwrap().name, "legacy");
}
