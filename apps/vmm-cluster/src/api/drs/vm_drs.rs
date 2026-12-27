use super::*;
use crate::services::drs_service::policy::{self, Policy, View};

fn internal(e: rusqlite::Error) -> AppError {
    tracing::error!("DRS policy: {e}");
    AppError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "DRS policy unavailable".into(),
    )
}
fn fetch(db: &rusqlite::Connection, id: &str) -> Result<View, AppError> {
    policy::read(db, id)
        .map_err(internal)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "VM not found".into()))
}

pub async fn get_vm_drs(
    State(state): State<Arc<ClusterState>>,
    _user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<View>, AppError> {
    let db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    Ok(Json(fetch(&db, &id)?))
}

pub async fn put_vm_drs(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<Policy>,
) -> Result<Json<View>, AppError> {
    require_admin(&user)?;
    let mut db = state
        .db
        .lock()
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "DB lock".into()))?;
    let tx = db.transaction().map_err(internal)?;
    policy::init(&tx).map_err(internal)?;
    fetch(&tx, &id)?;
    if !body.valid(&tx, &id).map_err(internal)? {
        return Err(AppError(
            StatusCode::BAD_REQUEST,
            "Invalid thresholds, cooldown or target hosts".into(),
        ));
    }
    body.save(&tx, &id).map_err(internal)?;
    AuditService::log(
        &tx,
        user.id,
        "drs.policy",
        "vm",
        &id,
        Some(&serde_json::to_string(&body).unwrap()),
    );
    let result = fetch(&tx, &id)?;
    tx.commit().map_err(internal)?;
    Ok(Json(result))
}

// A recommendation can predate an exclusion or a policy update. MigrationService
// independently verifies pending status, source and VM ownership at reservation.
pub(super) fn check_apply(
    db: &rusqlite::Connection,
    id: &str,
    target: &str,
) -> Result<(), AppError> {
    let view = fetch(db, id)?;
    if !view.policy.valid_target(db, id, target).map_err(internal)?
        || policy::excluded(db, id).map_err(internal)?
    {
        return Err(AppError(
            StatusCode::CONFLICT,
            "DRS policy excludes this placement".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
        routing::get,
        Router,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn call(app: &Router, role: &str, id: &str, body: Option<Value>, expected: u16) -> Value {
        let token = crate::auth::jwt::create_access_token(1, role, role, "", 1).unwrap();
        let request = Request::builder()
            .method(if body.is_some() { "PUT" } else { "GET" })
            .uri(format!("/api/vms/{id}/drs"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status().as_u16(), expected);
        if expected != 200 {
            return Value::Null;
        }
        serde_json::from_slice(&to_bytes(response.into_body(), 8192).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn authenticated_contract_and_atomic_replacement() {
        let state = Arc::new(crate::engine::ha::tests::fixture().0);
        let app = Router::new()
            .route("/api/vms/{id}/drs", get(get_vm_drs).put(put_vm_drs))
            .with_state(state.clone());
        let defaults = call(&app, "viewer", "vm", None, 200).await;
        assert_eq!(
            defaults,
            json!({"mode":"manual","cpu_threshold_pct":80,"ram_threshold_pct":85,"allowed_host_ids":[],"cooldown_secs":900,"last_reason":null,"last_blocker":null,"last_evaluated_at":null})
        );
        let body = json!({"mode":"automatic","cpu_threshold_pct":79,"ram_threshold_pct":90,"allowed_host_ids":["b"],"cooldown_secs":60});
        call(&app, "viewer", "vm", Some(body.clone()), 403).await;
        call(&app, "admin", "missing", None, 404).await;
        call(&app, "admin", "missing", Some(body.clone()), 404).await;
        call(&app, "admin", "vm", Some(defaults), 422).await;
        let saved = call(&app, "admin", "vm", Some(body.clone()), 200).await;
        for (k, v) in body.as_object().unwrap() {
            assert_eq!(saved[k], *v)
        }
        assert_eq!(saved["last_blocker"], policy::LIVE_BLOCK);
        for (k, v, status) in [
            ("allowed_host_ids", json!(["d"]), 400),
            ("allowed_host_ids", json!(["b", "b"]), 400),
            ("allowed_host_ids", json!(["missing"]), 400),
            ("cpu_threshold_pct", json!(0), 400),
            ("ram_threshold_pct", json!(101), 400),
            ("cooldown_secs", json!(59), 400),
            ("cooldown_secs", json!(86401), 400),
            ("mode", json!("cold"), 422),
        ] {
            let mut bad = body.clone();
            bad[k] = v;
            call(&app, "admin", "vm", Some(bad), status).await;
        }
        assert_eq!(saved, call(&app, "viewer", "vm", None, 200).await);
        state.db.lock().unwrap().execute_batch("INSERT INTO drs_recommendations(cluster_id,vm_id,source_host_id,target_host_id,reason)
            VALUES('c','vm','a','b','load'); CREATE TEMP TRIGGER fail_update BEFORE UPDATE ON drs_recommendations BEGIN SELECT RAISE(ABORT,'rollback'); END;").unwrap();
        let mut excluded = body;
        excluded["mode"] = json!("excluded");
        call(&app, "admin", "vm", Some(excluded.clone()), 500).await;
        assert_eq!(saved, call(&app, "viewer", "vm", None, 200).await);
        state
            .db
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_update")
            .unwrap();
        call(&app, "admin", "vm", Some(excluded), 200).await;
        let db = state.db.lock().unwrap();
        assert!(check_apply(&db, "vm", "b").is_err());
        assert!(db.query_row("SELECT status='expired' AND NOT EXISTS(SELECT 1 FROM migrations) FROM drs_recommendations",[],|r|r.get::<_,bool>(0)).unwrap());
    }
}

#[test]
fn stored_cluster_rule_precheck_rejects_missing_or_foreign_targets() {
    let (state, _) = crate::engine::ha::tests::fixture();
    let db = state.db.lock().unwrap();
    policy::init(&db).unwrap();
    assert!(check_apply(&db, "vm", "b").is_ok());
    for id in ["unknown", "d"] {
        assert!(
            matches!(
                check_apply(&db, "vm", id),
                Err(AppError(StatusCode::CONFLICT, _))
            ),
            "{id}"
        );
    }
    let mut p = fetch(&db, "vm").map_err(|e| e.1).unwrap().policy;
    p.allowed_host_ids = vec!["b".into(), "c".into()];
    p.save(&db, "vm").unwrap();
    db.execute("DELETE FROM hosts WHERE id='c'", []).unwrap();
    assert!(matches!(
        check_apply(&db, "vm", "b"),
        Err(AppError(StatusCode::CONFLICT, _))
    ));
}
