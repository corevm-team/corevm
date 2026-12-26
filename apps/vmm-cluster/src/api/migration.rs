//! Migration API — trigger VM migration between hosts.

use crate::auth::middleware::{require_operator, AppError, AuthUser};
use crate::services::audit::AuditService;
use crate::state::ClusterState;
use axum::http::StatusCode;
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize, Default)]
enum ColdOnly {
    #[default]
    #[serde(rename = "cold")]
    Cold,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MigrateRequest {
    pub target_host_id: String,
    #[serde(default)]
    #[serde(rename = "migration_type")]
    _kind: ColdOnly,
}

/// POST /api/vms/{id}/migrate — Migrate a VM to another host.
pub async fn migrate(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(vm_id): Path<String>,
    Json(body): Json<MigrateRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_operator(&user)?;
    let job = crate::services::migration::MigrationService::reserve(
        &state,
        &vm_id,
        Some(&body.target_host_id),
        None,
        Some(user.id),
        None,
    )
    .map_err(|e| AppError(StatusCode::CONFLICT, e))?;
    if let Ok(db) = state.db.lock() {
        AuditService::log(
            &db,
            user.id,
            "vm.migrate.requested",
            "vm",
            &vm_id,
            Some(&job.task),
        );
    }
    let task = job.task.clone();
    tokio::spawn(job.run(state));
    Ok(Json(
        serde_json::json!({"ok": true, "action": "migration_started", "task_id":task, "migration_type":"cold"}),
    ))
}

#[test]
fn live_requests_never_fall_back_to_cold() {
    let parse = |value| serde_json::from_value::<MigrateRequest>(value);
    assert!(parse(serde_json::json!({"target_host_id":"b"})).is_ok());
    assert!(parse(serde_json::json!({"target_host_id":"b","migration_type":"cold"})).is_ok());
    assert!(parse(serde_json::json!({"target_host_id":"b","migration_type":"live"})).is_err());
    assert!(parse(serde_json::json!({"target_host_id":"b","live":true})).is_err());
}

#[derive(Deserialize)]
struct TaskLink {
    migration_id: i64,
    migration_type: String,
    source_host: String,
    target_host: String,
}

#[derive(PartialEq, Eq, serde::Serialize)]
struct Checkpoint {
    task_id: String,
    task_status: String,
    progress_pct: i32,
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    id: i64,
    status: String,
    source: String,
    target: String,
    owner: Option<String>,
    cluster: String,
    active: bool,
    open_count: i64,
    task: Option<Checkpoint>,
}

impl Snapshot {
    // These are durable checkpoints from Migration::handoff, not estimates
    // based on the current hosts, task error strings or elapsed time.
    fn last_confirmed_step(&self) -> Option<&'static str> {
        let task = self.task.as_ref()?;
        match (self.status.as_str(), task.task_status.as_str()) {
            ("completed", "completed") if task.progress_pct == 100 => {
                return Some("source_retired")
            }
            ("in_progress", "running") | ("failed" | "needs_review", "failed") => {}
            _ => return None,
        }
        match task.progress_pct {
            0 => Some("reserved"),
            20 => Some("preflight_complete"),
            45 => Some("source_stopped"),
            75 => Some("target_assigned"),
            _ => None,
        }
    }
}

fn db_unavailable(_: impl std::fmt::Display) -> AppError {
    AppError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Migration inventory unavailable".into(),
    )
}

fn snapshot(state: &ClusterState, vm: &str) -> Result<Snapshot, AppError> {
    use rusqlite::OptionalExtension;
    let db = state.db.lock().map_err(db_unavailable)?;
    let sql = "SELECT m.id,m.status,m.source_host_id,m.target_host_id,v.host_id,v.cluster_id,
                      (SELECT count(*) FROM migrations WHERE vm_id=?1
                       AND status IN ('pending','in_progress','needs_review'))
               FROM migrations m JOIN vms v ON v.id=m.vm_id
               WHERE m.vm_id=?1 AND m.migration_type='cold'
               ORDER BY (m.status IN ('pending','in_progress','needs_review')) DESC, m.id DESC
               LIMIT 1";
    let mut record = db
        .query_row(sql, [vm], |r| {
            Ok(Snapshot {
                id: r.get(0)?,
                status: r.get(1)?,
                source: r.get(2)?,
                target: r.get(3)?,
                owner: r.get(4)?,
                cluster: r.get(5)?,
                active: state.active_vms.contains(vm),
                open_count: r.get(6)?,
                task: None,
            })
        })
        .optional()
        .map_err(db_unavailable)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "No cold migration for VM".into()))?;
    let open = matches!(
        record.status.as_str(),
        "pending" | "in_progress" | "needs_review"
    );
    if record.source == record.target || record.open_count != i64::from(open) {
        return Err(AppError(
            StatusCode::CONFLICT,
            "Ambiguous migration records".into(),
        ));
    }
    // A previous migration of the same VM can have identical endpoints.
    // Only the exact migration ID in the task details binds the two rows.
    let mut stmt = db
        .prepare(
            "SELECT id,status,progress_pct,details_json FROM tasks
         WHERE target_type='vm' AND target_id=?1 AND task_type='vm.migrate'",
        )
        .map_err(db_unavailable)?;
    let mut rows = stmt.query([vm]).map_err(db_unavailable)?;
    while let Some(row) = rows.next().map_err(db_unavailable)? {
        let Some(details) = row.get::<_, Option<String>>(3).map_err(db_unavailable)? else {
            continue;
        };
        let Ok(link) = serde_json::from_str::<TaskLink>(&details) else {
            continue;
        };
        if link.migration_id != record.id {
            continue;
        }
        if record.task.is_some()
            || link.source_host != record.source
            || link.target_host != record.target
            || link.migration_type != "cold"
        {
            record.task = None;
            break;
        }
        record.task = Some(Checkpoint {
            task_id: row.get(0).map_err(db_unavailable)?,
            task_status: row.get(1).map_err(db_unavailable)?,
            progress_pct: row.get(2).map_err(db_unavailable)?,
        });
    }
    Ok(record)
}

