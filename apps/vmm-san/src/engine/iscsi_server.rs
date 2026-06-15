//! iSCSI block I/O server — serves block reads/writes via Unix Domain Socket.
//!
//! One UDS listener per iSCSI-enabled volume. vmm-iscsi connects to these sockets
//! to translate iSCSI SCSI commands into block I/O on the CoreSAN volume.
//! Uses a virtual file `.iscsi-block` per volume for chunk storage.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use vmm_core::san_iscsi::*;
use crate::state::CoreSanState;

const BLOCK_SIZE: u64 = 512;
const MAX_IO_SIZE: u32 = 4 * 1024 * 1024; // 4 MB max per I/O
const MAX_CHUNK_CACHE: usize = 128;

/// Cached chunk in RAM.
struct ChunkBuf {
    data: Vec<u8>,
    dirty: bool,
    first_dirty: std::time::Instant,
    last_write: std::time::Instant,
}

/// Per-connection state for iSCSI block I/O.
struct BlockSession {
    volume_id: String,
    file_id: i64,
    max_size_bytes: u64,
    chunk_size: u64,
    local_raid: String,
    cache: HashMap<u32, ChunkBuf>,
}

/// Spawn UDS listeners for all iSCSI-enabled online volumes.
pub fn spawn_all(state: Arc<CoreSanState>) {
    let volumes: Vec<(String, String)> = {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT id, name FROM volumes WHERE status = 'online' AND access_protocols LIKE '%iscsi%'"
        ).unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap().filter_map(|r| r.ok()).collect()
    };

    std::fs::create_dir_all(vmm_core::san_disk::socket_dir()).ok();

    for (vol_id, vol_name) in volumes {
        spawn_volume_listener(state.clone(), vol_id, vol_name);
    }
}

/// Spawn a single UDS listener for a volume's iSCSI block I/O.
pub fn spawn_volume_listener(state: Arc<CoreSanState>, volume_id: String, volume_name: String) {
    std::fs::create_dir_all(vmm_core::san_disk::socket_dir()).ok();
    let sock_path = block_socket_path(&volume_id);
    std::fs::remove_file(&sock_path).ok();

    tokio::spawn(async move {
        let listener = match UnixListener::bind(&sock_path) {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("iSCSI block server: cannot bind {}: {}", sock_path, e);
                return;
            }
        };

        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sock_path,
            std::fs::Permissions::from_mode(0o666)).ok();

        tracing::info!("iSCSI block server: listening on {} (volume '{}')", sock_path, volume_name);

        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let st = state.clone();
                    let vid = volume_id.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_connection(st, vid, stream).await {
                            tracing::debug!("iSCSI block session ended: {}", e);
                        }
                    });
                }
                Err(e) => {
                    tracing::error!("iSCSI block server accept error: {}", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                }
            }
        }
    });
}

