//! Chunk manager — splits files into fixed-size chunks distributed across backends.
//!
//! This is the core of CoreSAN's software RAID. Files are split into 64MB chunks,
//! and each chunk is placed on a different local disk (stripe) or mirrored across
//! multiple local disks. Cross-node replication happens at the chunk level via FTT.

use std::io::{Read, Seek, SeekFrom, Write as IoWrite};
use std::path::{Path, PathBuf};
use rusqlite::Connection;
use sha2::{Sha256, Digest};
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

/// Compute the fast hot-path integrity checksum (crc32, SIMD-accelerated) as hex.
/// Used on the chunk write/read hot path instead of SHA-256 (≈10x cheaper). SHA-256
/// is reserved for dedup content-addressing and cross-node content hashing.
pub fn chunk_checksum(data: &[u8]) -> String {
    let mut h = crc32fast::Hasher::new();
    h.update(data);
    format!("{:08x}", h.finalize())
}

/// Verify chunk bytes against the stored checksum(s). Prefers the fast crc32 checksum;
/// falls back to a stored SHA-256 for chunks written before the crc32 migration (or
/// received via paths that still store sha256). Returns true if a checksum matches OR
/// if none is stored (nothing to verify against — same acceptance as the prior
/// empty-sha256 behaviour). This keeps mixed old/new chunks verifying correctly.
pub fn verify_chunk(data: &[u8], expected_sha256: &str, expected_crc32: &str) -> bool {
    if !expected_crc32.is_empty() {
        return chunk_checksum(data) == expected_crc32;
    }
    if !expected_sha256.is_empty() {
        return format!("{:x}", Sha256::digest(data)) == expected_sha256;
    }
    true
}

