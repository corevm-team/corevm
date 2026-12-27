//! A repair may restore bytes, never establish their identity.
use crate::state::{CoreSanState, QuorumStatus};
use crate::storage::chunk;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Generation {
    pub id: i64,
    pub file: i64,
    pub idx: u32,
    pub volume: String,
    pub version: i64,
    epoch: i64,
    tick: i64,
    tag: [u8; 16],
    pub sha: String,
    pub dedup: Option<String>,
    size: u64,
    capacity: u64,
}

// Snapshot the persistent membership, never keep a database guard over HTTP.
// Reusing the same address (or deleting and rejoining with the same ID)
// must not make an earlier response current again.
#[derive(PartialEq)]
pub(crate) struct Member {
    node: String,
    pub address: String,
    token: [u8; 16],
}

impl Member {
    pub fn load(db: &Connection, local: &str, node: &str) -> Result<Self, String> {
        if node.is_empty() || node == local {
            return Err("invalid peer identity".into());
        }
        db.query_row(
            "SELECT p.address,b.token FROM peers p JOIN peer_bindings_v1 b USING(node_id)
             WHERE p.node_id=?1 AND p.status='online' AND p.address<>''
             AND NOT EXISTS(SELECT 1 FROM peers other
                 WHERE other.node_id<>p.node_id AND other.address=p.address)",
            [node],
            |r| {
                Ok(Self {
                    node: node.into(),
                    address: r.get(0)?,
                    token: r.get(1)?,
                })
            },
        )
        .map_err(|e| format!("peer {node} unavailable or ambiguous: {e}"))
    }

    pub fn check(&self, db: &Connection, local: &str) -> Result<(), String> {
        if Self::load(db, local, &self.node)? != *self {
            return Err("peer membership changed during transfer".into());
        }
        Ok(())
    }
}

pub(crate) struct PeerCopy {
    member: Member,
    bytes: Vec<u8>,
}

impl PeerCopy {
    pub fn install(
        &self,
        state: &CoreSanState,
        g: &Generation,
        backend: &str,
        startup: bool,
    ) -> Result<(), String> {
        let db = state.db.write();
        self.member.check(&db, &state.node_id)?;
        g.publish(&db, state, backend, &self.bytes, None, startup)
    }
}

