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
    if p.orphaned_restart {
        blockers.push(
            "Restart reservation unresolved. Verify the activation and storage ownership before retrying."
                .into(),
        );
    }
    if p.activation_review {
        blockers.push(
            "HA activation uncertain. Verify both hosts and storage ownership before retrying."
                .into(),
        );
    } else if p.busy && !p.orphaned_restart {
        blockers.push("VM operation pending, running or awaiting review".into())
    }
    Json(json!({
        "vm_id":id,"mode":p.mode,"updated_at":p.updated_at,
        "source":if p.updated_at.is_some() {"policy"}else{"legacy"},
        "ha_protected":p.protected,"cluster_ha_enabled":p.cluster_enabled,"host_monitoring":p.monitoring,
        "recovery_needs_review":p.recovery_needs_review,
        "activation_review":p.activation_review,
        "blockers":blockers,"missing_evidence":p.evidence_gaps(p.mode),
        "ram_mirror":{"available":mirror.is_empty(),"blockers":mirror,
            "missing_evidence":p.evidence_gaps(Some(Mode::RamMirror))},
    }))
}

// Release records only the dispatch boundary, never proof of delivery.
fn ram_review_phase(db: &Connection, vm: &str) -> rusqlite::Result<Option<&'static str>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Review {
        phase: String,
        operation: String,
        vm_id: String,
        target_host: String,
    }
    #[derive(Deserialize)]
    struct Selection {
        target_host: String,
        ram_review: Review,
    }

    let mut stmt = db.prepare_cached(
        "SELECT CASE WHEN task_type='vm.ha_restore' AND status='needs_review' THEN id END,
                details_json FROM tasks WHERE target_type='vm' AND target_id=?1
           AND task_type IN ('vm.ha_restore','vm.ha_restart')
           AND status IN ('running','needs_review') LIMIT 2",
    )?;
    let mut rows = stmt.query([vm])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (Ok(id), Ok(raw)) = (row.get::<_, String>(0), row.get::<_, String>(1)) else {
        return Ok(None);
    };
    if rows.next()?.is_some() || id.trim().is_empty() {
        return Ok(None);
    }
    // Require objects and decode original bytes to reject duplicate fields.
    let Ok(shape) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    if !shape["ram_review"].is_object() {
        return Ok(None);
    }
    let Ok(selected) = serde_json::from_str::<Selection>(&raw) else {
        return Ok(None);
    };
    let review = selected.ram_review;
    Ok((review.phase == "activation_sent"
        && review.operation == id
        && review.vm_id == vm
        && !selected.target_host.trim().is_empty()
        && review.target_host == selected.target_host)
        .then_some("activation_sent"))
}

