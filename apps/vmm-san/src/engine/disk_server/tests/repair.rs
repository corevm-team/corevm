use super::*;
use crate::engine::{dedup, integrity::Sample, rebalancer, sanitize, verified::Generation};
use crate::state::{PeerConnection, PeerStatus};
use std::fs;

fn seed(state: &CoreSanState, bytes: &[u8]) -> Generation {
    let mut disk = open(state);
    disk.write(state, 0, bytes).unwrap();
    disk.flush(state).unwrap();
    disk.release(state);
    let id = chunk::deterministic_chunk_id(disk.file_id, 0);
    Generation::load(&state.db.read(), id).unwrap()
}

fn status(state: &CoreSanState, id: i64, backend: &str) -> String {
    state.db.read().query_row("SELECT state FROM chunk_replicas WHERE chunk_id=?1 AND backend_id=?2 AND node_id='local'",
        params![id,backend],|r|r.get(0)).unwrap()
}

fn age(state: &CoreSanState) {
    state
        .db
        .write()
        .execute(
            "UPDATE file_map SET updated_at=datetime('now','-2 minutes')",
            [],
        )
        .unwrap();
}

#[test]
fn same_hash_after_concurrent_write_invalidates_repair_and_scrub() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let sample = Sample::load(&state.db.read(), "local", g.id, "b").unwrap();
    let path = g.path(dir.0.to_str().unwrap()).unwrap();
    let old_data = fs::read(&path).unwrap();
    // Suspend the repair after reading. A writer publishes the same content
    // under a different version before the repair or scrub can take its lock.
    let writer = state.clone();
    std::thread::spawn(move || {
        let mut disk = open(&writer);
        disk.write(&writer, 0, b"original").unwrap();
        disk.flush(&writer).unwrap();
    })
    .join()
    .unwrap();
    let now = Generation::load(&state.db.read(), g.id).unwrap();
    assert_eq!(g.sha, now.sha);
    assert_ne!(g.version, now.version);
    assert!(g.install(&state, "b", &old_data).is_err());
    assert!(!sample.record(&state, "MISSING", false).unwrap());
    assert_eq!(status(&state, g.id, "b"), "synced");
    state
        .db
        .write()
        .execute("UPDATE file_map SET ownership_epoch=ownership_epoch+1", [])
        .unwrap();
    assert!(now.install(&state, "b", &old_data).is_err());
}

#[test]
fn sync_and_rename_failures_do_not_ack_or_leave_temporary_files() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let path = g.path(dir.0.to_str().unwrap()).unwrap();
    let parent = path.parent().unwrap();
    state
        .db
        .write()
        .execute("UPDATE chunk_replicas SET state='error'", [])
        .unwrap();
    fs::write(&path, b"damaged!").unwrap();
    chunk::FAIL_SYNC.with(|f| f.set(Some("file")));
    assert!(g.install(&state, "b", b"original").is_err());
    assert_eq!(fs::read(&path).unwrap(), b"damaged!");
    assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(g.install(&state, "b", b"original").is_err());
    assert!(path.is_dir());
    assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    fs::remove_dir(&path).unwrap();
    chunk::FAIL_SYNC.with(|f| f.set(Some("directory")));
    assert!(g.install(&state, "b", b"original").is_err());
    assert_eq!(status(&state, g.id, "b"), "error");
    assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    state.db.write().execute_batch("CREATE TRIGGER reject BEFORE INSERT ON chunk_replicas BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    assert!(g.install(&state, "b", b"original").is_err());
    assert_eq!(status(&state, g.id, "b"), "error");
    state
        .db
        .write()
        .execute_batch("DROP TRIGGER reject")
        .unwrap();
    g.install(&state, "b", b"original").unwrap();
    assert_eq!(status(&state, g.id, "b"), "synced");
}

#[test]
fn mirror_does_not_spread_a_corrupt_source() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let target = dir.0.join("mirror");
    let root = target.to_str().unwrap();
    state
        .db
        .write()
        .execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [root],
        )
        .unwrap();
    state
        .db
        .write()
        .execute("UPDATE volumes SET local_raid='mirror'", [])
        .unwrap();
    fs::write(g.path(dir.0.to_str().unwrap()).unwrap(), b"damaged!").unwrap();
    rebalancer::run_rebalance(&state);
    assert_eq!(status(&state, g.id, "b"), "error");
    assert!(!g.path(root).unwrap().exists());
    g.install(&state, "b", b"original").unwrap();
    rebalancer::run_rebalance(&state);
    assert_eq!(fs::read(g.path(root).unwrap()).unwrap(), b"original");
    assert_eq!(status(&state, g.id, "m"), "synced");
}

#[tokio::test]
async fn dedup_failure_preserves_sources_and_repair_uses_shared_path() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"originaloriginal");
    age(&state);
    let root = dir.0.to_str().unwrap();
    let src = g.path(root).unwrap();
    let obj = chunk::dedup_chunk_path(root, "v", &g.sha);
    fs::create_dir_all(obj.parent().unwrap()).unwrap();
    fs::write(&obj, b"damaged!").unwrap();
    chunk::FAIL_SYNC.with(|f| f.set(Some("file")));
    assert!(dedup::consolidate_sha256(&state, "v", &g.sha)
        .await
        .is_err());
    assert_eq!(fs::read(&src).unwrap(), b"original");
    state.db.write().execute_batch("CREATE TRIGGER reject BEFORE INSERT ON dedup_store BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    assert!(dedup::consolidate_sha256(&state, "v", &g.sha)
        .await
        .is_err());
    assert_eq!(fs::read(&src).unwrap(), b"original");
    assert_eq!(Generation::load(&state.db.read(), g.id).unwrap(), g);
    state
        .db
        .write()
        .execute_batch("DROP TRIGGER reject")
        .unwrap();
    dedup::consolidate_sha256(&state, "v", &g.sha)
        .await
        .unwrap();
    assert_eq!(fs::read(&obj).unwrap(), b"original");
    assert!(!src.exists());
    assert!(g.install(&state, "b", b"original").is_err());
    let shared = Generation::load(&state.db.read(), g.id).unwrap();
    fs::write(&obj, b"damaged!").unwrap();
    assert_eq!(sanitize::run_startup_sanitize(&state).await, (0, 2, 0));
    assert!(shared.install(&state, "b", b"damaged!").is_err());
    shared.install(&state, "b", b"original").unwrap();
    assert_eq!(fs::read(&obj).unwrap(), b"original");
    assert!(!src.exists());
    let mut disk = open(&state);
    disk.write(&state, 0, b"changed!").unwrap();
    disk.flush(&state).unwrap();
    dedup::cleanup_orphaned(&state, "v");
    assert_eq!(fs::read(&obj).unwrap(), b"original");
    assert_eq!(fs::read(&src).unwrap(), b"changed!");
}

