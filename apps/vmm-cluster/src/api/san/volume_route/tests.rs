use super::*;
use crate::{api::san, auth::middleware::AuthUser};
use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const ID: &str = "11223344-1122-4334-8112-123456789012";
const OTHER: &str = "11223344-1122-4334-8112-123456789013";

fn user() -> AuthUser {
    AuthUser {
        id: 1,
        username: "test".into(),
        role: "operator".into(),
    }
}
fn scope() -> VolumeQuery {
    VolumeQuery {
        cluster_id: Some("c".into()),
        volume_name: Some("demo".into()),
    }
}
fn report(node: &str, id: &str) -> Value {
    json!({"running":true,"node_id":node,"address":"local","volumes":[
        {"volume_id":id,"volume_name":"demo","status":"online","total_bytes":512,"free_bytes":256}]})
}
async fn fixture(status: Value, change: bool) -> (Arc<ClusterState>, Arc<Mutex<Vec<String>>>) {
    let (state, _) = crate::engine::ha::tests::fixture();
    let state = Arc::new(state);
    let events = Arc::new(Mutex::new(Vec::new()));
    state.db.lock().unwrap().execute_batch("
        DELETE FROM datastore_hosts WHERE host_id!='b';
        UPDATE hosts SET san_enabled=0 WHERE id IN ('a','c');
        INSERT INTO datastores(id,name,store_type,mount_source,mount_path,cluster_id,status)
        VALUES ('other','other','coresan','coresan://11223344-1122-4334-8112-123456789013','/vmm/san/demo','d','online');
        INSERT INTO datastore_hosts(datastore_id,host_id,san_node_id,mounted,mount_status)
        VALUES ('other','d','d',1,'mounted');").unwrap();
    for (host, reply) in [("b", status), ("d", report("d", OTHER))] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        state
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE hosts SET san_address=?1 WHERE id=?2",
                [addr.as_str(), host],
            )
            .unwrap();
        let log = events.clone();
        let db = state.clone();
        let service = Router::new()
            .route(
                "/api/status",
                get(move || async move {
                    if change {
                        db.db
                            .lock()
                            .unwrap()
                            .execute("UPDATE hosts SET san_node_id='new' WHERE id='b'", [])
                            .unwrap();
                    }
                    Json(reply)
                }),
            )
            .route(
                "/api/volumes/{id}/browse",
                get(move |Path(id): Path<String>| async move { Json(json!([host, id])) }),
            )
            .route(
                "/api/volumes/{id}/browse/{*path}",
                get(move |Path((id, path)): Path<(String, String)>| async move {
                    Json(json!([host, id, path]))
                }),
            )
            .route(
                "/api/volumes/{id}/allocate-disk",
                post(
                    move |Path(id): Path<String>, Json(body): Json<Value>| async move {
                        assert_eq!(body["expected_volume_name"], "demo");
                        log.lock().unwrap().push(format!("{host}/{id}"));
                        use axum::response::IntoResponse;
                        match body["path"].as_str().unwrap() {
                            "existing.raw" => (StatusCode::CONFLICT,"Disk already exists").into_response(),
                            "renamed.raw" => (StatusCode::CONFLICT,"Volume name changed").into_response(),
                            "partial.raw" => Json(json!({"success":true})).into_response(),
                            "wrong.raw" => Json(json!({"success":true, "path":format!("/vmm/san/{id}/other.raw"),"size_bytes":1073741824})).into_response(),
                            "missing.raw" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                            _ => Json(json!({"success":true, "path":format!("/vmm/san/{id}/new.raw"),"size_bytes":1073741824})).into_response(),
                        }
                    },
                ),
            );
        tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    }
    (state, events)
}

async fn allocate(
    state: &Arc<ClusterState>,
    q: VolumeQuery,
    id: &str,
) -> Result<Json<Value>, AppError> {
    san::allocate_disk(
        State(state.clone()),
        user(),
        Query(q),
        Path(id.into()),
        Json(json!({"size_gb":1,"path":"new.raw"})),
    )
    .await
}

