//! Migration API — trigger VM migration between hosts.

use crate::auth::middleware::{require_operator, AppError, AuthUser};
use crate::services::audit::AuditService;
use crate::services::migration::{read_journal, Receipt};
use crate::state::ClusterState;
use axum::http::StatusCode;
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use std::sync::Arc;
use vmm_core::cluster::{ColdAction, ColdFence, ColdImageSlot, ColdRuntime, ColdStatus};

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

pub(super) fn reservation_conflict(
    error: String,
    vm_id: &str,
    target_host_id: &str,
) -> (StatusCode, Json<serde_json::Value>) {
    let mut body = serde_json::json!({
        "error": error, "vm_id": vm_id, "target_host_id": target_host_id
    });
    if error == crate::services::placement::MISSING_PROOF {
        body["code"] = "coresan_slot_proof_required".into();
    }
    (StatusCode::CONFLICT, Json(body))
}

/// POST /api/vms/{id}/migrate — Migrate a VM to another host.
pub async fn migrate(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Path(vm_id): Path<String>,
    Json(body): Json<MigrateRequest>,
) -> Result<Json<serde_json::Value>, axum::response::ErrorResponse> {
    require_operator(&user)?;
    let job = crate::services::migration::MigrationService::reserve(
        &state,
        &vm_id,
        Some(&body.target_host_id),
        None,
        Some(user.id),
        None,
    )
    .map_err(|error| reservation_conflict(error, &vm_id, &body.target_host_id))?;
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
    ack_journal_version: Option<u32>,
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

#[derive(PartialEq, Eq, serde::Serialize)]
#[serde(tag = "format", rename_all = "snake_case")]
enum Journal {
    Legacy,
    Unavailable,
    V1 { entries: Vec<Receipt> },
}

impl Journal {
    fn pending_step(&self) -> Option<&'static str> {
        match self {
            Self::V1 { entries } => entries.last()?.step.strip_suffix("_intent"),
            _ => None,
        }
    }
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
    ha_blocked: bool,
    firmware_blocker: Option<&'static str>,
    san_slots: Vec<ColdImageSlot>,
    storage_blocker: Option<String>,
    task: Option<Checkpoint>,
    journal: Journal,
}