async fn probe(
    state: &ClusterState,
    cluster: &str,
    node: &str,
    vm: &str,
) -> Result<vmm_core::cluster::ColdStatus, &'static str> {
    let client = {
        let db = state.db.lock().map_err(|_| "inventory_unavailable")?;
        let conn = state.nodes.get(node).ok_or("not_connected")?;
        let matches: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM hosts WHERE id=?1 AND cluster_id=?2
             AND address=?3 AND agent_token=?4)",
                [node, cluster, &conn.address, &conn.agent_token],
                |r| r.get(0),
            )
            .map_err(|_| "inventory_unavailable")?;
        if !matches || conn.node_id != node || conn.agent_token.is_empty() {
            return Err("identity_mismatch");
        }
        crate::node_client::NodeClient::for_migration(&conn.address, &conn.agent_token)
            .map_err(|_| "client_unavailable")?
    };
    client.cold_status(node, vm).await
}

fn side(
    host: &str,
    task: Option<&Checkpoint>,
    result: Result<vmm_core::cluster::ColdStatus, &'static str>,
) -> serde_json::Value {
    use serde_json::json;
    use vmm_core::cluster::ColdFence;
    match result {
        Err(error) => {
            json!({"host_id":host,"observation":null,"error":error,"fence_matches_task":null})
        }
        Ok(observation) => {
            let matches = match (&observation.fence, task) {
                (ColdFence::Held { task }, Some(link)) => Some(*task == link.task_id),
                _ => None,
            };
            json!({"host_id":host,"observation":observation,"error":null,"fence_matches_task":matches})
        }
    }
}

/// GET /api/vms/{id}/migration/status. Observation must remain possible
/// while VmOperation blocks all mutations, including after a restart.
pub async fn status(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(vm): Path<String>,
) -> Result<impl axum::response::IntoResponse, AppError> {
    require_operator(&user)?;
    let record = snapshot(&state, &vm)?;
    let (source, target) = tokio::join!(
        probe(&state, &record.cluster, &record.source, &vm),
        probe(&state, &record.cluster, &record.target, &vm)
    );
    if record != snapshot(&state, &vm)? {
        return Err(AppError(
            StatusCode::CONFLICT,
            "Migration changed during inspection".into(),
        ));
    }
    let body = serde_json::json!({
        "vm_id":vm,"migration_id":record.id,"migration_type":"cold",
        "status":record.status,"owner_host_id":record.owner,
        "migration_blocked":record.open_count>0,"vm_operation_active":record.active,
        "task":record.task,"last_confirmed_step":record.last_confirmed_step(),
        "source":side(&record.source,record.task.as_ref(),source),
        "target":side(&record.target,record.task.as_ref(),target),
    });
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    ))
}