impl Generation {
    pub fn load(db: &Connection, id: i64) -> Result<Self, String> {
        db.query_row("SELECT fc.file_id,fc.chunk_index,f.volume_id,f.version,f.ownership_epoch,
            f.ownership_tick,fc.sha256,fc.dedup_sha256,fc.size_bytes,v.chunk_size_bytes,f.content_tag
            FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id JOIN volumes v ON v.id=f.volume_id
            WHERE fc.id=?1",[id],|r|Ok(Self{
                id,file:r.get(0)?,idx:r.get(1)?,volume:r.get(2)?,version:r.get(3)?,
                epoch:r.get(4)?,tick:r.get(5)?,sha:r.get(6)?,dedup:r.get(7)?,size:r.get(8)?,capacity:r.get(9)?,tag:r.get(10)?,
            })).map_err(|e|e.to_string())
    }

    pub fn current(&self, db: &Connection) -> Result<(), String> {
        if self != &Self::load(db, self.id)? {
            return Err("chunk generation changed".into());
        }
        Ok(())
    }

    pub fn path(&self, root: &str) -> Result<PathBuf, String> {
        if self.sha.len() != 64
            || !self.sha.bytes().all(|b| b.is_ascii_hexdigit())
            || self.version < 0
        {
            return Err("missing or invalid authoritative checksum or version".into());
        }
        match &self.dedup {
            Some(sha) if sha == &self.sha => Ok(chunk::dedup_chunk_path(root, &self.volume, sha)),
            Some(_) => Err("dedup identity mismatch".into()),
            None => Ok(chunk::chunk_path(root, &self.volume, self.file, self.idx)),
        }
    }

    pub fn matches(&self, len: usize, hash: &str) -> bool {
        len > 0 && (self.size..=self.capacity).contains(&(len as u64)) && self.sha == hash
    }
    pub fn verify(&self, bytes: &[u8]) -> Result<(), String> {
        if !self.matches(bytes.len(), &format!("{:x}", Sha256::digest(bytes))) {
            return Err(format!(
                "invalid data for chunk {} v{}",
                self.id, self.version
            ));
        }
        Ok(())
    }

    pub async fn fetch(
        &self,
        client: &crate::peer::client::PeerClient,
        state: &CoreSanState,
        node: &str,
    ) -> Result<PeerCopy, String> {
        self.path("")?;
        let member = Member::load(&state.db.read(), &state.node_id, node)?;
        let bytes = client
            .pull_chunk(
                &member.address,
                node,
                &self.volume,
                self.file,
                self.idx,
                self.version,
                self.capacity as usize,
            )
            .await?;
        Ok(PeerCopy { member, bytes })
    }

    pub fn install(&self, state: &CoreSanState, backend: &str, data: &[u8]) -> Result<(), String> {
        let db = state.db.write();
        self.publish(&db, state, backend, data, None, false)
    }

    // Only startup may restore already quarantined local bytes during sanitize.
    pub(super) fn publish(
        &self,
        db: &Connection,
        state: &CoreSanState,
        backend: &str,
        data: &[u8],
        evacuate: Option<&str>,
        startup: bool,
    ) -> Result<(), String> {
        self.current(db)?;
        self.verify(data)?;
        let root: String = db
            .query_row(
                "SELECT path FROM backends WHERE node_id=?1 AND id=?2 AND status='online'",
                params![state.node_id, backend],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let dst = self.path(&root)?;
        let quorum = state
            .quorum_status
            .read()
            .map_err(|_| "quorum unavailable")?;
        if *quorum == QuorumStatus::Fenced || (*quorum == QuorumStatus::Sanitizing && !startup) {
            return Err("repair fenced".into());
        }
        // The rename and SQLite commit cannot be atomic together. Record the
        // exact generation first. Never replay removal of the healthy source.
        if evacuate.is_none() {
            let recorded = db.execute(
                "INSERT OR REPLACE INTO repair_intents_v1
                (chunk_id,backend_id,node_id,file_id,content_tag,version,sha256,root)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    self.id,
                    backend,
                    state.node_id,
                    self.file,
                    self.tag,
                    self.version,
                    self.sha,
                    root
                ],
            )
            .map_err(|e| e.to_string())?;
            if recorded != 1 {
                return Err("repair intent unconfirmed".into());
            }
        }
        std::fs::create_dir_all(dst.parent().unwrap()).map_err(|e| e.to_string())?;
        if !sync_existing(&dst, data).map_err(|e| e.to_string())? {
            chunk::atomic_write(&dst, data).map_err(|e| e.to_string())?;
        }
        self.verify(&std::fs::read(&dst).map_err(|e| e.to_string())?)?;
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        crate::services::chunk::ChunkService::set_replica_synced(
            &tx,
            self.id,
            backend,
            &state.node_id,
        )
        .map_err(|e| e.to_string())?;
        // An older synced row can mask an ignored INSERT in the final lookup.
        if tx.changes() != 1 {
            return Err("replica update unconfirmed".into());
        }
        if let Some(old) = evacuate {
            let removed=tx.execute("DELETE FROM chunk_replicas WHERE chunk_id=?1 AND node_id=?2 AND backend_id=?3 AND state='synced'",
                params![self.id,state.node_id,old]).map_err(|e|e.to_string())?;
            if removed != 1 {
                return Err("evacuation source changed".into());
            }
        }
        if self.dedup.is_some() {
            for id in std::iter::once(backend).chain(evacuate) {
                recount(&tx, &self.volume, &self.sha, id, &state.node_id, data.len())?;
            }
        }
        let cleared = tx.execute(
            "DELETE FROM repair_intents_v1 WHERE chunk_id=?1 AND backend_id=?2 AND node_id=?3",
            params![self.id, backend, state.node_id],
        )
        .map_err(|e| e.to_string())?;
        if evacuate.is_none() && cleared != 1 {
            return Err("repair intent removal unconfirmed".into());
        }
        // Both normal repairs and evacuations must still refer to the verified path.
        let confirmed: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM chunk_replicas r JOIN backends b
                 ON b.id=r.backend_id AND b.node_id=r.node_id
                 WHERE r.chunk_id=?1 AND r.node_id=?2 AND r.backend_id=?3
                   AND r.state='synced' AND b.status='online' AND b.path=?4)",
                params![self.id, state.node_id, backend, root],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !confirmed {
            return Err("repair target unconfirmed".into());
        }
        self.current(&tx)?;
        tx.commit().map_err(|e| e.to_string())
    }
}

