//! Admin-only HA policy. The status endpoint remains readable while a VM
//! operation is in progress. A rejected change leaves the prior policy intact.

use crate::{
    auth::middleware::{require_admin, AppError, AuthUser},
    engine::ha::policy::{Mode, Policy},
    operations::VmOperation,
    state::ClusterState,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub struct Update {
    mode: Mode,
}

// Derived struct deserialization also accepts positional arrays. Require a
// single named key, including when a client sends duplicate JSON keys.
impl<'de> Deserialize<'de> for Update {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, Visitor};
        struct PolicyRequest;
        impl<'de> Visitor<'de> for PolicyRequest {
            type Value = Update;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object containing only mode")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Update, A::Error> {
                if map.next_key::<String>()?.as_deref() != Some("mode") {
                    return Err(A::Error::missing_field("mode"));
                }
                let mode = map.next_value()?;
                if map.next_key::<String>()?.is_some() {
                    return Err(A::Error::custom("Expected exactly one mode field"));
                }
                Ok(Update { mode })
            }
        }
        deserializer.deserialize_map(PolicyRequest)
    }
}

fn database_error(error: impl std::fmt::Display) -> AppError {
    tracing::error!("HA policy database error: {error}");
    AppError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "HA policy database unavailable".into(),
    )
}

fn read(db: &Connection, id: &str) -> Result<Policy, AppError> {
    Policy::load(db, id)
        .map_err(database_error)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "VM not found".into()))
}

fn status(id: &str, p: &Policy) -> Json<Value> {
    let mirror = p.blockers(Mode::RamMirror);
    let mut blockers = match p.mode {
        None => vec!["Unknown HA policy, automatic recovery blocked".into()],
        Some(Mode::RamMirror) => mirror.clone(),
        Some(Mode::Restart) => {
            let mut reasons = p.blockers(Mode::Restart);
            reasons.push(crate::engine::ha::fencing::UNAVAILABLE.into());
            reasons
        }
        Some(mode) => p.blockers(mode),
    };
    if p.mode
        .is_some_and(|mode| (mode != Mode::Off) != p.protected)
    {
        blockers.push("VM protection state disagrees with HA mode".into());
    }
    if p.recovery_needs_review {
        blockers.push(
            "HA activation uncertain. Verify both hosts and storage ownership before retrying."
                .into(),
        );
    } else if p.busy {
        blockers.push("VM operation pending, running or awaiting review".into())
    }
    Json(json!({
        "vm_id":id,"mode":p.mode,"updated_at":p.updated_at,
        "source":if p.updated_at.is_some() {"policy"}else{"legacy"},
        "ha_protected":p.protected,"cluster_ha_enabled":p.cluster_enabled,"host_monitoring":p.monitoring,
        "recovery_needs_review":p.recovery_needs_review,
        "blockers":blockers,"ram_mirror":{"available":mirror.is_empty(),"blockers":mirror},
    }))
}

pub async fn get(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    require_admin(&user)?;
    let db = state.db.lock().map_err(database_error)?;
    Ok(status(&id, &read(&db, &id)?))
}

