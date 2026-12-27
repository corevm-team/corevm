//! Direct disk I/O server — serves VM disk reads/writes via Unix Domain Socket.
//!
//! Bypasses FUSE entirely. One UDS listener per volume, one tokio task per VM connection.
//! Each session caches verified chunk images and writes through the shared chunk store.

use crate::state::CoreSanState;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use vmm_core::san_disk::*;

const MAX_CHUNK_CACHE: usize = 128;
const CACHE_BYTES: u64 = 256 * 1024 * 1024;

fn cache_limit(chunk_size: u64) -> usize {
    (CACHE_BYTES / chunk_size).min(MAX_CHUNK_CACHE as u64) as usize
}

/// Cached chunk in RAM (same concept as FUSE ChunkBuffer).
struct ChunkBuf {
    data: Vec<u8>,
    dirty: bool,
    written_end: u64,
    first_dirty: std::time::Instant,
    last_write: std::time::Instant,
}

/// Only an explicit successful barrier can expose a generation. Evictions
/// can commit a subset of dirty chunks and must not create this marker.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FlushPoint {
    pub version: i64,
    pub epoch: i64,
    pub tag: [u8; 16],
    pub token: uuid::Uuid,
    pub instance: [u8; 16],
    pub session: uuid::Uuid,
    pub client_pid: Option<i32>,
}

pub(crate) type Writers = Arc<dashmap::DashMap<i64, Option<FlushPoint>>>;

/// Per-connection state.
struct DiskSession {
    volume_id: String,
    file_id: i64,
    rel_path: String,
    chunk_size: u64,
    local_raid: String,
    epoch: i64,
    tag: [u8; 16],
    instance: [u8; 16],
    session: uuid::Uuid,
    client_pid: Option<i32>,
    writers: Writers,
    cache: HashMap<u32, ChunkBuf>, // chunk_index -> buffer
}

/// Spawn UDS listeners for all online volumes.
pub fn spawn_all(state: Arc<CoreSanState>) {
    let volumes: Vec<(String, String)> = {
        let db = state.db.read();
        let mut stmt = db
            .prepare("SELECT id, name FROM volumes WHERE status = 'online'")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    };

    // Ensure socket directory exists
    std::fs::create_dir_all(vmm_core::san_disk::socket_dir()).ok();

    for (vol_id, vol_name) in volumes {
        spawn_volume_listener(state.clone(), vol_id, vol_name);
    }
}

async fn bind_disk_socket(path: &std::path::Path) -> std::io::Result<UnixListener> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    // Volume creation and startup can both ask for the same listener.
    static BIND: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = BIND.lock().await;
    let occupied = match UnixListener::bind(path) {
        Err(e) if e.kind() == ErrorKind::AddrInUse => e,
        result => return result,
    };
    let before = std::fs::symlink_metadata(path)?;
    if !before.file_type().is_socket() {
        return Err(occupied);
    }
    let probe = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        tokio::net::UnixStream::connect(path),
    )
    .await;
    if !matches!(probe, Ok(Err(ref e)) if e.kind() == ErrorKind::ConnectionRefused) {
        return Err(occupied);
    }
    let now = std::fs::symlink_metadata(path)?;
    if (now.dev(), now.ino()) != (before.dev(), before.ino()) {
        return Err(occupied);
    }
    std::fs::remove_file(path)?;
    UnixListener::bind(path)
}

/// Spawn a single UDS listener for a volume.
pub fn spawn_volume_listener(state: Arc<CoreSanState>, volume_id: String, volume_name: String) {
    // Ensure socket directory exists
    std::fs::create_dir_all(vmm_core::san_disk::socket_dir()).ok();

    let sock_path = socket_path(&volume_id);

    tokio::spawn(async move {
        let listener = match bind_disk_socket(std::path::Path::new(&sock_path)).await {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("Disk server: cannot bind {}: {}", sock_path, e);
                return;
            }
        };

        // Make socket world-accessible (vmm-server runs as root too)
        std::fs::set_permissions(
            &sock_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o666),
        )
        .ok();

        tracing::info!(
            "Disk server: listening on {} (volume '{}')",
            sock_path,
            volume_name
        );

        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let deadline = tokio::time::Instant::now() + FIRST_HEADER_TIMEOUT;
                    let state = state.clone();
                    let vid = volume_id.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_accepted(state, vid, stream, deadline).await {
                            tracing::warn!("Disk server: connection error: {}", e);
                        }
                    });
                }
                Err(e) => {
                    tracing::error!("Disk server: accept error: {}", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                }
            }
        }
    });
}

