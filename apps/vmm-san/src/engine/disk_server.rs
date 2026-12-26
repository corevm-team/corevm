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

/// Cached chunk in RAM (same concept as FUSE ChunkBuffer).
struct ChunkBuf {
    data: Vec<u8>,
    dirty: bool,
    written_end: u64,
    first_dirty: std::time::Instant,
    last_write: std::time::Instant,
}

/// Per-connection state.
struct DiskSession {
    volume_id: String,
    file_id: i64,
    rel_path: String,
    chunk_size: u64,
    local_raid: String,
    epoch: i64,
    writers: Arc<dashmap::DashSet<i64>>,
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

/// Spawn a single UDS listener for a volume.
pub fn spawn_volume_listener(state: Arc<CoreSanState>, volume_id: String, volume_name: String) {
    // Ensure socket directory exists
    std::fs::create_dir_all(vmm_core::san_disk::socket_dir()).ok();

    let sock_path = socket_path(&volume_id);

    // Remove stale socket
    std::fs::remove_file(&sock_path).ok();

    tokio::spawn(async move {
        let listener = match UnixListener::bind(&sock_path) {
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
                    let state = state.clone();
                    let vid = volume_id.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_connection(state, vid, stream).await {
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

async fn handle_connection(
    state: Arc<CoreSanState>,
    volume_id: String,
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
) -> Result<(), String> {
    let mut session: Option<DiskSession> = None;
    let mut req_buf = [0u8; SanRequestHeader::SIZE];

    loop {
        // Read request header
        if stream.read_exact(&mut req_buf).await.is_err() {
            // Connection closed
            break;
        }

        let req = SanRequestHeader::from_bytes(&req_buf);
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
            SanCommand::Open => {
                // Read rel_path from payload
                let mut path_buf = vec![0u8; req.size as usize];
                if stream.read_exact(&mut path_buf).await.is_err() {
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
                    Ok(sess) => {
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
                                "SELECT size_bytes FROM file_map WHERE id=?1",
                                [sess.file_id],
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
        let (chunk_size, local_raid) = db.query_row(
            "SELECT v.chunk_size_bytes, v.local_raid FROM volumes v JOIN file_map f ON v.id=f.volume_id
             WHERE v.id=?1 AND f.id=?2 AND f.rel_path=?3 AND v.status='online'",
            params![volume, file_id, path], |r| Ok((r.get::<_,u64>(0)?, r.get(1)?)),
        ).optional().map_err(|_| SanStatus::ErrIo)?.ok_or(SanStatus::ErrNotFound)?;
        if chunk_size == 0 || chunk_size > 128 * 1024 * 1024 {
            return Err(SanStatus::ErrIo);
        }
        // The DB writer lock serializes opens. A node lease alone admits two
        // connections with independent dirty caches on this process.
        if state.disk_writers.contains(&file_id) {
            return Err(SanStatus::ErrLeaseDenied);
        }
        // A single statement binds the session to the epoch actually acquired.
        let now = chrono::Utc::now();
        let epoch = db
            .query_row(
                "UPDATE file_map SET ownership_epoch=ownership_epoch+(write_owner<>?1),
             write_owner=?1, write_lease_until=?2 WHERE id=?3 AND
             (write_owner='' OR write_owner=?1 OR write_lease_until<?4) RETURNING ownership_epoch",
                params![
                    state.node_id,
                    (now + chrono::Duration::seconds(30)).to_rfc3339(),
                    file_id,
                    now.to_rfc3339()
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| SanStatus::ErrIo)?
            .ok_or(SanStatus::ErrLeaseDenied)?;
        state.disk_writers.insert(file_id);
        Ok(Self {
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
        log_err!(state.db.write().execute(
            "UPDATE file_map SET write_owner='',write_lease_until='' WHERE id=?1 AND write_owner=?2 AND ownership_epoch=?3",
            params![self.file_id,state.node_id,self.epoch]), "release disk lease");
    }

    fn check_owner(&self, state: &CoreSanState, db: &rusqlite::Connection) -> Result<(), String> {
        drop(writable(state)?);
        db.query_row(
            "SELECT 1 FROM file_map f JOIN volumes v ON f.volume_id=v.id
            WHERE f.id=?1 AND f.write_owner=?2 AND f.ownership_epoch=?3 AND v.status='online'
            AND v.id=?4 AND f.rel_path=?5 AND v.chunk_size_bytes=?6",
            params![
                self.file_id,
                state.node_id,
                self.epoch,
                self.volume_id,
                self.rel_path,
                self.chunk_size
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
            && (end - 1) / self.chunk_size - offset / self.chunk_size >= MAX_CHUNK_CACHE as u64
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
                if self.cache.len() == MAX_CHUNK_CACHE {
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
                if self.cache.len() < MAX_CHUNK_CACHE {
                    self.cache.insert(r.chunk_index, buf);
                }
            }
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
        self.persist(state, stale)?;
        // Prepare all buffers before patching any bytes from this request.
        for r in &ranges {
            if self.cache.contains_key(&r.chunk_index) {
                continue;
            }
            if self.cache.len() >= MAX_CHUNK_CACHE {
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
                    self.persist(state, vec![victim])?;
                }
                self.cache.remove(&victim);
            }
            let buf = self.load(state, r.chunk_index)?;
            self.cache.insert(r.chunk_index, buf);
        }
        let _quorum = writable(state)?;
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
        if dirty.is_empty() {
            return self.check_owner(state, &state.db.read());
        }
        self.persist(state, dirty)
    }

    fn persist(&mut self, state: &CoreSanState, indices: Vec<u32>) -> Result<(), String> {
        if indices.is_empty() {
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
        tx.commit().map_err(|e| e.to_string())?;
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
        Ok(())
    }
}

#[cfg(test)]
mod tests;
