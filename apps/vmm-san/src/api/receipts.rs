//! On-demand, target-local disk evidence. Never a quorum, fencing or HA grant.
//! The caller must pin the exact receipt in its own checkpoint manifest.
use crate::auth::PEER_SECRET_HEADER;
use crate::engine::disk_server::FlushPoint;
use crate::state::{CoreSanState, PeerStatus, QuorumStatus};
use crate::storage::chunk;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use std::{collections::BTreeSet, fs::File, io::Read, path::PathBuf, sync::Arc, time::Duration};

type Error = (StatusCode, String);
type Result<T> = std::result::Result<T, Error>;
fn reject(msg: &str) -> Error {
    (StatusCode::CONFLICT, msg.into())
}
fn failure(e: impl std::fmt::Display) -> Error {
    tracing::warn!("Remote generation verification: {e}");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "generation verification unavailable".into(),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    checkpoint_id: String,
    source_node: String,
    target_node: String,
    volume_id: String,
    rel_path: String,
    file_id: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    format: u32,
    request: Request,
    version: i64,
    writer_epoch: i64,
    flush_id: String,
    size_bytes: u64,
    chunk_size: u64,
    chunk_count: u32,
    manifest_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    manifest: Manifest,
    receipt_id: String,
    target_epoch: i64,
    target_tick: i64,
}

fn authorize(state: &CoreSanState, headers: &HeaderMap) -> Result<()> {
    let secret = &state.config.peer.secret;
    if secret.trim().is_empty()
        || headers.get(PEER_SECRET_HEADER).map(|v| v.as_bytes()) != Some(secret.as_bytes())
    {
        return Err((
            StatusCode::UNAUTHORIZED,
            "configured peer authentication required".into(),
        ));
    }
    Ok(())
}

fn identity(
    db: &Connection,
    state: &CoreSanState,
    r: &Request,
    source: bool,
    online: bool,
) -> Result<String> {
    let (here, peer) = if source {
        (&r.source_node, &r.target_node)
    } else {
        (&r.target_node, &r.source_node)
    };
    if here != &state.node_id
        || here == peer
        || here.is_empty()
        || peer.is_empty()
        || r.volume_id.is_empty()
        || r.rel_path.is_empty()
        || r.checkpoint_id.trim().is_empty()
        || r.checkpoint_id.len() > 256
        || chunk::deterministic_file_id(&r.volume_id, &r.rel_path) != r.file_id
    {
        return Err(reject("invalid disk or node binding"));
    }
    if !matches!(
        *state.quorum_status.read().map_err(failure)?,
        QuorumStatus::Active | QuorumStatus::Degraded
    ) {
        return Err(reject("cluster quorum unavailable"));
    }
    let address: String = db
        .query_row(
            "SELECT address FROM peers WHERE node_id=?1
        AND EXISTS(SELECT 1 FROM node_settings WHERE key='node_id' AND value=?2)",
            params![peer, here],
            |r| r.get(0),
        )
        .map_err(|_| reject("unknown or replaced node"))?;
    if online
        && !state.peers.get(peer).is_some_and(|p| {
            p.node_id == *peer && p.address == address && p.status == PeerStatus::Online
        })
    {
        return Err(reject("peer offline or address changed"));
    }
    Ok(address)
}

#[derive(PartialEq)]
struct Copy {
    root: PathBuf,
    path: PathBuf,
    sha: String,
    min_len: u64,
    synced_at: Option<String>,
}
#[derive(PartialEq)]
struct Snapshot {
    tag: [u8; 16],
    version: i64,
    epoch: i64,
    tick: i64,
    size: u64,
    capacity: u64,
    count: u32,
    digest: String,
    copies: Vec<Copy>,
}