use crate::state::QuorumStatus;
use crate::storage::chunk;
use rusqlite::params;

mod inspect;

const FIRST_HEADER_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(2);

#[cfg(test)]
async fn handle_connection(
    state: Arc<CoreSanState>,
    volume_id: String,
    stream: tokio::net::UnixStream,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + FIRST_HEADER_TIMEOUT;
    handle_accepted(state, volume_id, stream, deadline).await
}

async fn handle_accepted(
    state: Arc<CoreSanState>,
    volume_id: String,
    mut stream: tokio::net::UnixStream,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    // Only the first command on a real Unix socket may inspect metadata.
    let mut header = [0; SanRequestHeader::SIZE];
    if !matches!(
        tokio::time::timeout_at(deadline, stream.read_exact(&mut header[..8])).await,
        Ok(Ok(_))
    ) || tokio::time::Instant::now() >= deadline
    {
        return Ok(());
    }
    let prefix = SanRequestHeader::from_bytes(&header);
    if prefix.magic == REQUEST_MAGIC && prefix.cmd == SanCommand::Inspect as u32 {
        inspect::serve(state, &volume_id, &mut stream, header, deadline).await;
        return Ok(());
    }
    if !matches!(
        tokio::time::timeout_at(deadline, stream.read_exact(&mut header[8..])).await,
        Ok(Ok(_))
    ) || tokio::time::Instant::now() >= deadline
    {
        return Ok(());
    }
    let pid = stream.peer_cred().ok().and_then(|cred| cred.pid());
    handle_stream(
        state,
        volume_id,
        Some((SanRequestHeader::from_bytes(&header), pid, deadline)),
        stream,
    )
    .await
}