impl Snapshot {
    // A dispatched request is not an acknowledgement. Progress percentages
    // are used only for legacy jobs which never had an ACK journal.
    fn last_confirmed_step(&self) -> Option<&'static str> {
        let task = self.task.as_ref()?;
        match &self.journal {
            Journal::Unavailable => return None,
            Journal::V1 { entries } => {
                return entries
                    .iter()
                    .rev()
                    .find(|r| !r.step.ends_with("_intent"))
                    .map(|r| r.step);
            }
            Journal::Legacy => {}
        }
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
                       AND status IN ('pending','in_progress','needs_review')),
                      EXISTS(SELECT 1 FROM tasks WHERE target_id=?1
                        AND task_type IN ('vm.ha_restart','vm.ha_restore')
                        AND status IN ('queued','pending','running','needs_review')),v.config_json
               FROM migrations m JOIN vms v ON v.id=m.vm_id
               WHERE m.vm_id=?1 AND m.migration_type='cold'
               ORDER BY (m.status IN ('pending','in_progress','needs_review')) DESC, m.id DESC
               LIMIT 1";
    let mut record = db
        .query_row(sql, [vm], |r| {
            let raw: String = r.get(8)?;
            let config = serde_json::from_str::<serde_json::Value>(&raw);
            let mut san_slots = Vec::new();
            let firmware_blocker = match config {
                Ok(ref config) if config.is_object() => {
                    if let Some(disks) = config["disk_images"].as_array() {
                        for (slot, disk) in disks.iter().enumerate() {
                            if disk.as_str().is_some_and(ColdImageSlot::uses_coresan) {
                                san_slots.push(ColdImageSlot::Disk(slot));
                            }
                        }
                    }
                    if config["iso_image"]
                        .as_str()
                        .is_some_and(ColdImageSlot::uses_coresan)
                    {
                        san_slots.push(ColdImageSlot::Iso);
                    }
                    crate::services::placement::check_firmware(config).err()
                }
                _ => Some("Cannot determine firmware from VM configuration"),
            };
            let storage_blocker = config.as_ref().ok().and_then(|cfg| {
                if firmware_blocker.is_some() {
                    return None;
                }
                vmm_core::cluster::cold_images(cfg).err()
            });
            Ok(Snapshot {
                storage_blocker,
                firmware_blocker,
                san_slots,
                id: r.get(0)?,
                status: r.get(1)?,
                source: r.get(2)?,
                target: r.get(3)?,
                owner: r.get(4)?,
                cluster: r.get(5)?,
                active: state.active_vms.contains(vm),
                open_count: r.get(6)?,
                ha_blocked: r.get(7)?,
                task: None,
                journal: Journal::Unavailable,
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
            record.journal = Journal::Unavailable;
            break;
        }
        let task_id: String = row.get(0).map_err(db_unavailable)?;
        record.journal = match link.ack_journal_version {
            None => Journal::Legacy,
            Some(1) => {
                match read_journal(&db, record.id, vm, &task_id, &record.source, &record.target) {
                    Ok(entries)
                        if !entries.is_empty()
                            && (record.status != "completed"
                                || entries.last().is_some_and(|e| e.step == "source_retired")) =>
                    {
                        Journal::V1 { entries }
                    }
                    _ => Journal::Unavailable,
                }
            }
            Some(_) => Journal::Unavailable,
        };
        record.task = Some(Checkpoint {
            task_id,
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
    client.cold_status(node, vm, None).await
}

type Observation = Result<ColdStatus, &'static str>;

// Local start eligibility describes the agent interlock only. Neither an
// absent agent nor a stopped VM after restart proves storage exclusivity.
fn local_start(obs: &Observation) -> &'static str {
    let Ok(o) = obs else { return "unknown" };
    match (&o.fence, o.defined, o.runtime) {
        (ColdFence::Held { .. }, _, _) => "fenced",
        (_, false, ColdRuntime::Absent) => "undefined",
        (_, true, ColdRuntime::Running | ColdRuntime::Paused | ColdRuntime::Stopping) => "active",
        (ColdFence::Clear, true, ColdRuntime::Stopped) => match o.writer_handoff_pending {
            Some(true) => "blocked",
            Some(false) => "possible",
            None => "unknown",
        },
        _ => "unknown",
    }
}

fn side(host: &str, task: Option<&Checkpoint>, result: &Observation) -> serde_json::Value {
    let observation = result.as_ref().ok();
    let matches = match (observation.map(|o| &o.fence), task) {
        (Some(ColdFence::Held { task }), Some(link)) => Some(*task == link.task_id),
        _ => None,
    };
    let receipt_matches = observation
        .and_then(|o| o.receipt.as_ref())
        .zip(task)
        .map(|(r, t)| r.task == t.task_id);
    let mut observation = observation.cloned();
    if let Some(obs) = &mut observation {
        obs.slot_binding = None;
    }
    serde_json::json!({"host_id":host,"observation":observation,"error":result.as_ref().err(),
        "fence_matches_task":matches,"receipt_matches_task":receipt_matches,"local_start":local_start(result)})
}

fn recovery(record: &Snapshot, source: &Observation, target: &Observation) -> serde_json::Value {
    use ColdRuntime::*;
    let mut checks = Vec::new();
    let mut check = |code: &str, host: Option<&str>| {
        checks.push(serde_json::json!({"code":code,"host_id":host}))
    };
    let unresolved = record.open_count > 0;
    let task = record.task.as_ref().map(|t| t.task_id.as_str());
    let confirmed = |step: &str| matches!(&record.journal,Journal::V1{entries} if entries.iter().any(|e|e.step==step));
    let assigned = confirmed("target_assigned");
    let retired = confirmed("source_retired");
    let expected_owner = if assigned {
        &record.target
    } else {
        &record.source
    };
    if record.active {
        check("wait_for_vm_operation", None);
    }
    if record.ha_blocked {
        check("inspect_ha_task", None);
    }
    if unresolved {
        check("verify_storage_writer_exclusion", None);
        check("verify_coresan_inventory", Some(&record.target));
    }
    if !matches!(record.journal, Journal::V1 { .. }) || task.is_none() {
        check("inspect_task_and_journal", None);
    } else if record.owner.as_ref() != Some(expected_owner) {
        check("reconcile_owner_with_journal", None);
    }
    if unresolved && !record.active && retired {
        check("inspect_unfinished_finalization", None);
    }
    if let Some(step) = record.journal.pending_step() {
        let (code, host) = match step {
            "install" => ("verify_install_receipt", &record.target),
            "retire" => ("verify_retire_receipt", &record.source),
            "fence" => ("verify_fence_receipt", &record.source),
            "start" => ("verify_target_runtime", &record.target),
            "stop" => ("verify_source_runtime", &record.source),
            "check_target" => ("verify_target_preflight", &record.target),
            _ => ("verify_source_preflight", &record.source),
        };
        check(code, Some(host));
    }
    let mut writers = 0;
    for (host, result, is_source) in [
        (&record.source, source, true),
        (&record.target, target, false),
    ] {
        let host = Some(host.as_str());
        let Ok(o) = result else {
            check("restore_agent_observation", host);
            continue;
        };
        let active = matches!(o.runtime, Running | Paused | Stopping);
        match o.writer_handoff_pending {
            Some(true) => check("verify_coresan_writer_handoff", host),
            None => check("missing_writer_handoff_status", host),
            Some(false) => {}
        }
        // An unknown interlock on a stopped VM still poses a writer risk.
        let possible = o.defined
            && o.runtime == Stopped
            && o.fence == ColdFence::Clear
            && o.writer_handoff_pending != Some(true);
        if active || possible {
            writers += 1;
            if host != record.owner.as_deref() {
                check("inspect_non_owner_start_risk", host);
            }
        }
        if o.defined == (o.runtime == Absent) || o.runtime == Unknown {
            check("compare_definition_and_runtime", host);
        }
        match &o.fence {
            ColdFence::Unknown => check("verify_local_interlock", host),
            ColdFence::Held { task: id }
                if !is_source || task != Some(id.as_str()) || active || !o.defined =>
            {
                check("inspect_fence_conflict", host)
            }
            ColdFence::Clear if is_source && confirmed("source_fenced") && !retired => {
                check("verify_source_fence_or_retirement", host)
            }
            _ => {}
        }
        if let Some(r) = &o.receipt {
            let consistent = match r.cold_v1 {
                ColdAction::Install => {
                    !is_source
                        && o.defined
                        && o.fence == ColdFence::Clear
                        && confirmed("install_intent")
                }
                ColdAction::Fence => {
                    is_source
                        && o.defined
                        && o.runtime == Stopped
                        && matches!(&o.fence,ColdFence::Held{task} if *task==r.task)
                        && confirmed("fence_intent")
                }
                ColdAction::Retire => {
                    is_source
                        && !o.defined
                        && o.runtime == Absent
                        && o.fence == ColdFence::Clear
                        && confirmed("retire_intent")
                }
                _ => false,
            };
            if Some(r.task.as_str()) != task || !consistent {
                check("inspect_receipt_conflict", host);
            }
        } else if (is_source && confirmed("source_fenced"))
            || (!is_source && confirmed("target_installed"))
        {
            check("locate_agent_receipt", host);
        }
        if unresolved && is_source && confirmed("source_stopped") && active {
            check("verify_source_runtime", host);
        }
        if is_source && retired && (o.defined || o.runtime != Absent) {
            check("verify_source_retirement", host);
        }
        if !is_source && confirmed("target_installed") && (!o.defined || o.runtime == Absent) {
            check("verify_target_definition", host);
        }
        if unresolved
            && !is_source
            && ((confirmed("target_running") && o.runtime != Running)
                || (!confirmed("start_intent") && active))
        {
            check("verify_target_runtime", host);
        }
    }
    if record.storage_blocker.is_some() {
        check("preserve_legacy_storage_and_review_ownership", None);
    }
    if record.firmware_blocker.is_some() {
        check("verify_persistent_firmware_state", Some(&record.target));
    }
    if writers > 1 {
        check("investigate_dual_writer_risk", None);
    }
    for slot in &record.san_slots {
        for host in [&record.source, &record.target] {
            checks.push(
                serde_json::json!({"code":"verify_coresan_uds_binding","host_id":host,"slot":slot}),
            );
        }
    }
    serde_json::json!({"storage_blocker":record.storage_blocker,"firmware_blocker":record.firmware_blocker,"cluster_start_blocked":unresolved || record.active || record.ha_blocked,
        "ha_blocked":record.ha_blocked,"next_checks":checks})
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
        "ack_journal":record.journal,"pending_step":record.journal.pending_step(),
        "recovery":recovery(&record,&source,&target),
        "source":side(&record.source,record.task.as_ref(),&source),
        "target":side(&record.target,record.task.as_ref(),&target),
    });
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    ))
}