async fn handle_connection(
    state: Arc<CoreSanState>,
    volume_id: String,
    mut stream: UnixStream,
) -> Result<(), String> {
    // Load volume metadata and set up block session
    let (max_size_bytes, chunk_size, local_raid) = {
        let db = state.db.read();
        db.query_row(
            "SELECT max_size_bytes, chunk_size_bytes, local_raid FROM volumes WHERE id = ?1",
            rusqlite::params![&volume_id],
            |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?, row.get::<_, String>(2)?)),
        ).map_err(|e| format!("volume lookup: {}", e))?
    };

    // Use a virtual file ".iscsi-block" for the block device
    let rel_path = ".iscsi-block";
    let file_id = crate::storage::chunk::deterministic_file_id(&volume_id, rel_path);

    // Ensure file_map entry exists for the virtual block file
    {
        let db = state.db.write();
        db.execute(
            "INSERT OR IGNORE INTO file_map (id, volume_id, rel_path, size_bytes, sha256, chunk_count)
             VALUES (?1, ?2, ?3, ?4, '', 0)",
            rusqlite::params![file_id, &volume_id, rel_path, max_size_bytes as i64],
        ).ok();
    }

    let mut session = BlockSession {
        volume_id: volume_id.clone(),
        file_id,
        max_size_bytes,
        chunk_size,
        local_raid,
        cache: HashMap::new(),
    };

    let mut hdr_buf = [0u8; IscsiRequestHeader::SIZE];
    // Periodic flusher: bound the crash-loss window for dirty RAM-cached chunks even
    // when the initiator goes idle. Cancellation-safe `read()` keeps framing intact.
    let mut flush_timer = tokio::time::interval(tokio::time::Duration::from_secs(2));
    flush_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let mut got = 0usize;
        let mut closed = false;
        while got < IscsiRequestHeader::SIZE {
            tokio::select! {
                r = stream.read(&mut hdr_buf[got..]) => {
                    match r {
                        Ok(0) | Err(_) => { closed = true; break; }
                        Ok(n) => got += n,
                    }
                }
                _ = flush_timer.tick() => {
                    flush_stale(&state, &mut session);
                }
            }
        }
        if closed {
            flush_all(&state, &mut session);
            break;
        }

        let hdr = IscsiRequestHeader::from_bytes(&hdr_buf);
        if hdr.magic != ISCSI_REQUEST_MAGIC {
            flush_all(&state, &mut session);
            return Err("invalid magic".into());
        }

        let cmd = match IscsiCommand::from_u32(hdr.cmd) {
            Some(c) => c,
            None => {
                send_response(&mut stream, IscsiResponseHeader::err(IscsiStatus::ProtocolError), &[]).await;
                continue;
            }
        };

        match cmd {
            IscsiCommand::ReadBlocks => {
                let byte_offset = hdr.lba * BLOCK_SIZE;
                let length = hdr.length;
                if length > MAX_IO_SIZE || byte_offset + length as u64 > max_size_bytes {
                    send_response(&mut stream, IscsiResponseHeader::err(IscsiStatus::OutOfRange), &[]).await;
                    continue;
                }

                match read_blocks(&state, &mut session, byte_offset, length as u64) {
                    Ok(data) => send_response(&mut stream, IscsiResponseHeader::ok(data.len() as u32), &data).await,
                    Err(()) => send_response(&mut stream, IscsiResponseHeader::err(IscsiStatus::IoError), &[]).await,
                }
            }

            IscsiCommand::WriteBlocks => {
                let byte_offset = hdr.lba * BLOCK_SIZE;
                let length = hdr.length;
                if length > MAX_IO_SIZE || byte_offset + length as u64 > max_size_bytes {
                    // Drain payload
                    let mut discard = vec![0u8; length as usize];
                    stream.read_exact(&mut discard).await.ok();
                    send_response(&mut stream, IscsiResponseHeader::err(IscsiStatus::OutOfRange), &[]).await;
                    continue;
                }

                let mut data = vec![0u8; length as usize];
                if stream.read_exact(&mut data).await.is_err() {
                    flush_all(&state, &mut session);
                    break;
                }

                match write_blocks(&state, &mut session, byte_offset, &data) {
                    Ok(()) => {
                        // Flush stale and evict if needed
                        flush_stale(&state, &mut session);
                        if session.cache.len() > MAX_CHUNK_CACHE {
                            evict_oldest(&state, &mut session);
                        }
                        send_response(&mut stream, IscsiResponseHeader::ok(0), &[]).await;
                    }
                    Err(()) => {
                        send_response(&mut stream, IscsiResponseHeader::err(IscsiStatus::IoError), &[]).await;
                    }
                }
            }

            IscsiCommand::Flush => {
                if flush_all(&state, &mut session) {
                    send_response(&mut stream, IscsiResponseHeader::ok(0), &[]).await;
                } else {
                    send_response(&mut stream, IscsiResponseHeader::err(IscsiStatus::IoError), &[]).await;
                }
            }

            IscsiCommand::GetCapacity => {
                let body = serde_json::json!({
                    "size_bytes": max_size_bytes,
                    "block_size": BLOCK_SIZE,
                }).to_string();
                send_response(&mut stream, IscsiResponseHeader::ok(body.len() as u32), body.as_bytes()).await;
            }

            IscsiCommand::GetAluaState => {
                // leader_node_id is not yet tracked in the volumes table;
                // default to active_optimized on every node for now.
                let alua_state = "active_optimized";
                let body = serde_json::json!({
                    "state": alua_state,
                    "tpg_id": &state.node_id,
                }).to_string();
                send_response(&mut stream, IscsiResponseHeader::ok(body.len() as u32), body.as_bytes()).await;
            }
        }
    }

    Ok(())
}