// Build the same ordered manifest on both nodes, independent of placement,
// deduplication and padding. Only registered thin disks have implicit holes.
// Their manifest binds the allocation and every written index, without
// walking the entire virtual address space.
fn snapshot(db: &Connection, state: &CoreSanState, r: &Request, source: bool) -> Result<Snapshot> {
    let (version,epoch,tick,size,capacity,count,owner):(i64,i64,i64,u64,u64,u32,String)=db.query_row(
        "SELECT f.version,f.ownership_epoch,f.ownership_tick,f.size_bytes,v.chunk_size_bytes,f.chunk_count,f.write_owner
         FROM file_map f JOIN volumes v ON f.volume_id=v.id WHERE f.id=?1 AND v.id=?2 AND f.rel_path=?3
         AND v.status='online'",params![r.file_id,r.volume_id,r.rel_path],
         |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?)))
         .map_err(|_|reject("missing disk identity"))?;
    if version <= 0
        || size == 0
        || capacity == 0
        || size.div_ceil(capacity) != u64::from(count)
        || (source && owner != state.node_id)
        || (!source && (!owner.is_empty() || state.disk_writers.contains_key(&r.file_id)))
    {
        return Err(reject("disk layout or writer conflict"));
    }
    let mut hash = Sha256::new();
    let thin = db
        .query_row(
            "SELECT allocation_id, EXISTS(SELECT 1 FROM thin_missing_v1 WHERE file_id=?1)
         FROM thin_allocations_v1 WHERE file_id=?1",
            [r.file_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()
        .map_err(failure)?;
    match &thin {
        Some((_, true)) => return Err(reject("missing written chunk")),
        Some((instance, false)) => {
            hash.update(b"CoreSAN-thin-manifest-v1");
            hash.update(instance.as_bytes());
        }
        None => hash.update(b"CoreSAN-manifest-v1"),
    }
    hash.update(r.file_id.to_le_bytes());
    hash.update(version.to_le_bytes());
    hash.update(size.to_le_bytes());
    hash.update(capacity.to_le_bytes());
    hash.update(count.to_le_bytes());
    // Keep holes and missing copies visible. The replica key orders backend_id
    // exactly like the joined b.id, without sorting mirrors for every chunk.
    let mut chunks = db
        .prepare(
            "SELECT fc.id,fc.chunk_index,fc.offset_bytes,fc.sha256,fc.dedup_sha256,
                CASE WHEN fc.sha256='' AND fc.dedup_sha256 IS NULL THEN
                    EXISTS(SELECT 1 FROM chunk_replicas WHERE chunk_id=fc.id)
                ELSE 0 END,local.path,chosen.synced_at
             FROM file_chunks fc
             LEFT JOIN chunk_replicas chosen ON chosen.rowid=(
                 SELECT cr.rowid FROM chunk_replicas cr JOIN backends b ON b.id=cr.backend_id
                 WHERE fc.sha256<>'' AND cr.chunk_id=fc.id AND cr.state='synced' AND cr.node_id=?2
                   AND b.node_id=?2 AND b.status='online'
                 ORDER BY cr.backend_id LIMIT 1)
             LEFT JOIN backends local ON local.id=chosen.backend_id
             WHERE fc.file_id=?1 ORDER BY fc.chunk_index",
        )
        .map_err(failure)?;
    let mut rows = chunks
        .query(params![r.file_id, state.node_id])
        .map_err(failure)?;
    let mut copies = Vec::new();
    let mut next = 0;
    while let Some(row) = rows.next().map_err(failure)? {
        let idx = row.get::<_, u32>(1).map_err(failure)?;
        if idx >= count || (thin.is_none() && idx != next) {
            return Err(reject("invalid chunk map"));
        }
        next = idx + 1;
        let id: i64 = row.get(0).map_err(failure)?;
        let offset = u64::from(idx) * capacity;
        if row.get::<_, u64>(2).map_err(failure)? != offset
            || id != chunk::deterministic_chunk_id(r.file_id, idx)
        {
            return Err(reject("chunk identity mismatch"));
        }
        let sha: String = row.get(3).map_err(failure)?;
        let dedup: Option<String> = row.get(4).map_err(failure)?;
        if sha.is_empty() && dedup.is_none() && !row.get::<_, bool>(5).map_err(failure)? {
            if thin.is_some() {
                continue;
            }
            hash.update(idx.to_le_bytes());
            hash.update([0]);
            continue;
        }
        if sha.len() != 64
            || !sha.bytes().all(|c| c.is_ascii_hexdigit())
            || dedup.as_ref().is_some_and(|v| v != &sha)
        {
            return Err(reject("invalid chunk checksum"));
        }
        hash.update(idx.to_le_bytes());
        hash.update([1]);
        hash.update(sha.as_bytes());
        let root: String = row
            .get(6)
            .map_err(|_| reject("missing local synced replica"))?;
        let synced_at: Option<String> = row
            .get(7)
            .map_err(|_| reject("missing local synced replica"))?;
        if !source {
            let path = if dedup.is_some() {
                chunk::dedup_chunk_path(&root, &r.volume_id, &sha)
            } else {
                chunk::chunk_path(&root, &r.volume_id, r.file_id, idx)
            };
            copies.push(Copy {
                root: root.into(),
                path,
                sha,
                min_len: capacity.min(size - offset),
                synced_at,
            });
        }
    }
    if thin.is_none() && next != count {
        return Err(reject("incomplete chunk map"));
    }
    Ok(Snapshot {
        tag: crate::db::content_tag(db, r.file_id).map_err(failure)?,
        version,
        epoch,
        tick,
        size,
        capacity,
        count,
        digest: format!("{:x}", hash.finalize()),
        copies,
    })
}

impl Snapshot {
    fn matches(&self, m: &Manifest) -> bool {
        m.format == 1
            && m.version == self.version
            && m.size_bytes == self.size
            && m.chunk_size == self.capacity
            && m.chunk_count == self.count
            && m.manifest_sha256 == self.digest
            && m.writer_epoch > 0
            && uuid::Uuid::parse_str(&m.flush_id).is_ok()
    }
    fn check_bytes(&self) -> Result<Vec<FileStamp>> {
        let mut stamps = Vec::with_capacity(self.copies.len());
        let mut dirs = BTreeSet::new();
        let mut buf = vec![0; 128 * 1024];
        for copy in &self.copies {
            let mut file = File::open(&copy.path).map_err(failure)?;
            let info = file.metadata().map_err(failure)?;
            stamps.push(stamp(&info));
            if !info.is_file() || !(copy.min_len..=self.capacity).contains(&info.len()) {
                return Err(reject("invalid chunk size"));
            }
            file.sync_all().map_err(failure)?;
            let mut digest = Sha256::new();
            loop {
                let n = file.read(&mut buf).map_err(failure)?;
                if n == 0 {
                    break;
                }
                digest.update(&buf[..n]);
            }
            if format!("{:x}", digest.finalize()) != copy.sha {
                return Err(reject("replica checksum mismatch"));
            }
            for dir in copy.path.ancestors().skip(1) {
                if !dir.starts_with(&copy.root) {
                    return Err(reject("invalid replica root"));
                }
                dirs.insert(dir.to_owned());
                if dir == copy.root {
                    break;
                }
            }
        }
        for dir in dirs.into_iter().rev() {
            File::open(dir)
                .and_then(|d| d.sync_all())
                .map_err(failure)?;
        }
        Ok(stamps)
    }
}

// SQLite rollback cannot roll back a completed rename. Catch replacements
// during the scan even when no metadata transaction survived.
type FileStamp = (u64, u64, u64, i64, i64);
fn stamp(m: &std::fs::Metadata) -> FileStamp {
    (m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec())
}

fn flushed(state: &CoreSanState, id: i64) -> Result<FlushPoint> {
    state
        .disk_writers
        .get(&id)
        .and_then(|p| *p)
        .ok_or_else(|| reject("no current clean UDS flush"))
}

pub(crate) fn source_manifest(state: &CoreSanState, r: Request) -> Result<(Manifest, String)> {
    let mut db = state.db.read();
    let tx = db.transaction().map_err(failure)?;
    let address = identity(&tx, state, &r, true, true)?;
    let point = flushed(state, r.file_id)?;
    let s = snapshot(&tx, state, &r, true)?;
    // Leave the WAL snapshot to see commits made during the manifest walk.
    drop(tx);
    let live: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM uds_sessions_v1 u JOIN file_map f ON f.id=u.file_id
         JOIN file_instances_v1 i ON i.file_id=f.id AND i.instance_id=u.instance_id
         WHERE u.file_id=?1 AND u.session_id=?2 AND u.epoch=f.ownership_epoch
         AND u.active=1 AND u.revoked=0 AND f.content_tag=?3 AND f.write_owner=u.node_id
         AND u.node_id=?4 AND u.instance_id=?5)",
            params![
                r.file_id,
                point.session.to_string(),
                point.tag,
                state.node_id,
                point.instance
            ],
            |r| r.get(0),
        )
        .map_err(failure)?;
    if !live
        || point.tag != s.tag
        || point.epoch != s.epoch
        || point.version != s.version
        || flushed(state, r.file_id)? != point
    {
        return Err(reject("source generation changed"));
    }
    Ok((
        Manifest {
            format: 1,
            request: r,
            version: s.version,
            writer_epoch: point.epoch,
            flush_id: point.token.to_string(),
            size_bytes: s.size,
            chunk_size: s.capacity,
            chunk_count: s.count,
            manifest_sha256: s.digest,
        },
        address,
    ))
}

