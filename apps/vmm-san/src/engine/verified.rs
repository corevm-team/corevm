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
        address: &str,
    ) -> Result<Vec<u8>, String> {
        self.path("")?;
        client
            .pull_chunk(
                address,
                &self.volume,
                self.file,
                self.idx,
                self.version,
                self.capacity as usize,
            )
            .await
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
        std::fs::create_dir_all(dst.parent().unwrap()).map_err(|e| e.to_string())?;
        chunk::atomic_write(&dst, data).map_err(|e| e.to_string())?;
        self.verify(&std::fs::read(&dst).map_err(|e| e.to_string())?)?;
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        crate::services::chunk::ChunkService::set_replica_synced(
            &tx,
            self.id,
            backend,
            &state.node_id,
        )
        .map_err(|e| e.to_string())?;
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
    db.execute("INSERT INTO dedup_store(sha256,volume_id,backend_id,size_bytes,ref_count)
        SELECT ?1,?2,?3,?4,COUNT(*) FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id
        JOIN chunk_replicas cr ON cr.chunk_id=fc.id
        WHERE fc.dedup_sha256=?1 AND f.volume_id=?2 AND cr.backend_id=?3 AND cr.node_id=?5
        ON CONFLICT(sha256,volume_id,backend_id) DO UPDATE SET ref_count=excluded.ref_count,size_bytes=excluded.size_bytes",
        params![sha,volume,backend,size,node]).map_err(|e|e.to_string())?;
    Ok(())
}
