//! Checksum verification shared by startup and the periodic scrub.
use super::verified::Generation;
use crate::peer::client::PeerClient;
use crate::state::CoreSanState;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::time::{interval, Duration};

pub fn spawn(state: Arc<CoreSanState>) {
    if !state.config.integrity.enabled {
        return;
    }
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(
            state.config.integrity.interval_secs.max(1),
        ));
        loop {
            tick.tick().await;
            if let Err(e) = scan(&state, false).await {
                tracing::error!("Integrity scan: {e}");
            }
        }
    });
}

#[derive(PartialEq)]
pub(crate) struct Sample {
    pub(crate) generation: Generation,
    backend: String,
    root: String,
    synced_at: Option<String>,
}

impl Sample {
    pub(crate) fn load(
        db: &Connection,
        node: &str,
        id: i64,
        backend: &str,
    ) -> Result<Self, String> {
        let generation = Generation::load(db, id)?;
        db.query_row("SELECT b.path,cr.synced_at FROM chunk_replicas cr JOIN backends b ON b.id=cr.backend_id
            WHERE cr.chunk_id=?1 AND cr.backend_id=?2 AND cr.node_id=?3 AND b.node_id=?3
            AND cr.state='synced' AND b.status<>'offline'",params![id,backend,node],|r|Ok(Self{
                generation,backend:backend.into(),root:r.get(0)?,synced_at:r.get(1)?,
            })).map_err(|e|e.to_string())
    }

    pub(crate) async fn read(&self) -> (Option<Vec<u8>>, String) {
        let g = &self.generation;
        let Ok(path) = g.path(&self.root) else {
            return (None, "UNVERIFIABLE".into());
        };
        let Ok(bytes) = tokio::fs::read(path).await else {
            return (None, "MISSING".into());
        };
        let actual = format!("{:x}", Sha256::digest(&bytes));
        (g.matches(bytes.len(), &actual).then_some(bytes), actual)
    }

    /// The file may have been replaced, repaired or deduplicated during read.
    pub(crate) fn record(
        &self,
        state: &CoreSanState,
        actual: &str,
        passed: bool,
    ) -> Result<bool, String> {
        let db = state.db.write();
        let g = &self.generation;
        if Self::load(&db, &state.node_id, g.id, &self.backend).as_ref() != Ok(self) {
            return Ok(false);
        }
        if !passed {
            db.execute("UPDATE chunk_replicas SET state='error' WHERE chunk_id=?1 AND backend_id=?2 AND node_id=?3",
                params![g.id,self.backend,state.node_id]).map_err(|e|e.to_string())?;
        }
        log_err!(
            db.execute(
                "INSERT INTO integrity_log(file_id,backend_id,expected_sha256,actual_sha256,passed)
            VALUES(?1,?2,?3,?4,?5)",
                params![g.file, self.backend, g.sha, actual, passed]
            ),
            "integrity log"
        );
        Ok(true)
    }
}

pub(super) async fn scan(state: &CoreSanState, startup: bool) -> Result<(u64, u64, u64), String> {
    let keys = {
        let db = state.db.read();
        let mut stmt=db.prepare("SELECT chunk_id,backend_id FROM chunk_replicas WHERE node_id=?1 AND state='synced'")
            .map_err(|e|e.to_string())?;
        let rows = stmt
            .query_map([&state.node_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let (mut passed, mut failed, mut repaired) = (0, 0, 0);
    let client = PeerClient::new(&state.config.peer.secret);
    for (id, backend) in keys {
        let Ok(sample) = Sample::load(&state.db.read(), &state.node_id, id, &backend) else {
            continue;
        };
        let g = &sample.generation;
        let (data, actual) = sample.read().await;
        let valid = data.is_some();
        drop(data);
        if !sample.record(state, &actual, valid)? {
            continue;
        }
        if valid {
            passed += 1;
            continue;
        }
        failed += 1;
        tracing::warn!("Integrity failure for chunk {id} on {backend}");
        if !startup {
            continue;
        }
        let peers: Vec<_> = state
            .peers
            .iter()
            .filter(|p| p.status == crate::state::PeerStatus::Online)
            .map(|p| p.address.clone())
            .collect();
        for address in peers {
            let Ok(data) = g.fetch(&client, &address).await else {
                continue;
            };
            let db = state.db.write();
            if g.publish(&db, state, &backend, &data, None, true).is_ok() {
                repaired += 1;
                failed -= 1;
                break;
            }
        }
    }
    tracing::info!("Integrity check: {passed} passed, {failed} failed, {repaired} repaired");
    Ok((passed, failed, repaired))
}
