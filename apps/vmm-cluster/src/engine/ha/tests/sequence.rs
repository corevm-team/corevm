//! Every phase runs in a separate test process. Only SQLite survives.
//! There is no guest, filesystem disk backend or real fencing authority here.
use super::*;

fn owner_and_history(state: &ClusterState, owner: &str, count: usize, epoch: i64) {
    assert!(state.active_vms.is_empty());
    let db = state.db.lock().unwrap();
    let vm = VmService::get(&db, "vm").unwrap();
    assert_eq!(vm.host_id.as_deref(), Some(owner));
    assert_eq!(vm.state, "running");
    let tasks = TaskService::list(&db, 10).unwrap();
    assert_eq!(tasks.len(), count);
    let (writer, last, operation): (String, i64, String) = db
        .query_row(
            "SELECT writer,epoch,operation FROM ha_writer_history WHERE domain=?1",
            [fencing::TEST_VOLUME],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(writer, "b");
    assert_eq!(last, epoch);
    let issuing_task = tasks.iter().find(|t| t.id == operation).unwrap();
    assert_eq!(
        issuing_task.status,
        if epoch == 5 {
            "failed"
        } else if owner == "a" {
            "needs_review"
        } else {
            "completed"
        }
    );
    assert_eq!(
        tasks.iter().filter(|t| t.status == "completed").count(),
        usize::from(owner == "c")
    );
}

fn reregister(state: &ClusterState) {
    return_source(state);
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE hosts SET agent_token='rotated' WHERE id='a'", [])
        .unwrap();
    state.nodes.get_mut("a").unwrap().agent_token = "rotated".into();
}

async fn attempt(
    state: &ClusterState,
    vm: &ClusterVm,
    fault: &str,
    phase: u8,
    error: Option<&str>,
) {
    let agent = MockAgent {
        state,
        phase: 0.into(),
        fault,
    };
    let result = recover_with(state, vm, "a", |_| Ok(&agent)).await;
    assert_eq!(agent.phase.get(), phase, "{fault} {result:?}");
    match error {
        None => result.unwrap(),
        Some(expected) => assert!(result.unwrap_err().contains(expected), "{fault}"),
    }
}

#[tokio::test]
#[ignore = "Run via the isolated HA quorum sequence script, once per phase"]
async fn quorum_restart_and_old_writer() {
    let phase = std::env::var("HA_PHASE").unwrap();
    let variant = std::env::var("HA_VARIANT").unwrap();
    assert!(matches!(variant.as_str(), "confirmed" | "uncertain"));
    let (mut state, vm) = fixture();
    let path = std::path::Path::new("ha-sequence.sqlite");
    assert_eq!(path.exists(), phase != "loss");
    if phase == "loss" {
        state
            .db
            .lock()
            .unwrap()
            .execute_batch("VACUUM INTO 'ha-sequence.sqlite'")
            .unwrap();
    }
    let db =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
        UPDATE hosts SET last_heartbeat=datetime('now') WHERE id IN ('b','c')",
    )
    .unwrap();
    state.db = std::sync::Mutex::new(db);
    if phase != "loss" && phase != "rejoin" {
        state.nodes.get_mut("a").unwrap().agent_token = "rotated".into();
    }
    let uncertain = variant == "uncertain";
    match phase.as_str() {
        "loss" => {
            attempt(&state, &vm, "lost_before_start", 1, Some("fresh quorum")).await;
            owner_and_history(&state, "a", 1, 5);
        }
        "rejoin" => {
            owner_and_history(&state, "a", 1, 5);
            reregister(&state);
            attempt(&state, &vm, "", 0, Some("Source no longer offline")).await;
            owner_and_history(&state, "a", 1, 5);
            crate::services::host::HostService::mark_offline(&state.db.lock().unwrap(), "a")
                .unwrap();
            {
                let mut a = state.nodes.get_mut("a").unwrap();
                a.status = NodeStatus::Offline;
                a.missed_heartbeats = 3;
            }
            // Fresh operation and renewed timestamps cannot revive epoch 5.
            attempt(&state, &vm, "", 0, Some("Stale or conflicting writer")).await;
            owner_and_history(&state, "a", 2, 5);
        }
        "fresh" => {
            owner_and_history(&state, "a", 2, 5);
            if uncertain {
                attempt(
                    &state,
                    &vm,
                    "fresh_lost_after_start",
                    2,
                    Some("fresh quorum"),
                )
                .await;
            } else {
                attempt(&state, &vm, "fresh", 2, None).await;
            }
            owner_and_history(&state, if uncertain { "a" } else { "c" }, 3, 7);
        }
        "late" => {
            let owner = if uncertain { "a" } else { "c" };
            owner_and_history(&state, owner, 3, 7);
            let retry = MockAgent {
                state: &state,
                phase: 0.into(),
                fault: "fresh",
            };
            assert!(recover_with(&state, &vm, "a", |_| Ok(&retry))
                .await
                .is_err());
            assert_eq!(retry.phase.get(), 0);
            reregister(&state);
            assert_eq!(heartbeat(&state, "a", "stopped"), 0);
            assert_eq!(heartbeat(&state, "a", "running"), 0);
            assert_eq!(
                crate::operations::VmOperation::acquire(&state, "vm").is_err(),
                uncertain
            );
            assert_eq!(
                Policy::load(&state.db.lock().unwrap(), "vm")
                    .unwrap()
                    .unwrap()
                    .recovery_needs_review,
                uncertain
            );
            owner_and_history(&state, owner, 3, 7);
        }
        _ => panic!("invalid phase"),
    }
    println!("HA sequence {variant} {phase} checked");
}