pub async fn update(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<Update>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_admin(&user)?;
    let _operation =
        VmOperation::acquire(&state, &id).map_err(|e| AppError(StatusCode::CONFLICT, e))?;
    let mut db = state.db.lock().map_err(database_error)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(database_error)?;
    let current = read(&tx, &id)?;
    let mut blockers = current.blockers(body.mode);
    if current.busy {
        blockers.push("VM operation pending, running or awaiting review".into())
    }
    let accepted = blockers.is_empty();
    if accepted {
        tx.execute(
            "INSERT INTO vm_ha_policy(vm_id,mode) VALUES(?1,?2)
            ON CONFLICT(vm_id) DO UPDATE SET mode=excluded.mode,updated_at=datetime('now')",
            params![id, body.mode.name()],
        )
        .map_err(database_error)?;
        tx.execute(
            "UPDATE vms SET ha_protected=?1,updated_at=datetime('now') WHERE id=?2",
            params![body.mode != Mode::Off, id],
        )
        .map_err(database_error)?;
    }
    // AuditService::log intentionally ignores insert failures. Policy changes
    // must instead roll back together with a missing audit record.
    let action = if accepted {
        "vm.ha.update"
    } else {
        "vm.ha.rejected"
    };
    let details =
        json!({"previous_mode":current.mode,"requested_mode":body.mode,"blockers":blockers});
    let logged = tx
        .execute(
            "INSERT INTO audit_log(user_id,action,target_type,target_id,details)
        VALUES(?1,?2,'vm',?3,?4)",
            params![user.id, action, id, details.to_string()],
        )
        .map_err(database_error)?;
    if logged != 1 {
        return Err(database_error("Missing audit record"));
    }
    let response = if accepted {
        let saved = read(&tx, &id)?;
        if saved.updated_at.is_none()
            || saved.mode != Some(body.mode)
            || saved.protected != (body.mode != Mode::Off)
        {
            return Err(database_error("HA policy write not confirmed"));
        }
        (StatusCode::OK, status(&id, &saved))
    } else {
        (
            StatusCode::CONFLICT,
            Json(
                json!({"error":"HA policy change blocked; existing mode unchanged",
            "vm_id":id,"mode":current.mode,"requested_mode":body.mode,"blockers":blockers}),
            ),
        )
    };
    tx.commit().map_err(database_error)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ha::tests::fixture;

    fn user(role: &str) -> AuthUser {
        AuthUser {
            id: 1,
            username: "test".into(),
            role: role.into(),
        }
    }

    async fn put(
        state: &Arc<ClusterState>,
        mode: Mode,
    ) -> Result<(StatusCode, Json<Value>), AppError> {
        update(
            State(state.clone()),
            user("admin"),
            Path("vm".into()),
            Json(Update { mode }),
        )
        .await
    }

    async fn read_status(state: &Arc<ClusterState>) -> Value {
        get(State(state.clone()), user("admin"), Path("vm".into()))
            .await
            .unwrap_or_else(|e| panic!("{}", e.1))
            .0
    }

    #[tokio::test]
    async fn routed_requests_enforce_auth_and_keep_blocked_policy_unchanged() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let mut state = fixture().0;
        state.jwt_secret = "in-memory-test-only".into();
        let token =
            crate::auth::jwt::create_access_token(1, "admin", "admin", &state.jwt_secret, 1)
                .unwrap();
        let app = crate::api::router().with_state(Arc::new(state));
        let path = "/api/vms/vm/ha";
        let anonymous = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        for (method, body, expected) in [
            ("PUT", r#"{"mode":"off"}"#, StatusCode::OK),
            ("PUT", r#"{"mode":"ram_mirror"}"#, StatusCode::CONFLICT),
            ("GET", "", StatusCode::OK),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), expected);
            let data = to_bytes(response.into_body(), 65536).await.unwrap();
            let json: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(json["mode"], "off");
        }
    }

    #[test]
    fn only_exact_mode_is_accepted() {
        for raw in [
            r#"{}"#,
            r#"["off"]"#,
            r#""restart""#,
            r#"{"mode":null}"#,
            r#"{"mode":"Restart"}"#,
            r#"{"mode":{"off":null}}"#,
            r#"{"mode":"unknown"}"#,
            r#"{"mode":"restart","mode":"off"}"#,
            r#"{"mode":"ram_mirror","quorum":true}"#,
        ] {
            assert!(serde_json::from_str::<Update>(raw).is_err(), "{raw}");
        }
        for mode in [Mode::Off, Mode::Restart, Mode::RamMirror] {
            assert_eq!(
                serde_json::from_value::<Update>(json!({"mode":mode}))
                    .unwrap()
                    .mode,
                mode
            );
        }
    }

    #[tokio::test]
    async fn admin_only_and_exclusive_changes() {
        let state = Arc::new(fixture().0);
        for role in ["operator", "viewer"] {
            assert_eq!(
                get(State(state.clone()), user(role), Path("vm".into()))
                    .await
                    .err()
                    .unwrap()
                    .0,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                update(
                    State(state.clone()),
                    user(role),
                    Path("vm".into()),
                    Json(Update { mode: Mode::Off })
                )
                .await
                .err()
                .unwrap()
                .0,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            get(State(state.clone()), user("admin"), Path("missing".into()))
                .await
                .err()
                .unwrap()
                .0,
            StatusCode::NOT_FOUND
        );
        let guard = VmOperation::acquire(&state, "vm").unwrap();
        assert_eq!(
            put(&state, Mode::Off).await.err().unwrap().0,
            StatusCode::CONFLICT
        );
        assert_eq!(read_status(&state).await["source"], "legacy");
        drop(guard);
        state
            .db
            .lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO migrations(vm_id,vm_name,source_host_id,target_host_id,status)
            VALUES('vm','guest','a','b','needs_review')",
            )
            .unwrap();
        assert_eq!(
            put(&state, Mode::Off).await.err().unwrap().0,
            StatusCode::CONFLICT
        );
        assert!(!state.active_vms.contains("vm"));
    }

    #[tokio::test]
    async fn stored_policy_survives_config_replacement_and_blocked_mirror() {
        let state = Arc::new(fixture().0);
        assert_eq!(read_status(&state).await["mode"], "restart");
        for mode in [Mode::Off, Mode::Restart] {
            let (code, Json(body)) = put(&state, mode)
                .await
                .unwrap_or_else(|e| panic!("{}", e.1));
            assert_eq!(code, StatusCode::OK);
            assert_eq!(body["source"], "policy");
            assert_eq!(body["mode"], mode.name());
            assert_eq!(body["ha_protected"], mode != Mode::Off);
            assert!(body["updated_at"].is_string());
            state
                .db
                .lock()
                .unwrap()
                .execute_batch(
                    "UPDATE vms SET config_json=json_set(config_json,
                '$.ha_mode','ram_mirror','$.fenced',1,'$.quorum',1,'$.synced',1)",
                )
                .unwrap();
            let (code, Json(rejected)) = put(&state, Mode::RamMirror)
                .await
                .unwrap_or_else(|e| panic!("{}", e.1));
            assert_eq!(code, StatusCode::CONFLICT);
            assert_eq!(rejected["mode"], mode.name());
            assert_eq!(rejected["requested_mode"], "ram_mirror");
            let current = read_status(&state).await;
            assert_eq!(current["mode"], mode.name());
            assert_eq!(body["blockers"], current["blockers"]);
            if mode == Mode::Restart {
                assert!(current["blockers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|b| b == crate::engine::ha::fencing::UNAVAILABLE));
            } else {
                assert_eq!(current["blockers"], json!([]));
            }
            assert_eq!(current["ram_mirror"]["available"], false);
            assert_eq!(current["ram_mirror"]["blockers"], rejected["blockers"]);
            for message in [
                "slot 0",
                "slot 1",
                "quorum",
                "writer",
                "fencing",
                "remote generation",
                "CPU",
                "devices",
            ] {
                assert!(rejected["blockers"].to_string().contains(message));
            }
        }
        let db = state.db.lock().unwrap();
        let log = crate::services::audit::AuditService::recent(&db, 10).unwrap();
        assert_eq!(log.len(), 4);
        assert_eq!(log[0].action, "vm.ha.rejected");
        assert_eq!(log[1].action, "vm.ha.update");
        assert_eq!(log[1].user_id, Some(1));
        assert_eq!(log[1].target_id.as_deref(), Some("vm"));
    }

    #[tokio::test]
    async fn disabled_cluster_blocks_activation_and_existing_mirror_stays_blocked() {
        let state = Arc::new(fixture().0);
        state
            .db
            .lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror');
            UPDATE clusters SET ha_enabled=0 WHERE id='c'",
            )
            .unwrap();
        let current = read_status(&state).await;
        assert_eq!(current["mode"], "ram_mirror");
        assert_eq!(current["cluster_ha_enabled"], false);
        assert!(current["blockers"].to_string().contains("fencing"));
        let (code, Json(body)) = put(&state, Mode::Restart)
            .await
            .unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(body["mode"], "ram_mirror");
        assert_eq!(read_status(&state).await["mode"], "ram_mirror");
        let (code, Json(body)) = put(&state, Mode::Off)
            .await
            .unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["mode"], "off");
    }

    #[tokio::test]
    async fn audit_failure_rolls_back_policy_and_inventory() {
        let state = Arc::new(fixture().0);
        state
            .db
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_log BEFORE INSERT ON audit_log
            BEGIN SELECT RAISE(ABORT,'audit unavailable'); END",
            )
            .unwrap();
        assert_eq!(
            put(&state, Mode::Off).await.err().unwrap().0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        let current = read_status(&state).await;
        assert_eq!(current["source"], "legacy");
        assert_eq!(current["ha_protected"], true);
        assert!(state.active_vms.is_empty());
    }
}