#[tokio::test]
async fn same_name_never_redirects_browse_or_allocation() {
    let (s, events) = fixture(report("c", ID), false).await;
    let result = san::browse_volume_root(State(s.clone()), user(), Query(scope()), Path(ID.into()))
        .await
        .ok()
        .unwrap();
    assert_eq!(result.0, json!(["b", ID]));
    assert!(allocate(&s, scope(), ID).await.is_ok());
    assert!(allocate(&s, scope(), OTHER).await.is_err());
    let other = VolumeQuery {
        cluster_id: Some("d".into()),
        ..scope()
    };
    assert!(allocate(&s, other, OTHER).await.is_ok());
    for bad in [
        VolumeQuery::default(),
        VolumeQuery {
            cluster_id: None,
            ..scope()
        },
        VolumeQuery {
            cluster_id: Some("".into()),
            ..scope()
        },
        VolumeQuery {
            volume_name: None,
            ..scope()
        },
        VolumeQuery {
            volume_name: Some("renamed".into()),
            ..scope()
        },
    ] {
        assert!(allocate(&s, bad, ID).await.is_err());
    }
    s.db.lock()
        .unwrap()
        .execute("UPDATE hosts SET status='offline' WHERE id='b'", [])
        .unwrap();
    assert!(allocate(&s, scope(), ID).await.is_err());
    assert!(VolumeQuery::default().hosts(&s, Some(OTHER)).is_err());
    assert_eq!(
        *events.lock().unwrap(),
        [format!("b/{ID}"), format!("d/{OTHER}")]
    );
}