/// Chunk-aware block read. Serves dirty/cached bytes from the write-back cache and the
/// rest from the chunk store, always returning exactly `size` bytes. Returns Err on a
/// genuine I/O error (data exists but is unreadable) so the LUN reports a SCSI error
/// instead of silently handing the initiator zeros.
fn read_blocks(state: &CoreSanState, sess: &mut BlockSession, offset: u64, size: u64) -> Result<Vec<u8>, ()> {
    let ranges = crate::storage::chunk::affected_chunks(offset, size, sess.chunk_size);
    let mut out: Vec<u8> = Vec::with_capacity(size as usize);

    for range in &ranges {
        if let Some(buf) = sess.cache.get(&range.chunk_index) {
            let start = range.local_offset as usize;
            let end = start + range.size as usize;
            if start >= buf.data.len() {
                out.extend(std::iter::repeat(0u8).take(range.size as usize));
            } else {
                let avail_end = end.min(buf.data.len());
                out.extend_from_slice(&buf.data[start..avail_end]);
                if avail_end < end {
                    out.extend(std::iter::repeat(0u8).take(end - avail_end));
                }
            }
        } else {
            let chunk_off = range.chunk_index as u64 * sess.chunk_size + range.local_offset;
            let db = state.db.read();
            match crate::storage::chunk::read_chunk_data(
                &db, sess.file_id, chunk_off, range.size,
                &sess.volume_id, &state.node_id, sess.chunk_size,
            ) {
                Ok(d) => out.extend_from_slice(&d),
                Err(e) => {
                    tracing::warn!("iSCSI READ EIO file_id={} off={} size={}: {}",
                        sess.file_id, chunk_off, range.size, e);
                    return Err(());
                }
            }
        }
    }

    if out.len() < size as usize {
        out.resize(size as usize, 0);
    }
    Ok(out)
}

/// Chunk-aware block write. Splits across chunk boundaries and patches each chunk's
/// write-back cache buffer (mirroring disk_server) so a write that spans a chunk boundary
/// can never bypass — and silently revert — dirty cached data. Returns Err if a partial
/// write needs existing content that exists but is unreadable.
fn write_blocks(state: &CoreSanState, sess: &mut BlockSession, offset: u64, data: &[u8]) -> Result<(), ()> {
    let chunk_size = sess.chunk_size;
    let mut remaining = data;
    let mut write_off = offset;

    while !remaining.is_empty() {
        let chunk_idx = (write_off / chunk_size) as u32;
        let local_offset = (write_off % chunk_size) as usize;
        let space_in_chunk = chunk_size as usize - local_offset;
        let write_len = remaining.len().min(space_in_chunk);

        if !sess.cache.contains_key(&chunk_idx) {
            let is_full_chunk = local_offset == 0 && write_len == chunk_size as usize;
            let loaded = if is_full_chunk {
                vec![0u8; chunk_size as usize]
            } else {
                let db = state.db.read();
                match crate::storage::chunk::read_chunk_data(
                    &db, sess.file_id, chunk_idx as u64 * chunk_size,
                    chunk_size, &sess.volume_id, &state.node_id, chunk_size,
                ) {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::warn!("iSCSI WRITE RMW load EIO file_id={} chunk={}: {}",
                            sess.file_id, chunk_idx, e);
                        return Err(());
                    }
                }
            };
            let now = std::time::Instant::now();
            sess.cache.insert(chunk_idx, ChunkBuf {
                data: loaded, dirty: false, first_dirty: now, last_write: now,
            });
        }

        let buf = sess.cache.get_mut(&chunk_idx).unwrap();
        let end = local_offset + write_len;
        if buf.data.len() < end {
            buf.data.resize(chunk_size as usize, 0);
        }
        buf.data[local_offset..end].copy_from_slice(&remaining[..write_len]);
        if !buf.dirty {
            buf.first_dirty = std::time::Instant::now();
        }
        buf.dirty = true;
        buf.last_write = std::time::Instant::now();

        remaining = &remaining[write_len..];
        write_off += write_len as u64;
    }
    Ok(())
}