#[tokio::test]
async fn sanitize_rejects_wrong_generation_bad_sha_and_missing_authority() {
    use axum::{routing::get, Router};
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let path = g.path(dir.0.to_str().unwrap()).unwrap();
    *state.quorum_status.write().unwrap() = QuorumStatus::Sanitizing;
    for (version, body, ok) in [
        (0, "original", false),
        (1, "damaged!", false),
        (1, "original", true),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/chunks/{vol}/{file}/{idx}",
            get(move || async move {
                (
                    [
                        ("X-CoreSAN-File-Version", version.to_string()),
                        ("X-CoreSAN-Sender-Node", "peer".to_string()),
                    ],
                    body,
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        state
            .db
            .write()
            .execute(
                "INSERT OR REPLACE INTO peers(node_id,address,status) VALUES ('peer',?1,'online')",
                [format!("http://{addr}")],
            )
            .unwrap();
        state.peers.insert(
            "peer".into(),
            PeerConnection {
                node_id: "peer".into(),
                address: format!("http://{addr}"),
                peer_port: addr.port(),
                hostname: "test".into(),
                status: PeerStatus::Online,
                missed_heartbeats: 0,
            },
        );
        fs::write(&path, b"broken!!").unwrap();
        state
            .db
            .write()
            .execute("UPDATE chunk_replicas SET state='synced'", [])
            .unwrap();
        let result = sanitize::run_startup_sanitize(&state).await;
        server.abort();
        let _ = server.await;
        assert_eq!(result, if ok { (0, 0, 1) } else { (0, 1, 0) });
        assert_eq!(
            status(&state, g.id, "b"),
            if ok { "synced" } else { "error" }
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            if ok { b"original" } else { b"broken!!" }
        );
        assert_eq!(Generation::load(&state.db.read(), g.id).unwrap(), g);
    }
    state
        .db
        .write()
        .execute("UPDATE file_chunks SET sha256=''", [])
        .unwrap();
    assert_eq!(sanitize::run_startup_sanitize(&state).await, (0, 1, 0));
    assert_eq!(status(&state, g.id, "b"), "error");
}

#[tokio::test]
async fn write_during_peer_fetch_preserves_new_generation() {
    use axum::{routing::get, Router};
    use tokio::sync::Notify;
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let arrived = started.clone();
    let release = resume.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/api/chunks/{vol}/{file}/{idx}",
        get(move || async move {
            arrived.notify_one();
            release.notified().await;
            (
                [
                    ("X-CoreSAN-File-Version", "1"),
                    ("X-CoreSAN-Sender-Node", "peer"),
                ],
                "original",
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = crate::peer::client::PeerClient::new("");
    let repair = async {
        state
            .db
            .write()
            .execute(
                "INSERT INTO peers(node_id,address,status) VALUES ('peer',?1,'online')",
                [address],
            )
            .unwrap();
        let data = g.fetch(&client, &state, "peer").await.unwrap();
        data.install(&state, &g, "b", false)
    };
    let write = async {
        started.notified().await;
        let mut disk = open(&state);
        disk.write(&state, 0, b"new data").unwrap();
        disk.flush(&state).unwrap();
        resume.notify_one();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(repair, write)
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
    assert!(result.is_err());
    assert_eq!(
        fs::read(g.path(dir.0.to_str().unwrap()).unwrap()).unwrap(),
        b"new data"
    );
    assert_eq!(status(&state, g.id, "b"), "synced");
    assert_eq!(Generation::load(&state.db.read(), g.id).unwrap().version, 2);
}

#[test]
fn evacuation_ranks_reused_backend_by_current_node() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let existing = dir.0.join("existing");
    let spare = dir.0.join("spare");
    let foreign = dir.0.join("foreign");
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path,free_bytes) VALUES
             ('existing','local',?1,200),('spare','old',?2,100),('foreign','old',?3,300)",
            params![
                existing.to_str().unwrap(),
                spare.to_str().unwrap(),
                foreign.to_str().unwrap()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO chunk_replicas(chunk_id,node_id,backend_id,state)
                    VALUES (?1,'old','spare','stale')",
            [g.id],
        )
        .unwrap();
        db.execute_batch(
            "UPDATE backends SET node_id='local' WHERE id='spare';
                          UPDATE backends SET status='draining' WHERE id='b';",
        )
        .unwrap();
    }
    // A verified local copy already exists on the larger backend.
    g.install(&state, "existing", b"original").unwrap();
    rebalancer::run_rebalance(&state);
    assert!(!foreign.exists());
    assert!(!g
        .path(dir.0.to_str().unwrap())
        .unwrap()
        .try_exists()
        .unwrap());
    let local: i64 = state.db.read().query_row(
        "SELECT COUNT(*) FROM chunk_replicas WHERE chunk_id=?1 AND node_id='local' AND state='synced'",
        [g.id], |r|r.get(0)).unwrap();
    assert_eq!(local, 2);
    for root in [&existing, &spare] {
        g.verify(&fs::read(g.path(root.to_str().unwrap()).unwrap()).unwrap())
            .unwrap();
    }
    let old: String = state.db.read().query_row(
        "SELECT state FROM chunk_replicas WHERE chunk_id=?1 AND node_id='old' AND backend_id='spare'",
        [g.id],|r|r.get(0)).unwrap();
    assert_eq!(old, "stale");
}

#[tokio::test]
async fn evacuation_keeps_shared_content_until_last_reference_moves() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"originaloriginal");
    age(&state);
    dedup::consolidate_sha256(&state, "v", &g.sha)
        .await
        .unwrap();
    let other = dir.0.join("other");
    let root = other.to_str().unwrap();
    let shared = chunk::dedup_chunk_path(dir.0.to_str().unwrap(), "v", &g.sha);
    let dst = chunk::dedup_chunk_path(root, "v", &g.sha);
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [root],
        )
        .unwrap();
        db.execute("UPDATE backends SET status='draining' WHERE id='b'", [])
            .unwrap();
    }
    // Fail exactly one move. Its sibling must not delete the shared source.
    chunk::FAIL_SYNC.with(|f| f.set(Some("file")));
    rebalancer::run_rebalance(&state);
    let refs = |backend: &str| {
        state
            .db
            .read()
            .query_row(
                "SELECT ref_count FROM dedup_store WHERE backend_id=?1",
                [backend],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!((refs("b"), refs("m")), (1, 1));
    assert_eq!(fs::read(&shared).unwrap(), b"original");
    assert_eq!(fs::read(&dst).unwrap(), b"original");
    rebalancer::run_rebalance(&state);
    assert_eq!((refs("b"), refs("m")), (0, 2));
    assert_eq!(
        chunk::read_chunk_data(&state.db.read(), g.file, 0, 16, "v", "local", 8).unwrap(),
        b"originaloriginal"
    );
}

#[tokio::test]
async fn interrupted_repair_restarts_after_enospc_and_metadata_rollback() {
    use std::os::unix::fs::MetadataExt;
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let source = g.path(dir.0.to_str().unwrap()).unwrap();
    let healthy = fs::metadata(&source).unwrap().ino();
    let root = dir.0.join("mirror");
    let mirror = g.path(root.to_str().unwrap()).unwrap();
    fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    fs::write(&mirror, b"damaged!").unwrap();
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [root.to_str().unwrap()],
        )
        .unwrap();
        db.execute("INSERT INTO chunk_replicas(chunk_id,node_id,backend_id,state) VALUES (?1,'local','m','error')",[g.id]).unwrap();
    }
    chunk::FAIL_SYNC.with(|f| f.set(Some("space")));
    let err = g.install(&state, "m", b"original").unwrap_err();
    assert!(err.contains("os error 28"), "{err}");
    assert_eq!(fs::read(&mirror).unwrap(), b"damaged!");
    assert_eq!(fs::read_dir(mirror.parent().unwrap()).unwrap().count(), 1);
    assert_eq!(status(&state, g.id, "m"), "error");
    state
        .db
        .write()
        .execute_batch(
            "CREATE TRIGGER reject_repair BEFORE INSERT ON chunk_replicas
        WHEN NEW.backend_id='m' BEGIN SELECT RAISE(ABORT,'metadata full'); END;",
        )
        .unwrap();
    drop(state);

    let restart = || {
        let (unused, mut next, rx) = fixture();
        Arc::get_mut(&mut next).unwrap().db =
            crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
        crate::db::init(&next.db.write()).unwrap();
        *next.quorum_status.write().unwrap() = QuorumStatus::Sanitizing;
        (unused, next, rx)
    };
    let (_tmp, next, _rx) = restart();
    sanitize::run_startup_sanitize(&next).await;
    assert_eq!(status(&next, g.id, "m"), "error");
    assert_eq!(fs::read(&mirror).unwrap(), b"original");
    let installed = fs::metadata(&mirror).unwrap().ino();
    assert_eq!(fs::metadata(&source).unwrap().ino(), healthy);
    next.db
        .write()
        .execute_batch("DROP TRIGGER reject_repair")
        .unwrap();
    drop(next);

    let (_tmp, last, _rx) = restart();
    sanitize::run_startup_sanitize(&last).await;
    assert_eq!(status(&last, g.id, "m"), "synced");
    assert_eq!(fs::metadata(&mirror).unwrap().ino(), installed);
    assert_eq!(fs::metadata(&source).unwrap().ino(), healthy);
    assert_eq!(fs::read(&source).unwrap(), b"original");
    assert_eq!(fs::read(&mirror).unwrap(), b"original");
    assert_eq!(fs::read_dir(mirror.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn drain_refresh_preserves_status_and_updates_stats() {
    let (dir, state, _rx) = fixture();
    let offline = dir.0.join("offline");
    fs::create_dir(&offline).unwrap();
    {
        let db = state.db.write();
        db.execute("UPDATE backends SET status='draining' WHERE id='b'", [])
            .unwrap();
        db.execute(
            "INSERT INTO backends(id,node_id,path,status) VALUES ('off','local',?1,'offline')",
            [offline.to_str().unwrap()],
        )
        .unwrap();
    }
    crate::engine::backend_refresh::refresh_once_for_test(&state);
    let db = state.db.read();
    let row = |id: &str| {
        db.query_row(
            "SELECT status, last_check IS NOT NULL, total_bytes>0 FROM backends WHERE id=?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(row("b"), ("draining".into(), true, true));
    assert_eq!(row("off"), ("offline".into(), false, false));
}

#[test]
fn drain_refresh_cannot_revive_backend_offlined_after_selection() {
    let (dir, state, _rx) = fixture();
    let other = dir.0.join("other");
    fs::create_dir(&other).unwrap();
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('other','local',?1)",
            [other.to_str().unwrap()],
        )
        .unwrap();
        // Whichever row is refreshed first, take the other selected row offline.
        db.execute_batch("CREATE TEMP TRIGGER offline_next AFTER UPDATE OF last_check ON backends
            BEGIN UPDATE backends SET status='offline' WHERE id<>NEW.id AND last_check IS NULL; END;").unwrap();
    }
    crate::engine::backend_refresh::refresh_once_for_test(&state);
    let counts: (i64, i64) = state
        .db
        .read()
        .query_row(
            "SELECT SUM(status='online' AND last_check IS NOT NULL),
                SUM(status='offline' AND last_check IS NULL AND total_bytes=0) FROM backends",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1));
}

#[test]
fn drain_ignored_target_insert_keeps_last_synced_source() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    assert!(g.dedup.is_none());
    let source = g.path(dir.0.to_str().unwrap()).unwrap();
    let other = dir.0.join("other");
    let target = g.path(other.to_str().unwrap()).unwrap();
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [other.to_str().unwrap()],
        )
        .unwrap();
        db.execute_batch(
            "UPDATE backends SET status='draining' WHERE id='b';
            CREATE TEMP TRIGGER skip_target BEFORE INSERT ON chunk_replicas
            WHEN NEW.backend_id='m' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    }
    rebalancer::run_rebalance(&state);
    // Prove the copy reached disk. Verified bytes alone cannot release the source.
    g.verify(&fs::read(&target).unwrap()).unwrap();
    let mapping = || {
        state.db.read().query_row(
            "SELECT status,
             (SELECT COUNT(*) FROM chunk_replicas WHERE chunk_id=?1 AND backend_id='b' AND state='synced'),
             (SELECT COUNT(*) FROM chunk_replicas WHERE chunk_id=?1 AND backend_id='m' AND state='synced')
             FROM backends WHERE id='b'", [g.id],
            |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))).unwrap()
    };
    assert_eq!(mapping(), ("draining".into(), 1, 0));
    g.verify(&fs::read(&source).unwrap()).unwrap();
    state
        .db
        .write()
        .execute_batch("DROP TRIGGER skip_target")
        .unwrap();
    rebalancer::run_rebalance(&state);
    assert_eq!(mapping(), ("offline".into(), 0, 1));
    g.verify(&fs::read(&target).unwrap()).unwrap();
    assert!(!source.try_exists().unwrap());
}

#[test]
fn refresh_rechecks_path_after_probe_and_preserves_existing_files() {
    let (dir, state, _rx) = fixture();
    let existing = dir.0.join(".coresan_health_check");
    fs::write(&existing, b"preserve").unwrap();
    let before = fs::read_dir(&dir.0).unwrap().count();
    assert!(crate::storage::backend::is_healthy(dir.0.to_str().unwrap()));
    assert_eq!(fs::read(&existing).unwrap(), b"preserve");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), before);

    let new_path = dir.0.join("replacement");
    crate::engine::backend_refresh::refresh_using(&state, |_| {
        // The writer is available while the slow probe runs.
        state
            .db
            .write()
            .execute(
                "UPDATE backends SET path=?1, total_bytes=500,free_bytes=300 WHERE id='b'",
                [new_path.to_str().unwrap()],
            )
            .unwrap();
        (false, (1, 0))
    })
    .unwrap();
    let saved: (String, u64, u64) = state
        .db
        .read()
        .query_row(
            "SELECT status, total_bytes, free_bytes FROM backends WHERE id='b'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(saved, ("online".into(), 500, 300));
}

