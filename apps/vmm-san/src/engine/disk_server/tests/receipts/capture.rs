use super::*;
use crate::api::receipts::{open_disk, source_manifest};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use vmm_core::cluster::ColdSanOpen;

pub(super) async fn proof(state: &Arc<CoreSanState>, file: i64) -> Result<ColdSanOpen, StatusCode> {
    let mut headers = HeaderMap::new();
    headers.insert(PEER_SECRET_HEADER, SECRET.parse().unwrap());
    let response = open_disk(State(state.clone()), headers, Path(("v".into(), file)))
        .await
        .map_err(|(status, _)| status)?;
    Ok(serde_json::from_value(response.0).unwrap())
}

fn manifest(state: &CoreSanState, file: i64) -> Result<Value, StatusCode> {
    let request = serde_json::from_value(json!({"checkpoint_id":"capture",
        "source_node":"source","target_node":"target","volume_id":"v",
        "rel_path":"disk","file_id":file}))
    .unwrap();
    source_manifest(state, request)
        .map(|(m, _)| serde_json::to_value(m).unwrap())
        .map_err(|(status, _)| status)
}

async fn connect(
    state: &Arc<CoreSanState>,
    path: &[u8],
) -> (
    tokio::net::UnixStream,
    tokio::task::JoinHandle<Result<(), String>>,
) {
    let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
    let worker = tokio::spawn(handle_connection(state.clone(), "v".into(), server));
    request(&mut client, SanCommand::Open, 0, path, SanStatus::Ok).await;
    (client, worker)
}

