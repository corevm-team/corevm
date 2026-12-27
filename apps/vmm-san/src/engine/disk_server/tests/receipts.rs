use super::*;
use crate::{
    auth::PEER_SECRET_HEADER,
    peer::client::PeerClient,
    state::{PeerConnection, PeerStatus},
};
use serde_json::{json, Value};
use std::fs;

const SECRET: &str = "test-only-shared-key";
struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Server {
    async fn start(state: &Arc<CoreSanState>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = crate::api::router().with_state(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, task }
    }
    async fn post(&self, op: &str, body: &Value) -> Result<Value, u16> {
        let response = reqwest::Client::new()
            .post(format!("{}/api/replication/v1/{op}", self.url))
            .header(PEER_SECRET_HEADER, SECRET)
            .json(body)
            .send()
            .await
            .unwrap();
        if !response.status().is_success() {
            return Err(response.status().as_u16());
        }
        Ok(response.json().await.unwrap())
    }
    async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

fn identify(state: &mut Arc<CoreSanState>, id: &str) {
    let state = Arc::get_mut(state).unwrap();
    state.node_id = id.into();
    state.config.peer.secret = SECRET.into();
    let db = state.db.write();
    crate::load_or_create_node_id(&db);
    db.execute(
        "UPDATE node_settings SET value=?1 WHERE key='node_id'",
        [id],
    )
    .unwrap();
    db.execute("UPDATE backends SET node_id=?1", [id]).unwrap();
}

pub(super) fn link(state: &CoreSanState, peer: &str, url: &str) {
    state
        .db
        .write()
        .execute(
            "INSERT INTO peers(node_id,address,status) VALUES (?1,?2,'online')",
            params![peer, url],
        )
        .unwrap();
    state.peers.insert(
        peer.into(),
        PeerConnection {
            node_id: peer.into(),
            address: url.into(),
            peer_port: 0,
            hostname: "test".into(),
            status: PeerStatus::Online,
            missed_heartbeats: 0,
        },
    );
}

struct Pair {
    src: Arc<CoreSanState>,
    dst: Arc<CoreSanState>,
    source: Server,
    target: Server,
    disk: DiskSession,
    query: Value,
    _events: [Receiver<WriteEvent>; 2],
    _source_dir: TempDir,
    target_dir: TempDir,
}

impl Pair {
    async fn new() -> Self {
        let (source_dir, mut src, rx) = fixture();
        let (target_dir, mut dst, ry) = fixture();
        identify(&mut src, "source");
        identify(&mut dst, "target");
        let source = Server::start(&src).await;
        let target = Server::start(&dst).await;
        link(&src, "target", &target.url);
        link(&dst, "source", &source.url);
        let disk = open(&src);
        let query = json!({"checkpoint_id":"checkpoint-1","source_node":"source","target_node":"target",
            "volume_id":"v","rel_path":"disk","file_id":disk.file_id});
        Self {
            src,
            dst,
            source,
            target,
            disk,
            query,
            _events: [rx, ry],
            _source_dir: source_dir,
            target_dir,
        }
    }
    async fn transfer(&self, idx: Option<u32>) -> usize {
        crate::engine::push_replicator::push_pending(
            &self.src,
            &PeerClient::new(SECRET),
            self.disk.file_id,
            "target",
            &self.target.url,
            idx,
        )
        .await
        .unwrap()
    }
    async fn seed(&mut self) -> Value {
        self.disk.write(&self.src, 0, b"abcdefghABCDEFGH").unwrap();
        self.disk.flush(&self.src).unwrap();
        assert_eq!(self.transfer(None).await, 2);
        self.source.post("confirm", &self.query).await.unwrap()
    }
    fn count(&self) -> i64 {
        self.dst
            .db
            .read()
            .query_row("SELECT COUNT(*) FROM replication_receipts_v1", [], |r| {
                r.get(0)
            })
            .unwrap()
    }
    fn path(&self, idx: u32) -> PathBuf {
        chunk::chunk_path(
            self.target_dir.0.to_str().unwrap(),
            "v",
            self.disk.file_id,
            idx,
        )
    }
}

#[tokio::test]
async fn verify_selects_the_first_synced_online_local_copy_per_chunk() {
    let mut p = Pair::new().await;
    let pin = p.seed().await;
    // Insert a second replica for just the last chunk. Its backend sorts
    // before b but lacks the file, so an attempted read must fail.
    {
        let db = p.dst.db.write();
        db.execute(
            "INSERT INTO backends(id,node_id,path) VALUES ('a','target',?1)",
            [p.target_dir.0.join("missing").to_str().unwrap()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state)
             VALUES (?1,'a','target','synced')",
            [chunk::deterministic_chunk_id(p.disk.file_id, 1)],
        )
        .unwrap();
    }
    assert_eq!(p.target.post("verify", &pin).await, Err(503));
    p.dst
        .db
        .write()
        .execute("UPDATE backends SET status='offline' WHERE id='a'", [])
        .unwrap();
    assert_eq!(p.target.post("verify", &pin).await.unwrap(), pin);
    p.dst
        .db
        .write()
        .execute_batch(
            "UPDATE backends SET status='online' WHERE id='a';
         UPDATE chunk_replicas SET state='stale' WHERE backend_id='a';",
        )
        .unwrap();
    assert_eq!(p.target.post("verify", &pin).await.unwrap(), pin);
    p.dst
        .db
        .write()
        .execute("UPDATE backends SET status='offline' WHERE id='b'", [])
        .unwrap();
    assert_eq!(p.target.post("verify", &pin).await, Err(409));
}

#[tokio::test]
async fn stale_or_missing_pin_is_rejected_before_target_io() {
    let mut p = Pair::new().await;
    let old = p.seed().await;
    p.disk.flush(&p.src).unwrap();
    let current = p.source.post("confirm", &p.query).await.unwrap();
    assert_ne!(old, current);
    // Missing bytes would produce an I/O failure if VERIFY reached check_bytes.
    fs::remove_file(p.path(0)).unwrap();
    assert_eq!(p.target.post("verify", &old).await, Err(409));
    let mut other = current.clone();
    other["receipt_id"] = old["receipt_id"].clone();
    assert_eq!(p.target.post("verify", &other).await, Err(409));
    assert_eq!(p.target.post("verify", &current).await, Err(503));
    p.dst
        .db
        .write()
        .execute("DELETE FROM replication_receipts_v1", [])
        .unwrap();
    assert_eq!(p.target.post("verify", &current).await, Err(409));
    assert_eq!(p.count(), 0);
}

#[tokio::test]
async fn incomplete_transfer_and_dirty_cache_cannot_confirm() {
    let mut p = Pair::new().await;
    p.disk.write(&p.src, 0, b"abcdefghABCDEFGH").unwrap();
    assert!(p.source.post("confirm", &p.query).await.is_err());
    p.disk.flush(&p.src).unwrap();
    assert!(p.source.post("confirm", &p.query).await.is_err());
    assert_eq!(p.transfer(Some(0)).await, 1);
    // Even a forged sender-side synced marker is not remote durability.
    p.src
        .db
        .write()
        .execute(
            "UPDATE chunk_replicas SET state='synced' WHERE node_id='target'",
            [],
        )
        .unwrap();
    assert!(p.source.post("confirm", &p.query).await.is_err());
    assert_eq!(p.count(), 0);
    p.src
        .db
        .write()
        .execute(
            "UPDATE chunk_replicas SET state='stale' WHERE node_id='target'",
            [],
        )
        .unwrap();
    assert_eq!(p.transfer(Some(1)).await, 1);
    let receipt = p.source.post("confirm", &p.query).await.unwrap();
    assert_eq!(p.source.post("confirm", &p.query).await.unwrap(), receipt);
    assert_eq!(receipt["manifest"]["format"], 1);
    assert_eq!(receipt["manifest"]["chunk_count"], 2);
    p.disk.write(&p.src, 7, b"new").unwrap();
    assert!(p.source.post("confirm", &p.query).await.is_err());
    p.disk.flush(&p.src).unwrap();
    assert!(p.source.post("confirm", &p.query).await.is_err());
    assert_eq!(p.transfer(None).await, 2);
    assert!(p.target.post("verify", &receipt).await.is_err());
    let latest = p.source.post("confirm", &p.query).await.unwrap();
    assert_eq!(latest["manifest"]["version"], 2);
    assert_ne!(
        latest["manifest"]["manifest_sha256"],
        receipt["manifest"]["manifest_sha256"]
    );
}

#[tokio::test]
async fn restart_rechecks_exact_receipt_without_live_source() {
    let mut p = Pair::new().await;
    let proof = p.seed().await;
    let path = p.path(1);
    let db_path = p.target_dir.0.join("test.sqlite");
    p.target.stop().await;
    p.source.stop().await;
    drop(p.dst);
    // A fresh state, fresh SQLite connections and empty in-memory peer map.
    let (_unused, mut fresh, _rx) = fixture();
    {
        let state = Arc::get_mut(&mut fresh).unwrap();
        state.db = crate::state::DbPool::new(&db_path).unwrap();
        crate::db::init(&state.db.write()).unwrap();
        state.node_id = crate::load_or_create_node_id(&state.db.write());
        state.config.peer.secret = SECRET.into();
        *state.quorum_status.write().unwrap() = QuorumStatus::Degraded;
        state
            .db
            .write()
            .execute("UPDATE peers SET status='offline'", [])
            .unwrap();
    }
    let target = Server::start(&fresh).await;
    assert_eq!(target.post("verify", &proof).await.unwrap(), proof);
    let mut forged = proof.clone();
    forged["manifest"]["request"]["checkpoint_id"] = json!("another");
    assert!(target.post("verify", &forged).await.is_err());
    fs::write(&path, b"corrupt!").unwrap();
    assert!(target.post("verify", &proof).await.is_err());
    fs::remove_file(path).unwrap();
    assert!(target.post("verify", &proof).await.is_err());
}

#[tokio::test]
async fn node_change_quorum_loss_and_failed_receipt_commit_fail_closed() {
    let mut p = Pair::new().await;
    let proof = p.seed().await;
    assert_eq!(p.count(), 1);
    let mut wrong = p.query.clone();
    wrong["target_node"] = json!("source");
    assert!(p.source.post("confirm", &wrong).await.is_err());
    *p.dst.quorum_status.write().unwrap() = QuorumStatus::Fenced;
    assert!(p.target.post("verify", &proof).await.is_err());
    *p.dst.quorum_status.write().unwrap() = QuorumStatus::Active;
    p.dst
        .db
        .write()
        .execute(
            "UPDATE node_settings SET value='replacement' WHERE key='node_id'",
            [],
        )
        .unwrap();
    assert!(p.target.post("verify", &proof).await.is_err());
    assert!(p.source.post("confirm", &p.query).await.is_err());
    p.dst.db.write().execute_batch("UPDATE node_settings SET value='target' WHERE key='node_id';
        DELETE FROM replication_receipts_v1;
        CREATE TRIGGER reject BEFORE INSERT ON replication_receipts_v1 BEGIN SELECT RAISE(ABORT,'no space'); END;").unwrap();
    assert!(p.source.post("confirm", &p.query).await.is_err());
    assert_eq!(p.count(), 0);
    assert!(p.target.post("verify", &proof).await.is_err());
    p.target.stop().await;
    assert!(p.source.post("confirm", &p.query).await.is_err());
}

#[tokio::test]
async fn sparse_holes_are_explicit_and_untrusted_requests_fail() {
    let mut p = Pair::new().await;
    p.disk.write(&p.src, 16, b"tail").unwrap();
    p.disk.flush(&p.src).unwrap();
    assert_eq!(p.transfer(None).await, 1);
    let unauth = reqwest::Client::new()
        .post(format!("{}/api/replication/v1/confirm", p.source.url))
        .json(&p.query)
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);
    let proof = p.source.post("confirm", &p.query).await.unwrap();
    assert_eq!(proof["manifest"]["size_bytes"], 20);
    assert_eq!(proof["manifest"]["chunk_count"], 3);
    p.dst
        .db
        .write()
        .execute("DELETE FROM file_chunks WHERE chunk_index=0", [])
        .unwrap();
    assert!(p.target.post("verify", &proof).await.is_err());
    assert!(p.source.post("confirm", &p.query).await.is_err());
}

#[tokio::test]
async fn stale_seal_cannot_replace_the_latest_checkpoint_even_with_identical_bytes() {
    let mut p = Pair::new().await;
    let first = p.seed().await;
    // A second flush rotates the barrier without changing any disk bytes.
    p.disk.flush(&p.src).unwrap();
    p.query["checkpoint_id"] = json!("checkpoint-2");
    let second = p.source.post("confirm", &p.query).await.unwrap();
    assert_eq!(first["manifest"]["version"], second["manifest"]["version"]);
    assert_ne!(
        first["manifest"]["flush_id"],
        second["manifest"]["flush_id"]
    );
    assert!(p.target.post("seal", &first["manifest"]).await.is_err());
    assert!(p.target.post("verify", &first).await.is_err());
    assert_eq!(p.target.post("verify", &second).await.unwrap(), second);
    p.dst
        .db
        .write()
        .execute("DELETE FROM peers WHERE node_id='source'", [])
        .unwrap();
    assert_eq!(p.count(), 0);
    assert!(p.target.post("verify", &second).await.is_err());
}

#[cfg(target_os = "linux")]
mod admission;
mod capture;
mod grant;
mod races;
mod thin;

#[tokio::test]
async fn stalled_peer_bounded_backlog_recovers_latest_after_restart() {
    use crate::engine::{
        push_replicator::run_push_replicator, replication::process_stale_chunk_replicas,
    };
    use tokio::time::{timeout, Duration};
    // Stop responding after metadata was accepted. No timers drive ordering.
    let entered = Arc::new(tokio::sync::Notify::new());
    let signal = entered.clone();
    let router = axum::Router::new()
        .route(
            "/api/file-meta/sync",
            axum::routing::post(|| async { "ok" }),
        )
        .fallback(move || async move {
            signal.notify_one();
            std::future::pending::<()>().await
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stalled = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (dir, mut src, rx) = fixture();
    identify(&mut src, "source");
    link(&src, "target", &url);
    let (_healthy_dir, mut healthy, _events) = fixture();
    identify(&mut healthy, "healthy");
    link(&healthy, "source", "http://source.invalid");
    let online = Server::start(&healthy).await;
    link(&src, "healthy", &online.url);
    let mut disk = open(&src);
    let worker = tokio::spawn(run_push_replicator(src.clone(), rx));
    disk.write(&src, 0, b"original").unwrap();
    disk.flush(&src).unwrap();
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let wait_synced = || async {
        timeout(Duration::from_secs(3),async {
            loop {
                let ready:bool=src.db.read().query_row(
                    "SELECT EXISTS(SELECT 1 FROM chunk_replicas WHERE node_id='healthy' AND state='synced')",
                    [],|r|r.get(0)).unwrap();
                if ready {return;}
                tokio::task::yield_now().await;
            }
        }).await.expect("healthy peer blocked by stalled transfer");
    };
    wait_synced().await;
    disk.write(&src, 0, b"nextdata").unwrap();
    disk.flush(&src).unwrap();
    wait_synced().await;
    assert_eq!(open(&healthy).read(&healthy, 0, 8).unwrap(), b"nextdata");
    online.stop().await;
    let start = std::time::Instant::now();
    for i in 1..=192u64 {
        disk.write(&src, 0, &i.to_le_bytes()).unwrap();
        disk.flush(&src).unwrap();
    }
    let elapsed = start.elapsed();
    let stale = |s: &CoreSanState| {
        s.db.read()
            .query_row(
                "SELECT count(*) FROM chunk_replicas WHERE state='stale' AND node_id='target'",
                [],
                |r| r.get::<_, usize>(0),
            )
            .unwrap()
    };
    assert_eq!(stale(&src), 1);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    stalled.abort();
    let _ = stalled.await;
    disk.release(&src);
    drop(disk);
    drop(src);

    let (_unused, mut fresh, _rx) = fixture();
    let state = Arc::get_mut(&mut fresh).unwrap();
    state.db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&state.db.write()).unwrap();
    state.node_id = crate::load_or_create_node_id(&state.db.write());
    state.config.peer.secret = SECRET.into();
    assert_eq!(stale(&fresh), 1);
    let (_target_dir, mut dst, _ry) = fixture();
    identify(&mut dst, "target");
    let target = Server::start(&dst).await;
    fresh.db.write().execute("DELETE FROM peers", []).unwrap();
    link(&fresh, "target", &target.url);
    link(&dst, "source", "http://source.invalid");
    process_stale_chunk_replicas(&fresh, &PeerClient::new(SECRET)).await;
    assert_eq!(stale(&fresh), 0);
    let mut recovered = open(&dst);
    assert_eq!(recovered.read(&dst, 0, 8).unwrap(), 192u64.to_le_bytes());
    assert_eq!(
        dst.db
            .read()
            .query_row("SELECT version FROM file_map", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        194
    );
    target.stop().await;
    eprintln!("192 local flushes while remote PUT stalled: {elapsed:?}");
}

#[test]
fn stalled_consumer_has_bounded_notifications() {
    let (_dir, state, rx) = fixture();
    let mut disk = open(&state);
    for i in 0..192u64 {
        disk.write(&state, 0, &i.to_le_bytes()).unwrap();
        disk.flush(&state).unwrap();
    }
    assert!(rx.len() <= 64, "{} queued events", rx.len());
}

#[tokio::test]
async fn stale_retry_rotates_past_blocked_first_page() {
    use crate::engine::replication::retry_page;
    let mut p = Pair::new().await;
    p.disk.write(&p.src, 0, b"original").unwrap();
    p.disk.flush(&p.src).unwrap();
    p.src.db.write().execute_batch("
        DELETE FROM chunk_replicas WHERE node_id='target';
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200)
        INSERT INTO peers(node_id,address,status) SELECT 'waiting-'||i,'http://waiting-'||i,'online' FROM n;
        INSERT INTO chunk_replicas(chunk_id,node_id,state)
          SELECT c.id,p.node_id,'stale' FROM file_chunks c CROSS JOIN peers p WHERE p.node_id LIKE 'waiting-%';
        INSERT INTO chunk_replicas(chunk_id,node_id,state) SELECT id,'target','stale' FROM file_chunks;
    ").unwrap();
    let client = PeerClient::new(SECRET);
    let next = retry_page(&p.src, &client, 0).await;
    assert!(next > 0);
    assert!(!p.path(0).exists());
    assert_eq!(retry_page(&p.src, &client, next).await, 0);
    assert_eq!(fs::read(p.path(0)).unwrap(), b"original");
}

#[tokio::test]
async fn locked_volume_cannot_hide_other_volume_at_end_of_full_retry_page() {
    use crate::engine::replication::retry_page;

    let mut p = Pair::new().await;
    let locked = open(&p.dst);
    // Keep each request below the disk session cache limit. A occupies
    // the first 199 stale rows for the same peer, B exactly the last one.
    for (offset, chunks) in [(0, 100), (800, 99)] {
        p.disk.write(&p.src, offset, &vec![1; chunks * 8]).unwrap();
        p.disk.flush(&p.src).unwrap();
    }
    let volume = uuid::Uuid::new_v4().to_string();
    let file = chunk::deterministic_file_id(&volume, "disk");
    for state in [&p.src, &p.dst] {
        let db = state.db.write();
        db.execute(
            "INSERT INTO volumes(id,name,status,chunk_size_bytes) VALUES(?1,'second','online',8)",
            [&volume],
        )
        .unwrap();
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES(?1,?2,'disk')",
            params![file, volume],
        )
        .unwrap();
    }
    let mut other = DiskSession::open(&p.src, &volume, "disk".into()).unwrap();
    other.write(&p.src, 0, b"arrived!").unwrap();
    other.flush(&p.src).unwrap();
    let path = chunk::chunk_path(p.target_dir.0.to_str().unwrap(), &volume, file, 0);
    let stale = || {
        p.src
            .db
            .read()
            .query_row(
                "SELECT COUNT(*) FROM chunk_replicas WHERE node_id='target' AND state='stale'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(stale(), 200);
    let client = PeerClient::new(SECRET);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let next = retry_page(&p.src, &client, 0).await;
        assert!(next > 0);
        assert!(!path.exists());
        assert_eq!(retry_page(&p.src, &client, next).await, 0);
        assert_eq!(stale(), 199);
        assert_eq!(fs::read(&path).unwrap(), b"arrived!");
        assert!(!p.path(0).exists());
    })
    .await
    .unwrap();
    locked.release(&p.dst);
}

#[tokio::test]
async fn stale_local_copy_falls_back_after_oversized_peer_response() {
    use crate::engine::replication::process_stale_chunk_replicas;
    let mut p = Pair::new().await;
    let receipt = p.seed().await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let router = axum::Router::new().fallback(move || async move {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (
            [
                ("X-CoreSAN-File-Version", "1"),
                ("X-CoreSAN-Sender-Node", "bad"),
            ],
            "far too long",
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad = Server {
        url: format!("http://{}", listener.local_addr().unwrap()),
        task: tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    };
    link(&p.dst, "bad", &bad.url);
    fs::write(p.path(0), b"bad data").unwrap();
    p.dst
        .db
        .write()
        .execute_batch(
            "
        UPDATE chunk_replicas SET state='stale' WHERE node_id='target' AND chunk_id IN
            (SELECT id FROM file_chunks WHERE chunk_index=0);
        INSERT INTO chunk_replicas(chunk_id,node_id,state)
            SELECT id,'bad','synced' FROM file_chunks WHERE chunk_index=0;",
        )
        .unwrap();
    assert!(p.target.post("verify", &receipt).await.is_err());
    process_stale_chunk_replicas(&p.dst, &PeerClient::new(SECRET)).await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(fs::read(p.path(0)).unwrap(), b"abcdefgh");
    assert_eq!(p.target.post("verify", &receipt).await.unwrap(), receipt);
    bad.stop().await;
}

#[tokio::test]
async fn busy_disk_does_not_starve_another_disk_on_same_peer() {
    use crate::engine::replication::retry_page;
    let mut p = Pair::new().await;
    let blocked = open(&p.dst);
    p.disk.write(&p.src, 0, b"waiting!").unwrap();
    p.disk.flush(&p.src).unwrap();
    let other = chunk::deterministic_file_id("v", "other");
    p.src
        .db
        .write()
        .execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','other')",
            [other],
        )
        .unwrap();
    let mut disk = DiskSession::open(&p.src, "v", "other".into()).unwrap();
    disk.write(&p.src, 0, b"arrived!").unwrap();
    disk.flush(&p.src).unwrap();
    let client = PeerClient::new(SECRET);
    let next = retry_page(&p.src, &client, 0).await;
    assert!(next > 0);
    assert_eq!(retry_page(&p.src, &client, next).await, 0);
    assert_eq!(
        chunk::read_chunk_data(&p.dst.db.read(), other, 0, 8, "v", "target", 8).unwrap(),
        b"arrived!"
    );
    assert!(!p.path(0).exists());
    blocked.release(&p.dst);
    drop(blocked);
    retry_page(&p.src, &client, 0).await;
    assert_eq!(fs::read(p.path(0)).unwrap(), b"waiting!");
}

#[tokio::test]
async fn open_disk_proof_is_read_only_and_distinguishes_reused_names() {
    use SanCommand::*;
    let (_dir, mut state, _rx) = fixture();
    identify(&mut state, "source");
    let server = Server::start(&state).await;
    let file = chunk::deterministic_file_id("v", "disk");
    let url = format!("{}/api/replication/v1/open-disks/v/{file}", server.url);
    let http = reqwest::Client::new();
    let get = || http.get(&url).header(PEER_SECRET_HEADER, SECRET).send();
    let connect = || {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        (
            client,
            tokio::spawn(handle_connection(state.clone(), "v".into(), server)),
        )
    };
    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(get().await.unwrap().status(), 409);
    let (mut client, task) = connect();
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut client, Write, 0, b"original", SanStatus::Ok).await;
    assert_eq!(get().await.unwrap().status(), 409);
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let changes = || state.db.write().total_changes();
    let before = changes();
    let proof: Value = get()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(proof["client_pid"], std::process::id());
    assert_eq!(proof["transport"], "coresan-uds");
    assert_eq!(proof["file_id"], file.to_string());
    assert_eq!(proof["version"], 1);
    assert_eq!(get().await.unwrap().json::<Value>().await.unwrap(), proof);
    assert_eq!(changes(), before);
    state
        .db
        .write()
        .execute("UPDATE volumes SET name='renamed'", [])
        .unwrap();
    assert_eq!(get().await.unwrap().json::<Value>().await.unwrap(), proof);
    request(&mut client, Write, 0, b"new data", SanStatus::Ok).await;
    assert_eq!(get().await.unwrap().status(), 409);
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let changed: Value = get().await.unwrap().json().await.unwrap();
    assert_eq!(proof["local_instance_id"], changed["local_instance_id"]);
    assert_eq!(proof["session_id"], changed["session_id"]);
    assert_ne!(proof["flush_id"], changed["flush_id"]);
    state
        .db
        .write()
        .execute("UPDATE file_map SET rel_path='renamed'", [])
        .unwrap();
    assert_eq!(get().await.unwrap().status(), 409);
    state
        .db
        .write()
        .execute("UPDATE file_map SET rel_path='disk'", [])
        .unwrap();
    assert_eq!(get().await.unwrap().status(), 409);
    drop(client);
    assert!(task.await.unwrap().is_err());
    let (mut client, task) = connect();
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let reopened: Value = get().await.unwrap().json().await.unwrap();
    assert_eq!(proof["local_instance_id"], reopened["local_instance_id"]);
    assert_ne!(proof["session_id"], reopened["session_id"]);
    request(&mut client, Close, 0, b"", SanStatus::Ok).await;
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(get().await.unwrap().status(), 409);
    {
        let db = state.db.write();
        crate::services::file::FileService::delete(&db, "v", "disk").unwrap();
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','disk')",
            [file],
        )
        .unwrap();
    }
    let (mut client, task) = connect();
    request(&mut client, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut client, Write, 0, b"original", SanStatus::Ok).await;
    request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
    let replaced: Value = get().await.unwrap().json().await.unwrap();
    assert_eq!(proof["file_id"], replaced["file_id"]);
    assert_eq!(proof["version"], replaced["version"]);
    assert_ne!(proof["local_instance_id"], replaced["local_instance_id"]);
    drop(client);
    task.await.unwrap().unwrap();
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_uds_flushes_during_peer_repair_survive_restart() {
    use crate::engine::replication::process_stale_chunk_replicas;
    use tokio::{
        sync::{Barrier, Notify},
        time::{timeout, Duration, Instant},
    };
    use SanCommand::*;
    const WRITERS: usize = 4;
    const ROUNDS: u64 = 24;
    let mut p = Pair::new().await;
    p.seed().await;
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (arrived, release) = (entered.clone(), resume.clone());
    // Delay the real CoreSAN GET response. The repair task must not be
    // holding any DB locks while the four distinct UDS disks are flushed.
    let router = crate::api::router()
        .with_state(p.src.clone())
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let (arrived, release) = (arrived.clone(), release.clone());
                async move {
                    let response = next.run(req).await;
                    arrived.notify_one();
                    release.notified().await;
                    response
                }
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = Server {
        url: format!("http://{}", listener.local_addr().unwrap()),
        task: tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    };
    p.dst
        .db
        .write()
        .execute(
            "UPDATE peers SET address=?1 WHERE node_id='source'",
            [&peer.url],
        )
        .unwrap();
    p.dst.peers.get_mut("source").unwrap().address = peer.url.clone();
    fs::write(p.path(0), b"bad data").unwrap();
    p.dst
        .db
        .write()
        .execute(
            "UPDATE chunk_replicas SET state='stale' WHERE node_id='target'
        AND chunk_id IN (SELECT id FROM file_chunks WHERE chunk_index=0)",
            [],
        )
        .unwrap();
    let dst = p.dst.clone();
    let repair =
        tokio::spawn(
            async move { process_stale_chunk_replicas(&dst, &PeerClient::new(SECRET)).await },
        );
    timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    let gate = Arc::new(Barrier::new(WRITERS));
    let mut writers = tokio::task::JoinSet::new();
    let start = Instant::now();
    for index in 0..WRITERS {
        let path = format!("load-{index}");
        let file = chunk::deterministic_file_id("v", &path);
        p.dst
            .db
            .write()
            .execute(
                "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v',?2)",
                params![file, path],
            )
            .unwrap();
        let dst = p.dst.clone();
        let gate = gate.clone();
        writers.spawn(async move {
            let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
            let task = tokio::spawn(handle_connection(dst, "v".into(), server));
            request(&mut client, Open, 0, path.as_bytes(), SanStatus::Ok).await;
            let mut timings = Vec::new();
            for round in 1..=ROUNDS {
                let bytes = ((index as u64) << 32 | round).to_le_bytes();
                request(&mut client, Write, 0, &bytes, SanStatus::Ok).await;
                gate.wait().await;
                let t = Instant::now();
                request(&mut client, Flush, 0, b"", SanStatus::Ok).await;
                timings.push(t.elapsed());
            }
            request(&mut client, Close, 0, b"", SanStatus::Ok).await;
            drop(client);
            task.await.unwrap().unwrap();
            timings
        });
    }
    let mut timings = Vec::new();
    timeout(Duration::from_secs(90), async {
        while let Some(done) = writers.join_next().await {
            timings.extend(done.unwrap());
        }
    })
    .await
    .unwrap();
    timings.sort();
    let n = timings.len();
    assert_eq!(n, WRITERS * ROUNDS as usize);
    assert_eq!(p._events[1].len(), 64);
    eprintln!(
        "CoreSAN load {n} UDS FLUSH, elapsed {:?}, p50 {:?}, p95 {:?}, max {:?}, queue 64",
        start.elapsed(),
        timings[n / 2],
        timings[n * 95 / 100],
        timings[n - 1]
    );
    assert!(!repair.is_finished());
    resume.notify_one();
    repair.await.unwrap();
    peer.stop().await;
    p.target.stop().await;
    drop(p.dst);
    let (_temp, mut fresh, _rx) = fixture();
    let state = Arc::get_mut(&mut fresh).unwrap();
    state.db = crate::state::DbPool::new(&p.target_dir.0.join("test.sqlite")).unwrap();
    crate::db::init(&state.db.write()).unwrap();
    state.node_id = crate::load_or_create_node_id(&state.db.write());
    assert_eq!(
        crate::engine::sanitize::run_startup_sanitize(&fresh).await,
        (6, 0, 0)
    );
    assert_eq!(
        open(&fresh).read(&fresh, 0, 16).unwrap(),
        b"abcdefghABCDEFGH"
    );
    for i in 0..WRITERS {
        let mut disk = DiskSession::open(&fresh, "v", format!("load-{i}")).unwrap();
        assert_eq!(
            disk.read(&fresh, 0, 8).unwrap(),
            ((i as u64) << 32 | ROUNDS).to_le_bytes()
        );
        assert_eq!(
            fresh
                .db
                .read()
                .query_row(
                    "SELECT version FROM file_map WHERE id=?1",
                    [disk.file_id],
                    |r| r.get::<_, u64>(0)
                )
                .unwrap(),
            ROUNDS
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_volume_slots_keep_independent_writers_and_receipts() {
    use crate::engine::push_replicator::push_pending;
    use SanCommand::*;
    let mut p = Pair::new().await;
    let checkpoint = uuid::Uuid::new_v4().to_string();
    p.query["checkpoint_id"] = json!(checkpoint);
    p.disk.release(&p.src);
    drop(p.disk);
    let first = chunk::deterministic_file_id("v", "disk");
    let second = chunk::deterministic_file_id("v", "data");
    p.src
        .db
        .write()
        .execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','data')",
            [second],
        )
        .unwrap();
    let connect = || {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        (
            client,
            tokio::spawn(handle_connection(p.src.clone(), "v".into(), server)),
        )
    };
    let (mut a, ta) = connect();
    let (mut b, tb) = connect();
    assert_eq!(
        request(&mut a, Open, 0, b"disk", SanStatus::Ok).await,
        first.to_le_bytes()
    );
    assert_eq!(
        request(&mut b, Open, 0, b"data", SanStatus::Ok).await,
        second.to_le_bytes()
    );
    request(&mut a, Write, 0, b"slot-one", SanStatus::Ok).await;
    request(&mut b, Write, 0, b"slot-two", SanStatus::Ok).await;
    async fn paired(
        a: &mut tokio::net::UnixStream,
        b: &mut tokio::net::UnixStream,
        cmd: SanCommand,
    ) {
        let gate = tokio::sync::Barrier::new(2);
        tokio::join!(
            async {
                gate.wait().await;
                request(a, cmd, 0, b"", SanStatus::Ok).await
            },
            async {
                gate.wait().await;
                request(b, cmd, 0, b"", SanStatus::Ok).await
            }
        );
    }
    paired(&mut a, &mut b, Flush).await;
    let proof = |id| {
        let url = format!("{}/api/replication/v1/open-disks/v/{id}", p.source.url);
        async move {
            reqwest::Client::new()
                .get(url)
                .header(PEER_SECRET_HEADER, SECRET)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let (pa, pb) = tokio::join!(proof(first), proof(second));
    for field in ["file_id", "session_id", "local_instance_id", "flush_id"] {
        assert_ne!(pa[field], pb[field]);
    }
    let client = PeerClient::new(SECRET);
    for id in [first, second] {
        assert_eq!(
            push_pending(&p.src, &client, id, "target", &p.target.url, None)
                .await
                .unwrap(),
            1
        );
    }
    let mut other = p.query.clone();
    other["file_id"] = json!(second);
    assert!(p.source.post("confirm", &other).await.is_err());
    other["rel_path"] = json!("data");
    let (ra, rb) = tokio::join!(
        p.source.post("confirm", &p.query),
        p.source.post("confirm", &other)
    );
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_ne!(ra["receipt_id"], rb["receipt_id"]);
    assert_eq!(ra["manifest"]["flush_id"], pa["flush_id"]);
    assert_eq!(rb["manifest"]["flush_id"], pb["flush_id"]);
    grant::check(
        &p.src,
        &p.dst,
        &p.target,
        &checkpoint,
        [("disk", &pa, &ra), ("data", &pb, &rb)],
    )
    .await;
    let mut mixed = ra.clone();
    mixed["manifest"] = rb["manifest"].clone();
    assert!(p.target.post("verify", &mixed).await.is_err());

    // Closing and reopening just one disk must not disturb the other slot.
    request(&mut a, Close, 0, b"", SanStatus::Ok).await;
    assert!(!p.src.disk_writers.contains_key(&first));
    assert_eq!(proof(second).await, pb);
    assert_eq!(p.source.post("confirm", &other).await.unwrap(), rb);
    request(&mut a, Open, 0, b"disk", SanStatus::Ok).await;
    request(&mut a, Flush, 0, b"", SanStatus::Ok).await;
    assert_ne!(proof(first).await["session_id"], pa["session_id"]);
    assert_eq!(proof(second).await, pb);
    let replacement = p.source.post("confirm", &p.query).await.unwrap();
    assert!(p.target.post("verify", &ra).await.is_err());
    assert_eq!(p.target.post("verify", &rb).await.unwrap(), rb);
    paired(&mut a, &mut b, Close).await;
    drop((a, b));
    ta.await.unwrap().unwrap();
    tb.await.unwrap().unwrap();
    assert!(p.src.disk_writers.is_empty());
    assert_eq!(
        p.src
            .db
            .read()
            .query_row(
                "SELECT count(*) FROM uds_sessions_v1 WHERE active=0 AND revoked=0",
                [],
                |row| row.get::<_, usize>(0)
            )
            .unwrap(),
        2
    );
    assert!(p.source.post("confirm", &p.query).await.is_err());
    assert!(p.source.post("confirm", &other).await.is_err());
    for r in [replacement, rb] {
        assert_eq!(p.target.post("verify", &r).await.unwrap(), r);
    }
    for (id, bytes) in [(first, b"slot-one"), (second, b"slot-two")] {
        assert_eq!(
            chunk::read_chunk_data(&p.dst.db.read(), id, 0, 8, "v", "target", 8).unwrap(),
            bytes
        );
    }
}

#[tokio::test]
async fn journal_rejects_replaced_peer_during_pull() {
    use crate::engine::verified::{resume_repairs, Generation};
    use tokio::sync::Notify;
    let mut p = Pair::new().await;
    let receipt = p.seed().await;
    let id = chunk::deterministic_chunk_id(p.disk.file_id, 0);
    let g = Generation::load(&p.dst.db.read(), id).unwrap();
    fs::write(p.path(0), b"bad data").unwrap();
    chunk::FAIL_SYNC.with(|f| f.set(Some("space")));
    assert!(g.install(&p.dst, "b", b"abcdefgh").is_err());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (arrive, wait) = (entered.clone(), release.clone());
    let router = axum::Router::new().fallback(move || async move {
        arrive.notify_one();
        wait.notified().await;
        (
            [
                ("X-CoreSAN-File-Version", "1"),
                ("X-CoreSAN-Sender-Node", "old"),
            ],
            "abcdefgh",
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let old = Server {
        url: format!("http://{}", listener.local_addr().unwrap()),
        task: tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    };
    link(&p.dst, "old", &old.url);
    {
        let db = p.dst.db.write();
        db.execute(
            "UPDATE chunk_replicas SET state='error' WHERE chunk_id=?1",
            [id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO chunk_replicas(chunk_id,node_id,state) VALUES (?1,'old','synced')",
            [id],
        )
        .unwrap();
    }
    let intent = || {
        p.dst.db.read().query_row(
            "SELECT file_id,content_tag,version,sha256,root FROM repair_intents_v1
             WHERE chunk_id=?1 AND backend_id='b' AND node_id=?2",
            params![id,p.dst.node_id],
            |r| Ok((r.get::<_,i64>(0)?, r.get::<_,Vec<u8>>(1)?, r.get::<_,i64>(2)?,
                    r.get::<_,String>(3)?, r.get::<_,String>(4)?)),
        )
    };
    let original = intent().unwrap();
    let dst = p.dst.clone();
    let job = tokio::spawn(async move { resume_repairs(&dst).await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    p.dst
        .db
        .write()
        .execute("DELETE FROM peers WHERE node_id='old'", [])
        .unwrap();
    p.dst.peers.remove("old");
    link(&p.dst, "replacement", &old.url);
    release.notify_one();
    assert_eq!(job.await.unwrap(), (0, 1));
    assert_eq!(intent().unwrap(), original);
    assert_eq!(fs::read(p.path(0)).unwrap(), b"bad data");
    assert!(p.target.post("verify", &receipt).await.is_err());
    p.dst
        .db
        .write()
        .execute(
            "UPDATE chunk_replicas SET state='synced' WHERE chunk_id=?1 AND node_id='source'",
            [id],
        )
        .unwrap();
    assert_eq!(resume_repairs(&p.dst).await.unwrap(), (1, 0));
    assert!(matches!(intent(), Err(rusqlite::Error::QueryReturnedNoRows)));
    assert_eq!(fs::read(p.path(0)).unwrap(), b"abcdefgh");
    assert_eq!(p.target.post("verify", &receipt).await.unwrap(), receipt);
}

#[tokio::test]
async fn removed_peer_cannot_rewrite_confirmed_disk() {
    use sha2::Digest;
    let mut p = Pair::new().await;
    let receipt = p.seed().await;
    link(&p.dst, "old", "http://old.invalid");
    p.dst
        .db
        .write()
        .execute("DELETE FROM peers WHERE node_id='old'", [])
        .unwrap();
    // An obsolete cache entry or the correct shared secret is insufficient.
    let client = PeerClient::new(SECRET);
    let put = client
        .push_chunk_versioned(
            &p.target.url,
            "v",
            p.disk.file_id,
            0,
            b"abcdefgh".to_vec(),
            "disk",
            "old",
            (1, &format!("{:x}", sha2::Sha256::digest(b"abcdefgh"))),
        )
        .await;
    let meta = reqwest::Client::new()
        .post(format!("{}/api/file-meta/sync", p.target.url))
        .header(PEER_SECRET_HEADER, SECRET)
        .header("X-CoreSAN-Sender-Node", "old")
        .json(
            &json!({"volume_id":"v","rel_path":"disk","size_bytes":8,"version":2,
            "chunk_count":1,"chunk_size_bytes":8,"pending_chunks":[[0,"0".repeat(64)]]}),
        )
        .send()
        .await
        .unwrap();
    assert!(
        put.is_err(),
        "obsolete PUT accepted, metadata response {}",
        meta.status()
    );
    assert_eq!(meta.status().as_u16(), 403);
    assert_eq!(p.target.post("verify", &receipt).await.unwrap(), receipt);
    assert_eq!(fs::read(p.path(0)).unwrap(), b"abcdefgh");
}

#[tokio::test]
async fn offline_target_retry_restores_receipt_without_second_flush() {
    use crate::engine::replication::retry_page;
    let mut p = Pair::new().await;
    let client = PeerClient::new(SECRET);
    let status = |value: &str| {
        assert_eq!(
            p.dst
                .db
                .write()
                .execute(
                    "UPDATE backends SET status=?1 WHERE id='b' AND node_id='target'",
                    [value],
                )
                .unwrap(),
            1
        );
    };
    status("offline");
    p.disk.write(&p.src, 0, b"restored").unwrap();
    p.disk.flush(&p.src).unwrap();
    let point = || (*p.src.disk_writers.get(&p.disk.file_id).unwrap()).unwrap();
    let original = point();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let cursor = retry_page(&p.src, &client, 0).await;
        assert!(!p.path(0).exists());
        assert!(p.source.post("confirm", &p.query).await.is_err());
        assert_eq!(p.count(), 0);
        let remote: String = p
            .src
            .db
            .read()
            .query_row(
                "SELECT state FROM chunk_replicas WHERE chunk_id=?1 AND node_id='target'",
                [chunk::deterministic_chunk_id(p.disk.file_id, 0)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remote, "stale");

        status("online");
        retry_page(&p.src, &client, cursor).await;
        assert_eq!(fs::read(p.path(0)).unwrap(), b"restored");
        let receipt = p.source.post("confirm", &p.query).await.unwrap();
        assert_eq!(p.target.post("verify", &receipt).await.unwrap(), receipt);
        assert_eq!(point(), original);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn overflow_recovers_flushed_bytes_before_the_next_poll() {
    use tokio::time::{interval_at, sleep, timeout, Duration, Instant};
    let mut p = Pair::new().await;
    // Leave the push queue full. Only durable repair can deliver this flush.
    for i in 0..p._events[0].max_capacity() {
        p.src
            .write_tx
            .send(WriteEvent {
                volume_id: "busy".into(),
                file_id: i as i64,
                rel_path: format!("pending-{i}"),
                version: 1,
                writer_node_id: p.src.node_id.clone(),
            })
            .unwrap();
    }
    p.disk.write(&p.src, 0, b"overflow").unwrap();
    p.disk.flush(&p.src).unwrap();
    assert!(!p.path(0).exists());
    let delayed = Duration::from_secs(60);
    let tick = interval_at(Instant::now() + delayed, delayed);
    let worker = crate::engine::replication::run(p.src.clone(), tick);
    let delivered = async {
        loop {
            let synced: bool = p
                .src
                .db
                .read()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM chunk_replicas
                 WHERE chunk_id=?1 AND node_id='target' AND state='synced')",
                    [chunk::deterministic_chunk_id(p.disk.file_id, 0)],
                    |r| r.get(0),
                )
                .unwrap();
            if synced {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = worker => panic!("repair exited"),
        result = timeout(Duration::from_secs(5), delivered) => result.unwrap(),
    }
    assert_eq!(fs::read(p.path(0)).unwrap(), b"overflow");
    let receipt = p.source.post("confirm", &p.query).await.unwrap();
    assert_eq!(p.target.post("verify", &receipt).await.unwrap(), receipt);
}