fn restart_repair_state(dir: &TempDir) -> Arc<CoreSanState> {
    let (_unused, mut state, _rx) = fixture();
    Arc::get_mut(&mut state).unwrap().db =
        crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&state.db.write()).unwrap();
    *state.quorum_status.write().unwrap() = QuorumStatus::Sanitizing;
    state
}

async fn failed_publication(trigger: &str, prior: &str) {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let other = dir.0.join("other");
    let root = other.to_str().unwrap();
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [root],
        )
        .unwrap();
        db.execute("INSERT INTO chunk_replicas(chunk_id,node_id,backend_id,state) VALUES (?1,'local','m',?2)",params![g.id,prior]).unwrap();
        db.execute_batch(trigger).unwrap();
    }
    let pending = |s: &CoreSanState| {
        s.db.read().query_row(
        "SELECT COUNT(*) FROM repair_intents_v1 i JOIN backends b ON b.id=i.backend_id AND b.path=i.root
         WHERE i.chunk_id=?1 AND i.node_id='local' AND i.backend_id='m' AND i.root=?2 AND i.version=?3 AND i.sha256=?4",
        params![g.id,root,g.version,g.sha], |r|r.get::<_,i64>(0)).unwrap()
    };
    let result = g.install(&state, "m", b"original");
    g.verify(&fs::read(g.path(root).unwrap()).unwrap()).unwrap();
    assert_eq!((result.is_err(), pending(&state)), (true, 1));
    assert_eq!(status(&state, g.id, "m"), prior);
    drop(state);
    let state = restart_repair_state(&dir);
    assert_eq!(pending(&state), 1);
    sanitize::run_startup_sanitize(&state).await;
    assert_eq!(pending(&state), 0);
    assert_eq!(status(&state, g.id, "m"), "synced");
    g.verify(&fs::read(g.path(root).unwrap()).unwrap()).unwrap();
}

