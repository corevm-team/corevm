//! Chunk manager — splits files into fixed-size chunks distributed across backends.
//!
//! This is the core of CoreSAN's software RAID. Files are split into 64MB chunks,
//! and each chunk is placed on a different local disk (stripe) or mirrored across
//! multiple local disks. Cross-node replication happens at the chunk level via FTT.

use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
pub const DEFAULT_CHUNK_SIZE: u64 = 4 * 1024 * 1024; // 4 MB

/// Deterministic file_id from (volume_id, rel_path).
/// Uses SHA256 truncated to i64 — guaranteed identical on every node/process.
pub fn deterministic_file_id(volume_id: &str, rel_path: &str) -> i64 {
    let input = format!("{}/{}", volume_id, rel_path);
    let hash = Sha256::digest(input.as_bytes());
    let bytes: [u8; 8] = hash[..8].try_into().unwrap();
    (i64::from_le_bytes(bytes) & 0x7FFF_FFFF_FFFF_FFFF)
}

/// Deterministic chunk_id from (file_id, chunk_index).
pub fn deterministic_chunk_id(file_id: i64, chunk_index: u32) -> i64 {
    let input = format!("{}:{}", file_id, chunk_index);
    let hash = Sha256::digest(input.as_bytes());
    let bytes: [u8; 8] = hash[..8].try_into().unwrap();
    (i64::from_le_bytes(bytes) & 0x7FFF_FFFF_FFFF_FFFF)
}

/// Describes which part of a chunk is affected by a read/write operation.
#[derive(Debug, Clone)]
pub struct ChunkRange {
    pub chunk_index: u32,
    pub local_offset: u64, // offset within the chunk
    pub size: u64,         // bytes affected in this chunk
}

/// Calculate which chunks are affected by a read/write at [offset..offset+size].
pub fn affected_chunks(offset: u64, size: u64, chunk_size: u64) -> Vec<ChunkRange> {
    if size == 0 || chunk_size == 0 {
        return Vec::new();
    }
    let first_chunk = (offset / chunk_size) as u32;
    let last_byte = offset + size - 1;
    let last_chunk = (last_byte / chunk_size) as u32;

    let mut ranges = Vec::new();
    for ci in first_chunk..=last_chunk {
        let chunk_start = ci as u64 * chunk_size;
        let range_start = offset.max(chunk_start);
        let range_end = (offset + size).min(chunk_start + chunk_size);
        ranges.push(ChunkRange {
            chunk_index: ci,
            local_offset: range_start - chunk_start,
            size: range_end - range_start,
        });
    }
    ranges
}

/// Build the filesystem path for a chunk file.
pub fn chunk_path(backend_path: &str, volume_id: &str, file_id: i64, chunk_index: u32) -> PathBuf {
    Path::new(backend_path)
        .join(".coresan")
        .join(volume_id)
        .join(file_id.to_string())
        .join(format!("chunk_{:06}", chunk_index))
}

/// Build the filesystem path for a content-addressed dedup chunk.
pub fn dedup_chunk_path(backend_path: &str, volume_id: &str, sha256: &str) -> PathBuf {
    Path::new(backend_path)
        .join(".coresan")
        .join(volume_id)
        .join(".dedup")
        .join(sha256)
}