#[cfg(test)]
mod diagnosis_tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
        routing::get,
        Router,
    };
    use serde_json::Value;
    use tower::ServiceExt;
    use vmm_core::cluster::{ColdFence, ColdRuntime, ColdStatus};

    fn fixture() -> Arc<ClusterState> {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db.execute_batch(
            r#"
            INSERT INTO clusters(id,name) VALUES('c','diagnosis');
            INSERT INTO hosts(id,hostname,address,cluster_id,agent_token)
            VALUES('a','a','a','c','secret-token'),('b','b','b','c','secret-token');
            INSERT INTO vms(id,name,cluster_id,host_id,config_json)
            VALUES('v','vm','c','b','{"secret":"not-public"}');
            INSERT INTO migrations(id,vm_id,vm_name,source_host_id,target_host_id,status,error)
            VALUES(4,'v','vm','a','b','needs_review','private-agent-error'),
                  (5,'v','vm','a','b','completed',NULL);
            INSERT INTO tasks(id,task_type,target_type,target_id,status,progress_pct,details_json)
            VALUES ('task','vm.migrate','vm','v','failed',75,
                '{"migration_id":4,"source_host":"a","target_host":"b","migration_type":"cold"}'),
                ('other','vm.migrate','vm','v','completed',100,
                '{"migration_id":5,"source_host":"a","target_host":"b","migration_type":"cold"}'),
                ('legacy','vm.migrate','vm','v','failed',45,'bad json');
        "#,
        )
        .unwrap();
        Arc::new(ClusterState {
            active_vms: Default::default(),
            nodes: Default::default(),
            db: std::sync::Mutex::new(db),
            config: Default::default(),
            jwt_secret: "diagnosis-test-secret".into(),
            started_at: std::time::Instant::now(),
            discovery: Arc::new(crate::engine::discovery::DiscoveryStore::new()),
            san_health: Default::default(),
        })
    }

    #[tokio::test]
    async fn diagnosis_route_is_authenticated_read_only_and_tolerates_missing_agents() {
        let state = fixture();
        state
            .db
            .lock()
            .unwrap()
            .execute_batch("PRAGMA query_only=ON")
            .unwrap();
        state.active_vms.insert("v".into());
        let app = Router::new()
            .route("/api/vms/{id}/migration/status", get(status))
            .with_state(state.clone());
        for (role, id, expected) in [
            ("", "v", StatusCode::UNAUTHORIZED),
            ("viewer", "v", StatusCode::FORBIDDEN),
            ("admin", "missing", StatusCode::NOT_FOUND),
            ("operator", "v", StatusCode::OK),
        ] {
            let mut request = Request::get(format!("/api/vms/{id}/migration/status"));
            if !role.is_empty() {
                let token =
                    crate::auth::jwt::create_access_token(1, role, role, &state.jwt_secret, 1)
                        .unwrap();
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            if expected != StatusCode::OK {
                continue;
            }
            assert_eq!(response.headers()["cache-control"], "no-store");
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            let data: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(data["migration_id"], 4);
            assert_eq!(data["task"]["task_id"], "task");
            assert_eq!(data["owner_host_id"], "b");
            assert_eq!(data["last_confirmed_step"], "target_assigned");
            assert_eq!(data["migration_blocked"], true);
            assert_eq!(data["vm_operation_active"], true);
            for host in ["source", "target"] {
                assert!(data[host]["observation"].is_null());
                assert_eq!(data[host]["error"], "not_connected");
            }
            for secret in ["secret-token", "not-public", "private-agent-error"] {
                assert!(!data.to_string().contains(secret));
            }
        }
        assert!(state.active_vms.contains("v"));
    }

    #[test]
    fn diagnosis_never_infers_a_step_from_unrelated_or_ambiguous_tasks() {
        let state = fixture();
        let change = |sql| state.db.lock().unwrap().execute_batch(sql).unwrap();
        let load = || snapshot(&state, "v").unwrap_or_else(|e| panic!("{}", e.1));
        change(
            "UPDATE migrations SET status='in_progress' WHERE id=4;
            UPDATE tasks SET status='running',progress_pct=45 WHERE id='task'",
        );
        let before = load();
        assert_eq!(before.last_confirmed_step(), Some("source_stopped"));
        change("UPDATE tasks SET progress_pct=76 WHERE id='task'");
        assert!(before != load());
        assert_eq!(load().last_confirmed_step(), None);
        change("UPDATE tasks SET details_json=(SELECT details_json FROM tasks WHERE id='task') WHERE id='other'");
        assert!(load().task.is_none());
        change("DELETE FROM tasks WHERE id!='legacy'");
        assert_eq!(load().last_confirmed_step(), None);
        change("UPDATE migrations SET status='needs_review' WHERE id=5");
        assert!(matches!(
            snapshot(&state, "v"),
            Err(AppError(StatusCode::CONFLICT, _))
        ));
    }

    #[test]
    fn diagnosis_distinguishes_held_foreign_and_unknown_fences() {
        let task = Checkpoint {
            task_id: "task".into(),
            task_status: "failed".into(),
            progress_pct: 45,
        };
        for (fence, expected) in [
            (
                ColdFence::Held {
                    task: "task".into(),
                },
                Value::Bool(true),
            ),
            (
                ColdFence::Held {
                    task: "other".into(),
                },
                Value::Bool(false),
            ),
            (ColdFence::Unknown, Value::Null),
            (ColdFence::Clear, Value::Null),
        ] {
            let observation = ColdStatus {
                node: "a".into(),
                vm: "v".into(),
                defined: true,
                runtime: ColdRuntime::Stopped,
                fence,
            };
            let source = side("a", Some(&task), Ok(observation));
            assert_eq!(source["fence_matches_task"], expected);
            assert_eq!(source["observation"]["runtime"], "stopped");
        }
    }
}
