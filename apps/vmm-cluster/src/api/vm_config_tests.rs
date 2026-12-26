use super::*;
use crate::engine::ha::{
    policy::{Mode, Policy},
    tests::fixture,
};
use serde_json::json;

fn stopped(mode: &str) -> Arc<ClusterState> {
    let (state, _) = fixture();
    state
        .db
        .lock()
        .unwrap()
        .execute(
            "UPDATE vms SET state='stopped', ha_protected=1,
         config_json=json_set(config_json,'$.ha_mode',?1) WHERE id='vm'",
            [mode],
        )
        .unwrap();
    Arc::new(state)
}

async fn edit(state: &Arc<ClusterState>, config: serde_json::Value) -> StatusCode {
    let operator = AuthUser {
        id: 1,
        username: "operator".into(),
        role: "operator".into(),
    };
    match update(
        State(state.clone()),
        operator,
        Path("vm".into()),
        Json(config),
    )
    .await
    {
        Ok(_) => StatusCode::OK,
        Err(AppError(status, _)) => status,
    }
}

#[tokio::test]
async fn editing_config_cannot_erase_or_change_legacy_mirror_policy() {
    let state = stopped("ram_mirror");
    assert_eq!(edit(&state, json!({"ram_mb":512})).await, StatusCode::OK);
    assert_eq!(
        edit(&state, json!({"ram_mb":768,"ha_mode":"restart"})).await,
        StatusCode::OK
    );
    let db = state.db.lock().unwrap();
    let policy = Policy::load(&db, "vm").unwrap().unwrap();
    assert_eq!(policy.mode, Some(Mode::RamMirror));
    assert!(policy.updated_at.is_some());
    assert_eq!(policy.config["ram_mb"], 768);
}

#[tokio::test]
async fn unknown_policy_preserves_original_configuration() {
    let state = stopped("unknown");
    assert_eq!(
        edit(&state, json!({"ram_mb":512})).await,
        StatusCode::CONFLICT
    );
    let db = state.db.lock().unwrap();
    let policy = Policy::load(&db, "vm").unwrap().unwrap();
    assert_eq!(policy.mode, None);
    assert_eq!(policy.config["ram_mb"], 1024);
    assert!(policy.updated_at.is_none());
}

#[tokio::test]
async fn failed_rename_rolls_back_policy_and_config() {
    let state = stopped("ram_mirror");
    state.db.lock().unwrap().execute_batch(
        "CREATE TRIGGER reject_rename BEFORE UPDATE OF name ON vms BEGIN SELECT RAISE(ABORT, 'reject'); END;"
    ).unwrap();
    assert_eq!(
        edit(&state, json!({"name":"renamed","ram_mb":512})).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let db = state.db.lock().unwrap();
    let policy = Policy::load(&db, "vm").unwrap().unwrap();
    assert!(policy.updated_at.is_none());
    assert_eq!(policy.mode, Some(Mode::RamMirror));
    assert_eq!(policy.config["ram_mb"], 1024);
}