#[tokio::test]
async fn publish_guard_path_changed_after_insert() {
    failed_publication(
        "CREATE TEMP TRIGGER change_root AFTER INSERT ON chunk_replicas
        WHEN NEW.backend_id='m' BEGIN UPDATE backends SET path=path||'/changed' WHERE id='m'; END;",
        "error",
    )
    .await;
}

#[tokio::test]
async fn publish_guard_ignored_insert() {
    failed_publication(
        "CREATE TEMP TRIGGER skip BEFORE INSERT ON chunk_replicas
        WHEN NEW.backend_id='m' BEGIN SELECT RAISE(IGNORE); END;",
        "error",
    )
    .await;
}

#[tokio::test]
async fn publish_guard_ignored_insert_with_old_synced_row() {
    failed_publication(
        "CREATE TEMP TRIGGER skip BEFORE INSERT ON chunk_replicas
        WHEN NEW.backend_id='m' BEGIN SELECT RAISE(IGNORE); END;",
        "synced",
    )
    .await;
}

#[tokio::test]
async fn publish_guard_interrupted_drain_restart_reads_source() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let other = dir.0.join("other");
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [other.to_str().unwrap()],
        )
        .unwrap();
        db.execute_batch(
            "UPDATE backends SET status='draining' WHERE id='b';
            CREATE TEMP TRIGGER skip BEFORE INSERT ON chunk_replicas
            WHEN NEW.backend_id='m' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    }
    rebalancer::run_rebalance(&state);
    g.verify(&fs::read(g.path(other.to_str().unwrap()).unwrap()).unwrap())
        .unwrap();
    drop(state);
    let state = restart_repair_state(&dir);
    sanitize::run_startup_sanitize(&state).await;
    let db = state.db.read();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM repair_intents_v1", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM chunk_replicas WHERE backend_id='m'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        chunk::read_chunk_data(&db, g.file, 0, 8, "v", "local", 8).unwrap(),
        b"original"
    );
}

#[tokio::test]
async fn publish_guard_ignored_intent_removal() {
    failed_publication(
        "CREATE TEMP TRIGGER keep_intent BEFORE DELETE ON repair_intents_v1
         BEGIN SELECT RAISE(IGNORE); END;",
        "error",
    )
    .await;
}

#[test]
fn publish_guard_ignored_intent_cannot_start_copy() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let other = dir.0.join("other");
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [other.to_str().unwrap()],
        )
        .unwrap();
        db.execute_batch(
            "CREATE TEMP TRIGGER skip_intent BEFORE INSERT ON repair_intents_v1
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    }
    assert!(g.install(&state, "m", b"original").is_err());
    assert!(!other.try_exists().unwrap());
    assert_eq!(status(&state, g.id, "b"), "synced");
}

async fn shared_repair_restart(fault: &str) {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"originaloriginal");
    age(&state);
    dedup::consolidate_sha256(&state, "v", &g.sha)
        .await
        .unwrap();
    let mirror = dir.0.join("mirror");
    let root = mirror.to_str().unwrap();
    let (first, second) = {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [root],
        )
        .unwrap();
        let load = |i| Generation::load(&db, chunk::deterministic_chunk_id(g.file, i)).unwrap();
        (load(0), load(1))
    };
    assert_eq!(first.dedup.as_ref(), Some(&g.sha));
    assert_eq!(second.dedup, first.dedup);
    first.install(&state, "m", b"original").unwrap();
    let check = |s: &CoreSanState, mirror_refs: i64, pending: i64| {
        let db = s.db.read();
        for (backend, expected) in [("b", 2), ("m", mirror_refs)] {
            let counts: (i64, i64) = db
                .query_row(
                    "SELECT ref_count,(SELECT COUNT(*) FROM chunk_replicas
                 WHERE backend_id=?1 AND node_id='local' AND state='synced' AND chunk_id IN (?3,?4))
                 FROM dedup_store WHERE volume_id='v' AND backend_id=?1 AND sha256=?2",
                    params![backend, g.sha, first.id, second.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(counts, (expected, expected), "{backend}");
        }
        let intents: i64=db.query_row(
            "SELECT COUNT(*) FROM repair_intents_v1 WHERE chunk_id=?1 AND backend_id='m' AND sha256=?2",
            params![second.id,g.sha],|r|r.get(0)).unwrap();
        assert_eq!(intents, pending);
        assert_eq!(
            chunk::read_chunk_data(&db, g.file, 0, 16, "v", "local", 8).unwrap(),
            b"originaloriginal"
        );
        first
            .verify(&fs::read(first.path(root).unwrap()).unwrap())
            .unwrap();
    };
    check(&state, 1, 0);
    state.db.write().execute_batch(fault).unwrap();
    let result = second.install(&state, "m", b"original");
    check(&state, 1, 1);
    assert!(result.is_err());
    drop(state);
    let next = restart_repair_state(&dir);
    check(&next, 1, 1);
    sanitize::run_startup_sanitize(&next).await;
    check(&next, 2, 0);
    // Force both logical reads through the recovered mirror.
    next.db
        .write()
        .execute("UPDATE backends SET status='offline' WHERE id='b'", [])
        .unwrap();
    check(&next, 2, 0);
}