async fn send_response(stream: &mut UnixStream, header: IscsiResponseHeader, data: &[u8]) {
    let _ = stream.write_all(&header.to_bytes()).await;
    if !data.is_empty() {
        let _ = stream.write_all(data).await;
    }
}

/// Flush stale cached chunks to disk (>5s idle or >10s dirty). Chunks that fail to
/// persist are kept dirty (and cached) for retry — unpersisted data is never dropped.
fn flush_stale(state: &CoreSanState, sess: &mut BlockSession) {
    let now = std::time::Instant::now();
    let idle = std::time::Duration::from_secs(5);
    let max_dirty = std::time::Duration::from_secs(10);

    let stale: Vec<u32> = sess.cache.iter()
        .filter(|(_, b)| b.dirty && (
            now.duration_since(b.last_write) > idle ||
            now.duration_since(b.first_dirty) > max_dirty
        ))
        .map(|(k, _)| *k)
        .collect();

    for idx in stale {
        let ok = if let Some(buf) = sess.cache.get(&idx) {
            if buf.dirty { write_chunk(state, sess, idx, &buf.data) } else { true }
        } else { true };
        if ok {
            if let Some(buf) = sess.cache.get_mut(&idx) {
                buf.dirty = false;
            }
        }
    }
}

/// Flush ALL dirty chunks to disk. Returns true only if every dirty chunk was durably
/// written. Failed chunks are kept dirty (never drained/dropped) so the caller surfaces
/// the failure to the initiator as a SCSI I/O error.
fn flush_all(state: &CoreSanState, sess: &mut BlockSession) -> bool {
    let dirty_indices: Vec<u32> = sess.cache.iter()
        .filter(|(_, b)| b.dirty)
        .map(|(k, _)| *k)
        .collect();

    let mut all_ok = true;
    let mut flushed = 0usize;
    for idx in &dirty_indices {
        let ok = if let Some(buf) = sess.cache.get(idx) {
            write_chunk(state, sess, *idx, &buf.data)
        } else { true };
        if ok {
            if let Some(buf) = sess.cache.get_mut(idx) {
                buf.dirty = false;
            }
            flushed += 1;
        } else {
            all_ok = false;
        }
    }

    if flushed > 0 {
        tracing::info!("iSCSI block server: flushed {} chunks for volume {}", flushed, sess.volume_id);
    }
    all_ok
}

/// Evict the oldest cached chunk. A dirty chunk that fails to persist is NOT evicted.
fn evict_oldest(state: &CoreSanState, sess: &mut BlockSession) {
    let oldest = sess.cache.iter()
        .min_by_key(|(_, b)| b.last_write)
        .map(|(k, _)| *k);

    if let Some(idx) = oldest {
        let dirty = sess.cache.get(&idx).map(|b| b.dirty).unwrap_or(false);
        if dirty {
            let ok = if let Some(buf) = sess.cache.get(&idx) {
                write_chunk(state, sess, idx, &buf.data)
            } else { true };
            if !ok {
                return; // keep the dirty chunk cached, retry later
            }
        }
        sess.cache.remove(&idx);
    }
}

/// Write a chunk to disk via the chunk system. Returns true on success.
fn write_chunk(state: &CoreSanState, sess: &BlockSession, chunk_index: u32, data: &[u8]) -> bool {
    let offset = chunk_index as u64 * sess.chunk_size;
    let db = state.db.write();
    match crate::storage::chunk::write_chunk_data(
        &db, sess.file_id, offset, data,
        &sess.volume_id, &state.node_id, sess.chunk_size, &sess.local_raid,
    ) {
        Ok(_) => true,
        Err(e) => {
            tracing::error!("iSCSI block server: write_chunk FAILED for volume {}: {}", sess.volume_id, e);
            false
        }
    }
}