pub(super) fn recount(
    db: &Connection,
    volume: &str,
    sha: &str,
    backend: &str,
    node: &str,
    size: usize,
) -> Result<(), String> {
    let changed = db.execute("INSERT INTO dedup_store(sha256,volume_id,backend_id,size_bytes,ref_count)
        SELECT ?1,?2,?3,?4,COUNT(*) FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id
        JOIN chunk_replicas cr ON cr.chunk_id=fc.id
        WHERE fc.dedup_sha256=?1 AND f.volume_id=?2 AND cr.backend_id=?3 AND cr.node_id=?5
        ON CONFLICT(sha256,volume_id,backend_id) DO UPDATE SET ref_count=excluded.ref_count,size_bytes=excluded.size_bytes",
        params![sha,volume,backend,size,node]).map_err(|e|e.to_string())?;
    if changed != 1 {
        return Err("dedup reference count unconfirmed".into());
    }
    Ok(())
}

// A previous attempt may already have renamed the correct bytes. Re-sync the
// existing inode and its directory instead of allocating another full copy.
fn sync_existing(path: &std::path::Path, data: &[u8]) -> std::io::Result<bool> {
    use std::{
        fs::File,
        io::{ErrorKind, Read},
    };
    let info = match std::fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !info.is_file() {
        return Err(std::io::Error::other("invalid repair target"));
    }
    if info.len() != data.len() as u64 {
        return Ok(false);
    }
    let mut file = File::open(path)?;
    let mut buf = vec![0; 64 * 1024];
    for part in data.chunks(buf.len()) {
        file.read_exact(&mut buf[..part.len()])?;
        if &buf[..part.len()] != part {
            return Ok(false);
        }
    }
    file.sync_all()?;
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(true)
}

// Called during startup, before any sessions or background workers exist.
// Verify the destination first, then try healthy local mirrors and peers.
// Never infer completion from an intent alone.
pub(super) async fn resume_repairs(state: &CoreSanState) -> Result<(u64, u64), String> {
    let (pending, deferred, offline) = {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT i.chunk_id,i.backend_id,i.root,b.status='online',b.status='offline' FROM repair_intents_v1 i
             JOIN file_chunks c ON c.id=i.chunk_id AND c.file_id=i.file_id AND c.sha256=i.sha256
             JOIN file_map f ON f.id=i.file_id AND f.content_tag=i.content_tag AND f.version=i.version
             JOIN backends b ON b.id=i.backend_id AND b.path=i.root AND b.node_id=i.node_id
             WHERE i.node_id=?1",
        ).map_err(|e| e.to_string())?;
        let mut rows = stmt.query([&state.node_id]).map_err(|e| e.to_string())?;
        let mut pending = Vec::new();
        let mut deferred = 0u64;
        let mut offline = 0u64;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            // Keep unavailable targets in the count only, never attempt their I/O.
            if !row.get::<_, bool>(3).map_err(|e| e.to_string())? {
                offline += row.get::<_, u64>(4).map_err(|e| e.to_string())?;
                deferred += 1;
                continue;
            }
            pending.push((
                row.get::<_, i64>(0).map_err(|e| e.to_string())?,
                row.get::<_, String>(1).map_err(|e| e.to_string())?,
                row.get::<_, String>(2).map_err(|e| e.to_string())?,
            ));
        }
        (pending, deferred, offline)
    };
    let mut completed = 0;
    let total = pending.len() as u64 + deferred;
    let client = crate::peer::client::PeerClient::new(&state.config.peer.secret);
    for (id, backend, root) in pending {
        let result = resume_one(state, &client, id, &backend, root, true).await;
        match result {
            Ok(()) => completed += 1,
            Err(e) => tracing::warn!("Repair {id} on {backend} still pending: {e}"),
        }
    }
    let remaining = total - completed;
    if remaining == 0 {
        tracing::info!("Startup repair replay finished, pending=0 repaired={completed}");
    } else {
        tracing::warn!(
            "Startup repair replay pending={remaining} offline={offline} other_unavailable={} failed={} repaired={completed}",
            deferred - offline,
            remaining - deferred,
        );
    }
    Ok((completed, remaining))
}