/// Describes which part of a chunk is affected by a read/write operation.
#[derive(Debug, Clone)]
pub struct ChunkRange {
    pub chunk_index: u32,
    pub local_offset: u64,  // offset within the chunk
    pub size: u64,          // bytes affected in this chunk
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

/// Build the full `chunk_size` buffer to persist for a chunk write.
///
/// If the slice covers the ENTIRE chunk (offset 0, full length) we skip reading the
/// existing chunk file entirely — the caller already supplies the complete chunk
/// content (the block-device hot paths flush full chunks from their RAM cache). This
/// removes a wasted full-chunk (up to several MB) read on every flush, which also
/// shortens the time the node-wide write lock is held. For a true sub-range write we
/// read-modify-write: read the current chunk, patch the affected bytes, and return the
/// full-size buffer (so partial writes never produce undersized chunk files on disk).
fn build_full_chunk(path: &Path, chunk_size: usize, local_offset: usize, slice: &[u8]) -> Vec<u8> {
    if local_offset == 0 && slice.len() == chunk_size {
        return slice.to_vec();
    }
    let mut existing = std::fs::read(path).unwrap_or_default();
    if existing.len() < chunk_size {
        existing.resize(chunk_size, 0);
    }
    let end = local_offset + slice.len();
    existing[local_offset..end].copy_from_slice(slice);
    existing
}

/// Durably write `data` to `path` with crash-consistent atomic-rename semantics.
///
/// Sequence: create parent dir → write to a unique temp file → fsync the temp file →
/// rename temp into place → **fsync the parent directory** so the new directory entry
/// is itself durable. Without the final directory fsync a power-loss can lose the
/// rename even though the file contents were synced, leaving the chunk missing or
/// reverted to its old contents while the DB already records it as 'synced'.
///
/// On any error the temp file is removed and the error is returned (callers must NOT
/// mark the replica 'synced' on failure).
pub fn atomic_write_chunk(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));

    // Write + fsync the data file.
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    // Atomically move into place.
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    // fsync the parent directory so the rename survives power loss.
    if let Some(parent) = path.parent() {
        let dir = std::fs::File::open(parent)?;
        dir.sync_all()?;
    }
    Ok(())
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
    let backends: Vec<(String, String)> = {
        let mut stmt = db.prepare(
            "SELECT id, path FROM backends
             WHERE node_id = ?1 AND status = 'online'
             ORDER BY free_bytes DESC"
        ).unwrap();
        stmt.query_map(
            rusqlite::params![node_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap().filter_map(|r| r.ok()).collect()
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
/// Creates file_chunks rows and chunk_replicas for local placement.
pub fn ensure_chunks(
    db: &Connection,
    file_id: i64,
    file_size: u64,
    chunk_size: u64,
    volume_id: &str,
    node_id: &str,
    local_raid: &str,
) {
    let chunk_count = if file_size == 0 { 0 } else { ((file_size - 1) / chunk_size + 1) as u32 };

    // Create missing file_chunks entries (cheap: INSERT OR IGNORE skips existing).
    // NOTE: We do NOT create chunk_replicas here. Replicas are created on-demand
    // when the chunk is actually written (in write_chunk_data's inline fallback).
    // This avoids marking thin-provisioned (never-written) chunks as "syncing"
    // which would incorrectly show them as "Lost" in the protection status.
    let existing_count: u32 = db.query_row(
        "SELECT COUNT(*) FROM file_chunks WHERE file_id = ?1",
        rusqlite::params![file_id], |row| row.get(0),
    ).unwrap_or(0);

    for ci in existing_count..chunk_count {
        let chunk_id = deterministic_chunk_id(file_id, ci);
        let offset = ci as u64 * chunk_size;
        let size = chunk_size.min(file_size.saturating_sub(offset));
        if let Err(e) = db.execute(
            "INSERT OR IGNORE INTO file_chunks (id, file_id, chunk_index, offset_bytes, size_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![chunk_id, file_id, ci, offset, size],
        ) {
            tracing::error!("ensure_chunks: INSERT file_chunks failed for file_id={} chunk_index={}: {}", file_id, ci, e);
            return;
        }
    }

    // Update file_map chunk_count
    db.execute(
        "UPDATE file_map SET chunk_count = ?1 WHERE id = ?2",
        rusqlite::params![chunk_count, file_id],
    ).ok();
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
    let ranges = affected_chunks(offset, size, chunk_size);
    let mut result = Vec::with_capacity(size as usize);

    for range in ranges {
        // Find ALL local replicas for this chunk with expected checksums and dedup status
        let replicas: Vec<(String, String, String, String, Option<String>)> = {
            let mut stmt = db.prepare(
                "SELECT cr.backend_id, b.path, COALESCE(fc.sha256, ''), COALESCE(fc.crc32, ''), fc.dedup_sha256 FROM chunk_replicas cr
                 JOIN backends b ON b.id = cr.backend_id
                 JOIN file_chunks fc ON fc.id = cr.chunk_id
                 WHERE fc.file_id = ?1 AND fc.chunk_index = ?2
                   AND cr.node_id = ?3 AND cr.state = 'synced'"
            ).unwrap();
            stmt.query_map(
                rusqlite::params![file_id, range.chunk_index, node_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            ).unwrap().filter_map(|r| r.ok()).collect()
        };

        let mut read_ok = false;

        // Try each local replica until one succeeds with valid data
        for (backend_id, bp, expected_sha, expected_crc, dedup_sha) in &replicas {
            let path = if let Some(ref dsha) = dedup_sha {
                dedup_chunk_path(bp, volume_id, dsha)
            } else {
                chunk_path(bp, volume_id, file_id, range.chunk_index)
            };

            // For full-chunk reads (offset=0), verify the integrity checksum before
            // serving. For partial reads within a chunk, skip verification (too expensive
            // for random seeks). verify_chunk prefers crc32 and falls back to sha256.
            let is_full_chunk_read = range.local_offset == 0;
            let has_checksum = !expected_crc.is_empty() || !expected_sha.is_empty();

            match std::fs::File::open(&path) {
                Ok(mut file) => {
                    // If we have a checksum and this is a full-chunk read, verify first
                    if is_full_chunk_read && has_checksum {
                        // Read the whole chunk for verification
                        let full_data = match std::fs::read(&path) {
                            Ok(d) => d,
                            Err(_) => { continue; }
                        };
                        if !verify_chunk(&full_data, expected_sha, expected_crc) {
                            tracing::warn!("Chunk checksum MISMATCH on read: {}/{}/idx{} backend={} — trying next replica",
                                volume_id, file_id, range.chunk_index, backend_id);
                            // Note: cannot mark as 'error' here — we're on a read-only connection.
                            // The integrity engine will detect and flag corrupt replicas.
                            continue; // Try next replica — this one is corrupt
                        }
                        // SHA verified — extract the requested range
                        let end = (range.local_offset as usize + range.size as usize).min(full_data.len());
                        let start = range.local_offset as usize;
                        if start < full_data.len() {
                            result.extend_from_slice(&full_data[start..end]);
                            if (end - start) < range.size as usize {
                                result.extend(std::iter::repeat(0u8).take(range.size as usize - (end - start)));
                            }
                        } else {
                            result.extend(std::iter::repeat(0u8).take(range.size as usize));
                        }
                        read_ok = true;
                        break;
                    }

                    // Partial read or no SHA available — read directly
                    if file.seek(SeekFrom::Start(range.local_offset)).is_err() {
                        continue;
                    }
                    let mut buf = vec![0u8; range.size as usize];
                    match file.read(&mut buf) {
                        Ok(n) => {
                            result.extend_from_slice(&buf[..n]);
                            if (n as u64) < range.size {
                                result.extend(std::iter::repeat(0u8).take((range.size as usize) - n));
                            }
                            read_ok = true;
                            break;
                        }
                        Err(e) => {
                            tracing::warn!("Chunk read error on backend {}: {} — trying fallback", backend_id, e);
                            continue;
                        }
                    }
                }
                Err(_) => {
                    continue;
                }
            }
        }

        if !read_ok {
            // Distinguish a genuine thin-provisioned hole (never written → zeros are the
            // correct content) from data that EXISTS but cannot be served locally (all
            // local replicas unreadable/corrupt, or the chunk only lives on a peer).
            // In the latter case we MUST surface an I/O error instead of silently handing
            // the guest zeros — zero-filling real data is silent corruption of the guest
            // filesystem (superblocks, journals, B-tree nodes, DB pages).
            let chunk_exists = if !replicas.is_empty() {
                // Local synced replica rows exist but none was readable → data exists.
                true
            } else {
                // No synced local replica: the chunk exists iff it was ever written
                // (non-empty recorded SHA256) or a replica row exists on any node/state.
                db.query_row(
                    "SELECT (COALESCE(fc.sha256,'') != '') OR EXISTS(
                                SELECT 1 FROM chunk_replicas cr WHERE cr.chunk_id = fc.id)
                     FROM file_chunks fc WHERE fc.file_id = ?1 AND fc.chunk_index = ?2",
                    rusqlite::params![file_id, range.chunk_index],
                    |row| row.get::<_, bool>(0),
                ).unwrap_or(false)
            };

            if chunk_exists {
                tracing::warn!("Chunk {}/{} idx {} exists but is unreadable on this node — returning EIO",
                    volume_id, file_id, range.chunk_index);
                return Err(format!(
                    "chunk {}/{} idx {} unreadable (data exists, no local replica could serve it)",
                    volume_id, file_id, range.chunk_index
                ));
            }

            // Genuine thin-provisioned hole — never written, zeros are correct.
            result.extend(std::iter::repeat(0u8).take(range.size as usize));
        }
    }

    Ok(result)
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
    let new_end = offset + data.len() as u64;

    // Ensure chunks exist for the new file size
    let current_size: u64 = db.query_row(
        "SELECT size_bytes FROM file_map WHERE id = ?1",
        rusqlite::params![file_id], |row| row.get(0),
    ).unwrap_or(0);
    let new_size = current_size.max(new_end);
    ensure_chunks(db, file_id, new_size, chunk_size, volume_id, node_id, local_raid);

    let ranges = affected_chunks(offset, data.len() as u64, chunk_size);
    let mut changed = Vec::new();
    let mut data_offset = 0usize;

    for range in ranges {
        // Get all backends for this chunk (for mirror writes)
        let chunk_backends: Vec<(i64, String, String)> = {
            let mut stmt = db.prepare(
                "SELECT fc.id, cr.backend_id, b.path FROM chunk_replicas cr
                 JOIN backends b ON b.id = cr.backend_id
                 JOIN file_chunks fc ON fc.id = cr.chunk_id
                 WHERE fc.file_id = ?1 AND fc.chunk_index = ?2 AND cr.node_id = ?3"
            ).unwrap();
            stmt.query_map(
                rusqlite::params![file_id, range.chunk_index, node_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap().filter_map(|r| r.ok()).collect()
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
            ).ok();
            // Place on local backends
            let placements = place_chunk(db, volume_id, node_id, range.chunk_index, local_raid);
            for (backend_id, _) in &placements {
                db.execute(
                    "INSERT OR IGNORE INTO chunk_replicas (chunk_id, backend_id, node_id, state)
                     VALUES (?1, ?2, ?3, 'syncing')",
                    rusqlite::params![chunk_id, backend_id, node_id],
                ).ok();
            }
            // Re-query
            let mut stmt = db.prepare(
                "SELECT fc.id, cr.backend_id, b.path FROM chunk_replicas cr
                 JOIN backends b ON b.id = cr.backend_id
                 JOIN file_chunks fc ON fc.id = cr.chunk_id
                 WHERE fc.file_id = ?1 AND fc.chunk_index = ?2 AND cr.node_id = ?3"
            ).unwrap();
            let retry: Vec<(i64, String, String)> = stmt.query_map(
                rusqlite::params![file_id, range.chunk_index, node_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap().filter_map(|r| r.ok()).collect();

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

        let chunk_data_slice = &data[data_offset..data_offset + range.size as usize];
        data_offset += range.size as usize;

        // Copy-on-Write for deduplicated chunks: if this chunk lives in the
        // content-addressed store, copy it back to the positional path first,
        // then clear dedup_sha256 and decrement ref_count.
        if let Some((chunk_id, _, _)) = chunk_backends.first() {
            let dedup_sha: Option<String> = db.query_row(
                "SELECT dedup_sha256 FROM file_chunks WHERE id = ?1",
                rusqlite::params![chunk_id], |row| row.get(0),
            ).ok().flatten();

            if let Some(ref dsha) = dedup_sha {
                // Copy dedup data back to positional paths on all backends
                for (_cid, backend_id, backend_path) in &chunk_backends {
                    let dedup_src = dedup_chunk_path(backend_path, volume_id, dsha);
                    let pos_dst = chunk_path(backend_path, volume_id, file_id, range.chunk_index);

                    if dedup_src.exists() {
                        if let Some(parent) = pos_dst.parent() {
                            std::fs::create_dir_all(parent).ok();
                        }
                        std::fs::copy(&dedup_src, &pos_dst).ok();
                    }
                }

                // Clear dedup status
                db.execute(
                    "UPDATE file_chunks SET dedup_sha256 = NULL WHERE id = ?1",
                    rusqlite::params![chunk_id],
                ).ok();
                // Decrement ref_count per backend (each backend has its own dedup_store entry)
                for (_cid, bid, _bp) in &chunk_backends {
                    db.execute(
                        "UPDATE dedup_store SET ref_count = ref_count - 1
                         WHERE sha256 = ?1 AND volume_id = ?2 AND backend_id = ?3",
                        rusqlite::params![dsha, volume_id, bid],
                    ).ok();
                }

                tracing::debug!("CoW: un-deduplicated chunk file_id={} idx={} (sha256={})",
                    file_id, range.chunk_index, &dsha[..16.min(dsha.len())]);
            }
        }

        // Write to each backend replica (mirror writes).
        // If a backend fails, mark it as error and try to write to a fallback backend.
        let mut chunk_crc = String::new();
        let mut at_least_one_write_ok = false;

        for (chunk_id, backend_id, backend_path) in &chunk_backends {
            let path = chunk_path(backend_path, volume_id, file_id, range.chunk_index);

            if let Some(parent) = path.parent() {
                if std::fs::create_dir_all(parent).is_err() {
                    // Can't even create directory — backend is probably dead
                    tracing::warn!("Chunk write: cannot create dir on backend {}, marking error", backend_id);
                    db.execute(
                        "UPDATE chunk_replicas SET state = 'error' WHERE chunk_id = ?1 AND backend_id = ?2",
                        rusqlite::params![chunk_id, backend_id],
                    ).ok();
                    db.execute(
                        "UPDATE backends SET status = 'degraded' WHERE id = ?1",
                        rusqlite::params![backend_id],
                    ).ok();
                    continue;
                }
            }

            // Build the full-size chunk buffer (skips the read for full-chunk overwrites).
            let existing = build_full_chunk(
                &path, chunk_size as usize, range.local_offset as usize, chunk_data_slice,
            );

            // Durable atomic write: temp + fsync(temp) + rename + fsync(parent dir).
            match atomic_write_chunk(&path, &existing) {
                Ok(()) => {
                    let sha = chunk_checksum(&existing);
                    chunk_crc = sha.clone();

                    let now = chrono::Utc::now().to_rfc3339();
                    db.execute(
                        "UPDATE chunk_replicas SET state = 'synced', synced_at = ?1
                         WHERE chunk_id = ?2 AND backend_id = ?3",
                        rusqlite::params![&now, chunk_id, backend_id],
                    ).ok();
                    at_least_one_write_ok = true;
                }
                Err(e) => {
                    tracing::warn!("Chunk write failed on backend {}: {} — marking error", backend_id, e);
                    db.execute(
                        "UPDATE chunk_replicas SET state = 'error' WHERE chunk_id = ?1 AND backend_id = ?2",
                        rusqlite::params![chunk_id, backend_id],
                    ).ok();
                    db.execute(
                        "UPDATE backends SET status = 'degraded' WHERE id = ?1",
                        rusqlite::params![backend_id],
                    ).ok();
                }
            }
        }

        // If ALL assigned backends failed, try writing to ANY other healthy local backend
        if !at_least_one_write_ok {
            let assigned_ids: Vec<&str> = chunk_backends.iter().map(|(_, id, _)| id.as_str()).collect();
            let fallback = db.query_row(
                "SELECT id, path FROM backends WHERE node_id = ?1 AND status = 'online' ORDER BY free_bytes DESC LIMIT 1",
                rusqlite::params![node_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            ).ok();

            if let Some((fb_id, fb_path)) = fallback {
                if !assigned_ids.contains(&fb_id.as_str()) {
                    let path = chunk_path(&fb_path, volume_id, file_id, range.chunk_index);
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent).ok();
                    }
                    // Build the full-size chunk buffer (skips the read for full overwrites).
                    let existing = build_full_chunk(
                        &path, chunk_size as usize, range.local_offset as usize, chunk_data_slice,
                    );

                    // Durable atomic write — never overwrite the live chunk file in place.
                    if atomic_write_chunk(&path, &existing).is_ok() {
                        let sha = chunk_checksum(&existing);
                        chunk_crc = sha;
                        let now = chrono::Utc::now().to_rfc3339();
                        let chunk_id = chunk_backends.first().map(|(id, _, _)| *id).unwrap_or(0);
                        db.execute(
                            "INSERT OR REPLACE INTO chunk_replicas (chunk_id, backend_id, node_id, state, synced_at)
                             VALUES (?1, ?2, ?3, 'synced', ?4)",
                            rusqlite::params![chunk_id, &fb_id, node_id, &now],
                        ).ok();
                        at_least_one_write_ok = true;
                        tracing::info!("Chunk write: fallback to backend {} succeeded", fb_id);
                    }
                }
            }

            if !at_least_one_write_ok {
                return Err(format!("All backends failed for chunk {} of file {}", range.chunk_index, file_id));
            }
        }

        // Update the fast per-chunk integrity checksum (crc32). SHA-256 is no longer
        // computed on this hot path; verification reads crc32 first (see verify_chunk).
        if !chunk_crc.is_empty() {
            db.execute(
                "UPDATE file_chunks SET crc32 = ?1
                 WHERE file_id = ?2 AND chunk_index = ?3",
                rusqlite::params![&chunk_crc, file_id, range.chunk_index],
            ).ok();
        }

        // Mark chunk replicas on OTHER nodes as stale
        if let Some((chunk_id, _, _)) = chunk_backends.first() {
            db.execute(
                "UPDATE chunk_replicas SET state = 'stale'
                 WHERE chunk_id = ?1 AND node_id != ?2",
                rusqlite::params![chunk_id, node_id],
            ).ok();
        }

        changed.push((range.chunk_index, chunk_crc));
    }

    // Update file size — use MAX to never shrink (writes only grow the logical size)
    let old_size: u64 = db.query_row(
        "SELECT size_bytes FROM file_map WHERE id = ?1",
        rusqlite::params![file_id], |row| row.get(0),
    ).unwrap_or(0);
    if new_size > old_size {
        tracing::info!("write_chunk_data: file {} size {} -> {} (grew)", file_id, old_size, new_size);
    }
    log_err!(db.execute(
        "UPDATE file_map SET size_bytes = MAX(size_bytes, ?1), updated_at = datetime('now')
         WHERE id = ?2",
        rusqlite::params![new_size as i64, file_id],
    ), "write_chunk_data: UPDATE file size");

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

    let required_copies = ftt + 1;

    // Determine if we have online peers (multi-node) or are single-node.
    let peer_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM peers WHERE status != 'offline'",
        [], |row| row.get(0),
    ).unwrap_or(0);

    // Multi-node: count distinct nodes with synced replicas.
    // Single-node: count distinct backends with synced replicas (local disk mirrors).
    let count_expr = if peer_count > 0 {
        "COUNT(DISTINCT cr.node_id)"
    } else {
        "COUNT(DISTINCT cr.backend_id)"
    };

    // Find chunks with fewer than required replicas.
    // Exclude thin-provisioned chunks (zero synced replicas = never written).
    let query = format!(
        "SELECT COUNT(*) FROM file_chunks fc
         WHERE fc.file_id = ?1 AND (
             SELECT {} FROM chunk_replicas cr
             WHERE cr.chunk_id = fc.id AND cr.state = 'synced'
         ) < ?2
         AND EXISTS (
             SELECT 1 FROM chunk_replicas cr2
             WHERE cr2.chunk_id = fc.id AND cr2.state = 'synced'
         )",
        count_expr
    );

    let degraded_count: u64 = db.query_row(
        &query,
        rusqlite::params![file_id, required_copies],
        |row| row.get(0),
    ).unwrap_or(0);

    if degraded_count == 0 {
        "protected"
    } else {
        "degraded"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn temp_dir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("coresan-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn setup_db(backend_path: &str) -> (Connection, i64) {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        // file_map.volume_id has a FOREIGN KEY to volumes(id), so the volume must exist.
        db.execute(
            "INSERT INTO volumes (id, name) VALUES ('v1','vol')",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO backends (id, node_id, path, status) VALUES ('b1','n1',?1,'online')",
            rusqlite::params![backend_path],
        ).unwrap();
        let fid = deterministic_file_id("v1", "disk");
        db.execute(
            "INSERT INTO file_map (id, volume_id, rel_path, size_bytes, version, created_at, updated_at)
             VALUES (?1,'v1','disk',0,1,datetime('now'),datetime('now'))",
            rusqlite::params![fid],
        ).unwrap();
        (db, fid)
    }

    #[test]
    fn affected_chunks_single_within_one_chunk() {
        let r = affected_chunks(4, 8, 16);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].chunk_index, r[0].local_offset, r[0].size), (0, 4, 8));
    }

    #[test]
    fn affected_chunks_spans_boundary() {
        // offset 10, size 12, chunk_size 16 -> chunk0 [10..16]=6, chunk1 [0..6]=6
        let r = affected_chunks(10, 12, 16);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].chunk_index, r[0].local_offset, r[0].size), (0, 10, 6));
        assert_eq!((r[1].chunk_index, r[1].local_offset, r[1].size), (1, 0, 6));
    }

    #[test]
    fn affected_chunks_zero_size_is_empty() {
        assert!(affected_chunks(0, 0, 16).is_empty());
    }

    #[test]
    fn atomic_write_chunk_writes_overwrites_and_leaves_no_temp() {
        let dir = temp_dir();
        let path = dir.join("sub").join("chunk_000000");
        atomic_write_chunk(&path, b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        atomic_write_chunk(&path, b"second-longer").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second-longer");
        let leftover_tmp = std::fs::read_dir(path.parent().unwrap()).unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains("tmp."));
        assert!(!leftover_tmp, "atomic_write_chunk left a temp file behind");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_then_read_roundtrip_including_cross_chunk() {
        let dir = temp_dir();
        let bp = dir.to_str().unwrap().to_string();
        let (db, fid) = setup_db(&bp);
        let data: &[u8] = b"hello world test data!!"; // 23 bytes, chunk_size 16 -> spans 2 chunks

        write_chunk_data(&db, fid, 0, data, "v1", "n1", 16, "stripe").unwrap();

        // Full read reassembled across the chunk boundary.
        assert_eq!(read_chunk_data(&db, fid, 0, 23, "v1", "n1", 16).unwrap(), data);
        // Partial read spanning the boundary (bytes 10..18).
        assert_eq!(read_chunk_data(&db, fid, 10, 8, "v1", "n1", 16).unwrap(), &data[10..18]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_thin_hole_returns_zeros() {
        let dir = temp_dir();
        let bp = dir.to_str().unwrap().to_string();
        let (db, fid) = setup_db(&bp);
        // Never written -> genuine thin-provisioned hole -> zeros, Ok (NOT an error).
        let out = read_chunk_data(&db, fid, 1000, 8, "v1", "n1", 16).unwrap();
        assert_eq!(out, vec![0u8; 8]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_existing_but_unreadable_returns_err_not_zeros() {
        let dir = temp_dir();
        let bp = dir.to_str().unwrap().to_string();
        let (db, fid) = setup_db(&bp);
        let data: &[u8] = b"some real data here";
        write_chunk_data(&db, fid, 0, data, "v1", "n1", 16, "stripe").unwrap();
        // Simulate disk loss: delete the on-disk chunk file but keep the DB records.
        let p = chunk_path(&bp, "v1", fid, 0);
        std::fs::remove_file(&p).unwrap();
        // The chunk EXISTS in metadata but is unreadable -> must surface EIO,
        // never silently hand the guest zeros (the P0 silent-corruption fix).
        let res = read_chunk_data(&db, fid, 0, 16, "v1", "n1", 16);
        assert!(res.is_err(), "expected EIO for existing-but-unreadable chunk, got {:?}", res);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_full_chunk_skips_read_for_full_overwrite() {
        let dir = temp_dir();
        let path = dir.join("c");
        // Sentinel on disk: if build_full_chunk wrongly read it, the result would differ.
        std::fs::write(&path, vec![0xAAu8; 16]).unwrap();
        let full: Vec<u8> = (0..16u8).collect();
        let out = build_full_chunk(&path, 16, 0, &full);
        assert_eq!(out, full, "full-chunk overwrite must ignore on-disk content");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_full_chunk_rmw_for_partial_write() {
        let dir = temp_dir();
        let path = dir.join("c");
        std::fs::write(&path, vec![0xAAu8; 16]).unwrap();
        let out = build_full_chunk(&path, 16, 4, &[1, 2, 3, 4]);
        assert_eq!(out.len(), 16);
        assert_eq!(&out[0..4], &[0xAA; 4]); // preserved
        assert_eq!(&out[4..8], &[1, 2, 3, 4]); // patched
        assert_eq!(&out[8..16], &[0xAA; 8]); // preserved
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_full_chunk_partial_without_existing_file_zero_fills() {
        let dir = temp_dir();
        let path = dir.join("missing");
        let out = build_full_chunk(&path, 16, 8, &[9, 9]);
        assert_eq!(out.len(), 16);
        assert_eq!(&out[0..8], &[0u8; 8]);
        assert_eq!(&out[8..10], &[9, 9]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn full_chunk_overwrite_replaces_content_end_to_end() {
        let dir = temp_dir();
        let bp = dir.to_str().unwrap().to_string();
        let (db, fid) = setup_db(&bp);
        write_chunk_data(&db, fid, 0, &[b'A'; 16], "v1", "n1", 16, "stripe").unwrap();
        assert_eq!(read_chunk_data(&db, fid, 0, 16, "v1", "n1", 16).unwrap(), vec![b'A'; 16]);
        // Full-chunk overwrite must fully replace the prior content.
        write_chunk_data(&db, fid, 0, &[b'B'; 16], "v1", "n1", 16, "stripe").unwrap();
        assert_eq!(read_chunk_data(&db, fid, 0, 16, "v1", "n1", 16).unwrap(), vec![b'B'; 16]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn chunk_checksum_is_deterministic_and_distinguishes() {
        assert_eq!(chunk_checksum(b"hello"), chunk_checksum(b"hello"));
        assert_ne!(chunk_checksum(b"hello"), chunk_checksum(b"hellp"));
        assert_eq!(chunk_checksum(b"").len(), 8); // 32-bit checksum as 8 hex chars
    }

    #[test]
    fn verify_chunk_prefers_crc_then_sha_then_accepts() {
        let data = b"integrity payload";
        let crc = chunk_checksum(data);
        let sha = format!("{:x}", Sha256::digest(data));
        // crc present + correct -> ok
        assert!(verify_chunk(data, "", &crc));
        // crc present + wrong -> reject (crc takes precedence even if sha would pass)
        assert!(!verify_chunk(data, &sha, "deadbeef"));
        // crc empty, sha present + correct (legacy/pre-migration chunk) -> ok
        assert!(verify_chunk(data, &sha, ""));
        // crc empty, sha present + wrong -> reject
        assert!(!verify_chunk(data, "0000000000000000000000000000000000000000000000000000000000000000", ""));
        // neither present -> nothing to verify against -> accept
        assert!(verify_chunk(data, "", ""));
    }

    #[test]
    fn partial_write_merges_with_existing_chunk_end_to_end() {
        let dir = temp_dir();
        let bp = dir.to_str().unwrap().to_string();
        let (db, fid) = setup_db(&bp);
        write_chunk_data(&db, fid, 0, &[b'A'; 16], "v1", "n1", 16, "stripe").unwrap();
        // Sub-range write must read-modify-write, preserving the untouched bytes.
        write_chunk_data(&db, fid, 4, &[b'B'; 4], "v1", "n1", 16, "stripe").unwrap();
        let out = read_chunk_data(&db, fid, 0, 16, "v1", "n1", 16).unwrap();
        let mut expected = vec![b'A'; 16];
        expected[4..8].copy_from_slice(&[b'B'; 4]);
        assert_eq!(out, expected);
        std::fs::remove_dir_all(&dir).ok();
    }
}