#[tokio::test]
async fn changed_host_or_volume_during_probe_stops_before_write() {
    let mut ambiguous = report("c", ID);
    ambiguous["volumes"]
        .as_array_mut()
        .unwrap()
        .push(report("c", OTHER)["volumes"][0].clone());
    let mut offline = report("c", ID);
    offline["volumes"][0]["status"] = json!("offline");
    for (status, change) in [
        (report("c", ID), true),
        (report("new", ID), false),
        (report("c", OTHER), false),
        (ambiguous, false),
        (offline, false),
    ] {
        let (s, events) = fixture(status, change).await;
        assert!(allocate(&s, scope(), ID).await.is_err());
        assert!(events.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn unregistered_admin_volume_requires_unambiguous_cluster_and_correct_node() {
    let (s, events) = fixture(report("c", ID), false).await;
    let admin = VolumeQuery {
        volume_name: None,
        ..scope()
    };
    s.db.lock()
        .unwrap()
        .execute("DELETE FROM datastores WHERE id='ds'", [])
        .unwrap();
    assert!(admin.client(&s, Some(ID), None).await.is_ok());
    assert!(admin.client(&s, Some(OTHER), None).await.is_err());
    assert!(admin.client(&s, Some(ID), Some("d")).await.is_err());
    assert!(allocate(&s, scope(), ID).await.is_err());
    assert!(VolumeQuery::default()
        .client(&s, Some(ID), None)
        .await
        .is_err());
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stale_member_and_unregistered_new_node_invalidate_the_whole_selection() {
    let (s, events) = fixture(report("c", ID), false).await;
    for change in [
        "UPDATE datastore_hosts SET mounted=0 WHERE host_id='b'",
        "UPDATE datastore_hosts SET mounted=1, san_node_id='different' WHERE host_id='b'",
        "UPDATE datastore_hosts SET san_node_id='c' WHERE host_id='b'; UPDATE hosts SET san_enabled=1 WHERE id='c'",
    ] {
        s.db.lock().unwrap().execute_batch(change).unwrap();
        assert!(allocate(&s,scope(),ID).await.is_err());
    }
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn registered_subdirectory_reaches_the_selected_volume_unchanged() {
    let (state, _) = fixture(report("c", ID), false).await;
    let path = "debian #11/媒体 + ? %20";
    let result = san::browse_volume(
        State(state),
        user(),
        Query(scope()),
        Path((ID.into(), path.into())),
    )
    .await
    .ok()
    .unwrap();
    assert_eq!(result.0, json!(["b", ID, path]));
}

#[tokio::test]
async fn allocation_preserves_conflicts_and_never_retries_uncertain_responses() {
    let (state, events) = fixture(report("c", ID), false).await;
    for (path, message) in [
        ("existing.raw", Some("Disk already exists")),
        ("renamed.raw", Some("Volume name changed")),
        ("partial.raw", None),
        ("wrong.raw", None),
        ("missing.raw", None),
    ] {
        let response = san::allocate_disk(
            State(state.clone()),
            user(),
            Query(scope()),
            Path(ID.into()),
            Json(json!({"size_gb":1,"path":path,"expected_volume_name":"stale"})),
        )
        .await;
        let AppError(status, text) = response.unwrap_err();
        if let Some(message) = message {
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(text, message);
        } else {
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert!(text.contains("unconfirmed"));
        }
    }
    assert_eq!(events.lock().unwrap().len(), 5);
}

async fn backend_host(
    state: &Arc<ClusterState>,
    host: &'static str,
    reply: Value,
    status: StatusCode,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    state.db.lock().unwrap().execute(
        "UPDATE hosts SET san_enabled=1, san_node_id=?1, san_address=?2, status='online' WHERE id=?1",
        [host, &addr],
    ).unwrap();
    let service = Router::new().route(
        "/api/volumes/{id}/backends",
        get(move || async move { (status, Json(reply)) }),
    );
    tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
}

async fn inventory(state: &Arc<ClusterState>, coverage: &str) -> Value {
    let mut q = scope();
    q.volume_name = None;
    let response = san::list_backends(State(state.clone()), user(), Query(q), Path(ID.into()))
        .await
        .ok()
        .unwrap();
    assert_eq!(response.headers()["x-corevm-inventory"], coverage);
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn backend_inventory_distinguishes_empty_failed_and_offline_pools() {
    let (state, _) = fixture(report("b", ID), false).await;
    let row = json!({"node_id":"b","id":"one","path":"/pool","_host_id":"wrong"});
    backend_host(&state, "b", json!([row]), StatusCode::OK).await;
    backend_host(&state, "a", json!([]), StatusCode::OK).await;
    let rows = inventory(&state, "complete").await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["_host_id"], "b");
    assert!(rows[0].get("volume_id").is_none());
    backend_host(&state, "a", json!([]), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(inventory(&state, "partial").await, rows);
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE hosts SET status='offline' WHERE id='a'", [])
        .unwrap();
    assert_eq!(inventory(&state, "partial").await, rows);
    backend_host(&state, "b", json!([]), StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(inventory(&state, "partial").await, json!([]));
}

#[tokio::test]
async fn backend_inventory_checks_node_ids_duplicates_and_changed_routes() {
    let (state, _) = fixture(report("b", ID), false).await;
    backend_host(&state, "b", json!([]), StatusCode::OK).await;
    assert_eq!(inventory(&state, "complete").await, json!([]));
    let row = json!({"node_id":"b","id":"one","path":"/pool"});
    for bad in [
        json!({}),
        json!([null]),
        json!([{"id":"one","path":"/pool","node_id":"d"}]),
    ] {
        backend_host(&state, "b", bad, StatusCode::OK).await;
        assert_eq!(inventory(&state, "partial").await, json!([]));
    }
    backend_host(&state, "b", json!([row, row]), StatusCode::OK).await;
    assert_eq!(
        inventory(&state, "partial").await.as_array().unwrap().len(),
        1
    );
    let route = VolumeQuery {
        volume_name: None,
        ..scope()
    };
    let before = route.hosts(&state, Some(ID)).ok().unwrap();
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE hosts SET san_address='changed' WHERE id='b'", [])
        .unwrap();
    assert!(route.backend_coverage(&state, ID, &before).is_err());
}

async fn removal_service(
    state: &Arc<ClusterState>,
    status: StatusCode,
    reply: Value,
    live: bool,
) -> Arc<Mutex<Vec<Value>>> {
    use axum::response::IntoResponse;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE hosts SET san_address=?1 WHERE id='b'", [addr])
        .unwrap();
    let posts = Arc::new(Mutex::new(Vec::new()));
    let log = posts.clone();
    let service = Router::new()
        .route(
            "/api/status",
            get(move || async move {
                if live {
                    Json(report("c", ID)).into_response()
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, "internal data").into_response()
                }
            }),
        )
        .route(
            "/api/volumes/{id}/remove-host",
            post(
                move |Path(volume): Path<String>, Json(body): Json<Value>| async move {
                    log.lock().unwrap().push(json!([volume, body]));
                    (status, Json(reply))
                },
            ),
        );
    tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    posts
}

async fn remove(state: &Arc<ClusterState>, node: &str) -> (StatusCode, Value) {
    use axum::response::IntoResponse;
    let response = san::volume_remove_host(
        State(state.clone()),
        user(),
        Query(scope()),
        Path(ID.into()),
        Json(vmm_core::san_volume::RemoveHostRequest {
            node_id: node.into(),
        }),
    )
    .await
    .into_response();
    let code = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (code, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn removal_confirms_only_matching_nonempty_results_and_never_retries() {
    let (state, _) = fixture(report("c", ID), false).await;
    let good = json!({"volume_id":ID,"node_id":"c","success":true,"replicas_removed":2,"message":"internal data"});
    let conflict =
        json!({"volume_id":ID,"node_id":"c","code":"coresan_no_replicas","error":"internal data"});
    for (status, reply, expected) in [
        (200, good.clone(), 200),
        (409, conflict.clone(), 409),
        (
            200,
            {
                let mut r = good.clone();
                r["error"] = json!("failed");
                r
            },
            502,
        ),
        (
            409,
            {
                let mut r = conflict.clone();
                r["success"] = json!(true);
                r
            },
            502,
        ),
        (409, json!({"error":"legacy message"}), 502),
        (500, json!({"error":"internal data"}), 502),
        (200, json!({"success":true,"replicas_removed":1}), 502),
        (
            200,
            {
                let mut r = good.clone();
                r["replicas_removed"] = json!(0);
                r
            },
            502,
        ),
        (
            200,
            {
                let mut r = good.clone();
                r["success"] = json!(false);
                r
            },
            502,
        ),
        (
            200,
            {
                let mut r = good.clone();
                r["volume_id"] = json!(OTHER);
                r
            },
            502,
        ),
        (
            409,
            {
                let mut r = conflict.clone();
                r["node_id"] = json!("d");
                r
            },
            502,
        ),
        (
            409,
            {
                let mut r = conflict.clone();
                r["code"] = json!("unknown");
                r
            },
            502,
        ),
    ] {
        let log = removal_service(&state, StatusCode::from_u16(status).unwrap(), reply, true).await;
        let (code, body) = remove(&state, "c").await;
        assert_eq!(code.as_u16(), expected);
        assert_eq!(*log.lock().unwrap(), [json!([ID,{"node_id":"c"}])]);
        assert!(!body.to_string().contains("internal data"));
        if expected == 409 {
            assert_eq!(body["code"], "coresan_no_replicas");
        }
        if expected == 200 {
            assert_eq!(body["replicas_removed"], 2);
        }
        if expected != 502 {
            assert_eq!(body["volume_id"], ID);
            assert_eq!(body["node_id"], "c");
        }
    }
}

#[tokio::test]
async fn failed_status_or_foreign_node_prevents_removal() {
    let (state, _) = fixture(report("c", ID), false).await;
    let log = removal_service(&state, StatusCode::OK, json!({}), false).await;
    assert_eq!(remove(&state, "d").await.0, StatusCode::CONFLICT);
    assert_eq!(remove(&state, "c").await.0, StatusCode::BAD_GATEWAY);
    assert!(log.lock().unwrap().is_empty());
    let Json(all) = san::status(State(state), user()).await.ok().unwrap();
    let failed = all
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["_host_id"] == "b")
        .unwrap();
    assert_eq!(failed["running"], false);
    assert!(failed.get("storage_total_bytes").is_none());
    assert_eq!(failed["error"], "CoreSAN status unavailable");
}