/// Select backend(s) for a new chunk based on local RAID policy.
/// Returns Vec of (backend_id, backend_path) — 1 for stripe, N for mirror.
pub fn place_chunk(
    db: &Connection,
    _volume_id: &str,
    node_id: &str,
    chunk_index: u32,
    local_raid: &str,
) -> Vec<(String, String)> {
    // Backends are a node-wide pool shared by all volumes
    let candidates = (|| -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = db.prepare_cached(
            "SELECT id, path FROM backends WHERE node_id=?1 AND status='online'
             ORDER BY free_bytes DESC, id",
        )?;
        let rows = stmt.query_map([node_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    })();
    let backends = match candidates {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Backend placement query failed: {e}");
            return Vec::new();
        }
    };

    if backends.is_empty() {
        tracing::error!(
            "place_chunk: NO online backends for node_id='{}' — chunk placement impossible!",
            node_id
        );
        return Vec::new();
    }

    match local_raid {
        "stripe" => {
            // Round-robin: chunk_index % num_backends
            let idx = (chunk_index as usize) % backends.len();
            vec![backends[idx].clone()]
        }
        "mirror" => {
            // All local backends get a copy
            backends
        }
        "stripe_mirror" => {
            // Stripe across pairs: chunk on 2 backends
            if backends.len() < 2 {
                return backends;
            }
            let idx = (chunk_index as usize * 2) % backends.len();
            let idx2 = (idx + 1) % backends.len();
            vec![backends[idx].clone(), backends[idx2].clone()]
        }
        _ => {
            vec![backends[0].clone()]
        }
    }
}

