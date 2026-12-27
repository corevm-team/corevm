use super::*;
use crate::engine::{metadata_sync::reconcile_allocations, push_replicator::push_pending};
use axum::{
    extract::{Path, State},
    Json,
};
use std::os::unix::fs::MetadataExt;

const SIZE: u64 = 1 << 30;
const CHUNK: u64 = 3072;

async fn create(state: &Arc<CoreSanState>, path: &str) -> i64 {
    let result = crate::api::files::allocate_disk(
        State(state.clone()),
        Path("v".into()),
        Json(
            serde_json::from_value(json!({"path":path,"size_gb":1,"expected_volume_name":"test"}))
                .unwrap(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(result.0["size_bytes"], SIZE);
    chunk::deterministic_file_id("v", path)
}

fn identity_of(s: &CoreSanState, id: i64) -> (String, Vec<u8>, u64, i64, u64) {
    s.db.read().query_row("SELECT a.allocation_id,i.instance_id,f.size_bytes,f.version,f.chunk_count
        FROM file_map f JOIN file_instances_v1 i ON f.id=i.file_id JOIN thin_allocations_v1 a ON a.file_id=f.id
        WHERE f.id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap()
}

fn layout(s: &CoreSanState, id: i64) -> (u64, u64, u64) {
    s.db.read()
        .query_row(
            "SELECT COUNT(*),COALESCE(SUM(size_bytes),0),COALESCE(MAX(chunk_index),0)
        FROM file_chunks WHERE file_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

fn delivered(s: &CoreSanState, id: i64) -> bool {
    s.db.read()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM thin_delivered_v1 WHERE file_id=?1 AND peer='target')",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn thin_create_without_receiver_survives_restart_and_lost_ack() {
    let (dir, mut src, rx) = fixture();
    let (target_dir, mut dst, _ry) = fixture();
    identify(&mut src, "source");
    identify(&mut dst, "target");
    for s in [&src, &dst] {
        s.db.write()
            .execute_batch(
                "UPDATE volumes SET chunk_size_bytes=3072;
          UPDATE backends SET claimed_disk_id='fixture',free_bytes=4294967296;",
            )
            .unwrap();
    }
    let server = Server::start(&dst).await;
    link(&src, "target", &server.url);
    link(&dst, "source", "http://source.invalid");
    drop(rx);
    let id = create(&src, "thin.raw").await;
    let original = identity_of(&src, id);
    assert_eq!(
        (original.2, original.3, original.4),
        (SIZE, 1, SIZE.div_ceil(CHUNK))
    );
    assert_eq!(layout(&src, id), (0, 0, 0));
    let target = src.peers.get("target").unwrap().value().clone();
    drop(src);

    let (_unused, mut fresh, _events) = fixture();
    let s = Arc::get_mut(&mut fresh).unwrap();
    s.db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&s.db.write()).unwrap();
    s.node_id = crate::load_or_create_node_id(&s.db.write());
    s.config.peer.secret = SECRET.into();
    s.peers.insert("target".into(), target);
    assert!(!s.is_leader.load(std::sync::atomic::Ordering::Relaxed));
    let client = PeerClient::new(SECRET);
    // Commit at the target, lose the local acknowledgement, then replay.
    s.db.write()
        .execute_batch(
            "CREATE TRIGGER lose_ack BEFORE INSERT ON thin_delivered_v1
        BEGIN SELECT RAISE(ABORT,'lost acknowledgement'); END;",
        )
        .unwrap();
    reconcile_allocations(s, &client).await.unwrap();
    assert!(!delivered(s, id));
    let received = identity_of(&dst, id);
    assert_eq!(original.0, received.0);
    // Same path, version and size are insufficient to adopt another allocation.
    let conflict = json!({
        "volume_id":"v","rel_path":"thin.raw","file_id":id,"version":1,
        "size_bytes":SIZE,"chunk_size_bytes":CHUNK,"chunk_count":SIZE.div_ceil(CHUNK),
        "pending_chunks":[],"thin_instance":uuid::Uuid::new_v4().to_string()
    });
    let error = client
        .push_file_meta(&server.url, "source", &conflict)
        .await
        .unwrap_err();
    assert!(error.contains("409"));
    assert_eq!(received, identity_of(&dst, id));
    assert_eq!(
        (received.2, received.3, received.4),
        (SIZE, 1, SIZE.div_ceil(CHUNK))
    );
    s.db.write()
        .execute_batch("DROP TRIGGER lose_ack;")
        .unwrap();
    reconcile_allocations(s, &client).await.unwrap();
    assert!(delivered(s, id));
    assert_eq!(original, identity_of(s, id));
    assert_eq!(received, identity_of(&dst, id));
    let before = dst.db.write().total_changes();
    reconcile_allocations(s, &client).await.unwrap();
    assert_eq!(dst.db.write().total_changes(), before);
    let read = |offset| chunk::read_chunk_data(&dst.db.read(), id, offset, 2, "v", "target", CHUNK);
    assert_eq!(read(SIZE - 2).unwrap(), [0, 0]);
    assert_eq!(layout(&dst, id), (0, 0, 0));
    let path = chunk::chunk_path(
        target_dir.0.to_str().unwrap(),
        "v",
        id,
        (SIZE / CHUNK) as u32,
    );
    let folder = path.parent().unwrap();
    assert!(!folder.exists());

    // The first real write must carry its declaration even for a sparse tail.
    let mut disk = DiskSession::open(s, "v", "thin.raw".into()).unwrap();
    use crate::api::receipts::{scan, source_manifest, ScanRequest};
    let manifest = || {
        let request = serde_json::from_value(json!({"checkpoint_id":"thin-check",
            "source_node":"source","target_node":"target","volume_id":"v",
            "rel_path":"thin.raw","file_id":id}))
        .unwrap();
        source_manifest(s, request).unwrap().0
    };
    disk.flush(s).unwrap();
    let empty = manifest();
    scan(&dst, ScanRequest::Seal(&empty)).unwrap();
    disk.write(s, SIZE - 1, b"x").unwrap();
    disk.flush(s).unwrap();
    // Metadata must still declare the tail if the bytes cannot yet be read.
    s.db.write()
        .execute("UPDATE backends SET status='offline'", [])
        .unwrap();
    assert_eq!(
        push_pending(s, &client, id, "target", &server.url, None)
            .await
            .unwrap(),
        0
    );
    assert!(read(SIZE - 2).is_err());
    assert_eq!(read(0).unwrap(), [0, 0]);
    assert!(!path.exists());
    s.db.write()
        .execute("UPDATE backends SET status='online'", [])
        .unwrap();
    assert_eq!(
        push_pending(s, &client, id, "target", &server.url, None)
            .await
            .unwrap(),
        1
    );
    let allocated = || fs::metadata(&path).unwrap().blocks() * 512;
    let bytes = allocated();
    assert!(bytes < SIZE);
    assert_eq!(read(SIZE - 2).unwrap(), [0, b'x']);
    assert_eq!(read(CHUNK - 1).unwrap(), [0, 0]);
    assert_eq!(layout(&dst, id), (1, SIZE % CHUNK, SIZE / CHUNK));
    assert_eq!(fs::metadata(&path).unwrap().len(), CHUNK);
    assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
    assert_eq!(allocated(), bytes);
    eprintln!(
        "Thin tail: {} logical bytes, {CHUNK} stored bytes, {bytes} allocated bytes",
        SIZE % CHUNK
    );
    let written = manifest();
    scan(&dst, ScanRequest::Seal(&written)).unwrap();
    assert!(scan(&dst, ScanRequest::Seal(&empty)).is_err());
    fs::remove_file(&path).unwrap();
    assert!(read(SIZE - 2).is_err());
    assert!(scan(&dst, ScanRequest::Seal(&written)).is_err());
    dst.db
        .write()
        .execute("DELETE FROM file_chunks WHERE file_id=?1", [id])
        .unwrap();
    assert!(read(SIZE - 2).is_err());
    assert!(scan(&dst, ScanRequest::Seal(&written)).is_err());
    assert_eq!(read(0).unwrap(), [0, 0]);
    disk.release(s);
    drop(disk);
    crate::services::file::FileService::delete(&s.db.write(), "v", "thin.raw").unwrap();
    assert!(!delivered(s, id));
    assert_eq!(create(&fresh, "thin.raw").await, id);
    assert_ne!(identity_of(&fresh, id).0, original.0);
    assert!(crate::engine::push_replicator::push_snapshot(
        &fresh,
        &client,
        id,
        "target",
        &server.url,
        None,
        Some(&original.0),
    )
    .await
    .unwrap_err()
    .contains("replaced"));
    reconcile_allocations(&fresh, &client).await.unwrap();
    assert!(!delivered(&fresh, id));
    assert_eq!(identity_of(&dst, id).0, received.0);
}

// Pause the first successful HTTP response only after the actual import commits.
async fn delayed_import(
    src: &mut Arc<CoreSanState>,
    dst: &mut Arc<CoreSanState>,
) -> (Server, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
    use axum::{
        extract::Request,
        middleware::{from_fn, Next},
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    identify(src, "source");
    identify(dst, "target");
    for s in [&*src, &*dst] {
        s.db.write()
            .execute_batch(
                "UPDATE volumes SET chunk_size_bytes=3072;
         UPDATE backends SET claimed_disk_id='fixture',free_bytes=68719476736;",
            )
            .unwrap();
    }
    let committed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = (
        committed.clone(),
        release.clone(),
        Arc::new(AtomicBool::new(true)),
    );
    let router = crate::api::router().with_state(dst.clone()).layer(from_fn(
        move |request: Request, next: Next| {
            let (ready, proceed, first) = gate.clone();
            async move {
                let response = next.run(request).await;
                if response.status().is_success() && first.swap(false, Ordering::SeqCst) {
                    ready.notify_one();
                    proceed.notified().await;
                }
                response
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    link(src, "target", &url);
    link(dst, "source", "http://source.invalid");
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (Server { url, task }, committed, release)
}

async fn worker_once(s: Arc<CoreSanState>) {
    reconcile_allocations(&s, &PeerClient::new(SECRET))
        .await
        .unwrap();
}

#[tokio::test]
async fn thin_worker_restart_passes_blocked_import_across_pages() {
    let (dir, mut src, rx) = fixture();
    drop(rx);
    let (_dst_dir, mut dst, _ry) = fixture();
    let (_server, committed, release) = delayed_import(&mut src, &mut dst).await;
    let mut ids = Vec::new();
    for i in 0..18 {
        ids.push(create(&src, &format!("batch-{i}.raw")).await);
    }
    ids.sort_unstable();
    let first = ids[0];
    let task = tokio::spawn(worker_once(src.clone()));
    tokio::time::timeout(std::time::Duration::from_secs(5), committed.notified())
        .await
        .unwrap();
    let received = identity_of(&dst, first);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    release.notify_one();
    assert!(!delivered(&src, first));
    dst.disk_writers.insert(first, None);
    Arc::get_mut(&mut src).unwrap().db =
        crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&src.db.write()).unwrap();
    worker_once(src.clone()).await;
    assert_eq!(ids.iter().filter(|id| delivered(&src, **id)).count(), 16);
    worker_once(src.clone()).await;
    for &id in &ids[1..] {
        assert!(delivered(&src, id));
        assert_eq!(identity_of(&src, id).0, identity_of(&dst, id).0);
    }
    worker_once(src.clone()).await;
    assert!(!delivered(&src, first));
    dst.disk_writers.remove(&first);
    worker_once(src.clone()).await;
    assert!(delivered(&src, first));
    assert_eq!(received, identity_of(&dst, first));
}

#[tokio::test]
async fn thin_late_import_reply_cannot_ack_recreated_path() {
    let (_dir, mut src, rx) = fixture();
    drop(rx);
    let (_target_dir, mut dst, _ry) = fixture();
    let (_server, committed, release) = delayed_import(&mut src, &mut dst).await;
    let id = create(&src, "reuse.raw").await;
    let original = identity_of(&src, id);
    let worker = tokio::spawn(worker_once(src.clone()));
    tokio::time::timeout(std::time::Duration::from_secs(5), committed.notified())
        .await
        .unwrap();
    let remote = identity_of(&dst, id);
    assert_eq!(remote.0, original.0);
    crate::services::file::FileService::delete(&src.db.write(), "v", "reuse.raw").unwrap();
    assert!(!src
        .db
        .read()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM thin_allocations_v1 WHERE file_id=?1)",
            [id],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    assert_eq!(create(&src, "reuse.raw").await, id);
    let current = identity_of(&src, id);
    assert_ne!(original.0, current.0);
    assert_ne!(original.1, current.1);
    release.notify_one();
    worker.await.unwrap();
    assert!(!delivered(&src, id));
    assert_eq!(identity_of(&src, id), current);
    // The target still holds the old instance, so retry must remain pending.
    worker_once(src.clone()).await;
    assert!(!delivered(&src, id));
    assert_eq!(identity_of(&dst, id), remote);
    crate::services::file::FileService::delete(&dst.db.write(), "v", "reuse.raw").unwrap();
    worker_once(src.clone()).await;
    assert!(delivered(&src, id));
    assert_eq!(identity_of(&dst, id).0, current.0);
}

#[tokio::test]
async fn thin_failing_peer_does_not_hide_healthy_peer_on_next_page() {
    let (_dir, mut src, rx) = fixture();
    drop(rx);
    let (_busy_dir, mut busy, _rx) = fixture();
    let (_dst_dir, mut dst, _ry) = fixture();
    identify(&mut src, "source");
    identify(&mut busy, "busy");
    identify(&mut dst, "target");
    for state in [&src, &busy, &dst] {
        state
            .db
            .write()
            .execute_batch(
                "UPDATE volumes SET chunk_size_bytes=3072;
         UPDATE backends SET claimed_disk_id='fixture',free_bytes=68719476736;",
            )
            .unwrap();
    }
    let busy_server = Server::start(&busy).await;
    let healthy_server = Server::start(&dst).await;
    link(&src, "busy", &busy_server.url);
    link(&src, "target", &healthy_server.url);
    link(&busy, "source", "http://source.invalid");
    link(&dst, "source", "http://source.invalid");
    let mut ids = Vec::new();
    for i in 0..9 {
        let id = create(&src, &format!("peer-{i}.raw")).await;
        busy.disk_writers.insert(id, None);
        ids.push(id);
    }
    worker_once(src.clone()).await;
    assert_eq!(ids.iter().filter(|id| delivered(&src, **id)).count(), 8);
    worker_once(src.clone()).await;
    for id in ids {
        assert!(delivered(&src, id));
        assert_eq!(identity_of(&dst, id).0, identity_of(&src, id).0);
    }
    assert_eq!(
        src.db
            .read()
            .query_row(
                "SELECT COUNT(*) FROM thin_delivered_v1 WHERE peer='busy'",
                [],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn thin_same_size_rewrite_transfers_only_changed_chunk_and_rejects_old_receipt() {
    let (_src_dir, mut src, _rx) = fixture();
    let (_dst_dir, mut dst, _ry) = fixture();
    identify(&mut src, "source");
    identify(&mut dst, "target");
    for state in [&src, &dst] {
        state
            .db
            .write()
            .execute_batch(
                "UPDATE volumes SET chunk_size_bytes=3072;
         UPDATE backends SET claimed_disk_id='fixture',free_bytes=4294967296;",
            )
            .unwrap();
    }
    let source = Server::start(&src).await;
    let target = Server::start(&dst).await;
    link(&src, "target", &target.url);
    link(&dst, "source", &source.url);
    let id = create(&src, "thin.raw").await;
    let query = json!({"checkpoint_id":"same-size","source_node":"source","target_node":"target",
        "volume_id":"v","rel_path":"thin.raw","file_id":id});
    let mut disk = DiskSession::open(&src, "v", "thin.raw".into()).unwrap();
    let client = PeerClient::new(SECRET);
    let send = || push_pending(&src, &client, id, "target", &target.url, None);
    disk.write(&src, 0, b"head").unwrap();
    disk.write(&src, SIZE - 1, b"a").unwrap();
    disk.flush(&src).unwrap();
    assert_eq!(send().await.unwrap(), 2);
    let old = source.post("confirm", &query).await.unwrap();
    target.post("verify", &old).await.unwrap();
    let initial = identity_of(&dst, id);
    let head = chunk::chunk_path(_dst_dir.0.to_str().unwrap(), "v", id, 0);
    let pinned = fs::File::open(&head).unwrap();
    disk.write(&src, SIZE - 1, b"b").unwrap();
    disk.flush(&src).unwrap();
    assert!(source.post("confirm", &query).await.is_err());
    assert_eq!(send().await.unwrap(), 1);
    assert_eq!(
        fs::metadata(head).unwrap().ino(),
        pinned.metadata().unwrap().ino()
    );
    assert_eq!(target.post("verify", &old).await.unwrap_err(), 409);
    let current = source.post("confirm", &query).await.unwrap();
    assert_ne!(
        old["manifest"]["manifest_sha256"],
        current["manifest"]["manifest_sha256"]
    );
    target.post("verify", &current).await.unwrap();
    let after = identity_of(&dst, id);
    assert_eq!(after.0, initial.0);
    assert_eq!(after.2, SIZE);
    assert_eq!(after.3, initial.3 + 1);
    assert_eq!(layout(&dst, id), (2, CHUNK + SIZE % CHUNK, SIZE / CHUNK));
    assert_eq!(
        chunk::read_chunk_data(&dst.db.read(), id, SIZE - 2, 2, "v", "target", CHUNK).unwrap(),
        [0, b'b']
    );
    assert_eq!(send().await.unwrap(), 0);
    disk.release(&src);
}

#[tokio::test]
async fn thin_sparse_max_index_requires_verified_tail() {
    use sha2::{Digest, Sha256};
    let (dir, mut dst, _rx) = fixture();
    identify(&mut dst, "target");
    link(&dst, "source", "http://source.invalid");
    // Fail immediately if import ever tries to allocate the holes.
    dst.db
        .write()
        .execute_batch(
            "CREATE TRIGGER bound_sparse BEFORE INSERT ON file_chunks
        WHEN NEW.chunk_index<>4294967294 BEGIN SELECT RAISE(ABORT,'enumerated a hole'); END;",
        )
        .unwrap();
    let target = Server::start(&dst).await;
    let client = PeerClient::new(SECRET);
    let id = chunk::deterministic_file_id("v", "huge.raw");
    let idx = u32::MAX - 1;
    let offset = u64::from(idx) * 8;
    let sha = format!("{:x}", Sha256::digest(b"end"));
    let meta = json!({"volume_id":"v","rel_path":"huge.raw","file_id":id,"version":1,
        "size_bytes":offset+3,"chunk_size_bytes":8,"chunk_count":u32::MAX,
        "pending_chunks":[[idx,sha]],"thin_instance":uuid::Uuid::new_v4().to_string()});
    client
        .push_file_meta(&target.url, "source", &meta)
        .await
        .unwrap();
    assert_eq!(layout(&dst, id), (1, 3, u64::from(idx)));
    let read =
        |start, len| chunk::read_chunk_data(&dst.db.read(), id, start, len, "v", "target", 8);
    assert_eq!(read(offset - 2, 2).unwrap(), [0, 0]);
    assert!(read(offset - 2, 3).is_err());
    client
        .push_chunk_versioned(
            &target.url,
            "v",
            id,
            idx,
            b"end".to_vec(),
            "huge.raw",
            "source",
            (1, &sha),
        )
        .await
        .unwrap();
    assert_eq!(read(offset - 2, 5).unwrap(), b"\0\0end");
    let path = chunk::chunk_path(dir.0.to_str().unwrap(), "v", id, idx);
    // Even a one-byte read must validate bytes outside the requested slice.
    fs::write(&path, b"enX").unwrap();
    assert!(read(offset, 1).is_err());
    fs::write(&path, b"e").unwrap();
    assert!(read(offset - 1, 2).is_err());
}

#[tokio::test]
async fn thin_overflow_after_commit_keeps_fenced_work_for_separate_reconciliation() {
    use tokio::time::{interval_at, sleep, timeout, Duration, Instant};
    let mut p = Pair::new().await;
    p.src
        .db
        .write()
        .execute(
            "UPDATE backends SET claimed_disk_id='fixture',free_bytes=4294967296",
            [],
        )
        .unwrap();

    // Leave an independent stale chunk and fill the remaining slots exactly.
    p.disk.write(&p.src, 0, b"preserve").unwrap();
    p.disk.flush(&p.src).unwrap();
    for i in p._events[0].len()..p._events[0].max_capacity() {
        p.src
            .write_tx
            .send(WriteEvent {
                volume_id: "v".into(),
                rel_path: format!("pending-{i}"),
                file_id: i as i64,
                version: 1,
                writer_node_id: p.src.node_id.clone(),
            })
            .unwrap();
    }

    // Fail at COMMIT, after both file_map and thin_allocations_v1 were inserted.
    p.src.db.write().execute_batch(
        "CREATE TEMP TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE deferred_fk(id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TEMP TRIGGER fail_commit AFTER INSERT ON main.thin_allocations_v1
         BEGIN INSERT INTO deferred_fk VALUES(1); END;"
    ).unwrap();
    let error = crate::api::files::allocate_disk(
        State(p.src.clone()),
        Path("v".into()),
        Json(serde_json::from_value(json!({"path":"thin.raw","size_gb":1})).unwrap()),
    )
    .await
    .unwrap_err();
    assert!(error.1.contains("FOREIGN KEY"), "{error:?}");
    assert!(
        timeout(Duration::from_millis(20), p.src.write_tx.overflowed())
            .await
            .is_err()
    );
    p.src
        .db
        .write()
        .execute_batch("DROP TRIGGER fail_commit")
        .unwrap();

    let id = create(&p.src, "thin.raw").await;
    let original = identity_of(&p.src, id);
    assert_eq!(layout(&p.src, id), (0, 0, 0));
    assert!(!delivered(&p.src, id));
    let chunk_id = chunk::deterministic_chunk_id(p.disk.file_id, 0);
    let status = || {
        p.src
            .db
            .read()
            .query_row(
                "SELECT state FROM chunk_replicas WHERE chunk_id=?1 AND node_id='target'",
                [chunk_id],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    };

    // A listener without a handler also catches attempts that never write data.
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = |url: &str| {
        p.src
            .db
            .write()
            .execute("UPDATE peers SET address=?1 WHERE node_id='target'", [url])
            .unwrap();
        p.src.peers.get_mut("target").unwrap().address = url.to_owned();
    };
    route(&format!("http://{}", probe.local_addr().unwrap()));

    // Only the overflow can reset the initial 60s tick to the short period.
    *p.src.quorum_status.write().unwrap() = QuorumStatus::Fenced;
    let tick = interval_at(
        Instant::now() + Duration::from_secs(60),
        Duration::from_secs(1),
    );
    let worker = crate::engine::replication::run(p.src.clone(), tick);
    let check = async {
        assert!(timeout(Duration::from_millis(50), probe.accept())
            .await
            .is_err());
        route(&p.target.url);
        assert_eq!(status(), "stale");
        assert!(!p.path(0).exists());
        *p.src.quorum_status.write().unwrap() = QuorumStatus::Active;
        while status() != "synced" {
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fs::read(p.path(0)).unwrap(), b"preserve");
        assert!(!delivered(&p.src, id));
        let present: bool = p
            .dst
            .db
            .read()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM file_map WHERE id=?1)",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!present);
        reconcile_allocations(&p.src, &PeerClient::new(SECRET))
            .await
            .unwrap();
        assert!(delivered(&p.src, id));
        let received = identity_of(&p.dst, id);
        assert_eq!(received.0, original.0);
        assert_eq!(received.2, SIZE);
        assert_eq!(layout(&p.dst, id), (0, 0, 0));
    };
    tokio::select! {
        biased;
        _ = worker => panic!("retry worker exited"),
        result = timeout(Duration::from_secs(5),check) => result.unwrap(),
    }
}

#[tokio::test]
async fn thin_restart_with_offline_cursor_serves_target_across_wrap() {
    let (dir, mut src, rx) = fixture();
    drop(rx);
    let (_dst_dir, mut dst, _ry) = fixture();
    identify(&mut src, "source");
    identify(&mut dst, "target");
    for state in [&src, &dst] {
        state
            .db
            .write()
            .execute_batch(
                "UPDATE volumes SET chunk_size_bytes=3072;
             UPDATE backends SET claimed_disk_id='fixture',free_bytes=68719476736;",
            )
            .unwrap();
    }
    let healthy = Server::start(&dst).await;
    link(&src, "target", &healthy.url);
    link(&dst, "source", "http://127.0.0.1:1");
    link(&src, "unavailable", "http://127.0.0.1:1");
    let mut ids = Vec::new();
    for i in 0..18 {
        ids.push(create(&src, &format!("restart-{i}.raw")).await);
    }
    ids.sort_unstable();
    // Model a persisted cursor whose peer went offline before restart.
    // "target" sorts before "unavailable", so exactly 16 targets follow.
    {
        let db = src.db.write();
        db.execute(
            "INSERT INTO thin_cursor_v1(singleton,file_id,peer) VALUES(1,?1,'unavailable')",
            [ids[1]],
        )
        .unwrap();
        db.execute(
            "UPDATE peers SET status='offline' WHERE node_id='unavailable'",
            [],
        )
        .unwrap();
    }
    src.peers.get_mut("unavailable").unwrap().status = PeerStatus::Offline;
    Arc::get_mut(&mut src).unwrap().db =
        crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&src.db.write()).unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        worker_once(src.clone()).await;
        for (index, &id) in ids.iter().enumerate() {
            assert_eq!(delivered(&src, id), index >= 2);
        }
        worker_once(src.clone()).await;
    })
    .await
    .unwrap();
    for id in ids {
        assert!(delivered(&src, id));
        assert_eq!(identity_of(&dst, id).0, identity_of(&src, id).0);
    }
    let pending: i64 = src
        .db
        .read()
        .query_row(
            "SELECT COUNT(*) FROM thin_allocations_v1 a JOIN peers p ON p.node_id='unavailable'
         WHERE p.status='offline' AND a.origin=1 AND NOT EXISTS
         (SELECT 1 FROM thin_delivered_v1 d WHERE d.peer=p.node_id AND d.file_id=a.file_id)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pending, 18);
}