pub(crate) async fn confirm(
    State(state): State<Arc<CoreSanState>>,
    headers: HeaderMap,
    Json(r): Json<Request>,
) -> Result<Json<Receipt>> {
    authorize(&state, &headers)?;
    let src = state.clone();
    let (manifest, address) = tokio::task::spawn_blocking(move || source_manifest(&src, r))
        .await
        .map_err(failure)??;
    let receipt: Receipt = peer_request(&state, &address, "seal", &manifest).await?;
    if receipt.manifest != manifest || uuid::Uuid::parse_str(&receipt.receipt_id).is_err() {
        return Err(reject("wrong target receipt"));
    }
    let req = manifest.request.clone();
    let current = tokio::task::spawn_blocking(move || source_manifest(&state, req))
        .await
        .map_err(failure)??;
    if current != (manifest, address) {
        return Err(reject("source changed during confirmation"));
    }
    Ok(Json(receipt))
}

async fn peer_request<T: serde::de::DeserializeOwned>(
    state: &CoreSanState,
    address: &str,
    op: &str,
    m: &Manifest,
) -> Result<T> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(failure)?;
    let response = client
        .post(format!(
            "{}/api/replication/v1/{op}",
            address.trim_end_matches('/')
        ))
        .header(PEER_SECRET_HEADER, &state.config.peer.secret)
        .json(m)
        .send()
        .await
        .map_err(failure)?;
    if response.status() != StatusCode::OK {
        return Err(reject("peer did not confirm the requested generation"));
    }
    response.json().await.map_err(failure)
}