/// Ensure chunk entries exist in the database for a file of given size.
/// Placement is deferred until the first write.
fn ensure_chunks(
    db: &Connection,
    file_id: i64,
    file_size: u64,
    chunk_size: u64,
) -> Result<(), String> {
    let chunk_count = if file_size == 0 {
        0
    } else {
        ((file_size - 1) / chunk_size + 1) as u32
    };

    // Create missing file_chunks entries (cheap: INSERT OR IGNORE skips existing).
    // NOTE: We do NOT create chunk_replicas here. Replicas are created on-demand
    // when the chunk is actually written (in write_chunk_data's inline fallback).
    // This avoids marking thin-provisioned (never-written) chunks as "syncing"
    // which would incorrectly show them as "Lost" in the protection status.
    let existing_count: u32 = db
        .query_row(
            "SELECT COUNT(*) FROM file_chunks WHERE file_id = ?1",
            rusqlite::params![file_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;

    for ci in existing_count..chunk_count {
        let chunk_id = deterministic_chunk_id(file_id, ci);
        let offset = ci as u64 * chunk_size;
        let size = chunk_size.min(file_size.saturating_sub(offset));
        if let Err(e) = db.execute(
            "INSERT OR IGNORE INTO file_chunks (id, file_id, chunk_index, offset_bytes, size_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![chunk_id, file_id, ci, offset, size],
        ) {
            tracing::error!(
                "ensure_chunks: INSERT file_chunks failed for file_id={} chunk_index={}: {}",
                file_id,
                ci,
                e
            );
            return Err(e.to_string());
        }
    }

    // Update file_map chunk_count
    db.execute(
        "UPDATE file_map SET chunk_count = ?1 WHERE id = ?2",
        rusqlite::params![chunk_count, file_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static CHUNK_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Read bytes from a file by assembling data from multiple chunk backends.
pub fn read_chunk_data(
    db: &Connection,
    file_id: i64,
    offset: u64,
    size: u64,
    volume_id: &str,
    node_id: &str,
    chunk_size: u64,
) -> Result<Vec<u8>, String> {
    #[cfg(test)]
    CHUNK_READS.with(|count| count.set(count.get() + 1));
    let mut result = Vec::with_capacity(size as usize);
    let mut stmt = db.prepare_cached(
        "SELECT b.path, fc.sha256, fc.dedup_sha256, cr.chunk_id IS NOT NULL, fc.size_bytes FROM file_chunks fc
         LEFT JOIN chunk_replicas cr ON cr.chunk_id = fc.id
         LEFT JOIN backends b ON b.id = cr.backend_id AND cr.node_id = ?3 AND cr.state = 'synced' AND b.status <> 'offline'
         WHERE fc.file_id = ?1 AND fc.chunk_index = ?2
         UNION ALL SELECT NULL,'missing',NULL,1,0 FROM thin_missing_v1
             WHERE file_id=?1 AND chunk_index=?2"
    ).map_err(|e| e.to_string())?;
    for range in affected_chunks(offset, size, chunk_size) {
        let mut rows = stmt
            .query(rusqlite::params![file_id, range.chunk_index, node_id])
            .map_err(|e| e.to_string())?;
        let mut found = false;
        let mut read_ok = false;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let backend: Option<String> = row.get(0).map_err(|e| e.to_string())?;
            let expected: String = row.get(1).map_err(|e| e.to_string())?;
            let dedup: Option<String> = row.get(2).map_err(|e| e.to_string())?;
            found |= !expected.is_empty()
                || dedup.is_some()
                || row.get::<_, bool>(3).map_err(|e| e.to_string())?;
            let Some(bp) = backend else { continue };
            let path = match &dedup {
                Some(sha) => dedup_chunk_path(&bp, volume_id, sha),
                None => chunk_path(&bp, volume_id, file_id, range.chunk_index),
            };
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let expected_len: u64 = row.get(4).map_err(|e| e.to_string())?;
            if bytes.len() as u64 > chunk_size || (bytes.len() as u64) < expected_len {
                continue;
            }
            if !expected.is_empty() && format!("{:x}", Sha256::digest(&bytes)) != expected {
                continue;
            }
            let start = range.local_offset as usize;
            let len = range.size as usize;
            let available = bytes.len().saturating_sub(start).min(len);
            if available > 0 {
                result.extend_from_slice(&bytes[start..start + available]);
            }
            result.resize(result.len() + len - available, 0);
            read_ok = true;
            break;
        }
        if !read_ok {
            // Thin-provisioned holes have neither a checksum nor any replica record.
            if found {
                return Err(format!(
                    "No readable replica for file {file_id} chunk {}",
                    range.chunk_index
                ));
            }
            result.resize(result.len() + range.size as usize, 0);
        }
    }
    Ok(result)
}

// One-shot, thread-local faults keep parallel tests and production I/O isolated.
#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_SYNC: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn check_sync(stage: &str) -> std::io::Result<()> {
    FAIL_SYNC.with(|fault| {
        if fault.get() == Some(stage) {
            fault.set(None);
            if stage == "space" {
                return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
            }
            return Err(std::io::Error::other("injected sync failure"));
        }
        Ok(())
    })
}

/// Publish only complete files and propagate both file and directory sync errors.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::File::create_new(&tmp)?;
    let result = (|| {
        #[cfg(test)]
        if FAIL_SYNC.with(|fault| fault.get() == Some("space")) {
            file.write_all(&bytes[..bytes.len() / 2])?;
            check_sync("space")?;
        }
        file.write_all(bytes)?;
        #[cfg(test)]
        check_sync("file")?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        #[cfg(test)]
        check_sync("directory")?;
        std::fs::File::open(path.parent().unwrap())?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

/// Write bytes to a file by distributing across chunk backends.
/// Returns list of (chunk_index, sha256) for changed chunks.
pub fn write_chunk_data(
    db: &Connection,
    file_id: i64,
    offset: u64,
    data: &[u8],
    volume_id: &str,
    node_id: &str,
    chunk_size: u64,
    local_raid: &str,
) -> Result<Vec<(u32, String)>, String> {
    let end = offset
        .checked_add(data.len() as u64)
        .ok_or("offset overflow")?;
    write_chunk_image(
        db, file_id, offset, data, volume_id, node_id, chunk_size, local_raid, end,
    )
}

/// The cached final chunk is padded to chunk_size. Padding is not file growth.
pub(crate) fn write_chunk_image(
    db: &Connection,
    file_id: i64,
    offset: u64,
    data: &[u8],
    volume_id: &str,
    node_id: &str,
    chunk_size: u64,
    local_raid: &str,
    new_end: u64,
) -> Result<Vec<(u32, String)>, String> {
    // Ensure chunks exist for the new file size
    let (current_size, known_chunks): (u64, u32) = db
        .query_row(
            "SELECT size_bytes, chunk_count FROM file_map WHERE id = ?1",
            rusqlite::params![file_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let new_size = current_size.max(new_end);
    if chunk_size == 0
        || new_size > i64::MAX as u64
        || new_size.div_ceil(chunk_size) > u32::MAX as u64
    {
        return Err("unrepresentable file size".into());
    }
    // Avoid a COUNT over every chunk for each overwrite of a provisioned VM disk.
    // Missing placement for the specific target is handled inline below.
    if new_size.div_ceil(chunk_size) > u64::from(known_chunks) {
        ensure_chunks(db, file_id, new_size, chunk_size)?;
    }

    let ranges = affected_chunks(offset, data.len() as u64, chunk_size);
    let mut changed = Vec::new();
    let mut data_offset = 0usize;

    for range in ranges {
        // Build one verified image before placement, shared across mirrors and fallback.
        let slice = &data[data_offset..data_offset + range.size as usize];
        data_offset += slice.len();
        let mut image;
        let bytes = if range.size == chunk_size {
            slice
        } else {
            image = read_chunk_data(
                db,
                file_id,
                range.chunk_index as u64 * chunk_size,
                chunk_size,
                volume_id,
                node_id,
                chunk_size,
            )?;
            let start = range.local_offset as usize;
            image[start..start + slice.len()].copy_from_slice(slice);
            &image
        };
        // Never create a directory on the underlying filesystem of an offline mount.
        db.execute(
            "UPDATE chunk_replicas SET state='stale' WHERE node_id=?1
            AND chunk_id=(SELECT id FROM file_chunks WHERE file_id=?2 AND chunk_index=?3)
            AND backend_id IN (SELECT id FROM backends WHERE status='offline')",
            rusqlite::params![node_id, file_id, range.chunk_index],
        )
        .map_err(|e| e.to_string())?;
        // Get all backends for this chunk (for mirror writes)
        let chunk_backends: Vec<(i64, String, String)> = {
            let mut stmt = db.prepare_cached(
                "SELECT fc.id, cr.backend_id, b.path FROM chunk_replicas cr
                 JOIN backends b ON b.id = cr.backend_id
                 JOIN file_chunks fc ON fc.id = cr.chunk_id
                 WHERE fc.file_id = ?1 AND fc.chunk_index = ?2 AND cr.node_id = ?3 AND b.status <> 'offline'"
            ).map_err(|e|e.to_string())?;
            let rows = stmt
                .query_map(
                    rusqlite::params![file_id, range.chunk_index, node_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(|e| e.to_string())?
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?;
            rows
        };

        // If no backends found, create the replica placement inline and retry
        let chunk_backends = if chunk_backends.is_empty() {
            let chunk_id = deterministic_chunk_id(file_id, range.chunk_index);
            // Ensure file_chunk exists
            let ci_offset = range.chunk_index as u64 * chunk_size;
            let ci_size = chunk_size.min(new_size.saturating_sub(ci_offset));
            db.execute(
                "INSERT OR IGNORE INTO file_chunks (id, file_id, chunk_index, offset_bytes, size_bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![chunk_id, file_id, range.chunk_index, ci_offset, ci_size],
            ).map_err(|e|e.to_string())?;
            // Place on local backends
            let placements = place_chunk(db, volume_id, node_id, range.chunk_index, local_raid);
            for (backend_id, _) in &placements {
                db.execute(
                    "INSERT OR IGNORE INTO chunk_replicas (chunk_id, backend_id, node_id, state)
                     VALUES (?1, ?2, ?3, 'syncing')",
                    rusqlite::params![chunk_id, backend_id, node_id],
                )
                .map_err(|e| e.to_string())?;
            }
            // Re-query
            let mut stmt = db.prepare_cached(
                "SELECT fc.id, cr.backend_id, b.path FROM chunk_replicas cr
                 JOIN backends b ON b.id = cr.backend_id
                 JOIN file_chunks fc ON fc.id = cr.chunk_id
                 WHERE fc.file_id = ?1 AND fc.chunk_index = ?2 AND cr.node_id = ?3 AND b.status <> 'offline'"
            ).map_err(|e|e.to_string())?;
            let retry: Vec<(i64, String, String)> = stmt
                .query_map(
                    rusqlite::params![file_id, range.chunk_index, node_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(|e| e.to_string())?
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?;

            if retry.is_empty() {
                tracing::error!(
                    "write_chunk_data: NO backends even after inline placement for file_id={} chunk={} node={}",
                    file_id, range.chunk_index, node_id
                );
                return Err(format!(
                    "No backends available for chunk {} of file {} on node {}",
                    range.chunk_index, file_id, node_id
                ));
            }
            retry
        } else {
            chunk_backends
        };

        let chunk_id = chunk_backends[0].0;
        let dedup: Option<String> = db
            .query_row(
                "SELECT dedup_sha256 FROM file_chunks WHERE id=?1",
                [chunk_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        // Write to each backend replica (mirror writes).
        // If a backend fails, mark it as error and try to write to a fallback backend.
        let chunk_sha = format!("{:x}", Sha256::digest(bytes));
        let mut at_least_one_write_ok = false;

        for (chunk_id, backend_id, backend_path) in &chunk_backends {
            let path = chunk_path(backend_path, volume_id, file_id, range.chunk_index);

            if let Some(parent) = path.parent() {
                if std::fs::create_dir_all(parent).is_err() {
                    // Can't even create directory — backend is probably dead
                    tracing::warn!(
                        "Chunk write: cannot create dir on backend {}, marking error",
                        backend_id
                    );
                    db.execute(
                        "UPDATE chunk_replicas SET state = 'error' WHERE chunk_id = ?1 AND backend_id = ?2",
                        rusqlite::params![chunk_id, backend_id],
                    ).map_err(|e|e.to_string())?;
                    db.execute(
                        "UPDATE backends SET status = 'degraded' WHERE id = ?1",
                        rusqlite::params![backend_id],
                    )
                    .map_err(|e| e.to_string())?;
                    continue;
                }
            }

            match atomic_write(&path, bytes) {
                Ok(()) => {
                    db.execute(
                        "UPDATE chunk_replicas SET state='synced', synced_at=?1
                         WHERE chunk_id=?2 AND backend_id=?3 AND node_id=?4",
                        rusqlite::params![
                            chrono::Utc::now().to_rfc3339(),
                            chunk_id,
                            backend_id,
                            node_id
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                    at_least_one_write_ok = true;
                }
                Err(e) => {
                    tracing::warn!(
                        "Chunk write failed on backend {}: {} — marking degraded",
                        backend_id,
                        e
                    );
                    db.execute(
                        "UPDATE chunk_replicas SET state = 'error' WHERE chunk_id = ?1 AND backend_id = ?2",
                        rusqlite::params![chunk_id, backend_id],
                    ).map_err(|e|e.to_string())?;
                    db.execute(
                        "UPDATE backends SET status = 'degraded' WHERE id = ?1",
                        rusqlite::params![backend_id],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }

        // If ALL assigned backends failed, try writing to ANY other healthy local backend
        if !at_least_one_write_ok {
            let assigned_ids: Vec<&str> = chunk_backends
                .iter()
                .map(|(_, id, _)| id.as_str())
                .collect();
            let fallback = db.query_row(
                "SELECT id, path FROM backends WHERE node_id = ?1 AND status = 'online' ORDER BY free_bytes DESC LIMIT 1",
                rusqlite::params![node_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            ).ok();

            if let Some((fb_id, fb_path)) = fallback {
                if !assigned_ids.contains(&fb_id.as_str()) {
                    let path = chunk_path(&fb_path, volume_id, file_id, range.chunk_index);
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    if atomic_write(&path, bytes).is_ok() {
                        let now = chrono::Utc::now().to_rfc3339();
                        db.execute(
                            "INSERT OR REPLACE INTO chunk_replicas (chunk_id, backend_id, node_id, state, synced_at)
                             VALUES (?1, ?2, ?3, 'synced', ?4)",
                            rusqlite::params![chunk_id, &fb_id, node_id, &now],
                        ).map_err(|e|e.to_string())?;
                        at_least_one_write_ok = true;
                        tracing::info!("Chunk write: fallback to backend {} succeeded", fb_id);
                    }
                }
            }

            if !at_least_one_write_ok {
                return Err(format!(
                    "All backends failed for chunk {} of file {}",
                    range.chunk_index, file_id
                ));
            }
        }

        if let Some(sha) = dedup {
            for (_, bid, _) in &chunk_backends {
                db.execute(
                    "UPDATE dedup_store SET ref_count=ref_count-1
                    WHERE sha256=?1 AND volume_id=?2 AND backend_id=?3",
                    rusqlite::params![sha, volume_id, bid],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        // Update chunk SHA256
        {
            db.execute(
                "UPDATE file_chunks SET sha256 = ?1, dedup_sha256 = NULL
                 WHERE file_id = ?2 AND chunk_index = ?3",
                rusqlite::params![&chunk_sha, file_id, range.chunk_index],
            )
            .map_err(|e| e.to_string())?;
        }

        // Persist the first pending transfer too. Without a placeholder a
        // lost queue event or failed initial push leaves nothing to retry.
        db.execute(
            "INSERT OR IGNORE INTO chunk_replicas(chunk_id,backend_id,node_id,state)
             SELECT ?1,'',node_id,'stale' FROM peers WHERE node_id<>?2",
            rusqlite::params![chunk_id, node_id],
        )
        .map_err(|e| e.to_string())?;
        {
            db.execute(
                "UPDATE chunk_replicas SET state = 'stale'
                 WHERE chunk_id = ?1 AND node_id != ?2",
                rusqlite::params![chunk_id, node_id],
            )
            .map_err(|e| e.to_string())?;
        }

        changed.push((range.chunk_index, chunk_sha));
    }

    // Update file size — use MAX to never shrink (writes only grow the logical size)
    db.execute(
        "UPDATE file_map SET size_bytes = MAX(size_bytes, ?1), updated_at = datetime('now')
         WHERE id = ?2",
        rusqlite::params![new_size as i64, file_id],
    )
    .map_err(|e| e.to_string())?;

    Ok(changed)
}

/// Compute protection status for a file based on FTT.
///
/// Multi-node: a chunk is protected if it exists on `ftt + 1` distinct nodes.
/// Single-node: a chunk is protected if it exists on `ftt + 1` distinct backends
/// (local mirror across multiple disks).
pub fn compute_protection_status(db: &Connection, file_id: i64, ftt: u32) -> &'static str {
    if ftt == 0 {
        return "unprotected";
    }

    let required_copies = u64::from(ftt) + 1;

    // An outage must not switch a configured cluster to local mirror counting.
    let peer_count: i64 = db
        .query_row("SELECT COUNT(*) FROM peers", [], |row| row.get(0))
        .unwrap_or(1);

    // Multi-node: count distinct nodes with synced replicas.
    // Single-node: count distinct backends with synced replicas (local disk mirrors).
    let count_expr = if peer_count > 0 {
        "COUNT(DISTINCT cr.node_id)"
    } else {
        "COUNT(DISTINCT CASE WHEN cr.backend_id<>'' AND EXISTS (
             SELECT 1 FROM backends b WHERE b.id=cr.backend_id AND b.node_id=cr.node_id AND b.status<>'offline'
         ) THEN cr.backend_id END)"
    };

    // Find chunks with fewer than required replicas.
    // Exclude only holes with neither checksum nor replica history.
    let query = format!(
        "SELECT COUNT(*) FROM file_chunks fc
         WHERE fc.file_id = ?1 AND (
             SELECT {} FROM chunk_replicas cr
             WHERE cr.chunk_id = fc.id AND cr.state = 'synced'
         ) < ?2
         AND (fc.sha256 <> '' OR fc.dedup_sha256 IS NOT NULL OR EXISTS (
             SELECT 1 FROM chunk_replicas cr2 WHERE cr2.chunk_id = fc.id
         ))",
        count_expr
    );

    let degraded_count: u64 = db
        .query_row(&query, rusqlite::params![file_id, required_copies], |row| {
            row.get(0)
        })
        .unwrap_or(1);

    if degraded_count == 0 {
        "protected"
    } else {
        "degraded"
    }
}