#[tokio::test]
async fn shared_repair_rollback_after_recount() {
    shared_repair_restart(
        "CREATE TEMP TRIGGER keep_intent BEFORE DELETE ON repair_intents_v1
        WHEN OLD.backend_id='m' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .await;
}

#[tokio::test]
async fn shared_repair_ignored_recount() {
    shared_repair_restart(
        "CREATE TEMP TRIGGER skip_count BEFORE UPDATE OF ref_count ON dedup_store
        WHEN NEW.backend_id='m' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .await;
}

fn pending_local_copy(state: &CoreSanState, dir: &TempDir) -> Generation {
    let g = seed(state, b"original");
    let other = dir.0.join("old");
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [other.to_str().unwrap()],
        )
        .unwrap();
        db.execute_batch(
            "CREATE TEMP TRIGGER skip BEFORE INSERT ON chunk_replicas
            WHEN NEW.backend_id='m' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    }
    assert!(g.install(state, "m", b"original").is_err());
    g.verify(&fs::read(g.path(other.to_str().unwrap()).unwrap()).unwrap())
        .unwrap();
    g
}

#[test]
fn resume_reused_id_rejects_replacement_root() {
    // One blocked I/O thread makes the first filesystem await deterministic.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            for after_selection in [false, true] {
                let (dir, state, _rx) = fixture();
                let g = pending_local_copy(&state, &dir);
                let old = dir.0.join("old");
                let new = dir.0.join("replacement");
                let path = g.path(new.to_str().unwrap()).unwrap();
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, b"unowned!").unwrap();
                let switch = |s: &CoreSanState, root: &std::path::Path| {
                    assert_eq!(
                        s.db.write()
                            .execute(
                                "UPDATE backends SET path=?1 WHERE id='m'",
                                [root.to_str().unwrap()]
                            )
                            .unwrap(),
                        1
                    );
                };
                if !after_selection {
                    switch(&state, &new);
                }
                drop(state);
                let next = restart_repair_state(&dir);
                if after_selection {
                    let (release, wait) = tokio::sync::oneshot::channel::<()>();
                    let (started, ready) = tokio::sync::oneshot::channel();
                    let worker = tokio::task::spawn_blocking(move || {
                        started.send(()).unwrap();
                        let _ = wait.blocking_recv();
                    });
                    ready.await.unwrap();
                    let recovery = crate::engine::verified::resume_repairs(&next);
                    tokio::pin!(recovery);
                    tokio::select! {
                        biased;
                        result = &mut recovery => panic!("expected pending read, got {result:?}"),
                        _ = std::future::ready(()) => {}
                    }
                    switch(&next, &new);
                    release.send(()).unwrap();
                    worker.await.unwrap();
                    let result = recovery.await.unwrap();
                    assert_eq!(fs::read(&path).unwrap(), b"unowned!");
                    assert_eq!(result, (0, 1));
                } else {
                    sanitize::run_startup_sanitize(&next).await;
                }
                assert_eq!(fs::read(&path).unwrap(), b"unowned!");
                let counts: (i64, i64) = next
                    .db
                    .read()
                    .query_row(
                        "SELECT (SELECT COUNT(*) FROM chunk_replicas WHERE backend_id='m'),
                 (SELECT COUNT(*) FROM repair_intents_v1 WHERE backend_id='m' AND root=?1)",
                        [old.to_str().unwrap()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(counts, (0, 1));
                switch(&next, &old);
                assert_eq!(
                    crate::engine::verified::resume_repairs(&next)
                        .await
                        .unwrap(),
                    (1, 0)
                );
                assert_eq!(status(&next, g.id, "m"), "synced");
            }
        });
}

