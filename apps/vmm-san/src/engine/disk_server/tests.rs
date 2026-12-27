use super::*;
use crate::engine::push_replicator::WriteEvent;
use std::path::PathBuf;
use tokio::sync::mpsc::Receiver;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn fixture() -> (TempDir, Arc<CoreSanState>, Receiver<WriteEvent>) {
    let path = std::env::current_dir()
        .unwrap()
        .join(format!(".san-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    let dir = TempDir(path);
    let db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    {
        let conn = db.write();
        crate::db::init(&conn).unwrap();
        conn.execute(
            "INSERT INTO volumes(id,name,status,chunk_size_bytes) VALUES ('v','test','online',8)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','disk')",
            [chunk::deterministic_file_id("v", "disk")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('b','local',?1)",
            [dir.0.to_str().unwrap()],
        )
        .unwrap();
    }
    let (write_tx, rx) = crate::engine::push_replicator::channel();
    let state = Arc::new(CoreSanState {
        db,
        write_tx,
        peers: Default::default(),
        config: Default::default(),
        config_path: None,
        receipt_scans: Default::default(),
        disk_writers: Default::default(),
        node_id: "local".into(),
        hostname: "test".into(),
        started_at: std::time::Instant::now(),
        quorum_status: std::sync::RwLock::new(QuorumStatus::Active),
        is_leader: Default::default(),
    });
    (dir, state, rx)
}

fn source_headers(state: &CoreSanState) -> axum::http::HeaderMap {
    state.db.write().execute("INSERT OR IGNORE INTO peers(node_id,address,status) VALUES ('source','http://source.invalid','online')",[]).unwrap();
    let mut h = axum::http::HeaderMap::new();
    h.insert("X-CoreSAN-Sender-Node", "source".parse().unwrap());
    h.insert(
        crate::auth::PEER_SECRET_HEADER,
        state.config.peer.secret.parse().unwrap(),
    );
    h
}

fn open(state: &CoreSanState) -> DiskSession {
    DiskSession::open(state, "v", "disk".into()).unwrap()
}

async fn request(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    cmd: SanCommand,
    offset: u64,
    payload: &[u8],
    expected: SanStatus,
) -> Vec<u8> {
    let req = SanRequestHeader {
        magic: REQUEST_MAGIC,
        cmd: cmd as u32,
        file_id: 0,
        offset,
        size: payload.len() as u32,
        flags: 0,
    };
    stream.write_all(&req.to_bytes()).await.unwrap();
    if cmd != SanCommand::Read {
        stream.write_all(payload).await.unwrap();
    }
    let mut bytes = [0; SanResponseHeader::SIZE];
    stream.read_exact(&mut bytes).await.unwrap();
    let response = SanResponseHeader::from_bytes(&bytes);
    let status = response.status;
    assert_eq!(status, expected as u32);
    let mut out = vec![0; response.size as usize];
    stream.read_exact(&mut out).await.unwrap();
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_path_two_volumes_keep_independent_writers() {
    use tokio::net::UnixStream;
    use SanCommand::*;

    let (_dir, state, _rx) = fixture();
    let volumes = [
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    ];
    let [a, b] = volumes
        .each_ref()
        .map(|v| chunk::deterministic_file_id(v, "disk"));
    assert_ne!(a, b);
    for (volume, id) in volumes.iter().zip([a, b]) {
        let db = state.db.write();
        db.execute(
            "INSERT INTO volumes(id,name,status,chunk_size_bytes) VALUES(?1,?1,'online',8)",
            [volume],
        )
        .unwrap();
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(?1,?2,'disk',8)",
            params![id, volume],
        )
        .unwrap();
    }
    let [(mut left, l), (mut right, r)] = volumes.each_ref().map(|v| {
        let (client, server) = UnixStream::pair().unwrap();
        (
            client,
            tokio::spawn(handle_connection(state.clone(), v.clone(), server)),
        )
    });
    let ok = SanStatus::Ok;
    let (first, second) = tokio::join!(
        request(&mut left, Open, 0, b"disk", ok),
        request(&mut right, Open, 0, b"disk", ok)
    );
    assert_eq!(first, a.to_le_bytes());
    assert_eq!(second, b.to_le_bytes());
    assert_eq!(state.disk_writers.len(), 2);

    request(&mut left, Write, 0, b"volume-A", ok).await;
    request(&mut right, Write, 0, b"volume-B", ok).await;
    request(&mut right, Flush, 0, &[], ok).await;
    let point = || (*state.disk_writers.get(&b).unwrap()).unwrap();
    let confirmed = point();
    assert!(state.disk_writers.get(&a).unwrap().is_none());
    request(&mut left, Flush, 0, &[], ok).await;
    assert_eq!(point(), confirmed);
    request(&mut left, Close, 0, &[], ok).await;
    assert!(!state.disk_writers.contains_key(&a));
    assert_eq!(point(), confirmed);
    assert_eq!(request(&mut right, Read, 0, &[0; 8], ok).await, b"volume-B");
    request(&mut right, Write, 7, b"C", ok).await;
    request(&mut right, Close, 0, &[], ok).await;
    drop((left, right));
    l.await.unwrap().unwrap();
    r.await.unwrap().unwrap();
    assert!(state.disk_writers.is_empty());

    // Fresh sessions must read the persisted bytes, not the original caches.
    for (volume, expected) in volumes.iter().zip([b"volume-A", b"volume-C"]) {
        let mut disk = DiskSession::open(&state, volume, "disk".into()).unwrap();
        assert_eq!(disk.read(&state, 0, 8).unwrap(), expected);
        disk.release(&state);
    }
}

#[tokio::test]
async fn failed_flush_and_close_keep_session_retryable() {
    use SanCommand::*;
    let (_dir, state, mut rx) = fixture();
    let (mut client, server) = tokio::io::duplex(1024);
    let task = tokio::spawn(handle_stream(state.clone(), "v".into(), None, server));
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut client, Write, 6, b"abcdef", SanStatus::Ok).await;
    request(&mut client, Open, 0, b"disk", SanStatus::ErrLeaseDenied).await;
    state
        .db
        .write()
        .execute("UPDATE backends SET status='offline'", [])
        .unwrap();
    for cmd in [Flush, Close] {
        request(&mut client, cmd, 0, b"", SanStatus::ErrIo).await;
    }
    assert!(rx.try_recv().is_err());
    assert_eq!(
        request(&mut client, Read, 6, &[0; 6], SanStatus::Ok).await,
        b"abcdef"
    );
    state
        .db
        .write()
        .execute("UPDATE backends SET status='online'", [])
        .unwrap();
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    assert_eq!(rx.try_recv().unwrap().version, 1);
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    assert!(rx.try_recv().is_err());
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(open(&state).read(&state, 6, 6).unwrap(), b"abcdef");
}

#[test]
fn mixed_read_and_unreadable_replica() {
    let (dir, state, _rx) = fixture();
    let mut s = open(&state);
    s.write(&state, 0, b"abcdefghABCDEFGH").unwrap();
    s.flush(&state).unwrap();
    s.cache.clear();
    s.write(&state, 8, b"xy").unwrap();
    assert_eq!(s.read(&state, 6, 12).unwrap(), b"ghxyCDEFGH\0\0");
    s.cache.remove(&0);
    let path = chunk::chunk_path(dir.0.to_str().unwrap(), "v", s.file_id, 0);
    std::fs::write(&path, b"corrupt!").unwrap();
    assert!(s.read(&state, 1, 1).is_err());
    assert!(s.write(&state, 1, b"x").is_err());
    std::fs::remove_file(path).unwrap();
    assert!(s.read(&state, 0, 8).is_err());
    assert!(s.read(&state, u64::MAX, 2).is_err());
}

#[test]
fn clean_flushes_refresh_proof_without_reloading_or_replicating_data() {
    let (_dir, state, mut rx) = fixture();
    let mut disk = open(&state);
    disk.write(&state, 0, b"baseline").unwrap();
    disk.flush(&state).unwrap();
    assert!(rx.try_recv().is_ok());
    disk.cache.clear();
    let file = disk.file_id;
    let point = || state.disk_writers.get(&file).unwrap().value().unwrap();
    let first = point();
    let mut seen = std::collections::HashSet::from([first.token]);
    let changes = state.db.write().total_changes();
    let reads = chunk::CHUNK_READS.get();
    for _ in 0..128 {
        disk.flush(&state).unwrap();
        let current = point();
        assert!(seen.insert(current.token));
        assert_eq!(
            current,
            FlushPoint {
                token: current.token,
                ..first
            }
        );
    }
    assert_eq!(state.db.write().total_changes(), changes);
    assert_eq!(chunk::CHUNK_READS.get(), reads);
    assert!(rx.is_empty());
    assert!(disk.cache.is_empty());
    assert_eq!(disk.read(&state, 0, 8).unwrap(), b"baseline");
    assert!(chunk::CHUNK_READS.get() > reads);
    *state.quorum_status.write().unwrap() = QuorumStatus::Fenced;
    assert!(disk.flush(&state).is_err());
    assert!(state.disk_writers.get(&disk.file_id).unwrap().is_none());
}

#[test]
fn fenced_and_superseded_writer_cannot_flush() {
    let (_dir, state, mut rx) = fixture();
    let mut s = open(&state);
    s.write(&state, 0, b"keep").unwrap();
    for status in [QuorumStatus::Fenced, QuorumStatus::Sanitizing] {
        *state.quorum_status.write().unwrap() = status;
        assert!(s.write(&state, 0, b"lost").is_err());
        assert!(s.flush(&state).is_err());
        assert_eq!(s.read(&state, 0, 4).unwrap(), b"keep");
    }
    *state.quorum_status.write().unwrap() = QuorumStatus::Degraded;
    state
        .db
        .write()
        .execute("UPDATE file_map SET ownership_epoch=ownership_epoch+1", [])
        .unwrap();
    assert!(s.flush(&state).is_err());
    s.release(&state);
    assert_eq!(
        state
            .db
            .read()
            .query_row("SELECT write_owner FROM file_map", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "local"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn failed_eviction_and_stale_flush_retain_dirty_bytes() {
    let (_dir, state, mut rx) = fixture();
    let mut s = open(&state);
    for i in 0..MAX_CHUNK_CACHE {
        s.write(&state, i as u64 * 8, &[i as u8]).unwrap();
    }
    state
        .db
        .write()
        .execute("UPDATE backends SET status='offline'", [])
        .unwrap();
    assert!(s.write(&state, 1024, b"x").is_err());
    assert_eq!(s.cache.len(), MAX_CHUNK_CACHE);
    assert!(s.cache.values().all(|b| b.dirty));
    s.cache.get_mut(&0).unwrap().last_write -= std::time::Duration::from_secs(6);
    assert!(s.write(&state, 0, b"x").is_err());
    assert_eq!(s.cache[&0].data[0], 0);
    assert!(rx.try_recv().is_err());
    state
        .db
        .write()
        .execute("UPDATE backends SET status='online'", [])
        .unwrap();
    s.write(&state, 1024, b"x").unwrap();
    assert_eq!(rx.try_recv().unwrap().version, 1);
    s.write(&state, 1032, b"y").unwrap();
    assert_eq!(rx.try_recv().unwrap().version, 2);
    assert_eq!(s.cache.len(), MAX_CHUNK_CACHE);
}

#[test]
fn metadata_failure_does_not_publish_or_clean() {
    let (_dir, state, mut rx) = fixture();
    let mut s = open(&state);
    s.write(&state, 0, b"bytes").unwrap();
    state.db.write().execute_batch("CREATE TRIGGER fail BEFORE UPDATE OF version ON file_map BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    assert!(s.flush(&state).is_err());
    assert!(s.cache[&0].dirty);
    assert!(rx.try_recv().is_err());
    state.db.write().execute_batch("DROP TRIGGER fail").unwrap();
    s.flush(&state).unwrap();
    assert_eq!(rx.try_recv().unwrap().version, 1);
}

#[test]
fn old_ack_cannot_clear_stale_or_mask_lost_replicas() {
    use crate::engine::push_replicator::record_ack;
    let (_dir, state, _rx) = fixture();
    let mut s = open(&state);
    assert!(matches!(
        DiskSession::open(&state, "v", "disk".into()),
        Err(SanStatus::ErrLeaseDenied)
    ));
    s.write(&state, 0, b"first").unwrap();
    s.flush(&state).unwrap();
    let sha: String = state
        .db
        .read()
        .query_row("SELECT sha256 FROM file_chunks", [], |r| r.get(0))
        .unwrap();
    assert!(record_ack(&state.db.write(), s.file_id, 0, 1, &sha, "peer"));
    s.write(&state, 0, b"later").unwrap();
    s.flush(&state).unwrap();
    let db = state.db.write();
    assert!(!record_ack(&db, s.file_id, 0, 1, &sha, "peer"));
    assert!(!record_ack(&db, s.file_id, 0, 2, &sha, "peer"));
    assert_eq!(
        db.query_row(
            "SELECT state FROM chunk_replicas WHERE node_id='peer'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "stale"
    );
    db.execute("UPDATE chunk_replicas SET state='error'", [])
        .unwrap();
    assert_eq!(
        chunk::compute_protection_status(&db, s.file_id, 1),
        "degraded"
    );
    assert_eq!(
        db.query_row("SELECT size_bytes FROM file_map", [], |r| r
            .get::<_, u64>(0))
            .unwrap(),
        5
    );
}

#[tokio::test]
async fn receiver_rejects_stale_version_checksum_and_metadata_errors() {
    use axum::{
        extract::{Path, State},
        http::StatusCode,
    };
    let (_dir, state, _rx) = fixture();
    let id = chunk::deterministic_file_id("v", "disk");
    let receive = |headers| {
        crate::api::chunks::write_chunk(
            headers,
            State(state.clone()),
            Path(("v".into(), id, 0)),
            axum::body::Bytes::from_static(b"received"),
        )
    };
    let mut headers = source_headers(&state);
    headers.insert("X-CoreSAN-File-Version", "1".parse().unwrap());
    assert_eq!(
        receive(headers.clone()).await.unwrap_err().0,
        StatusCode::CONFLICT
    );
    headers.insert("X-CoreSAN-File-Version", "0".parse().unwrap());
    headers.insert("X-CoreSAN-Chunk-SHA256", "wrong".parse().unwrap());
    assert_eq!(
        receive(headers.clone()).await.unwrap_err().0,
        StatusCode::CONFLICT
    );
    headers.remove("X-CoreSAN-Chunk-SHA256");
    assert_eq!(
        receive(headers.clone()).await.unwrap_err().0,
        StatusCode::CONFLICT
    );
    use sha2::{Digest, Sha256};
    let sha = format!("{:x}", Sha256::digest(b"received"));
    crate::api::chunks::sync_file_meta(
        source_headers(&state),
        State(state.clone()),
        axum::Json(serde_json::json!({
            "volume_id":"v","rel_path":"disk","size_bytes":8,"version":1,"chunk_count":1,
            "chunk_size_bytes":8,"pending_chunks":[[0,sha]]
        })),
    )
    .await
    .unwrap();
    headers.insert("X-CoreSAN-File-Version", "1".parse().unwrap());
    assert_eq!(
        receive(source_headers(&state)).await.unwrap_err().0,
        StatusCode::CONFLICT
    );
    state.db.write().execute_batch("CREATE TRIGGER fail BEFORE INSERT ON chunk_replicas BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    assert_eq!(
        receive(headers.clone()).await.unwrap_err().0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    state.db.write().execute_batch("DROP TRIGGER fail").unwrap();
    assert_eq!(receive(headers).await.unwrap(), StatusCode::OK);
    assert_eq!(open(&state).read(&state, 0, 8).unwrap(), b"received");
}

#[test]
fn mirror_recovers_corruption_and_skips_offline_backend() {
    let (dir, state, _rx) = fixture();
    let second = dir.0.join("mirror");
    state
        .db
        .write()
        .execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('m','local',?1)",
            [second.to_str().unwrap()],
        )
        .unwrap();
    state
        .db
        .write()
        .execute("UPDATE volumes SET local_raid='mirror'", [])
        .unwrap();
    let mut s = open(&state);
    s.write(&state, 0, b"original").unwrap();
    s.flush(&state).unwrap();
    let first = chunk::chunk_path(dir.0.to_str().unwrap(), "v", s.file_id, 0);
    std::fs::write(&first, b"damaged!").unwrap();
    s.cache.clear();
    assert_eq!(s.read(&state, 1, 3).unwrap(), b"rig");
    state
        .db
        .write()
        .execute("UPDATE backends SET status='offline' WHERE id='b'", [])
        .unwrap();
    s.write(&state, 0, b"O").unwrap();
    s.flush(&state).unwrap();
    assert_eq!(std::fs::read(first).unwrap(), b"damaged!");
    s.cache.clear();
    assert_eq!(s.read(&state, 0, 8).unwrap(), b"Original");
}

#[test]
fn replication_queue_failure_does_not_clean_cache() {
    let (_dir, state, rx) = fixture();
    drop(rx);
    let mut s = open(&state);
    s.write(&state, 0, b"test").unwrap();
    assert!(s.flush(&state).is_err());
    assert!(s.cache[&0].dirty);
}

#[tokio::test]
async fn unix_disconnect_flushes_and_releases_writer() {
    use SanCommand::*;
    let (_dir, state, mut rx) = fixture();
    let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
    let task = tokio::spawn(handle_connection(state.clone(), "v".into(), server));
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut client, Write, 7, b"abc", SanStatus::Ok).await;
    assert_eq!(
        request(&mut client, GetSize, 0, b"", SanStatus::Ok).await,
        10u64.to_le_bytes()
    );
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(rx.try_recv().unwrap().version, 1);
    assert_eq!(open(&state).read(&state, 7, 3).unwrap(), b"abc");
}

#[tokio::test]
async fn loopback_retries_remote_placeholder_after_writer_closes() {
    use crate::engine::{push_replicator::push_pending, replication::process_stale_chunk_replicas};
    use crate::peer::client::PeerClient;
    use crate::state::{PeerConnection, PeerStatus};
    let (src, state, _rx) = fixture();
    let (_dst, mut remote, _remote_rx) = fixture();
    Arc::get_mut(&mut remote).unwrap().node_id = "peer".into();
    remote
        .db
        .write()
        .execute("UPDATE backends SET node_id='peer'", [])
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let address = format!("http://{addr}");
    receipts::link(&remote, "local", "http://local.invalid");
    let router = crate::api::router().with_state(remote.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    state.peers.insert(
        "peer".into(),
        PeerConnection {
            node_id: "peer".into(),
            address: address.clone(),
            peer_port: addr.port(),
            hostname: "test".into(),
            status: PeerStatus::Online,
            missed_heartbeats: 0,
        },
    );
    state
        .db
        .write()
        .execute(
            "INSERT INTO peers(node_id,address,status) VALUES ('peer',?1,'online')",
            [&address],
        )
        .unwrap();
    let client = PeerClient::new("");
    let mut disk = open(&state);
    disk.write(&state, 0, b"abcdefghABCDEFGH").unwrap();
    disk.flush(&state).unwrap();
    let push = || push_pending(&state, &client, disk.file_id, "peer", &address, None);
    assert_eq!(
        state
            .db
            .read()
            .query_row(
                "SELECT COUNT(*) FROM chunk_replicas WHERE node_id='peer' AND state='stale'",
                [],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
        2
    );
    assert_eq!(push().await.unwrap(), 2);
    assert_eq!(push().await.unwrap(), 0);
    assert_eq!(
        client
            .pull_chunk(&address, "peer", "v", disk.file_id, 0, 1, 8)
            .await
            .unwrap(),
        b"abcdefgh"
    );
    assert!(client
        .pull_chunk(&address, "peer", "v", disk.file_id, 0, 2, 8)
        .await
        .is_err());
    let mut writer = open(&remote);
    assert_eq!(writer.read(&remote, 6, 4).unwrap(), b"ghAB");
    disk.write(&state, 8, b"xy").unwrap();
    disk.flush(&state).unwrap();
    let stale = || {
        state.db.read().query_row("SELECT COUNT(*) FROM chunk_replicas WHERE node_id='peer' AND state='stale' AND backend_id=''",[],|r|r.get::<_,usize>(0)).unwrap()
    };
    assert_eq!(stale(), 1);
    process_stale_chunk_replicas(&state, &client).await;
    assert_eq!(stale(), 1);
    assert_eq!(
        remote
            .db
            .read()
            .query_row("SELECT version FROM file_map", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    writer.release(&remote);
    drop(writer);
    // Metadata succeeds but the source disappears before the HTTP PUT.
    let path = chunk::chunk_path(src.0.to_str().unwrap(), "v", disk.file_id, 1);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    process_stale_chunk_replicas(&state, &client).await;
    assert_eq!(stale(), 1);
    assert!(chunk::read_chunk_data(&remote.db.read(), disk.file_id, 8, 2, "v", "peer", 8).is_err());
    assert_eq!(
        chunk::read_chunk_data(&remote.db.read(), disk.file_id, 0, 2, "v", "peer", 8).unwrap(),
        b"ab"
    );
    std::fs::write(&path, bytes).unwrap();
    process_stale_chunk_replicas(&state, &client).await;
    assert_eq!(stale(), 0);
    assert_eq!(open(&remote).read(&remote, 6, 4).unwrap(), b"ghxy");
    server.abort();
    let _ = server.await;
}

#[test]
fn pull_rechecks_checksum_and_backend_before_publication() {
    use crate::engine::verified::Generation;
    let (dir, state, _rx) = fixture();
    let mut disk = open(&state);
    disk.write(&state, 0, b"previous").unwrap();
    disk.flush(&state).unwrap();
    disk.write(&state, 0, b"new data").unwrap();
    disk.flush(&state).unwrap();
    let id = chunk::deterministic_chunk_id(disk.file_id, 0);
    let path = chunk::chunk_path(dir.0.to_str().unwrap(), "v", disk.file_id, 0);
    let generation = Generation::load(&state.db.read(), id).unwrap();
    assert!(generation.install(&state, "b", b"previous").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"new data");
    std::fs::remove_file(&path).unwrap();
    state
        .db
        .write()
        .execute("UPDATE backends SET status='offline'", [])
        .unwrap();
    assert!(generation.install(&state, "b", b"new data").is_err());
    assert!(!path.exists());
    state
        .db
        .write()
        .execute("UPDATE backends SET status='online'", [])
        .unwrap();
    generation.install(&state, "b", b"new data").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new data");
}

#[tokio::test]
async fn received_chunk_replaces_dedup_reference_and_invalidates_old_peer() {
    use axum::extract::{Path, State};
    let (dir, state, _rx) = fixture();
    let mut disk = open(&state);
    disk.write(&state, 0, b"original").unwrap();
    disk.flush(&state).unwrap();
    let id = disk.file_id;
    disk.release(&state);
    drop(disk);
    {
        let db = state.db.write();
        let sha: String = db
            .query_row("SELECT sha256 FROM file_chunks", [], |r| r.get(0))
            .unwrap();
        let dest = chunk::dedup_chunk_path(dir.0.to_str().unwrap(), "v", &sha);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::rename(chunk::chunk_path(dir.0.to_str().unwrap(), "v", id, 0), dest).unwrap();
        db.execute_batch("UPDATE file_chunks SET dedup_sha256=sha256;
            INSERT INTO dedup_store(sha256,volume_id,backend_id,size_bytes) SELECT sha256,'v','b',8 FROM file_chunks;
            INSERT INTO chunk_replicas(chunk_id,node_id,state) SELECT id,'old','synced' FROM file_chunks;").unwrap();
    }
    assert_eq!(
        crate::api::chunks::read_chunk(State(state.clone()), Path(("v".into(), id, 0)))
            .await
            .unwrap()
            .1,
        b"original"
    );
    use sha2::{Digest, Sha256};
    let received_sha = format!("{:x}", Sha256::digest(b"received"));
    crate::api::chunks::sync_file_meta(
        source_headers(&state),
        State(state.clone()),
        axum::Json(serde_json::json!({
            "volume_id":"v","rel_path":"disk","size_bytes":8,"version":2,"chunk_count":1,
            "chunk_size_bytes":8,"pending_chunks":[[0,received_sha]]
        })),
    )
    .await
    .unwrap();
    let mut headers = source_headers(&state);
    headers.insert("X-CoreSAN-File-Version", "2".parse().unwrap());
    crate::api::chunks::write_chunk(
        headers,
        State(state.clone()),
        Path(("v".into(), id, 0)),
        axum::body::Bytes::from_static(b"received"),
    )
    .await
    .unwrap();
    assert_eq!(open(&state).read(&state, 0, 8).unwrap(), b"received");
    let db = state.db.read();
    assert_eq!(
        db.query_row("SELECT ref_count FROM dedup_store", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT state FROM chunk_replicas WHERE node_id='old'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "stale"
    );
}

#[tokio::test]
async fn announced_first_copy_is_not_a_hole_and_rejects_wrong_payload() {
    use axum::{
        extract::{Path, State},
        http::StatusCode,
        Json,
    };
    use sha2::{Digest, Sha256};
    let (dir, state, _rx) = fixture();
    let id = chunk::deterministic_file_id("v", "disk");
    let sha = format!("{:x}", Sha256::digest(b"expected"));
    let meta = serde_json::json!({"volume_id":"v","rel_path":"disk","size_bytes":16,"version":1,
        "chunk_count":2,"chunk_size_bytes":8,"pending_chunks":[[1,sha]]});
    crate::api::chunks::sync_file_meta(source_headers(&state), State(state.clone()), Json(meta))
        .await
        .unwrap();
    let read = |offset| chunk::read_chunk_data(&state.db.read(), id, offset, 8, "v", "local", 8);
    assert_eq!(read(0).unwrap(), [0; 8]);
    assert!(read(8).is_err());
    let mut headers = source_headers(&state);
    headers.insert("X-CoreSAN-File-Version", "1".parse().unwrap());
    let put = |bytes| {
        crate::api::chunks::write_chunk(
            headers.clone(),
            State(state.clone()),
            Path(("v".into(), id, 1)),
            axum::body::Bytes::from_static(bytes),
        )
    };
    assert_eq!(put(b"not same").await.unwrap_err().0, StatusCode::CONFLICT);
    assert!(!chunk::chunk_path(dir.0.to_str().unwrap(), "v", id, 1).exists());
    put(b"expected").await.unwrap();
    assert_eq!(read(8).unwrap(), b"expected");
}

mod allocation;
mod receipts;
mod repair;

#[test]
fn disk_cache_bounds_include_unaligned_maximum_requests() {
    let mib = 1024 * 1024;
    for chunk in [mib, 4 * mib, 32 * mib, 63 * mib, 90 * mib, 128 * mib] {
        let slots = cache_limit(chunk);
        assert!(slots <= MAX_CHUNK_CACHE);
        assert!(slots as u64 * chunk <= CACHE_BYTES);
        assert!(chunk::affected_chunks(chunk - 1, 64 * mib, chunk).len() <= slots);
    }
    assert_eq!(cache_limit(128 * mib), 2);
}

#[test]
fn failed_replica_migration_rolls_back_and_retries() {
    let (_dir, state, _rx) = fixture();
    let mut disk = open(&state);
    disk.write(&state, 0, b"survives").unwrap();
    disk.flush(&state).unwrap();
    let db = state.db.write();
    db.execute_batch(
        "ALTER TABLE chunk_replicas RENAME TO saved_replicas;
        CREATE TABLE chunk_replicas (
            chunk_id INTEGER, backend_id TEXT, node_id TEXT, state TEXT, synced_at TEXT,
            PRIMARY KEY (chunk_id, backend_id));
        INSERT INTO chunk_replicas SELECT * FROM saved_replicas;
        DROP TABLE saved_replicas;
        CREATE TABLE chunk_replicas_new(incompatible INTEGER);",
    )
    .unwrap();
    assert!(crate::db::init(&db).is_err());
    let count = || {
        db.query_row(
            "SELECT count(*) FROM chunk_replicas WHERE state='synced'",
            [],
            |r| r.get::<_, usize>(0),
        )
        .unwrap()
    };
    assert_eq!(count(), 1);
    db.execute_batch("DROP TABLE chunk_replicas_new").unwrap();
    crate::db::init(&db).unwrap();
    assert_eq!(count(), 1);
    assert_eq!(
        db.query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn truncated_write_frame_does_not_modify_previous_bytes() {
    let (_dir, state, mut rx) = fixture();
    let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
    let task = tokio::spawn(handle_connection(state.clone(), "v".into(), server));
    request(&mut client, SanCommand::Open, 0, b"disk", SanStatus::Ok).await;
    request(
        &mut client,
        SanCommand::Write,
        0,
        b"retained",
        SanStatus::Ok,
    )
    .await;
    let hdr = SanRequestHeader {
        magic: REQUEST_MAGIC,
        cmd: SanCommand::Write as u32,
        file_id: 0,
        offset: 0,
        size: 8,
        flags: 0,
    };
    client.write_all(&hdr.to_bytes()).await.unwrap();
    client.write_all(b"cut").await.unwrap();
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(rx.try_recv().unwrap().version, 1);
    assert!(rx.try_recv().is_err());
    assert_eq!(open(&state).read(&state, 0, 8).unwrap(), b"retained");
}

mod guest;

#[tokio::test]
async fn socket_restart_preserves_regular_file_and_live_listener() {
    let (dir, _state, _rx) = fixture();
    let path = PathBuf::from(dir.0.file_name().unwrap()).join("v.sock");
    std::fs::write(&path, b"keep").unwrap();
    assert!(bind_disk_socket(&path).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    std::fs::remove_file(&path).unwrap();
    let listener = bind_disk_socket(&path).await.unwrap();
    assert!(bind_disk_socket(&path).await.is_err());
    drop(listener);
    assert!(bind_disk_socket(&path).await.is_ok());
}

#[test]
fn socket_restart_offline_second_volume_denies_open() {
    use tokio::net::UnixStream;
    use tokio::time::{sleep, timeout, Duration};
    use SanCommand::*;

    // Keep the socket-directory override private to the child test process.
    const CHILD: &str = "CORESAN_TEST_OFFLINE_RESTART";
    if std::env::var_os(CHILD).is_none() {
        let root = TempDir(
            std::env::current_dir()
                .unwrap()
                .join(uuid::Uuid::new_v4().to_string()),
        );
        std::fs::create_dir(&root.0).unwrap();
        let name = concat!(
            module_path!(),
            "::socket_restart_offline_second_volume_denies_open"
        );
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(&root.0)
            .env(CHILD, "1")
            .env("VMM_SAN_SOCK_DIR", "sockets")
            .arg("--exact")
            .arg(name.split_once("::").unwrap().1)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(root.0.join("sockets/v.sock").exists());
        return;
    }
    assert_eq!(socket_dir(), "sockets");
    async fn connect(id: &str) -> UnixStream {
        loop {
            match UnixStream::connect(socket_path(id)).await {
                Ok(stream) => return stream,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    sleep(Duration::from_millis(5)).await
                }
                Err(e) => panic!("connect: {e}"),
            }
        }
    }

    let (dir, state, _rx) = fixture();
    let second = uuid::Uuid::new_v4().to_string();
    let id = chunk::deterministic_file_id(&second, "disk");
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO volumes(id,name,status) VALUES(?1,'second','online')",
            [&second],
        )
        .unwrap();
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES(?1,?2,'disk')",
            params![id, second],
        )
        .unwrap();
    }
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    runtime().block_on(async {
        spawn_all(state.clone());
        timeout(Duration::from_secs(3), async {
            let mut b = connect(&second).await;
            assert_eq!(
                request(&mut b, Open, 0, b"disk", SanStatus::Ok).await,
                id.to_le_bytes()
            );
            request(&mut b, Close, 0, b"", SanStatus::Ok).await;
            assert_eq!(
                state
                    .db
                    .write()
                    .execute("UPDATE volumes SET status='offline' WHERE id=?1", [&second])
                    .unwrap(),
                1
            );
        })
        .await
        .unwrap();
    });
    drop(state);

    let (_unused, mut fresh, _rx2) = fixture();
    Arc::get_mut(&mut fresh).unwrap().db =
        crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&fresh.db.write()).unwrap();
    runtime().block_on(async {
        spawn_all(fresh.clone());
        timeout(Duration::from_secs(3), async {
            let mut a = connect("v").await;
            request(&mut a, Open, 0, b"disk", SanStatus::Ok).await;
            assert_eq!(
                UnixStream::connect(socket_path(&second)).await.unwrap_err().kind(),
                std::io::ErrorKind::ConnectionRefused
            );
            let status: String = fresh.db.read().query_row(
                "SELECT v.status FROM volumes v JOIN file_map f ON f.volume_id=v.id WHERE v.id=?1 AND f.id=?2 AND f.rel_path='disk'",
                params![second, id], |row| row.get(0),
            ).unwrap();
            assert_eq!(status, "offline");

            // Exercise the independent OPEN check even with a reachable listener.
            spawn_volume_listener(fresh.clone(), second.clone(), "second".into());
            let mut b = connect(&second).await;
            let before = fresh.db.write().total_changes();
            assert!(request(&mut b, Open, 0, b"disk", SanStatus::ErrNotFound)
                .await
                .is_empty());
            assert_eq!(fresh.db.write().total_changes(), before);
            assert!(!fresh.disk_writers.contains_key(&id));
            request(&mut a, Flush, 0, b"", SanStatus::Ok).await;
            request(&mut a, Close, 0, b"", SanStatus::Ok).await;
        })
        .await
        .unwrap();
    });
}

#[tokio::test]
async fn socket_restart_reopens_sqlite_and_reads_flushed_bytes() {
    use SanCommand::*;
    let (dir, state, _rx) = fixture();
    let path = PathBuf::from(dir.0.file_name().unwrap()).join("v.sock");
    let listener = bind_disk_socket(&path).await.unwrap();
    let mut client = tokio::net::UnixStream::connect(&path).await.unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let worker = tokio::spawn(handle_connection(state, "v".into(), stream));
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut client, Write, 6, b"persist", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
    drop(listener);

    let (_unused, mut fresh, _fresh_rx) = fixture();
    Arc::get_mut(&mut fresh).unwrap().db =
        crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&fresh.db.write()).unwrap();
    assert_eq!(
        crate::engine::sanitize::run_startup_sanitize(&fresh).await,
        (2, 0, 0)
    );
    let listener = bind_disk_socket(&path).await.unwrap();
    let mut client = tokio::net::UnixStream::connect(&path).await.unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let worker = tokio::spawn(handle_connection(fresh, "v".into(), stream));
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    assert_eq!(
        request(&mut client, Read, 5, &[0; 8], SanStatus::Ok).await,
        b"\0persist"
    );
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    worker.await.unwrap().unwrap();
}

#[test]
fn closing_deleted_disk_cannot_release_recreated_writer() {
    let (_dir, state, _rx) = fixture();
    let first = open(&state);
    {
        let db = state.db.write();
        db.execute("DELETE FROM file_map WHERE id=?1", [first.file_id])
            .unwrap();
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path,write_owner,ownership_epoch)
            VALUES (?1,'v','disk','local',?2)",
            params![first.file_id, first.epoch],
        )
        .unwrap();
    }
    first.release(&state);
    assert_eq!(
        state
            .db
            .read()
            .query_row("SELECT write_owner FROM file_map", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "local"
    );
}

#[tokio::test]
async fn superseded_uds_writer_stays_denied_after_reconnect_and_restart() {
    use SanCommand::*;
    let (dir, state, mut events) = fixture();
    let socket = PathBuf::from(dir.0.file_name().unwrap()).join("v.sock");
    let listener = bind_disk_socket(&socket).await.unwrap();
    let mut client = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let task = tokio::spawn(handle_connection(state.clone(), "v".into(), stream));
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut client, Write, 0, b"original", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    assert_eq!(events.try_recv().unwrap().version, 1);
    request(&mut client, Write, 0, b"dirty!!!", SanStatus::Ok).await;
    *state.quorum_status.write().unwrap() = QuorumStatus::Fenced;
    state
        .db
        .write()
        .execute_batch(
            "UPDATE file_map SET ownership_epoch=ownership_epoch+1,
        write_owner='successor',write_lease_until='';",
        )
        .unwrap();
    *state.quorum_status.write().unwrap() = QuorumStatus::Active;
    request(&mut client, Write, 0, b"replayed", SanStatus::ErrIo).await;
    request(&mut client, Flush, 0, b"", SanStatus::ErrIo).await;
    request(&mut client, Close, 0, b"", SanStatus::ErrIo).await;
    drop(client);
    assert!(task.await.unwrap().is_err());
    assert!(events.try_recv().is_err());
    assert_eq!(
        state
            .db
            .read()
            .query_row("SELECT write_owner FROM file_map", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "successor"
    );
    let deny = |s: Arc<CoreSanState>| async {
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_connection(s, "v".into(), server));
        request(&mut client, Open, 0, b"disk", SanStatus::ErrLeaseDenied).await;
        request(&mut client, Write, 0, b"replayed", SanStatus::ErrNotFound).await;
        request(&mut client, Flush, 0, b"", SanStatus::ErrNotFound).await;
        drop(client);
        task.await.unwrap().unwrap();
    };
    deny(state.clone()).await;
    state
        .db
        .write()
        .execute("UPDATE file_map SET write_owner=''", [])
        .unwrap();
    deny(state.clone()).await;
    drop(state);
    drop(listener);
    let (_other, mut fresh, _rx) = fixture();
    Arc::get_mut(&mut fresh).unwrap().db =
        crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&fresh.db.write()).unwrap();
    deny(fresh.clone()).await;
    assert_eq!(
        fresh
            .db
            .read()
            .query_row("SELECT version FROM file_map", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        chunk::read_chunk_data(
            &fresh.db.read(),
            chunk::deterministic_file_id("v", "disk"),
            0,
            8,
            "v",
            "local",
            8
        )
        .unwrap(),
        b"original"
    );
}