pub async fn get(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    require_admin(&user)?;
    let mut db = state.db.lock().map_err(database_error)?;
    let snapshot = db.savepoint().map_err(database_error)?;
    let mut policy = read(&snapshot, &id)?;
    if policy.recovery_running && !state.active_vms.contains(&id) {
        policy.activation_review = true;
        policy.recovery_needs_review = true;
    }
    let phase = if policy.activation_review {
        ram_review_phase(&snapshot, &id).map_err(database_error)?
    } else {
        None
    };
    snapshot.commit().map_err(database_error)?;
    let mut response = status(&id, &policy);
    response.0["ram_review_phase"] = json!(phase);
    Ok(response)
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
            "vm_id":id,"mode":current.mode,"requested_mode":body.mode,"blockers":blockers,
            "missing_evidence":current.evidence_gaps(Some(body.mode))}),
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
            let evidence = if expected == StatusCode::CONFLICT {
                assert_eq!(json["requested_mode"], "ram_mirror");
                &json["missing_evidence"]
            } else {
                assert_eq!(json["missing_evidence"], json!([]));
                assert_eq!(json["ram_mirror"]["available"], false);
                &json["ram_mirror"]["missing_evidence"]
            };
            assert_eq!(
                *evidence,
                json!([
                    {"code":"quorum","role":"cluster"},
                    {"code":"host_fence","role":"source","host_id":"a"},
                    {"code":"atomic_activation","role":"target","host_id":null},
                    {"code":"consistent_checkpoint","role":"source","host_id":"a"},
                    {"code":"exclusive_writer","role":"target","host_id":null,"slot":0},
                    {"code":"coresan_identity","role":"source","host_id":"a","slot":0},
                    {"code":"remote_generation","role":"target","host_id":null,"slot":0},
                    {"code":"receipt_verify","role":"target","host_id":null,"slot":0},
                    {"code":"exclusive_writer","role":"target","host_id":null,"slot":1},
                    {"code":"coresan_identity","role":"source","host_id":"a","slot":1},
                    {"code":"remote_generation","role":"target","host_id":null,"slot":1},
                    {"code":"receipt_verify","role":"target","host_id":null,"slot":1}
                ])
            );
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

    #[tokio::test]
    async fn evidence_gaps_identify_sparse_disks_and_orphaned_target_without_paths() {
        let (state, _) = fixture();
        let state = Arc::new(state);
        state.db.lock().unwrap().execute_batch(r#"
            UPDATE vms SET config_json='{"ram_mb":1024,"disk_images":["/private/a","","/private/b"]}';
        "#).unwrap();
        let (_, Json(rejected)) = put(&state, Mode::RamMirror)
            .await
            .unwrap_or_else(|e| panic!("{}", e.1));
        let before = read_status(&state).await;
        assert_eq!(
            before["ram_mirror"]["missing_evidence"],
            rejected["missing_evidence"]
        );
        assert!(rejected["missing_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["role"] == "target" && g["host_id"].is_null()));
        state.db.lock().unwrap().execute_batch(r#"
            INSERT INTO tasks(id,task_type,target_type,target_id,status,details_json)
            VALUES('old','vm.ha_restart','vm','vm','running','{"source_host":"a","target_host":"c","secret":"private"}');
        "#).unwrap();
        let status = read_status(&state).await;
        assert_eq!(status["recovery_needs_review"], true);
        assert!(!status.to_string().contains("private"));
        let gaps = status["ram_mirror"]["missing_evidence"].as_array().unwrap();
        assert!(gaps
            .iter()
            .any(|g| g["code"] == "host_fence" && g["host_id"] == "a"));
        assert!(!gaps.iter().any(|g| g["slot"] == 1));
        for slot in [0, 2] {
            assert!(gaps.iter().any(|g| g["slot"] == slot
                && g["code"] == "receipt_verify"
                && g["host_id"] == "c"));
        }
    }

    #[tokio::test]
    async fn malformed_slots_do_not_hide_other_disks_or_permit_a_policy_change() {
        let state = Arc::new(fixture().0);
        state.db.lock().unwrap().execute_batch(r#"
            INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror');
            UPDATE vms SET config_json='{"ram_mb":1024,"disk_images":["/secret/a","/secret/a",null,"","/vmm/san/demo/secret-b","/secret/c"]}';
        "#).unwrap();
        let status = read_status(&state).await;
        assert_eq!(status["ram_mirror"]["available"], false);
        assert!(!status.to_string().contains("secret"));
        let gaps = status["missing_evidence"].as_array().unwrap();
        let slots: Vec<_> = gaps
            .iter()
            .filter(|g| g["code"] == "disk_inventory")
            .map(|g| g["slot"].as_u64().unwrap())
            .collect();
        assert_eq!(slots, [0, 1, 2, 5]);
        assert!(!gaps.iter().any(|g| g["slot"] == 3));
        assert!(gaps
            .iter()
            .any(|g| g["code"] == "receipt_verify" && g["slot"] == 4));
        for mode in [Mode::Restart, Mode::RamMirror] {
            let (code, Json(body)) = put(&state, mode)
                .await
                .unwrap_or_else(|e| panic!("{}", e.1));
            assert_eq!(code, StatusCode::CONFLICT);
            assert_eq!(body["mode"], "ram_mirror");
            assert!(body["missing_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["code"] == "disk_inventory" && g["slot"] == 2));
        }
        assert_eq!(read_status(&state).await["mode"], "ram_mirror");
    }

    #[tokio::test]
    async fn ambiguous_unregistered_or_cross_cluster_tasks_never_name_a_target() {
        let state = Arc::new(fixture().0);
        state
            .db
            .lock()
            .unwrap()
            .execute_batch(
                "
            INSERT INTO tasks(id,task_type,target_type,target_id,status)
            VALUES('old','vm.ha_restart','vm','vm','needs_review')",
            )
            .unwrap();
        for raw in [
            r#"{"source_host":"a","target_host":"d"}"#,
            r#"{"source_host":"b","target_host":"c"}"#,
            r#"{"source_host":"a","target_host":"a"}"#,
            r#"{"source_host":"a","target_host":"unknown"}"#,
            r#"{"source_host":"a","target_host":"c","target_host":"b"}"#,
            r#"["a","c"]"#,
            "malformed",
        ] {
            state
                .db
                .lock()
                .unwrap()
                .execute("UPDATE tasks SET details_json=?1", [raw])
                .unwrap();
            let status = read_status(&state).await;
            assert_eq!(status["recovery_needs_review"], true);
            let gaps = status["missing_evidence"].as_array().unwrap();
            assert!(gaps.iter().any(|g| g["role"] == "target"));
            assert!(
                gaps.iter()
                    .filter(|g| g["role"] == "target")
                    .all(|g| g["host_id"].is_null()),
                "{raw}"
            );
        }
        state.db.lock().unwrap().execute_batch(r#"
            INSERT INTO tasks(id,task_type,target_type,target_id,status) VALUES('other','vm.ha_restore','vm','vm','running');
            UPDATE tasks SET details_json='{"source_host":"a","target_host":"b"}';
        "#).unwrap();
        let status = read_status(&state).await;
        assert!(status["missing_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .all(|g| g["host_id"] != "b"));
    }

    #[tokio::test]
    async fn read_only_status_distinguishes_restart_task_loss_per_vm() {
        let state = Arc::new(fixture().0);
        {
            let db = state.db.lock().unwrap();
            db.execute_batch(
                "INSERT INTO vms(id,name,cluster_id,host_id,state,config_json)
                 SELECT 'other','other','c','a',state,config_json FROM vms WHERE id='vm';
                 CREATE TABLE ha_restart_reservations(
                   operation TEXT PRIMARY KEY,vm_id TEXT,target_host_id TEXT,completed INTEGER);
                 INSERT INTO ha_restart_reservations VALUES
                   ('private-operation','vm','private-target',0),
                   ('closed','other','private-host',1);
                 CREATE TABLE ha_generation_history(volume TEXT,object_id TEXT,operation TEXT);
                 INSERT INTO ha_generation_history VALUES('','other','missing-restore');
                 PRAGMA query_only=ON;",
            )
            .unwrap();
        }
        let before = state.db.lock().unwrap().total_changes();
        for (vm, restart) in [("vm", true), ("other", false)] {
            let status = get(State(state.clone()), user("admin"), Path(vm.into()))
                .await
                .unwrap_or_else(|e| panic!("{}", e.1))
                .0;
            assert_eq!(status["vm_id"], vm);
            assert_eq!(status["activation_review"], !restart);
            assert_eq!(status["recovery_needs_review"], true);
            assert!(!status.to_string().contains("private-"));
            assert!(!status.to_string().contains("missing-restore"));
            assert_eq!(
                status["blockers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|b| b.as_str().unwrap().contains("Restart reservation")),
                restart
            );
            for view in [&status, &status["ram_mirror"]] {
                assert_eq!(
                    view["missing_evidence"].as_array().unwrap().contains(
                        &json!({"code":"unresolved_restart_reservation","role":"cluster"})
                    ),
                    restart
                );
            }
        }
        assert_eq!(state.db.lock().unwrap().total_changes(), before);
    }

    #[tokio::test]
    async fn restart_hold_preserves_independent_activation_warning() {
        for activation in [
            "INSERT INTO tasks(id,task_type,target_type,target_id,status,details_json)
             VALUES('private-ram','vm.ha_restore','vm','vm','needs_review',
             '{\"target_hostname\":\"private-host\"}')",
            "CREATE TABLE ha_generation_history(volume TEXT,object_id TEXT,operation TEXT);
             INSERT INTO ha_generation_history VALUES('','vm','private-ram')",
        ] {
            let state = Arc::new(fixture().0);
            let before = {
                let db = state.db.lock().unwrap();
                db.execute_batch("CREATE TABLE ha_restart_reservations(
                     operation TEXT PRIMARY KEY,vm_id TEXT,target_host_id TEXT,completed INTEGER);
                     INSERT INTO ha_restart_reservations VALUES('private-op','vm','private-host',0);").unwrap();
                db.execute_batch(activation).unwrap();
                db.execute_batch("PRAGMA query_only=ON").unwrap();
                db.total_changes()
            };
            let status = read_status(&state).await;
            assert_eq!(status["recovery_needs_review"], true);
            assert_eq!(status["activation_review"], true);
            let reasons = status["blockers"].to_string();
            assert!(reasons.contains("Restart reservation unresolved"));
            assert!(reasons.contains("HA activation uncertain"));
            assert!(!status.to_string().contains("private-"));
            assert_eq!(state.db.lock().unwrap().total_changes(), before);
        }
    }

    #[tokio::test]
    async fn reassigned_running_operation_cannot_cover_restart_hold() {
        for (kind, target) in [
            ("vm.ha_restart", "other"),
            ("vm.migrate", "vm"),
            ("vm.ha_restore", "vm"),
        ] {
            let state = Arc::new(fixture().0);
            let before = {
                let db = state.db.lock().unwrap();
                db.execute_batch("CREATE TABLE ha_restart_reservations(
                     operation TEXT PRIMARY KEY,vm_id TEXT,target_host_id TEXT,completed INTEGER);
                     INSERT INTO ha_restart_reservations VALUES('private-op','vm','private-host',0);").unwrap();
                db.execute(
                    "INSERT INTO tasks(id,task_type,target_type,target_id,status)
                     VALUES('private-op',?1,'vm',?2,'running')",
                    params![kind, target],
                )
                .unwrap();
                db.execute_batch("PRAGMA query_only=ON").unwrap();
                assert!(crate::engine::ha::orphaned_reservation(&db, "vm").unwrap());
                db.total_changes()
            };
            let status = read_status(&state).await;
            assert_eq!(status["recovery_needs_review"], true);
            assert!(status["missing_evidence"]
                .as_array()
                .unwrap()
                .contains(&json!({"code":"unresolved_restart_reservation","role":"cluster"})));
            assert!(!status.to_string().contains("private-"));
            assert_eq!(state.db.lock().unwrap().total_changes(), before);
        }
    }
}