#[tokio::test]
async fn resume_reused_id_new_generation_supersedes_failed_copy() {
    let (dir, state, _rx) = fixture();
    let old = pending_local_copy(&state, &dir);
    state
        .db
        .write()
        .execute("UPDATE backends SET status='offline' WHERE id='m'", [])
        .unwrap();
    let current = seed(&state, b"new data");
    assert_ne!(current.version, old.version);
    assert_eq!(
        state
            .db
            .read()
            .query_row("SELECT COUNT(*) FROM repair_intents_v1", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    state
        .db
        .write()
        .execute("UPDATE backends SET status='online' WHERE id='m'", [])
        .unwrap();
    assert!(current.install(&state, "m", b"new data").is_err());
    assert!(old.install(&state, "m", b"original").is_err());
    drop(state);
    let next = restart_repair_state(&dir);
    sanitize::run_startup_sanitize(&next).await;
    assert_eq!(status(&next, current.id, "m"), "synced");
    current
        .verify(&fs::read(current.path(dir.0.join("old").to_str().unwrap()).unwrap()).unwrap())
        .unwrap();
    assert_eq!(
        next.db
            .read()
            .query_row("SELECT COUNT(*) FROM repair_intents_v1", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn online_return_without_restart_checks_existing_workers() {
    for raid in ["mirror", "stripe"] {
        let (dir, state, _rx) = fixture();
        state
            .db
            .write()
            .execute("UPDATE volumes SET ftt=0,local_raid=?1", [raid])
            .unwrap();
        let g = pending_local_copy(&state, &dir);
        state
            .db
            .write()
            .execute("UPDATE backends SET status='offline' WHERE id='m'", [])
            .unwrap();
        drop(state);
        let next = restart_repair_state(&dir);
        assert_eq!(sanitize::run_startup_sanitize(&next).await, (1, 1, 0));
        *next.quorum_status.write().unwrap() = QuorumStatus::Solo;
        next.db
            .write()
            .execute("UPDATE backends SET status='online' WHERE id='m'", [])
            .unwrap();
        let counts = || {
            next.db.read().query_row(
            "SELECT (SELECT COUNT(*) FROM repair_intents_v1 WHERE chunk_id=?1 AND backend_id='m'),
                    (SELECT COUNT(*) FROM chunk_replicas WHERE chunk_id=?1 AND backend_id='m' AND state='synced')",
            [g.id], |r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?))).unwrap()
        };
        assert_eq!(counts(), (1, 0));
        let client = crate::peer::client::PeerClient::new("");
        let mut cursor = crate::engine::verified::RepairCursor::default();
        rebalancer::run_rebalance(&next);
        assert_eq!(counts(), if raid == "mirror" { (0, 1) } else { (1, 0) });
        cursor.retry(&next, &client).await.unwrap();
        assert_eq!(counts(), (0, 1));
        assert_eq!(status(&next, g.id, "m"), "synced");
        g.verify(&fs::read(g.path(dir.0.join("old").to_str().unwrap()).unwrap()).unwrap())
            .unwrap();
    }
}

#[tokio::test]
async fn online_return_busy_backend_cannot_starve_next_target() {
    let (dir, state, _rx) = fixture();
    // Prepare distinct, valid chunks before scheduling any repairs.
    let g = seed(&state, b"original".repeat(10).as_slice());
    let mut ids: Vec<_> = (0..10)
        .map(|i| chunk::deterministic_chunk_id(g.file, i))
        .collect();
    ids.sort_unstable();
    for backend in ["a", "z"] {
        state
            .db
            .write()
            .execute(
                "INSERT INTO backends(id,node_id,path) VALUES (?1,'local',?2)",
                params![backend, dir.0.join(backend).to_str().unwrap()],
            )
            .unwrap();
    }
    let queue = |id, backend: &str| {
        let job = Generation::load(&state.db.read(), id).unwrap();
        chunk::FAIL_SYNC.with(|f| f.set(Some("space")));
        assert!(job.install(&state, backend, b"original").is_err());
    };
    let client = crate::peer::client::PeerClient::new("");
    let mut cursor = crate::engine::verified::RepairCursor::default();
    let mut serviced = Vec::new();
    for round in 0..4 {
        // At least LIMIT new, higher IDs for A before every tick.
        for &id in &ids[round * 2..round * 2 + 2] {
            queue(id, "a");
        }
        if round % 2 == 0 {
            queue(ids[8 + round / 2], "z");
        }
        cursor.retry(&state, &client).await.unwrap();
        let db = state.db.read();
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM chunk_replicas
            WHERE backend_id='z' AND node_id='local' AND state='synced'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        serviced.push(count);
    }
    assert_eq!(serviced, [0, 1, 1, 2]);
    for &id in &ids[8..] {
        let job = Generation::load(&state.db.read(), id).unwrap();
        job.verify(&fs::read(job.path(dir.0.join("z").to_str().unwrap()).unwrap()).unwrap())
            .unwrap();
    }
}

#[tokio::test]
async fn online_return_bounds_work_and_rotates_past_failure() {
    let (dir, state, _rx) = fixture();
    let g = pending_local_copy(&state, &dir);
    // Keep an offline target, a replaced path and an obsolete generation out
    // of the page. Three eligible jobs remain for the same chunk.
    for id in ["0", "1", "a", "c", "d"] {
        let path = dir.0.join(id);
        state
            .db
            .write()
            .execute(
                "INSERT INTO backends(id,node_id,path) VALUES (?1,'local',?2)",
                params![id, path.to_str().unwrap()],
            )
            .unwrap();
        chunk::FAIL_SYNC.with(|f| f.set(Some("space")));
        assert!(g.install(&state, id, b"original").is_err());
    }
    state
        .db
        .write()
        .execute_batch(
            "UPDATE backends SET status='offline' WHERE id='m';
         UPDATE backends SET path=path||'/new' WHERE id='0';
         UPDATE repair_intents_v1 SET version=version+1 WHERE backend_id='1';
         CREATE TEMP TRIGGER block_first BEFORE INSERT ON chunk_replicas
         WHEN NEW.backend_id IN ('a','c') BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    let pending = || {
        state.db.read().query_row(
        "SELECT group_concat(backend_id) FROM (SELECT backend_id FROM repair_intents_v1 ORDER BY backend_id)",
        [],|r|r.get::<_,String>(0)).unwrap()
    };
    let client = crate::peer::client::PeerClient::new("");
    let mut cursor = crate::engine::verified::RepairCursor::default();
    for q in [QuorumStatus::Fenced, QuorumStatus::Sanitizing] {
        *state.quorum_status.write().unwrap() = q;
        cursor.retry(&state, &client).await.unwrap();
        assert_eq!(pending(), "0,1,a,c,d,m");
        assert!(!g.path(dir.0.join("a").to_str().unwrap()).unwrap().exists());
    }
    *state.quorum_status.write().unwrap() = QuorumStatus::Active;
    cursor.retry(&state, &client).await.unwrap();
    assert_eq!(pending(), "0,1,a,c,d,m");
    for id in ["a", "c"] {
        let path = g.path(dir.0.join(id).to_str().unwrap()).unwrap();
        g.verify(&fs::read(path).unwrap()).unwrap();
    }
    assert!(!g.path(dir.0.join("d").to_str().unwrap()).unwrap().exists());
    cursor.retry(&state, &client).await.unwrap();
    assert_eq!(pending(), "0,1,a,c,m");
    assert_eq!(status(&state, g.id, "d"), "synced");
    state
        .db
        .write()
        .execute_batch("DROP TRIGGER block_first")
        .unwrap();
    cursor.retry(&state, &client).await.unwrap();
    assert_eq!(pending(), "0,1,m");
    assert_eq!(status(&state, g.id, "a"), "synced");
    assert_eq!(status(&state, g.id, "c"), "synced");
    assert!(!dir.0.join("0/new").exists());
    assert!(!g.path(dir.0.join("1").to_str().unwrap()).unwrap().exists());
}

#[test]
fn online_return_rechecks_quorum_after_read() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let (dir, state, _rx) = fixture();
            let g = pending_local_copy(&state, &dir);
            state.db.write().execute_batch("DROP TRIGGER skip").unwrap();
            let client = crate::peer::client::PeerClient::new("");
            let mut cursor = crate::engine::verified::RepairCursor::default();
            for q in [QuorumStatus::Sanitizing, QuorumStatus::Fenced] {
                *state.quorum_status.write().unwrap() = QuorumStatus::Active;
                let (release, wait) = tokio::sync::oneshot::channel::<()>();
                let (started, ready) = tokio::sync::oneshot::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = wait.blocking_recv();
                });
                ready.await.unwrap();
                let retry = cursor.retry(&state, &client);
                tokio::pin!(retry);
                tokio::select! {
                    biased;
                    result=&mut retry=>panic!("expected pending read, got {result:?}"),
                    _=std::future::ready(())=>{}
                }
                *state.quorum_status.write().unwrap() = q;
                release.send(()).unwrap();
                worker.await.unwrap();
                retry.await.unwrap();
                let counts: (i64, i64) = state
                    .db
                    .read()
                    .query_row(
                        "SELECT (SELECT COUNT(*) FROM repair_intents_v1),
                     (SELECT COUNT(*) FROM chunk_replicas WHERE backend_id='m')",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(counts, (1, 0));
            }
            *state.quorum_status.write().unwrap() = QuorumStatus::Solo;
            cursor.retry(&state, &client).await.unwrap();
            assert_eq!(status(&state, g.id, "m"), "synced");
        });
}