/// Called back by the target after scanning, before persisting a new receipt.
pub(crate) async fn validate(
    State(state): State<Arc<CoreSanState>>,
    headers: HeaderMap,
    Json(m): Json<Manifest>,
) -> Result<Json<Manifest>> {
    authorize(&state, &headers)?;
    let request = m.request.clone();
    let (current, _) = tokio::task::spawn_blocking(move || source_manifest(&state, request))
        .await
        .map_err(failure)??;
    if current != m {
        return Err(reject("flush is no longer current"));
    }
    Ok(Json(current))
}

fn stored_receipt(db: &Connection, file: i64) -> Result<Option<String>> {
    db.query_row(
        "SELECT receipt FROM replication_receipts_v1 WHERE file_id=?1",
        [file],
        |row| row.get(0),
    )
    .optional()
    .map_err(failure)
}

pub(crate) struct Scan {
    previous: Option<String>,
    before: Snapshot,
    address: String,
    stamps: Vec<FileStamp>,
}

pub(crate) enum ScanRequest<'a> {
    Seal(&'a Manifest),
    Verify(&'a Receipt),
}

pub(crate) fn scan(state: &CoreSanState, request: ScanRequest<'_>) -> Result<Scan> {
    let (m, expected) = match request {
        ScanRequest::Seal(m) => (m, None),
        ScanRequest::Verify(receipt) => (&receipt.manifest, Some(receipt)),
    };
    let r = &m.request;
    let (before, address, previous) = {
        let mut db = state.db.read();
        let tx = db.transaction().map_err(failure)?;
        let address = identity(&tx, state, r, false, expected.is_none())?;
        let previous = stored_receipt(&tx, r.file_id)?;
        // Reject stale pins before walking the chunk map or syncing any files.
        // A match here never authorizes reuse: finish rechecks after the scan.
        if let Some(pin) = expected {
            let saved = previous
                .as_deref()
                .map(serde_json::from_str::<Receipt>)
                .transpose()
                .map_err(failure)?;
            if saved.as_ref() != Some(pin) {
                return Err(reject("missing or superseded receipt"));
            }
        }
        let s = snapshot(&tx, state, r, false)?;
        if !s.matches(m) {
            return Err(reject("manifest mismatch"));
        }
        (s, address, previous)
    };
    // Never hold the global SQLite writer lock during the disk scan.
    let stamps = before.check_bytes()?;
    Ok(Scan {
        previous,
        before,
        address,
        stamps,
    })
}

pub(crate) fn finish(
    state: &CoreSanState,
    m: Manifest,
    expected: Option<Receipt>,
    scan: Scan,
) -> Result<Json<Receipt>> {
    let Scan {
        previous,
        before,
        address,
        stamps,
    } = scan;
    let r = &m.request;
    let online = expected.is_none();
    let mut db = state.db.write();
    let tx = db.transaction().map_err(failure)?;
    if identity(&tx, state, r, false, online)? != address
        || snapshot(&tx, state, r, false)? != before
    {
        return Err(reject("target changed during verification"));
    }
    for (copy, seen) in before.copies.iter().zip(stamps) {
        if stamp(&std::fs::symlink_metadata(&copy.path).map_err(failure)?) != seen {
            return Err(reject("replica replaced during verification"));
        }
    }
    // A newer barrier can seal identical bytes while this scan waits for
    // source validation. Compare the entire slot, even across source changes.
    let current = stored_receipt(&tx, r.file_id)?;
    let saved = current
        .as_ref()
        .map(|s| serde_json::from_str::<Receipt>(s))
        .transpose()
        .map_err(failure)?;
    if let Some(saved) = saved {
        // Idempotent retries must not invalidate an already pinned receipt.
        if saved.manifest == m
            && saved.target_epoch == before.epoch
            && saved.target_tick == before.tick
            && expected.as_ref().is_none_or(|e| *e == saved)
        {
            return Ok(Json(saved));
        }
    }
    if expected.is_some() || previous != current {
        return Err(reject("missing or superseded receipt"));
    }
    let receipt = Receipt {
        manifest: m,
        receipt_id: uuid::Uuid::new_v4().to_string(),
        target_epoch: before.epoch,
        target_tick: before.tick,
    };
    let req = &receipt.manifest.request;
    tx.execute("INSERT OR REPLACE INTO replication_receipts_v1(file_id,source_node,receipt) VALUES (?1,?2,?3)",
        params![req.file_id,req.source_node,serde_json::to_string(&receipt).map_err(failure)?]).map_err(failure)?;
    tx.commit().map_err(failure)?;
    Ok(Json(receipt))
}

// One non-waiting slot per local file, shared by SEAL and VERIFY.
type ScanSlots = Arc<dashmap::DashMap<i64, ()>>;

struct ScanPermit(ScanSlots, i64);

impl Drop for ScanPermit {
    fn drop(&mut self) {
        self.0.remove(&self.1);
    }
}

async fn admitted<T: Send + 'static>(
    slots: &ScanSlots,
    file: i64,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    match slots.try_entry(file) {
        Some(dashmap::mapref::entry::Entry::Vacant(slot)) => {
            slot.insert(());
        }
        _ => return Err((StatusCode::SERVICE_UNAVAILABLE, "receipt scan busy".into())),
    }
    let permit = ScanPermit(slots.clone(), file);
    // Dropping the HTTP future detaches the blocking task. Its permit must
    // survive cancellation, including time queued in the blocking pool.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(failure)?
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_does_not_release_a_running_scan() {
        let slots = ScanSlots::default();
        let other = slots.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            admitted(&other, 17, move || {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            })
            .await
        });
        started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let busy = admitted(&slots, 17, || -> Result<()> { panic!("duplicate scan") })
            .await
            .unwrap_err();
        assert_eq!(busy.0, StatusCode::SERVICE_UNAVAILABLE);
        admitted(&slots, 18, || Ok(())).await.unwrap();
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while slots.contains_key(&17) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        admitted(&slots, 17, || Ok(())).await.unwrap();
        assert!(slots.is_empty());
    }

    #[tokio::test]
    async fn failed_scan_releases_slot() {
        let slots = ScanSlots::default();
        assert_eq!(
            admitted(&slots, 1, || Err::<(), _>(reject("mismatch")))
                .await
                .unwrap_err(),
            reject("mismatch")
        );
        admitted(&slots, 1, || Ok(())).await.unwrap();
        assert!(slots.is_empty());
    }
}