async fn resume_one(
    state: &CoreSanState,
    client: &crate::peer::client::PeerClient,
    id: i64,
    backend: &str,
    root: String,
    startup: bool,
) -> Result<(), String> {
    use crate::services::chunk::ChunkService;
    let g = Generation::load(&state.db.read(), id)?;
    // Filesystem and peer reads yield after the selection snapshot. Recheck
    // the exact pending target under the same writer lock as publication.
    let publish = |bytes: &[u8], peer: Option<&Member>| -> Result<(), String> {
        let db = state.db.write();
        if let Some(member) = peer {
            member.check(&db, &state.node_id)?;
        }
        db.query_row(
            "SELECT 1 FROM repair_intents_v1 i JOIN backends b
             ON b.id=i.backend_id AND b.node_id=i.node_id AND b.path=i.root
             WHERE i.chunk_id=?1 AND i.backend_id=?2 AND i.node_id=?3 AND i.root=?4
               AND i.file_id=?5 AND i.content_tag=?6 AND i.version=?7 AND i.sha256=?8
               AND b.status='online'",
            params![id, backend, state.node_id, root, g.file, g.tag, g.version, g.sha],
            |_| Ok(()),
        )
        .map_err(|e| format!("pending repair target unavailable: {e}"))?;
        g.publish(&db, state, backend, bytes, None, startup)
    };
    let mut roots = vec![root.clone()];
    for (bid, path) in
        ChunkService::get_local_replicas(&state.db.read(), g.file, g.idx, &state.node_id)
    {
        if bid != backend {
            roots.push(path);
        }
    }
    for path in roots {
        let src = g.path(&path)?;
        if !tokio::fs::symlink_metadata(&src)
            .await
            .is_ok_and(|m| m.is_file() && m.len() <= g.capacity)
        {
            continue;
        }
        let Ok(data) = tokio::fs::read(src).await else {
            continue;
        };
        if g.verify(&data).is_ok() {
            return publish(&data, None);
        }
    }
    let peers = ChunkService::nodes_with_chunk(&state.db.read(), id);
    for node in peers {
        let Ok(data) = g.fetch(client, state, &node).await else {
            continue;
        };
        if publish(&data.bytes, Some(&data.member)).is_ok() {
            return Ok(());
        }
    }
    Err("no verified repair source".into())
}

// Keep one cursor per existing repair worker. The composite key remains stable
// when publish replaces an intent before an I/O failure.
#[derive(Default)]
pub(super) struct RepairCursor(Option<(i64, String)>);

impl RepairCursor {
    const LIMIT: usize = 2;

    fn page(&self, state: &CoreSanState) -> rusqlite::Result<Vec<(i64, String, String)>> {
        let db = state.db.read();
        let mut stmt = db.prepare(
            "SELECT i.chunk_id,i.backend_id,i.root FROM repair_intents_v1 i
             JOIN file_chunks c ON c.id=i.chunk_id AND c.file_id=i.file_id AND c.sha256=i.sha256
             JOIN file_map f ON f.id=i.file_id AND f.content_tag=i.content_tag AND f.version=i.version
             JOIN backends b ON b.id=i.backend_id AND b.path=i.root AND b.node_id=i.node_id
             WHERE i.node_id=?1 AND b.status='online'
               AND (i.chunk_id,i.backend_id) > (?2,?3)
             ORDER BY i.chunk_id,i.backend_id LIMIT ?4",
        )?;
        let (chunk, backend) = self
            .0
            .as_ref()
            .map_or((i64::MIN, ""), |(id, b)| (*id, b.as_str()));
        let rows = stmt.query_map(params![state.node_id, chunk, backend, Self::LIMIT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        rows.collect()
    }

    pub(super) async fn retry(
        &mut self,
        state: &CoreSanState,
        client: &crate::peer::client::PeerClient,
    ) -> rusqlite::Result<()> {
        let allowed = || {
            state.quorum_status.read().is_ok_and(|q| {
                matches!(
                    *q,
                    QuorumStatus::Active | QuorumStatus::Degraded | QuorumStatus::Solo
                )
            })
        };
        if !allowed() {
            return Ok(());
        }
        let mut page = self.page(state)?;
        if page.is_empty() && self.0.take().is_some() {
            page = self.page(state)?;
        }
        let last = page.len() < Self::LIMIT;
        for (id, backend, root) in page {
            if !allowed() {
                return Ok(());
            }
            // Advance even when this particular target remains unavailable.
            self.0 = Some((id, backend.clone()));
            if let Err(e) = resume_one(state, client, id, &backend, root, false).await {
                tracing::warn!("Repair {id} on {backend} still pending: {e}");
            }
        }
        if last {
            self.0 = None;
        }
        Ok(())
    }
}
