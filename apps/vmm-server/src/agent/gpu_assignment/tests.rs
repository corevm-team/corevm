use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::Mutex;
use tower::ServiceExt;
use vmm_core::cluster::ManagedNodeConfig;

const URL: &str = "/agent/vms/a/gpu-assignment?cluster_id=c&host_id=h&role=source";
const OFF: &str = r#"INSERT INTO gpu_allocations VALUES('0000:01:00.0',8,'{"mode":"off"}');"#;
const VDRS: &str =
    r#"INSERT INTO gpu_allocations VALUES('0000:02:00.0',3,'{"mode":"vdrs","vm_ids":["a"]}');"#;
const FIXED: &str = r#"INSERT INTO gpu_allocations VALUES('0000:03:00.0',2,'{"mode":"fixed","assignments":[{"vm_id":"a","time_percent":25,"vram_bytes":32800}]}');"#;

fn fixture(sql: &str) -> Arc<AppState> {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE vms(id TEXT PRIMARY KEY);
    INSERT INTO vms VALUES('a'),('b');
    CREATE TABLE gpu_allocations(bdf TEXT PRIMARY KEY,revision INTEGER NOT NULL CHECK(revision>0),policy TEXT NOT NULL);").unwrap();
    db.execute_batch(sql).unwrap();
    db.execute_batch("PRAGMA query_only=ON;").unwrap();
    Arc::new(AppState {
        db: Mutex::new(db),
        vms: Default::default(),
        config: Default::default(),
        jwt_secret: String::new(),
        started_at: std::time::Instant::now(),
        managed_config: Mutex::new(Some(ManagedNodeConfig {
            managed: true,
            cluster_id: "c".into(),
            cluster_url: String::new(),
            node_id: "h".into(),
            agent_token: "fixture".into(),
        })),
    })
}

async fn get(state: &Arc<AppState>, url: &str, tokens: &[&str], expected: StatusCode) -> Value {
    let mut req = Request::get(url);
    for token in tokens {
        req = req.header("X-Agent-Token", *token);
    }
    let before = state.db.lock().unwrap().total_changes();
    let response = crate::agent::router()
        .with_state(state.clone())
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
    let db = state.db.lock().unwrap();
    assert_eq!(db.total_changes(), before);
    assert!(db.is_autocommit());
    drop(db);
    if !expected.is_success() {
        return Value::Null;
    }
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    serde_json::from_slice(&to_bytes(response.into_body(), 8192).await.unwrap()).unwrap()
}