async fn handle_stream(
    state: Arc<CoreSanState>,
    volume_id: String,
    mut first: Option<(SanRequestHeader, Option<i32>, tokio::time::Instant)>,
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
) -> Result<(), String> {
    let mut session: Option<DiskSession> = None;
    let mut req_buf = [0u8; SanRequestHeader::SIZE];

    let client_pid = first.as_ref().and_then(|(_, pid, _)| *pid);
    loop {
        let (req, first_deadline) = if let Some((header, _, deadline)) = first.take() {
            (header, Some(deadline))
        } else {
            if stream.read_exact(&mut req_buf).await.is_err() {
                break;
            }
            (SanRequestHeader::from_bytes(&req_buf), None)
        };
        if req.magic != REQUEST_MAGIC {
            send_response(
                &mut stream,
                SanResponseHeader::err(SanStatus::ErrProtocol),
                &[],
            )
            .await;
            break;
        }

        let cmd = match SanCommand::from_u32(req.cmd) {
            Some(c) => c,
            None => {
                send_response(
                    &mut stream,
                    SanResponseHeader::err(SanStatus::ErrProtocol),
                    &[],
                )
                .await;
                continue;
            }
        };

        if (matches!(cmd, SanCommand::Open) && req.size > 4096) || req.size > 64 * 1024 * 1024 {
            send_response(
                &mut stream,
                SanResponseHeader::err(SanStatus::ErrProtocol),
                &[],
            )
            .await;
            break;
        }
        match cmd {
            SanCommand::Inspect => {
                send_response(
                    &mut stream,
                    SanResponseHeader::err(SanStatus::ErrProtocol),
                    &[],
                )
                .await;
                break;
            }
            SanCommand::Open => {
                // Read rel_path from payload
                let mut path_buf = vec![0u8; req.size as usize];
                if let Some(deadline) = first_deadline {
                    // A ready read can win timeout_at even after the deadline.
                    if !matches!(
                        tokio::time::timeout_at(deadline, stream.read_exact(&mut path_buf)).await,
                        Ok(Ok(_))
                    ) || tokio::time::Instant::now() >= deadline
                    {
                        break;
                    }
                } else if stream.read_exact(&mut path_buf).await.is_err() {
                    break;
                }
                let result = if session.is_some() {
                    Err(SanStatus::ErrLeaseDenied)
                } else if let Ok(path) = String::from_utf8(path_buf) {
                    DiskSession::open(&state, &volume_id, path)
                } else {
                    Err(SanStatus::ErrProtocol)
                };
                match result {
                    Ok(mut sess) => {
                        sess.client_pid = client_pid;
                        let fid = sess.file_id.to_le_bytes();
                        session = Some(sess);
                        send_response(&mut stream, SanResponseHeader::ok(8), &fid).await;
                    }
                    Err(status) => {
                        send_response(&mut stream, SanResponseHeader::err(status), &[]).await
                    }
                }
            }
            SanCommand::Read => {
                let result = session
                    .as_mut()
                    .ok_or(SanStatus::ErrNotFound)
                    .and_then(|s| s.read(&state, req.offset, req.size).map_err(io_error));
                match result {
                    Ok(data) => {
                        send_response(&mut stream, SanResponseHeader::ok(req.size), &data).await
                    }
                    Err(status) => {
                        send_response(&mut stream, SanResponseHeader::err(status), &[]).await
                    }
                }
            }
            SanCommand::Write => {
                let mut data = vec![0; req.size as usize];
                if stream.read_exact(&mut data).await.is_err() {
                    break;
                }
                let result = session
                    .as_mut()
                    .ok_or(SanStatus::ErrNotFound)
                    .and_then(|s| s.write(&state, req.offset, &data).map_err(io_error));
                send_response(&mut stream, result_header(result), &[]).await;
            }
            SanCommand::Flush | SanCommand::Close => {
                let result = session
                    .as_mut()
                    .ok_or(SanStatus::ErrNotFound)
                    .and_then(|s| s.flush(&state).map_err(io_error));
                if result.is_ok() && matches!(cmd, SanCommand::Close) {
                    session.take().unwrap().release(&state);
                }
                send_response(&mut stream, result_header(result), &[]).await;
            }
            SanCommand::GetSize => {
                let result = session
                    .as_ref()
                    .ok_or(SanStatus::ErrNotFound)
                    .and_then(|sess| {
                        let stored = state
                            .db
                            .read()
                            .query_row(
                                "SELECT size_bytes FROM file_map WHERE id=?1 AND content_tag=?2",
                                params![sess.file_id, sess.tag],
                                |row| row.get::<_, u64>(0),
                            )
                            .map_err(|e| io_error(e.to_string()))?;
                        Ok(sess
                            .cache
                            .values()
                            .fold(stored, |n, b| n.max(b.written_end)))
                    });
                match result {
                    Ok(size) => {
                        send_response(&mut stream, SanResponseHeader::ok(8), &size.to_le_bytes())
                            .await
                    }
                    Err(status) => {
                        send_response(&mut stream, SanResponseHeader::err(status), &[]).await
                    }
                }
            }
        }
    }

    // Connection closed — flush remaining data
    if let Some(mut sess) = session.take() {
        let result = sess.flush(&state);
        sess.release(&state);
        result.map_err(|e| format!("disconnect flush failed for {}: {e}", sess.rel_path))?;
    }

    Ok(())
}

async fn send_response(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    header: SanResponseHeader,
    data: &[u8],
) {
    let _ = stream.write_all(&header.to_bytes()).await;
    if !data.is_empty() {
        let _ = stream.write_all(data).await;
    }
}

fn io_error(error: String) -> SanStatus {
    tracing::error!("Disk server I/O failed: {error}");
    SanStatus::ErrIo
}

fn result_header(result: Result<(), SanStatus>) -> SanResponseHeader {
    match result {
        Ok(()) => SanResponseHeader::ok(0),
        Err(status) => SanResponseHeader::err(status),
    }
}

fn writable(state: &CoreSanState) -> Result<std::sync::RwLockReadGuard<'_, QuorumStatus>, String> {
    let quorum = state
        .quorum_status
        .read()
        .map_err(|_| "quorum unavailable")?;
    match *quorum {
        QuorumStatus::Active | QuorumStatus::Degraded | QuorumStatus::Solo => Ok(quorum),
        _ => Err("node fenced or sanitizing".into()),
    }
}

/// Input from a trusted caller after an explicit decision. Never inferred
/// from CLOSE, a timeout, local quorum status or an incoming UDS request.
pub(crate) struct UdsRevocation {
    pub decision_id: uuid::Uuid,
    pub node_id: String,
    pub file_id: i64,
    pub instance: [u8; 16],
    pub session: uuid::Uuid,
    pub version: i64,
    pub tag: [u8; 16],
    pub previous_epoch: i64,
    pub fence_epoch: i64,
}