#[tokio::test]
async fn offline_repair_counts_pending_until_online_restart() {
    use crate::engine::verified::resume_repairs;
    let (dir, state, _rx) = fixture();
    let g = pending_local_copy(&state, &dir);
    let path = g.path(dir.0.join("old").to_str().unwrap()).unwrap();
    fs::write(&path, b"damaged!").unwrap();
    let pending = |s: &CoreSanState| {
        s.db.read()
            .query_row(
                "SELECT COUNT(*) FROM repair_intents_v1 i JOIN backends b
         ON b.id=i.backend_id AND b.node_id=i.node_id AND b.path=i.root
         WHERE i.chunk_id=?1 AND i.version=?2 AND i.sha256=?3 AND i.backend_id='m'",
                params![g.id, g.version, g.sha],
                |r| r.get::<_, u64>(0),
            )
            .unwrap()
    };
    state
        .db
        .write()
        .execute("UPDATE backends SET status='offline' WHERE id='m'", [])
        .unwrap();
    drop(state);
    let next = restart_repair_state(&dir);
    let resumed = resume_repairs(&next).await.unwrap();
    let sanitized = sanitize::run_startup_sanitize(&next).await;
    assert_eq!(pending(&next), 1);
    assert_eq!(fs::read(&path).unwrap(), b"damaged!");
    assert_eq!((resumed, sanitized), ((0, 1), (1, 1, 0)));
    next.db
        .write()
        .execute("UPDATE backends SET status='online' WHERE id='m'", [])
        .unwrap();
    drop(next);
    let online = restart_repair_state(&dir);
    assert_eq!(sanitize::run_startup_sanitize(&online).await, (1, 0, 1));
    assert_eq!(pending(&online), 0);
    assert_eq!(status(&online, g.id, "m"), "synced");
    g.verify(&fs::read(path).unwrap()).unwrap();
    assert_eq!(resume_repairs(&online).await.unwrap(), (0, 0));
}

#[tokio::test]
async fn offline_repair_counts_only_bound_targets_in_mixed_batch() {
    let (dir, state, _rx) = fixture();
    let g = pending_local_copy(&state, &dir);
    for id in ["ready", "reused"] {
        let root = dir.0.join(id);
        state
            .db
            .write()
            .execute(
                "INSERT INTO backends(id,node_id,path) VALUES (?1,'local',?2)",
                params![id, root.to_str().unwrap()],
            )
            .unwrap();
        chunk::FAIL_SYNC.with(|f| f.set(Some("space")));
        assert!(g.install(&state, id, b"original").is_err());
    }
    state
        .db
        .write()
        .execute_batch(
            "UPDATE backends SET status='offline' WHERE id='m';
         UPDATE backends SET path=path||'/replacement' WHERE id='reused';",
        )
        .unwrap();
    drop(state);
    let next = restart_repair_state(&dir);
    assert_eq!(sanitize::run_startup_sanitize(&next).await, (1, 1, 1));
    assert_eq!(status(&next, g.id, "ready"), "synced");
    let ids: String = next.db.read().query_row(
        "SELECT group_concat(backend_id) FROM (SELECT backend_id FROM repair_intents_v1 ORDER BY backend_id)",
        [], |r|r.get(0)).unwrap();
    assert_eq!(ids, "m,reused");
    assert_eq!(
        crate::engine::verified::resume_repairs(&next)
            .await
            .unwrap(),
        (0, 1)
    );
}

#[tokio::test]
async fn startup_repair_log_distinguishes_offline_success_and_read_failure() {
    let (dir, state, _rx) = fixture();
    pending_local_copy(&state, &dir);
    state
        .db
        .write()
        .execute("UPDATE backends SET status='offline' WHERE id='m'", [])
        .unwrap();
    drop(state);
    let next = restart_repair_state(&dir);
    let capture = || async {
        let path = dir.0.join("startup.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(fs::File::create(&path).unwrap()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        sanitize::run_startup_sanitize(&next).await;
        fs::read_to_string(path).unwrap()
    };
    let offline = capture().await;
    assert!(
        offline.contains("Startup repair replay pending=1 offline=1"),
        "{offline}"
    );
    next.db
        .write()
        .execute("UPDATE backends SET status='online' WHERE id='m'", [])
        .unwrap();
    let done = capture().await;
    assert!(
        done.contains("Startup repair replay finished, pending=0 repaired=1"),
        "{done}"
    );
    next.db
        .write()
        .execute_batch("ALTER TABLE repair_intents_v1 RENAME TO inaccessible")
        .unwrap();
    let failed = capture().await;
    assert!(
        failed.contains("Startup repair replay aborted, pending count unknown"),
        "{failed}"
    );
    assert!(!failed.contains("Startup repair replay finished"));
    assert_eq!(
        *next.quorum_status.read().unwrap(),
        QuorumStatus::Sanitizing
    );
}

#[test]
fn online_return_new_content_keeps_only_current_intent() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all().max_blocking_threads(1).build().unwrap().block_on(async {
            let (dir,state,_rx)=fixture();
            let old=pending_local_copy(&state,&dir);
            let target=old.path(dir.0.join("old").to_str().unwrap()).unwrap();
            let set_status=|status:&str| {
                assert_eq!(state.db.write().execute("UPDATE backends SET status=?1 WHERE id='m'",[status]).unwrap(),1);
            };
            let intents=|| {
                let db=state.db.read();
                let mut stmt=db.prepare("SELECT version,sha256 FROM repair_intents_v1 WHERE chunk_id=?1 AND backend_id='m' AND node_id='local'").unwrap();
                let rows=stmt.query_map([old.id],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?))).unwrap();
                rows.collect::<Result<Vec<_>,_>>().unwrap()
            };
            let client=crate::peer::client::PeerClient::new("");
            let mut cursor=crate::engine::verified::RepairCursor::default();
            set_status("offline");
            cursor.retry(&state,&client).await.unwrap();
            assert_eq!(intents(),[(old.version,old.sha.clone())]);
            set_status("online");
            // Stop the selected old job at its first filesystem await.
            let (release,wait)=tokio::sync::oneshot::channel::<()>();
            let (started,ready)=tokio::sync::oneshot::channel();
            let worker=tokio::task::spawn_blocking(move||{
                started.send(()).unwrap();
                let _=wait.blocking_recv();
            });
            ready.await.unwrap();
            let current;
            {
                let retry=cursor.retry(&state,&client);
                tokio::pin!(retry);
                tokio::select!{
                    biased;
                    result=&mut retry=>panic!("expected pending read, got {result:?}"),
                    _=std::future::ready(())=>{}
                }
                set_status("offline");
                current=seed(&state,b"new data");
                assert_eq!(current.id,old.id);
                assert_ne!(current.sha,old.sha);
                assert!(current.version>old.version);
                assert!(intents().is_empty());
                set_status("online");
                // Leave the newer repair pending before the older one resumes.
                chunk::FAIL_SYNC.with(|f| f.set(Some("space")));
                assert!(current.install(&state,"m",b"new data").is_err());
                assert_eq!(intents(),[(current.version,current.sha.clone())]);
                state.db.write().execute_batch("DROP TRIGGER skip").unwrap();
                release.send(()).unwrap();
                worker.await.unwrap();
                retry.await.unwrap();
            }
            assert_eq!(intents(),[(current.version,current.sha.clone())]);
            assert_eq!(fs::read(&target).unwrap(),b"original");
            cursor.retry(&state,&client).await.unwrap();
            assert!(intents().is_empty());
            assert_eq!(status(&state,current.id,"m"),"synced");
            current.verify(&fs::read(target).unwrap()).unwrap();
        });
}