#[tokio::test]
async fn capture_dirty_abort_cannot_reuse_confirmed_flush() {
    use SanCommand::*;
    let (dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    link(&state, "target", "http://target.invalid");
    let file = chunk::deterministic_file_id("v", "disk");
    let (mut a, worker) = connect(&state, b"disk").await;
    request(&mut a, Write, 0, b"baseline", SanStatus::Ok).await;
    request(&mut a, Flush, 0, b"", SanStatus::Ok).await;
    let pinned = proof(&state, file).await.unwrap();
    request(&mut a, Flush, 0, b"", SanStatus::Ok).await;
    let final_open = proof(&state, file).await.unwrap();
    pinned.after_drain(&final_open).unwrap();
    let mut replay = serde_json::to_value(&pinned).unwrap();
    let original = uuid::Uuid::parse_str(replay["flush_id"].as_str().unwrap()).unwrap();
    for token in [
        original.simple().to_string(),
        uuid::Uuid::nil().to_string(),
        "invalid".into(),
    ] {
        replay["flush_id"] = json!(token);
        let stale: ColdSanOpen = serde_json::from_value(replay.clone()).unwrap();
        assert!(pinned.after_drain(&stale).is_err());
    }
    assert!(pinned.recheck(&final_open).is_err());
    final_open
        .recheck(&proof(&state, file).await.unwrap())
        .unwrap();
    let sealed = manifest(&state, file).unwrap();
    assert_eq!(
        sealed["flush_id"],
        serde_json::to_value(&final_open).unwrap()["flush_id"]
    );
    request(&mut a, Write, 0, b"unsaved!", SanStatus::Ok).await;
    assert_eq!(proof(&state, file).await, Err(StatusCode::CONFLICT));
    assert_eq!(manifest(&state, file), Err(StatusCode::CONFLICT));
    // Abort the handler without running its disconnect flush. Reopen SQLite
    // with an empty writer map, leaving the active session row intact.
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    drop((a, state));
    let (_unused, mut fresh, _events) = fixture();
    let s = Arc::get_mut(&mut fresh).unwrap();
    s.db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&s.db.write()).unwrap();
    s.node_id = crate::load_or_create_node_id(&s.db.write());
    s.config.peer.secret = SECRET.into();
    assert_eq!(proof(&fresh, file).await, Err(StatusCode::CONFLICT));
    let (mut b, task) = connect(&fresh, b"disk").await;
    assert_eq!(proof(&fresh, file).await, Err(StatusCode::CONFLICT));
    assert_eq!(
        request(&mut b, Read, 0, &[0; 8], SanStatus::Ok).await,
        b"baseline"
    );
    request(&mut b, Flush, 0, b"", SanStatus::Ok).await;
    let reopened = proof(&fresh, file).await.unwrap();
    assert!(final_open.recheck(&reopened).is_err());
    assert!(final_open.after_drain(&reopened).is_err());
    request(&mut b, Close, 0, b"", SanStatus::Ok).await;
    drop(b);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn capture_rejects_mismatched_persisted_slot_only() {
    use SanCommand::*;
    for field in ["node_id='other'", "instance_id=randomblob(16)"] {
        let (_dir, mut state, _rx) = fixture();
        identify(&mut state, "source");
        link(&state, "target", "http://target.invalid");
        let file = chunk::deterministic_file_id("v", "disk");
        let other = chunk::deterministic_file_id("v", "data");
        state
            .db
            .write()
            .execute(
                "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','data')",
                [other],
            )
            .unwrap();
        let (mut a, ta) = connect(&state, b"disk").await;
        let (mut b, tb) = connect(&state, b"data").await;
        for stream in [&mut a, &mut b] {
            request(stream, Write, 0, b"original", SanStatus::Ok).await;
            request(stream, Flush, 0, b"", SanStatus::Ok).await;
        }
        let pinned = proof(&state, file).await.unwrap();
        let sibling = proof(&state, other).await.unwrap();
        assert!(pinned.after_drain(&sibling).is_err());
        manifest(&state, file).unwrap();
        state
            .db
            .write()
            .execute(
                &format!("UPDATE uds_sessions_v1 SET {field} WHERE file_id=?1"),
                [file],
            )
            .unwrap();
        assert_eq!(
            proof(&state, file).await,
            Err(StatusCode::CONFLICT),
            "{field}"
        );
        assert_eq!(manifest(&state, file), Err(StatusCode::CONFLICT), "{field}");
        request(&mut a, Write, 0, b"rejected", SanStatus::ErrIo).await;
        request(&mut a, Flush, 0, b"", SanStatus::ErrIo).await;
        sibling
            .recheck(&proof(&state, other).await.unwrap())
            .unwrap();
        request(&mut b, Close, 0, b"", SanStatus::Ok).await;
        drop((a, b));
        assert!(ta.await.unwrap().is_err());
        tb.await.unwrap().unwrap();
    }
}

// A normal CLOSE ends the session but cannot fence the source for migration.
#[tokio::test]
async fn capture_clean_close_does_not_revoke_source_writer() {
    use SanCommand::*;
    let (_dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    link(&state, "target", "http://target.invalid");
    let file = chunk::deterministic_file_id("v", "disk");
    let (mut client, worker) = connect(&state, b"disk").await;
    request(&mut client, Write, 0, b"baseline", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let old = proof(&state, file).await.unwrap();
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
    assert_eq!(proof(&state, file).await, Err(StatusCode::CONFLICT));
    let (mut reopened, task) = connect(&state, b"disk").await;
    request(&mut reopened, Write, 0, b"new data", SanStatus::Ok).await;
    request(&mut reopened, Flush, 0, b"", SanStatus::Ok).await;
    let current = proof(&state, file).await.unwrap();
    assert!(old.after_drain(&current).is_err());
    assert!(old.recheck(&current).is_err());
    request(&mut reopened, Close, 0, b"", SanStatus::Ok).await;
    drop(reopened);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn capture_revoked_after_close_denies_reconnect_and_file_lease() {
    use crate::engine::write_lease::{acquire_lease, release_all_leases_for_node, LeaseResult};
    use SanCommand::*;
    let (dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    let (mut client, worker) = connect(&state, b"disk").await;
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
    {
        let db = state.db.write();
        // Exercise the local revocation trigger on an inactive binding.
        db.execute("UPDATE file_map SET write_owner='successor',ownership_epoch=ownership_epoch+1 WHERE rel_path='disk'",[]).unwrap();
        release_all_leases_for_node(&db, "successor");
    }
    drop(state);
    let (_other, mut fresh, _events) = fixture();
    let s = Arc::get_mut(&mut fresh).unwrap();
    s.db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&s.db.write()).unwrap();
    s.node_id = crate::load_or_create_node_id(&s.db.write());
    let (mut reopened, server) = tokio::net::UnixStream::pair().unwrap();
    let task = tokio::spawn(handle_connection(fresh.clone(), "v".into(), server));
    request(&mut reopened, Open, 0, b"disk", SanStatus::ErrLeaseDenied).await;
    drop(reopened);
    task.await.unwrap().unwrap();
    let db = fresh.db.write();
    let before = db.total_changes();
    assert!(matches!(
        acquire_lease(&db, "v", "disk", "source", QuorumStatus::Active),
        LeaseResult::Denied { .. }
    ));
    assert!(crate::services::file::FileService::acquire_lease(
        &db,
        "v",
        "disk",
        "source",
        QuorumStatus::Active
    )
    .is_err());
    assert_eq!(db.total_changes(), before);
}

#[tokio::test]
async fn capture_file_handle_cannot_renew_or_release_live_uds_writer() {
    use crate::services::file::FileService;
    use SanCommand::*;
    let (_dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    {
        let db = state.db.write();
        for _ in 0..2 {
            FileService::acquire_lease(&db, "v", "disk", "source", QuorumStatus::Active).unwrap();
        }
        assert_eq!(
            db.query_row("SELECT ownership_epoch FROM file_map", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        FileService::release_lease(&db, "v", "disk", "source");
    }
    let (mut client, worker) = connect(&state, b"disk").await;
    {
        let db = state.db.write();
        let before = db.total_changes();
        assert!(
            FileService::acquire_lease(&db, "v", "disk", "source", QuorumStatus::Active).is_err()
        );
        FileService::release_lease(&db, "v", "disk", "source");
        assert_eq!(db.total_changes(), before);
    }
    request(&mut client, Write, 0, b"baseline", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
    // A cleanly closed binding must not revoke itself on the first file lease.
    let db = state.db.write();
    for _ in 0..2 {
        FileService::acquire_lease(&db, "v", "disk", "source", QuorumStatus::Active).unwrap();
    }
    FileService::release_lease(&db, "v", "disk", "source");
    drop(db);
    let reopened = DiskSession::open(&state, "v", "disk".into()).unwrap();
    reopened.release(&state);
}

fn decision(s: &CoreSanState, file_id: i64) -> UdsRevocation {
    let point = s.disk_writers.get(&file_id).unwrap().value().unwrap();
    UdsRevocation {
        decision_id: uuid::Uuid::new_v4(),
        node_id: s.node_id.clone(),
        file_id,
        instance: point.instance,
        session: point.session,
        version: point.version,
        tag: point.tag,
        previous_epoch: point.epoch,
        fence_epoch: point.epoch + 1,
    }
}

#[tokio::test]
async fn uds_fence_blocks_dirty_session_disconnect_restart_and_path_reuse() {
    use SanCommand::*;
    let (dir, mut state, mut events) = fixture();
    identify(&mut state, "source");
    link(&state, "target", "http://target.invalid");
    let file = chunk::deterministic_file_id("v", "disk");
    let (mut client, worker) = connect(&state, b"disk").await;
    request(&mut client, Write, 0, b"baseline", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let d = decision(&state, file);
    assert_eq!(events.try_recv().unwrap().version, d.version);
    request(&mut client, Write, 0, b"unsealed", SanStatus::Ok).await;
    apply_uds_revocation(&state, &d).unwrap();
    request(&mut client, Write, 0, b"too late", SanStatus::ErrIo).await;
    request(&mut client, Flush, 0, b"", SanStatus::ErrIo).await;
    request(&mut client, Close, 0, b"", SanStatus::ErrIo).await;
    assert_eq!(proof(&state, file).await, Err(StatusCode::CONFLICT));
    assert_eq!(manifest(&state, file), Err(StatusCode::CONFLICT));
    drop(client);
    assert!(worker.await.unwrap().is_err());
    assert!(events.try_recv().is_err());
    drop(state);

    let (_other, mut fresh, _rx) = fixture();
    let s = Arc::get_mut(&mut fresh).unwrap();
    s.db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&s.db.write()).unwrap();
    s.node_id = crate::load_or_create_node_id(&s.db.write());
    assert_eq!(
        chunk::read_chunk_data(&s.db.read(), file, 0, 8, "v", "source", 8).unwrap(),
        b"baseline"
    );
    assert_eq!(
        s.db.read()
            .query_row(
                "SELECT version,ownership_epoch,write_owner FROM file_map WHERE id=?1",
                [file],
                |r| Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?
                ))
            )
            .unwrap(),
        (d.version, d.fence_epoch, String::new())
    );
    let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
    let task = tokio::spawn(handle_connection(fresh.clone(), "v".into(), server));
    request(&mut client, Open, 0, b"disk", SanStatus::ErrLeaseDenied).await;
    request(&mut client, Write, 0, b"too late", SanStatus::ErrNotFound).await;
    request(&mut client, Flush, 0, b"", SanStatus::ErrNotFound).await;
    drop(client);
    task.await.unwrap().unwrap();
    // Cascade deletes the session and instance. The decision must survive.
    crate::services::file::FileService::delete(&fresh.db.write(), "v", "disk").unwrap();
    fresh
        .db
        .write()
        .execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','disk')",
            [file],
        )
        .unwrap();
    assert!(matches!(
        DiskSession::open(&fresh, "v", "disk".into()),
        Err(SanStatus::ErrLeaseDenied)
    ));
    apply_uds_revocation(&fresh, &d).unwrap();
}

#[tokio::test]
async fn uds_fence_requires_exact_decision_and_commit_before_invalidating_flush() {
    use SanCommand::*;
    let (_dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    link(&state, "target", "http://target.invalid");
    let file = chunk::deterministic_file_id("v", "disk");
    let (mut client, worker) = connect(&state, b"disk").await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let stale = decision(&state, file);
    request(&mut client, Write, 0, b"baseline", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let mut d = decision(&state, file);
    let pinned = proof(&state, file).await.unwrap();
    assert!(apply_uds_revocation(&state, &stale).is_err());
    state
        .db
        .write()
        .execute_batch(
            "CREATE TRIGGER reject_fence BEFORE UPDATE OF ownership_epoch ON file_map
        BEGIN SELECT RAISE(ABORT,'injected error'); END;",
        )
        .unwrap();
    assert!(apply_uds_revocation(&state, &d).is_err());
    state
        .db
        .write()
        .execute_batch("DROP TRIGGER reject_fence")
        .unwrap();
    assert_eq!(
        state
            .db
            .read()
            .query_row("SELECT COUNT(*) FROM uds_fences_v1", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    pinned.recheck(&proof(&state, file).await.unwrap()).unwrap();
    apply_uds_revocation(&state, &d).unwrap();
    apply_uds_revocation(&state, &d).unwrap();
    d.fence_epoch += 1;
    assert!(apply_uds_revocation(&state, &d).is_err());
    assert!(state.disk_writers.get(&file).unwrap().is_none());
    assert_eq!(proof(&state, file).await, Err(StatusCode::CONFLICT));
    request(&mut client, Flush, 0, b"", SanStatus::ErrIo).await;
    drop(client);
    assert!(worker.await.unwrap().is_err());
}

#[tokio::test]
async fn uds_fence_after_close_rejects_replaced_session() {
    use SanCommand::*;
    let (_dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    let file = chunk::deterministic_file_id("v", "disk");
    let (mut client, worker) = connect(&state, b"disk").await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let first = decision(&state, file);
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
    let (mut client, worker) = connect(&state, b"disk").await;
    assert!(apply_uds_revocation(&state, &first).is_err());
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let second = decision(&state, file);
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
    apply_uds_revocation(&state, &second).unwrap();
    assert!(matches!(
        DiskSession::open(&state, "v", "disk".into()),
        Err(SanStatus::ErrLeaseDenied)
    ));
}

#[tokio::test]
async fn uds_fence_rejects_late_replication_before_local_commit() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    use SanCommand::*;
    let (dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    link(&state, "target", "http://target.invalid");
    let file = chunk::deterministic_file_id("v", "disk");
    let (mut client, worker) = connect(&state, b"disk").await;
    request(&mut client, Write, 0, b"baseline", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let d = decision(&state, file);
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
    apply_uds_revocation(&state, &d).unwrap();
    let path = chunk::chunk_path(dir.0.to_str().unwrap(), "v", file, 0);
    let pinned = fs::File::open(&path).unwrap();
    let unchanged = state.db.write().total_changes();
    let mut headers = HeaderMap::new();
    headers.insert(PEER_SECRET_HEADER, SECRET.parse().unwrap());
    headers.insert("X-CoreSAN-Sender-Node", "target".parse().unwrap());
    for version in [d.version - 1, d.version] {
        headers.insert("X-CoreSAN-File-Version", version.into());
        let reply = crate::api::chunks::write_chunk(
            headers.clone(),
            State(state.clone()),
            Path(("v".into(), file, 0)),
            axum::body::Bytes::from_static(b"baseline"),
        )
        .await;
        assert_eq!(reply.unwrap_err().0, StatusCode::CONFLICT);
    }
    let metadata = json!({"volume_id":"v","rel_path":"disk","file_id":file,"version":d.version,
        "size_bytes":8,"chunk_size_bytes":8,"chunk_count":1,
        "pending_chunks":[[0,format!("{:x}",Sha256::digest(b"obsolete"))]]});
    let reply =
        crate::api::chunks::sync_file_meta(headers, State(state.clone()), axum::Json(metadata))
            .await;
    assert_eq!(reply.unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(state.db.write().total_changes(), unchanged);
    assert_eq!(
        fs::metadata(&path).unwrap().ino(),
        pinned.metadata().unwrap().ino()
    );
    assert_eq!(fs::read(path).unwrap(), b"baseline");
}

#[tokio::test]
async fn uds_fence_set_rolls_back_both_disks_before_publishing_a_partial_result() {
    use SanCommand::*;
    let (dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    link(&state, "target", "http://target.invalid");
    let first = chunk::deterministic_file_id("v", "disk");
    let second = chunk::deterministic_file_id("v", "data");
    state
        .db
        .write()
        .execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','data')",
            [second],
        )
        .unwrap();
    let (mut a, worker_a) = connect(&state, b"disk").await;
    let (mut b, worker_b) = connect(&state, b"data").await;
    for socket in [&mut a, &mut b] {
        request(socket, Write, 0, b"baseline", SanStatus::Ok).await;
        request(socket, Flush, 0, b"", SanStatus::Ok).await;
    }
    let mut batch = [decision(&state, first), decision(&state, second)];
    let pinned = [
        proof(&state, first).await.unwrap(),
        proof(&state, second).await.unwrap(),
    ];
    assert!(apply_uds_revocations(&state, &[]).is_err());
    let original = batch[1].decision_id;
    batch[1].decision_id = batch[0].decision_id;
    assert!(apply_uds_revocations(&state, &batch).is_err());
    batch[1].decision_id = original;
    let session = batch[1].session;
    batch[1].session = batch[0].session;
    assert!(apply_uds_revocations(&state, &batch).is_err());
    batch[1].session = session;

    // The first update reaches the database. A stale second slot must undo
    // the epoch change and trigger effects as well as both decision records.
    batch[1].version += 1;
    assert!(apply_uds_revocations(&state, &batch).is_err());
    batch[1].version -= 1;
    assert_eq!(
        state
            .db
            .read()
            .query_row("SELECT COUNT(*) FROM uds_fences_v1", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    for (before, d) in pinned.iter().zip(&batch) {
        before
            .recheck(&proof(&state, d.file_id).await.unwrap())
            .unwrap();
    }
    apply_uds_revocations(&state, &batch).unwrap();
    for d in &batch {
        assert_eq!(proof(&state, d.file_id).await, Err(StatusCode::CONFLICT));
    }
    for socket in [&mut a, &mut b] {
        request(socket, Write, 0, b"too late", SanStatus::ErrIo).await;
    }
    drop((a, b));
    assert!(worker_a.await.unwrap().is_err());
    assert!(worker_b.await.unwrap().is_err());
    drop(state);

    let (_other, mut fresh, _rx) = fixture();
    let s = Arc::get_mut(&mut fresh).unwrap();
    s.db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&s.db.write()).unwrap();
    s.node_id = crate::load_or_create_node_id(&s.db.write());
    batch.reverse();
    apply_uds_revocations(s, &batch).unwrap();
    for path in ["disk", "data"] {
        assert!(matches!(
            DiskSession::open(s, "v", path.into()),
            Err(SanStatus::ErrLeaseDenied)
        ));
    }
    assert_eq!(
        s.db.read()
            .query_row("SELECT COUNT(*) FROM uds_fences_v1", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
}