#[cfg(test)]
pub(crate) mod diagnosis_tests {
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

    // Called after the real journal database has been closed and reopened
    // at each crash boundary. No agent connection survives the restart.
    pub(crate) fn assert_reopened(state: &ClusterState, vm: &str, history: &[&str]) {
        let record = snapshot(state, vm).unwrap_or_else(|e| panic!("{}", e.1));
        assert!(!record.active);
        assert_eq!(record.open_count, 1);
        assert_eq!(
            record.last_confirmed_step(),
            history
                .iter()
                .rev()
                .copied()
                .find(|step| !step.ends_with("_intent"))
        );
        let pending = history.last().unwrap().strip_suffix("_intent");
        assert_eq!(record.journal.pending_step(), pending);
        let missing = Err("not_connected");
        let diagnosis = recovery(&record, &missing, &missing);
        assert_eq!(diagnosis["cluster_start_blocked"], true);
        let checks = diagnosis["next_checks"].as_array().unwrap();
        assert_eq!(
            checks
                .iter()
                .filter(|v| v["code"] == "restore_agent_observation")
                .count(),
            2
        );
        let code = match pending {
            Some("install") => "verify_install_receipt",
            Some("retire") => "verify_retire_receipt",
            Some("fence") => "verify_fence_receipt",
            Some("start") => "verify_target_runtime",
            Some("stop") => "verify_source_runtime",
            Some("check_source") => "verify_source_preflight",
            Some("check_target") => "verify_target_preflight",
            Some(other) => panic!("Unhandled pending step {other}"),
            None if history.last() == Some(&"source_retired") => "inspect_unfinished_finalization",
            None => "verify_storage_writer_exclusion",
        };
        assert!(
            checks.iter().any(|v| v["code"] == code),
            "{code} missing at {history:?}"
        );
    }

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
            assert_eq!(data["recovery"]["cluster_start_blocked"], true);
            assert_eq!(data["source"]["local_start"], "unknown");
            assert!(data["recovery"]["next_checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["code"] == "restore_agent_observation" && c["host_id"] == "b"));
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
    fn legacy_storage_after_lost_install_ack_requires_review_without_rewriting_history() {
        let state = fixture();
        {
            let db = state.db.lock().unwrap();
            db.execute_batch(r#"UPDATE vms SET host_id='a',config_json='{"disk_images":["/old/private.img"]}';
                UPDATE tasks SET details_json=json_set(details_json,'$.ack_journal_version',1) WHERE id='task';
                CREATE TABLE migration_ack_journal(migration_id,seq,step,recorded_at,vm_id,task_id,source_host_id,target_host_id);"#).unwrap();
            for (i, step) in [
                "reserved",
                "target_absent",
                "check_target_intent",
                "target_checked",
                "check_source_intent",
                "source_checked",
                "preflight_stopped",
                "source_stopped",
                "fence_intent",
                "source_fenced",
                "install_intent",
            ]
            .iter()
            .enumerate()
            {
                db.execute(
                    "INSERT INTO migration_ack_journal VALUES(4,?1,?2,'utc','v','task','a','b')",
                    rusqlite::params![i + 1, step],
                )
                .unwrap();
            }
            db.execute_batch("PRAGMA query_only=ON").unwrap();
        }
        let record = snapshot(&state, "v").unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(record.last_confirmed_step(), Some("source_fenced"));
        assert_eq!(record.journal.pending_step(), Some("install"));
        let result = recovery(&record, &Err("offline"), &Err("offline"));
        assert_eq!(result["cluster_start_blocked"], true);
        assert!(result["next_checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["code"] == "preserve_legacy_storage_and_review_ownership"));
        assert!(result["storage_blocker"]
            .as_str()
            .unwrap()
            .contains("CoreSAN"));
        assert!(!result.to_string().contains("private.img"));
        assert!(crate::operations::VmOperation::acquire(&state, "v").is_err());
        assert!(record == snapshot(&state, "v").unwrap_or_else(|e| panic!("{}", e.1)));
    }

    #[test]
    fn legacy_review_exposes_current_firmware_and_sparse_uds_gaps_without_paths() {
        let state = fixture();
        for (uuid, reason) in [
            (None, "configuration UUID"),
            (Some("guest-1"), "copy may be stale"),
        ] {
            let config = serde_json::json!({"bios_type":"uefi","uuid":uuid,
                "disk_images":["/shared/one","","/vmm/san/private/disk"],"iso_image":"/vmm/san/private/boot.iso"});
            state
                .db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE vms SET config_json=?1 WHERE id='v'",
                    [config.to_string()],
                )
                .unwrap();
            let record = snapshot(&state, "v").unwrap_or_else(|e| panic!("{}", e.1));
            let result = recovery(&record, &Err("offline"), &Err("offline"));
            assert!(result["firmware_blocker"]
                .as_str()
                .unwrap()
                .contains(reason));
            assert_eq!(result["cluster_start_blocked"], true);
            assert!(!result.to_string().contains("private"));
            let checks = result["next_checks"].as_array().unwrap();
            for node in ["a", "b"] {
                for slot in [serde_json::json!({"disk":2}), serde_json::json!("iso")] {
                    assert!(checks.contains(&serde_json::json!({"code":"verify_coresan_uds_binding","host_id":node,"slot":slot})));
                }
            }
        }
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
                slot_binding: None,
                checkpoint_formats: None,
                writer_handoff_pending: None,
                node: "a".into(),
                vm: "v".into(),
                defined: true,
                runtime: ColdRuntime::Stopped,
                fence,
                receipt: None,
            };
            let source = side("a", Some(&task), &Ok(observation));
            assert_eq!(source["fence_matches_task"], expected);
            assert_eq!(source["observation"]["runtime"], "stopped");
        }
    }
    #[test]
    fn taskless_writer_status_keeps_missing_distinct_from_clear() {
        let state = fixture();
        let record = snapshot(&state, "v").unwrap_or_else(|e| panic!("{}", e.1));
        for (writer, expected) in [
            (None, "unknown"),
            (Some(true), "blocked"),
            (Some(false), "possible"),
        ] {
            let mut observed: ColdStatus = serde_json::from_value(serde_json::json!({
                "node":"b","vm":"v","defined":true,"runtime":"stopped","fence":{"state":"clear"}
            }))
            .unwrap();
            observed.writer_handoff_pending = writer;
            observed.slot_binding = Some(vmm_core::cluster::ColdSlotBinding {
                checkpoint_id: "private".into(),
                receipt_ids: vec!["private".into()],
            });
            let result = Ok(observed);
            let view = side("b", None, &result);
            assert_eq!(view["local_start"], expected);
            let wire = &view["observation"];
            assert!(wire.get("slot_binding").is_none());
            assert_eq!(
                wire.get("writer_handoff_pending"),
                writer.map(serde_json::Value::Bool).as_ref()
            );
            let recovery = recovery(&record, &Err("not_connected"), &result);
            assert_eq!(
                recovery["next_checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["code"] == "missing_writer_handoff_status"),
                writer.is_none()
            );
        }
    }

    #[test]
    fn lost_receipt_observations_never_advance_the_journal_or_authorize_start() {
        use vmm_core::cluster::ColdAck;
        let state = fixture();
        let mut record = snapshot(&state, "v").unwrap_or_else(|e| panic!("{}", e.1));
        record.owner = Some("a".into());
        let journal = |steps: &[&'static str]| Journal::V1 {
            entries: steps
                .iter()
                .enumerate()
                .map(|(i, step)| Receipt {
                    seq: i + 1,
                    step,
                    recorded_at: "utc".into(),
                })
                .collect(),
        };
        record.journal = journal(&["fence_intent", "source_fenced", "install_intent"]);
        let observation = |node: &str, action, fence| ColdStatus {
            node: node.into(),
            vm: "v".into(),
            defined: true,
            runtime: ColdRuntime::Stopped,
            fence,
            writer_handoff_pending: Some(false),
            checkpoint_formats: None,
            slot_binding: None,
            receipt: Some(ColdAck {
                node: node.into(),
                vm: "v".into(),
                task: "task".into(),
                cold_v1: action,
            }),
        };
        let mut src = observation(
            "a",
            ColdAction::Fence,
            ColdFence::Held {
                task: "task".into(),
            },
        );
        let mut dst = observation("b", ColdAction::Install, ColdFence::Clear);
        let inspect = |r: &Snapshot, a: &ColdStatus, b: &ColdStatus| {
            let value = recovery(r, &Ok(a.clone()), &Ok(b.clone()));
            assert_eq!(value["cluster_start_blocked"], true);
            value["next_checks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["code"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let checks = inspect(&record, &src, &dst);
        assert!(checks.contains(&"verify_install_receipt".into()));
        assert!(checks.contains(&"inspect_non_owner_start_risk".into()));
        assert_eq!(record.last_confirmed_step(), Some("source_fenced"));
        assert_eq!(local_start(&Ok(src.clone())), "fenced");
        assert_eq!(local_start(&Ok(dst.clone())), "possible");
        src.fence = ColdFence::Clear;
        assert!(inspect(&record, &src, &dst).contains(&"investigate_dual_writer_risk".into()));
        src.runtime = ColdRuntime::Running;
        src.fence = ColdFence::Held {
            task: "other".into(),
        };
        dst.runtime = ColdRuntime::Running;
        dst.receipt.as_mut().unwrap().task = "old".into();
        let checks = inspect(&record, &src, &dst);
        for code in [
            "inspect_fence_conflict",
            "inspect_receipt_conflict",
            "investigate_dual_writer_risk",
        ] {
            assert!(checks.contains(&code.into()));
        }
        src.defined = false;
        src.runtime = ColdRuntime::Absent;
        src.fence = ColdFence::Clear;
        src.receipt.as_mut().unwrap().cold_v1 = ColdAction::Retire;
        dst.receipt.as_mut().unwrap().task = "task".into();
        record.owner = Some("b".into());
        record.journal = journal(&[
            "source_fenced",
            "install_intent",
            "target_installed",
            "target_assigned",
            "target_running",
            "retire_intent",
        ]);
        assert!(inspect(&record, &src, &dst).contains(&"verify_retire_receipt".into()));
        assert_eq!(record.last_confirmed_step(), Some("target_running"));
        assert_eq!(record.journal.pending_step(), Some("retire"));
        record.open_count = 0;
        record.status = "completed".into();
        record.storage_blocker = None;
        record.journal = journal(&[
            "source_fenced",
            "install_intent",
            "target_installed",
            "target_assigned",
            "target_stopped",
            "retire_intent",
            "source_retired",
        ]);
        dst.runtime = ColdRuntime::Stopped;
        let clean = recovery(&record, &Ok(src.clone()), &Ok(dst.clone()));
        assert_eq!(clean["next_checks"], serde_json::json!([]));
        assert_eq!(clean["cluster_start_blocked"], false);
        assert_eq!(local_start(&Ok(src.clone())), "undefined");
        assert_eq!(local_start(&Ok(dst.clone())), "possible");
        record.ha_blocked = true;
        assert!(inspect(&record, &src, &dst).contains(&"inspect_ha_task".into()));
    }
}