fn queue_page_repair(state: &CoreSanState, g: &Generation, backend: &str) {
    chunk::FAIL_SYNC.with(|f| f.set(Some("space")));
    let err = g.install(state, backend, b"original").unwrap_err();
    assert!(err.contains("os error 28"), "{err}");
}

#[tokio::test]
async fn online_return_page_boundary_removal_rebind_and_reentry() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, b"original");
    let path = |name: &str| g.path(dir.0.join(name).to_str().unwrap()).unwrap();
    let register = |id: &str, name: &str| {
        state
            .db
            .write()
            .execute(
                "INSERT INTO backends(id,node_id,path) VALUES (?1,'local',?2)",
                params![id, dir.0.join(name).to_str().unwrap()],
            )
            .unwrap();
    };
    for n in 0..11 {
        let id = format!("a{n:02}");
        register(&id, &id);
    }
    for id in ["a08", "a09", "a10"] {
        queue_page_repair(&state, &g, id);
    }
    let pending = || {
        state.db.read().query_row(
        "SELECT group_concat(backend_id) FROM (SELECT backend_id FROM repair_intents_v1 ORDER BY backend_id)",
        [], |r|r.get::<_,String>(0)).unwrap()
    };
    let client = crate::peer::client::PeerClient::new("");
    let mut cursor = crate::engine::verified::RepairCursor::default();
    // a00..a07 are empty. The ninth ID is lookahead only.
    cursor.retry(&state, &client).await.unwrap();
    assert_eq!(pending(), "a08,a09,a10");
    for (name, bytes) in [
        ("a07", b"retired!"),
        ("a08", b"old root"),
        ("new08", b"new root"),
    ] {
        let dest = path(name);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(dest, bytes).unwrap();
    }
    {
        let db = state.db.write();
        db.execute_batch(
            "DELETE FROM backends WHERE id='a07';
                          UPDATE backends SET status='offline' WHERE id='a09';",
        )
        .unwrap();
        db.execute(
            "UPDATE backends SET path=?1 WHERE id='a08'",
            [dir.0.join("new08").to_str().unwrap()],
        )
        .unwrap();
    }
    cursor.retry(&state, &client).await.unwrap();
    assert_eq!(pending(), "a08,a09");
    assert_eq!(status(&state, g.id, "a10"), "synced");
    g.verify(&fs::read(path("a10")).unwrap()).unwrap();
    assert!(!path("a09").try_exists().unwrap());

    register("a07", "new07");
    queue_page_repair(&state, &g, "a07");
    state
        .db
        .write()
        .execute("UPDATE backends SET status='online' WHERE id='a09'", [])
        .unwrap();
    cursor.retry(&state, &client).await.unwrap();
    assert_eq!(pending(), "a08,a09");
    g.verify(&fs::read(path("new07")).unwrap()).unwrap();
    cursor.retry(&state, &client).await.unwrap();
    assert_eq!(pending(), "a08");
    assert_eq!(status(&state, g.id, "a09"), "synced");
    g.verify(&fs::read(path("a09")).unwrap()).unwrap();
    assert_eq!(fs::read(path("a07")).unwrap(), b"retired!");
    assert_eq!(fs::read(path("a08")).unwrap(), b"old root");
    assert_eq!(fs::read(path("new08")).unwrap(), b"new root");
    let invalid: (String, i64) = state
        .db
        .read()
        .query_row(
            "SELECT root,(SELECT COUNT(*) FROM chunk_replicas WHERE backend_id='a08')
         FROM repair_intents_v1 WHERE backend_id='a08'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(invalid, (dir.0.join("a08").to_str().unwrap().into(), 0));
}

#[tokio::test]
async fn online_return_low_chunk_retries_under_same_target_inflow() {
    let (dir, state, _rx) = fixture();
    let g = seed(&state, &b"original".repeat(14));
    let mut ids: Vec<_> = (0..14)
        .map(|i| chunk::deterministic_chunk_id(g.file, i))
        .collect();
    ids.sort_unstable();
    let root = dir.0.join("target");
    let root = root.to_str().unwrap();
    state
        .db
        .write()
        .execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [root],
        )
        .unwrap();
    let low = Generation::load(&state.db.read(), ids[0]).unwrap();
    state
        .db
        .write()
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER reject_low BEFORE INSERT ON chunk_replicas
         WHEN NEW.backend_id='m' AND NEW.chunk_id={} BEGIN SELECT RAISE(IGNORE); END;",
            low.id
        ))
        .unwrap();
    let mut cursor = crate::engine::verified::RepairCursor::default();
    let client = crate::peer::client::PeerClient::new("");
    let enqueue = |id| {
        let job = Generation::load(&state.db.read(), id).unwrap();
        queue_page_repair(&state, &job, "m");
    };
    enqueue(ids[0]);
    enqueue(ids[1]);
    for round in 0..6 {
        for &id in &ids[2 + round * 2..4 + round * 2] {
            enqueue(id);
        }
        if round == 3 {
            state
                .db
                .write()
                .execute_batch("DROP TRIGGER reject_low")
                .unwrap();
        }
        cursor.retry(&state, &client).await.unwrap();
        let counts:(i64,i64)=state.db.read().query_row(
            "SELECT (SELECT COUNT(*) FROM repair_intents_v1 WHERE backend_id='m' AND chunk_id=?1),
                    (SELECT COUNT(*) FROM chunk_replicas WHERE backend_id='m' AND chunk_id=?1 AND state='synced')",
            [low.id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        // Frozen ranges end at ids[3] and ids[7]. Retry low in rounds 1,3,6.
        assert_eq!(
            counts,
            if round < 5 { (1, 0) } else { (0, 1) },
            "round {}",
            round + 1
        );
        if round == 0 || round == 2 {
            let path = low.path(root).unwrap();
            low.verify(&fs::read(&path).unwrap()).unwrap();
            fs::write(path, b"damaged!").unwrap();
        }
    }
    low.verify(&fs::read(low.path(root).unwrap()).unwrap())
        .unwrap();
}