pub(crate) async fn seal(
    State(state): State<Arc<CoreSanState>>,
    headers: HeaderMap,
    Json(m): Json<Manifest>,
) -> Result<Json<Receipt>> {
    authorize(&state, &headers)?;
    let dst = state.clone();
    let check = m.clone();
    let scanned = admitted(&state.receipt_scans, m.request.file_id, move || {
        scan(&dst, ScanRequest::Seal(&check))
    })
    .await?;
    let current: Manifest = peer_request(&state, &scanned.address, "validate", &m).await?;
    if current != m {
        return Err(reject("source no longer confirms this manifest"));
    }
    tokio::task::spawn_blocking(move || finish(&state, m, None, scanned))
        .await
        .map_err(failure)?
}

pub(crate) async fn verify(
    State(state): State<Arc<CoreSanState>>,
    headers: HeaderMap,
    Json(receipt): Json<Receipt>,
) -> Result<Json<Receipt>> {
    authorize(&state, &headers)?;
    let slots = state.receipt_scans.clone();
    admitted(&slots, receipt.manifest.request.file_id, move || {
        let scanned = scan(&state, ScanRequest::Verify(&receipt))?;
        finish(&state, receipt.manifest.clone(), Some(receipt), scanned)
    })
    .await
}

/// Only the actual UDS connection can establish this local binding. A path
/// lookup or a mount of a similarly named filesystem is insufficient.
/// This read-only endpoint cannot acquire or renew a lease or create a seal.
pub(crate) async fn open_disk(
    State(state): State<Arc<CoreSanState>>,
    headers: HeaderMap,
    axum::extract::Path((volume, file)): axum::extract::Path<(String, i64)>,
) -> Result<Json<serde_json::Value>> {
    authorize(&state, &headers)?;
    let point = flushed(&state, file)?;
    let pid = point
        .client_pid
        .filter(|p| *p > 0)
        .ok_or_else(|| reject("missing UDS peer credentials"))?;
    let db = state.db.read();
    let (path, instance, tag, version, epoch): (String, [u8; 16], [u8; 16], i64, i64) = db
        .query_row(
            "SELECT f.rel_path,i.instance_id,f.content_tag,f.version,f.ownership_epoch
         FROM file_map f JOIN volumes v ON v.id=f.volume_id
         JOIN file_instances_v1 i ON i.file_id=f.id
         JOIN uds_sessions_v1 u ON u.file_id=f.id AND u.instance_id=i.instance_id
         WHERE f.id=?1 AND f.volume_id=?2 AND f.write_owner=?3 AND v.status='online'
         AND u.node_id=?3 AND u.session_id=?4 AND u.epoch=f.ownership_epoch AND u.active=1 AND u.revoked=0
         AND EXISTS(SELECT 1 FROM node_settings WHERE key='node_id' AND value=?3)",
            params![file, volume, state.node_id, point.session.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(failure)?
        .ok_or_else(|| reject("no matching live disk"))?;
    if chunk::deterministic_file_id(&volume, &path) != file
        || point.instance != instance
        || (point.tag, point.version, point.epoch) != (tag, version, epoch)
        || flushed(&state, file)? != point
    {
        return Err(reject("opened disk changed"));
    }
    Ok(Json(serde_json::json!({
        "format":1, "transport":"coresan-uds","node_id":state.node_id,
        "volume_id":volume,"file_id":file.to_string(),"rel_path":path,
        "local_instance_id":uuid::Uuid::from_bytes(instance).to_string(),
        "session_id":point.session.to_string(),"client_pid":pid,
        "version":version,"writer_epoch":epoch,"flush_id":point.token.to_string()
    })))
}