#[tokio::test]
async fn requires_current_registration_and_exact_scope() {
    let s = fixture("");
    for tokens in [&[][..], &["wrong"][..]] {
        get(&s, URL, tokens, StatusCode::UNAUTHORIZED).await;
    }
    get(&s, URL, &["fixture", "fixture"], StatusCode::FORBIDDEN).await;
    for url in [
        URL.replace("=h", "=other"),
        URL.replace("=c", "=other"),
        URL.replace("/a/", "/missing/"),
    ] {
        get(&s, &url, &["fixture"], StatusCode::CONFLICT).await;
    }
    for url in [
        URL.replace("&role=source", ""),
        URL.replace("source", "unknown"),
        URL.replace("/a/", "/%20/"),
        format!("{URL}&cluster_id=c"),
        format!("{URL}&extra=x"),
    ] {
        get(&s, &url, &["fixture"], StatusCode::BAD_REQUEST).await;
    }
    s.managed_config.lock().unwrap().as_mut().unwrap().managed = false;
    get(&s, URL, &["fixture"], StatusCode::FORBIDDEN).await;
    *s.managed_config.lock().unwrap() = None;
    get(&s, URL, &["fixture"], StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn target_absence_distinct_from_known_source_and_missing_table() {
    let s = fixture("");
    let src = get(&s, URL, &["fixture"], StatusCode::OK).await;
    assert_eq!(
        src,
        json!({"version":1,"cluster_id":"c","host_id":"h","vm_id":"a","role":"source","status":"unassigned","defined":true,"policy_revisions":[]})
    );
    let target = URL.replace("source", "target").replace("/a/", "/new/");
    let dst = get(&s, &target, &["fixture"], StatusCode::OK).await;
    assert_eq!(
        dst,
        json!({"version":1,"cluster_id":"c","host_id":"h","vm_id":"new","role":"target","status":"unassigned","defined":false,"policy_revisions":[]})
    );
    get(
        &fixture("DROP TABLE gpu_allocations;"),
        &target,
        &["fixture"],
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let r = crate::agent::router()
        .with_state(s)
        .oneshot(
            Request::put(URL)
                .header("X-Agent-Token", "fixture")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[cfg(all(feature = "linux", target_os = "linux"))]
#[tokio::test]
async fn complete_policy_vector_detects_changes_even_with_same_maximum() {
    for (sql, mode, revision, bdf) in [
        (VDRS, "vdrs", 3, "0000:02:00.0"),
        (FIXED, "fixed", 2, "0000:03:00.0"),
    ] {
        let s = fixture(&format!("{sql}{OFF}"));
        let a = get(&s, URL, &["fixture"], StatusCode::OK).await;
        assert_eq!(
            a,
            json!({"version":1,"cluster_id":"c","host_id":"h","vm_id":"a","role":"source","defined":true,
            "status":"assigned","bdf":bdf,"mode":mode,"revision":revision,
            "policy_revisions":[{"bdf":"0000:01:00.0","revision":8},{"bdf":bdf,"revision":revision}]})
        );
        let b = URL.replace("/a/", "/b/");
        let before = get(&s, &b, &["fixture"], StatusCode::OK).await;
        assert_eq!(before["status"], "unassigned");
        assert_eq!(before["policy_revisions"], a["policy_revisions"]);
        assert!(before.get("mode").is_none());
        s.db.lock().unwrap().execute_batch("PRAGMA query_only=OFF; UPDATE gpu_allocations SET revision=revision+1 WHERE revision<8; PRAGMA query_only=ON;").unwrap();
        let after = get(&s, &b, &["fixture"], StatusCode::OK).await;
        assert_ne!(before["policy_revisions"], after["policy_revisions"]);
    }
}

#[tokio::test]
async fn incomplete_or_conflicting_policies_never_clear_a_vm() {
    for bad in [
        format!("{VDRS}{FIXED}"),
        format!("{OFF} INSERT INTO gpu_allocations VALUES('0000:03:00.0',2,'bad');"),
        OFF.replace("0000:01:00.0", "bad"),
        VDRS.replace("\"a\"", "\"missing\""),
        VDRS.replace("\"a\"", "\"a\",\"a\""),
        FIXED.replace("32800", "1"),
        FIXED.replace("25", "101"),
        format!(
            "PRAGMA ignore_check_constraints=ON; {}",
            OFF.replace(",8,", ",0,")
        ),
        "DROP TABLE vms;".into(),
        "DROP TABLE gpu_allocations; CREATE VIEW gpu_allocations AS SELECT 1 AS revision, NULL AS policy, NULL AS bdf WHERE 0;".into(),
    ] {
        get(
            &fixture(&bad),
            &URL.replace("/a/", "/b/"),
            &["fixture"],
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
    }
}

#[tokio::test]
async fn registration_changed_after_extraction_is_rejected() {
    use axum::extract::FromRequestParts;
    let s = fixture("");
    let (mut parts, _) = Request::get(URL)
        .header("X-Agent-Token", "fixture")
        .body(Body::empty())
        .unwrap()
        .into_parts();
    let auth = AgentAuth::from_request_parts(&mut parts, &s)
        .await
        .ok()
        .unwrap();
    s.managed_config
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .agent_token = "rotated".into();
    let binding = Binding {
        cluster_id: "c".into(),
        host_id: "h".into(),
        role: Role::Source,
    };
    let err = show(
        auth,
        State(s),
        Path("a".into()),
        Query(binding),
        parts.headers,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.0, StatusCode::FORBIDDEN);
}

#[cfg(all(feature = "linux", target_os = "linux"))]
#[tokio::test]
async fn recheck_detects_assignment_and_removal_between_reads() {
    let s = fixture(OFF);
    let initial = get(&s, URL, &["fixture"], StatusCode::OK).await;
    assert_eq!(initial["status"], "unassigned");
    for (policy, status, revision) in [
        (r#"{"mode":"vdrs","vm_ids":["a"]}"#, "assigned", 9),
        (r#"{"mode":"off"}"#, "unassigned", 10),
    ] {
        {
            let db = s.db.lock().unwrap();
            db.execute_batch("PRAGMA query_only=OFF;").unwrap();
            db.execute(
                "UPDATE gpu_allocations SET policy=?1,revision=revision+1",
                [policy],
            )
            .unwrap();
            db.execute_batch("PRAGMA query_only=ON;").unwrap();
        }
        let current = get(&s, URL, &["fixture"], StatusCode::OK).await;
        assert_eq!(current["status"], status);
        assert_ne!(current["policy_revisions"], initial["policy_revisions"]);
        assert_eq!(current["policy_revisions"][0]["revision"], revision);
    }
}