/// Local enforcement only. A replay acknowledges exactly the same decision,
/// even if the original file has since disappeared. This grants no new lease.
pub(crate) fn apply_uds_revocation(state: &CoreSanState, d: &UdsRevocation) -> Result<(), String> {
    apply_uds_revocations(state, std::slice::from_ref(d))
}

/// Apply the per-file decisions for one node together. The caller supplies
/// the complete local set and is responsible for authority and membership.
/// This transaction cannot give a destination permission to write.
pub(crate) fn apply_uds_revocations(
    state: &CoreSanState,
    decisions: &[UdsRevocation],
) -> Result<(), String> {
    use std::collections::HashSet;
    if decisions.is_empty() {
        return Err("empty UDS revocation set".into());
    }
    let mut files = HashSet::new();
    let mut sessions = HashSet::new();
    let mut ids = HashSet::new();
    for d in decisions {
        if d.decision_id.is_nil()
            || d.session.is_nil()
            || d.node_id != state.node_id
            || d.node_id.is_empty()
            || d.previous_epoch <= 0
            || d.fence_epoch <= d.previous_epoch
            || !files.insert(d.file_id)
            || !sessions.insert(d.session)
            || !ids.insert(d.decision_id)
        {
            return Err("invalid or duplicate UDS revocation".into());
        }
    }

    let mut db = state.db.write();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    for decision in decisions {
        record_uds_revocation(&tx, decision)?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    // Only invalidate after the entire set commits. Retain the writer lock
    // through invalidation and keep connection slots occupied until Drop.
    for file in files {
        if let Some(mut slot) = state.disk_writers.get_mut(&file) {
            *slot = None;
        }
    }
    Ok(())
}

fn record_uds_revocation(tx: &rusqlite::Transaction<'_>, d: &UdsRevocation) -> Result<(), String> {
    let fields = params![
        d.file_id,
        d.decision_id.to_string(),
        d.node_id,
        d.instance,
        d.session.to_string(),
        d.version,
        d.tag,
        d.previous_epoch,
        d.fence_epoch
    ];
    let inserted = tx
        .execute(
            "INSERT INTO uds_fences_v1(file_id,decision_id,node_id,instance_id,session_id,
            version,content_tag,previous_epoch,fence_epoch)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT DO NOTHING",
            fields,
        )
        .map_err(|e| e.to_string())?;
    if inserted == 0 {
        tx.query_row(
            "SELECT 1 FROM uds_fences_v1 WHERE file_id=?1 AND decision_id=?2
            AND node_id=?3 AND instance_id=?4 AND session_id=?5 AND version=?6
            AND content_tag=?7 AND previous_epoch=?8 AND fence_epoch=?9",
            fields,
            |_| Ok(()),
        )
        .map_err(|_| "conflicting UDS revocation")?;
    } else {
        // The epoch trigger also revokes a cleanly closed session. Reject
        // stale decisions before they can fence a later writer or generation.
        let changed = tx
            .execute(
                "UPDATE file_map SET ownership_epoch=?1, write_owner='', write_lease_until=''
             WHERE id=?2 AND version=?3 AND content_tag=?4 AND ownership_epoch=?5
             AND EXISTS (SELECT 1 FROM uds_sessions_v1 u JOIN file_instances_v1 i
                 ON i.file_id=u.file_id AND i.instance_id=u.instance_id
                 WHERE u.file_id=?2 AND u.epoch=?5 AND u.node_id=?6 AND u.instance_id=?7
                   AND u.session_id=?8 AND u.revoked=0
                   AND ((u.active=1 AND file_map.write_owner=?6)
                     OR (u.active=0 AND file_map.write_owner='')))",
                params![
                    d.fence_epoch,
                    d.file_id,
                    d.version,
                    d.tag,
                    d.previous_epoch,
                    d.node_id,
                    d.instance,
                    d.session.to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
        if changed != 1 {
            return Err("UDS binding or generation changed".into());
        }
    }
    Ok(())
}

impl Drop for DiskSession {
    fn drop(&mut self) {
        self.writers.remove(&self.file_id);
    }
}

impl DiskSession {
    fn open(state: &CoreSanState, volume: &str, path: String) -> Result<Self, SanStatus> {
        use rusqlite::OptionalExtension;
        let file_id = chunk::deterministic_file_id(volume, &path);
        let db = state.db.write();
        let _quorum = writable(state).map_err(|_| SanStatus::ErrLeaseDenied)?;
        let (chunk_size, local_raid, instance) = db.query_row(
            "SELECT v.chunk_size_bytes, v.local_raid, i.instance_id FROM volumes v JOIN file_map f ON v.id=f.volume_id
             JOIN file_instances_v1 i ON i.file_id=f.id
             WHERE v.id=?1 AND f.id=?2 AND f.rel_path=?3 AND v.status='online'",
            params![volume, file_id, path], |r| Ok((r.get::<_,u64>(0)?, r.get(1)?,r.get(2)?)),
        ).optional().map_err(|_| SanStatus::ErrIo)?.ok_or(SanStatus::ErrNotFound)?;
        if chunk_size == 0 || chunk_size > 128 * 1024 * 1024 {
            return Err(SanStatus::ErrIo);
        }
        // The DB writer lock serializes opens. A node lease alone admits two
        // connections with independent dirty caches on this process.
        if state.disk_writers.contains_key(&file_id) {
            return Err(SanStatus::ErrLeaseDenied);
        }
        // An expired lease is not a handoff. Rotate only a matching local
        // binding. A revoked row survives reconnects, release and restart.
        let tx = db.unchecked_transaction().map_err(|_| SanStatus::ErrIo)?;
        let session = uuid::Uuid::new_v4();
        tx.execute("DELETE FROM uds_sessions_v1 WHERE file_id=?1 AND instance_id=?2
            AND node_id=?3 AND revoked=0 AND epoch=(SELECT ownership_epoch FROM file_map WHERE id=?1)",
            params![file_id,instance,state.node_id]).map_err(|_|SanStatus::ErrIo)?;
        let now = chrono::Utc::now();
        let epoch = tx
            .query_row(
                "UPDATE file_map SET ownership_epoch=ownership_epoch+1,
             write_owner=?1, write_lease_until=?2 WHERE id=?3 AND
             (write_owner='' OR write_owner=?1) AND ownership_epoch < 9223372036854775807
             AND NOT EXISTS(SELECT 1 FROM uds_fences_v1 WHERE file_id=?3)
             AND NOT EXISTS(SELECT 1 FROM uds_sessions_v1 WHERE file_id=?3) RETURNING ownership_epoch",
                params![
                    state.node_id,
                    (now + chrono::Duration::seconds(30)).to_rfc3339(),
                    file_id
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| SanStatus::ErrIo)?
            .ok_or(SanStatus::ErrLeaseDenied)?;
        tx.execute(
            "INSERT INTO uds_sessions_v1(file_id,instance_id,node_id,epoch,session_id)
            VALUES (?1,?2,?3,?4,?5)",
            params![file_id, instance, state.node_id, epoch, session.to_string()],
        )
        .map_err(|_| SanStatus::ErrIo)?;
        let tag = crate::db::content_tag(&tx, file_id).map_err(|_| SanStatus::ErrIo)?;
        tx.commit().map_err(|_| SanStatus::ErrIo)?;
        state.disk_writers.insert(file_id, None);
        Ok(Self {
            tag,
            instance,
            session,
            client_pid: None,
            writers: state.disk_writers.clone(),
            volume_id: volume.into(),
            file_id,
            rel_path: path,
            chunk_size,
            local_raid,
            epoch,
            cache: HashMap::new(),
        })
    }

    fn release(&self, state: &CoreSanState) {
        let result = (|| -> rusqlite::Result<()> {
            let db = state.db.write();
            let tx = db.unchecked_transaction()?;
            if tx.execute(
                "UPDATE uds_sessions_v1 SET active=0 WHERE file_id=?1 AND instance_id=?2
                AND node_id=?3 AND epoch=?4 AND session_id=?5 AND active=1 AND revoked=0",
                params![
                    self.file_id,
                    self.instance,
                    state.node_id,
                    self.epoch,
                    self.session.to_string()
                ],
            )? == 1
            {
                tx.execute(
                    "UPDATE file_map SET write_owner='',write_lease_until=''
                    WHERE id=?1 AND write_owner=?2 AND ownership_epoch=?3",
                    params![self.file_id, state.node_id, self.epoch],
                )?;
            }
            tx.commit()
        })();
        log_err!(result, "release disk lease");
    }

    fn check_owner(&self, state: &CoreSanState, db: &rusqlite::Connection) -> Result<(), String> {
        drop(writable(state)?);
        db.query_row(
            "SELECT 1 FROM file_map f JOIN volumes v ON f.volume_id=v.id
            WHERE f.id=?1 AND f.write_owner=?2 AND f.ownership_epoch=?3 AND v.status='online'
            AND v.id=?4 AND f.rel_path=?5 AND v.chunk_size_bytes=?6 AND f.content_tag=?7
            AND NOT EXISTS (SELECT 1 FROM uds_fences_v1 WHERE file_id=f.id)
            AND EXISTS (SELECT 1 FROM uds_sessions_v1 u
                JOIN file_instances_v1 i ON i.file_id=u.file_id AND i.instance_id=u.instance_id
                WHERE u.file_id=f.id AND u.session_id=?8 AND u.node_id=?2 AND u.instance_id=?9
                AND u.epoch=f.ownership_epoch AND u.active=1 AND u.revoked=0)",
            params![
                self.file_id,
                state.node_id,
                self.epoch,
                self.volume_id,
                self.rel_path,
                self.chunk_size,
                self.tag,
                self.session.to_string(),
                self.instance
            ],
            |_| Ok(()),
        )
        .map_err(|e| format!("invalid disk lease or volume: {e}"))
    }

    fn ranges(&self, offset: u64, size: u64) -> Result<Vec<chunk::ChunkRange>, String> {
        let end = offset.checked_add(size).ok_or("offset overflow")?;
        if end > i64::MAX as u64 || end.div_ceil(self.chunk_size) > u32::MAX as u64 {
            return Err("unrepresentable disk range".into());
        }
        if size > 0
            && (end - 1) / self.chunk_size - offset / self.chunk_size
                >= cache_limit(self.chunk_size) as u64
        {
            return Err("request spans too many chunks".into());
        }
        Ok(chunk::affected_chunks(offset, size, self.chunk_size))
    }

    fn load(&self, state: &CoreSanState, idx: u32) -> Result<ChunkBuf, String> {
        let data = chunk::read_chunk_data(
            &state.db.read(),
            self.file_id,
            idx as u64 * self.chunk_size,
            self.chunk_size,
            &self.volume_id,
            &state.node_id,
            self.chunk_size,
        )?;
        let now = std::time::Instant::now();
        Ok(ChunkBuf {
            data,
            dirty: false,
            written_end: 0,
            first_dirty: now,
            last_write: now,
        })
    }

    fn read(&mut self, state: &CoreSanState, offset: u64, size: u32) -> Result<Vec<u8>, String> {
        let ranges = self.ranges(offset, size as u64)?;
        let mut out = Vec::with_capacity(size as usize);
        for r in ranges {
            let start = r.local_offset as usize;
            let part = start..start + r.size as usize;
            if let Some(buf) = self.cache.get(&r.chunk_index) {
                out.extend_from_slice(&buf.data[part]);
            } else {
                // Verify once on fill. A read must never force dirty writeback.
                let buf = self.load(state, r.chunk_index)?;
                out.extend_from_slice(&buf.data[part]);
                if self.cache.len() == cache_limit(self.chunk_size) {
                    if let Some(idx) = self
                        .cache
                        .iter()
                        .filter(|(_, b)| !b.dirty)
                        .min_by_key(|(_, b)| b.last_write)
                        .map(|(&idx, _)| idx)
                    {
                        self.cache.remove(&idx);
                    }
                }
                if self.cache.len() < cache_limit(self.chunk_size) {
                    self.cache.insert(r.chunk_index, buf);
                }
            }
        }
        // A foreign write can invalidate even a fully cached read.
        if crate::db::content_tag(&state.db.read(), self.file_id).map_err(|e| e.to_string())?
            != self.tag
        {
            return Err("disk changed outside session".into());
        }
        Ok(out)
    }

    fn write(&mut self, state: &CoreSanState, offset: u64, data: &[u8]) -> Result<(), String> {
        self.check_owner(state, &state.db.read())?;
        let ranges = self.ranges(offset, data.len() as u64)?;

        let now = std::time::Instant::now();
        let stale = self
            .cache
            .iter()
            .filter(|(_, b)| {
                b.dirty
                    && (now.duration_since(b.last_write).as_secs() >= 5
                        || now.duration_since(b.first_dirty).as_secs() >= 10)
            })
            .map(|(&idx, _)| idx)
            .collect();
        self.persist(state, stale, false)?;
        // Prepare all buffers before patching any bytes from this request.
        for r in &ranges {
            if self.cache.contains_key(&r.chunk_index) {
                continue;
            }
            if self.cache.len() >= cache_limit(self.chunk_size) {
                let victim = self
                    .cache
                    .iter()
                    .filter(|(&idx, _)| {
                        idx < ranges[0].chunk_index || idx > ranges.last().unwrap().chunk_index
                    })
                    .min_by_key(|(_, b)| (b.dirty, b.last_write))
                    .map(|(&idx, _)| idx)
                    .ok_or("cache full")?;
                if self.cache[&victim].dirty {
                    self.persist(state, vec![victim], false)?;
                }
                self.cache.remove(&victim);
            }
            let buf = self.load(state, r.chunk_index)?;
            self.cache.insert(r.chunk_index, buf);
        }
        // Loading or evicting buffers may have raced a committed fence.
        // Serialize the final cache mutation with the decision, not disk reads.
        let db = state.db.write();
        self.check_owner(state, &db)?;
        let _quorum = writable(state)?;
        if !data.is_empty() {
            *self
                .writers
                .get_mut(&self.file_id)
                .ok_or("writer missing")? = None;
        }
        let mut pos = 0;
        for r in ranges {
            let b = self.cache.get_mut(&r.chunk_index).unwrap();
            let start = r.local_offset as usize;
            let len = r.size as usize;
            b.data[start..start + len].copy_from_slice(&data[pos..pos + len]);
            if !b.dirty {
                b.first_dirty = now;
            }
            b.written_end = b.written_end.max(offset + (pos + len) as u64);
            b.dirty = true;
            b.last_write = now;
            pos += len;
        }
        Ok(())
    }

    fn flush(&mut self, state: &CoreSanState) -> Result<(), String> {
        let dirty: Vec<_> = self
            .cache
            .iter()
            .filter(|(_, b)| b.dirty)
            .map(|(&idx, _)| idx)
            .collect();
        *self
            .writers
            .get_mut(&self.file_id)
            .ok_or("writer missing")? = None;
        self.persist(state, dirty, true)
    }

    fn mark_flushed(&self, version: i64) -> Result<(), String> {
        *self
            .writers
            .get_mut(&self.file_id)
            .ok_or("writer missing")? = Some(FlushPoint {
            version,
            epoch: self.epoch,
            tag: self.tag,
            token: uuid::Uuid::new_v4(),
            instance: self.instance,
            session: self.session,
            client_pid: self.client_pid,
        });
        Ok(())
    }

    fn persist(
        &mut self,
        state: &CoreSanState,
        indices: Vec<u32>,
        barrier: bool,
    ) -> Result<(), String> {
        if indices.is_empty() {
            if barrier {
                let db = state.db.write();
                self.check_owner(state, &db)?;
                let version = db
                    .query_row(
                        "SELECT version FROM file_map WHERE id=?1",
                        [self.file_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                self.mark_flushed(version)?;
            }
            return Ok(());
        }
        let mut db = state.db.write();
        let tx = db.transaction().map_err(|e| e.to_string())?;
        self.check_owner(state, &tx)?;
        for &idx in &indices {
            drop(writable(state)?);
            chunk::write_chunk_image(
                &tx,
                self.file_id,
                idx as u64 * self.chunk_size,
                &self.cache[&idx].data,
                &self.volume_id,
                &state.node_id,
                self.chunk_size,
                &self.local_raid,
                self.cache[&idx].written_end,
            )?;
        }
        // Keep the final quorum decision stable through the metadata commit.
        let _quorum = writable(state)?;
        let version = tx
            .query_row(
                "UPDATE file_map SET version=version+1, updated_at=datetime('now'),
            write_lease_until=?2 WHERE id=?1 RETURNING version",
                params![
                    self.file_id,
                    (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339()
                ],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        // RETURNING precedes SQLite AFTER triggers. Read the final tag inside
        // the transaction, and adopt it only if our own commit succeeds.
        let tag = crate::db::content_tag(&tx, self.file_id).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        self.tag = tag;
        state
            .write_tx
            .send(crate::engine::push_replicator::WriteEvent {
                volume_id: self.volume_id.clone(),
                rel_path: self.rel_path.clone(),
                file_id: self.file_id,
                version,
                writer_node_id: state.node_id.clone(),
            })
            .map_err(|_| "replication queue closed")?;
        for idx in indices {
            self.cache.get_mut(&idx).unwrap().dirty = false;
        }
        if barrier {
            // Bind the exact version committed above before releasing the DB lock.
            self.mark_flushed(version)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
