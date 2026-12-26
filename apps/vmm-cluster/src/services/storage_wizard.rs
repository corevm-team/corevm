//! Register a CoreSAN volume already provisioned through /api/san/volumes.
//! The wizard and direct API use the same read-only probes and atomic registration.
//! No filesystem mounts, disk claims or host package changes are needed here.

use crate::node_client::NodeClient;
use crate::services::{audit::AuditService, datastore::DatastoreService, event::EventService};
use crate::state::ClusterState;
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::collections::HashSet;
use vmm_core::cluster::{CoreSanNodeStatus, CoreSanVolumeStatus};

#[derive(Deserialize)]
pub struct Registration {
    pub name: String,
    pub cluster_id: String,
    pub store_type: String,
    pub mount_source: String,
    pub mount_path: String,
    #[serde(default)]
    pub mount_opts: String,
    pub host_ids: Option<Vec<String>>,
}

#[derive(PartialEq)]
struct Member {
    host: String,
    address: String,
    token: String,
    node: String,
}

pub fn require_coresan(kind: &str) -> Result<(), String> {
    if kind != "coresan" {
        return Err(
            "Cluster datastores require CoreSAN. Select an existing CoreSAN volume.".into(),
        );
    }
    Ok(())
}

pub fn volume_id(id: &str) -> Result<(), String> {
    let uuid = uuid::Uuid::parse_str(id).map_err(|_| "Invalid CoreSAN volume UUID")?;
    if uuid.is_nil() || uuid.to_string() != id {
        return Err("Expected a canonical CoreSAN volume UUID".into());
    }
    Ok(())
}

pub fn identity(source: &str, path: &str) -> Result<(), String> {
    volume_id(source.strip_prefix("coresan://").ok_or("Expected coresan://<volume UUID>")?)?;
    let name = path
        .strip_prefix("/vmm/san/")
        .ok_or("Expected /vmm/san/<volume name>")?;
    if matches!(name, "" | "." | "..")
        || name.trim() != name
        || name.contains('/')
        || name.chars().any(char::is_control)
    {
        return Err("Expected exactly one CoreSAN volume name".into());
    }
    Ok(())
}

pub fn volume<'a>(
    san: &'a CoreSanNodeStatus,
    node: &str,
    source: &str,
    path: &str,
) -> Option<&'a CoreSanVolumeStatus> {
    if !san.running || node.is_empty() || san.node_id != node {
        return None;
    }
    let id = source.strip_prefix("coresan://")?;
    let name = path.strip_prefix("/vmm/san/")?;
    let mut candidates = san
        .volumes
        .iter()
        .filter(|v| v.volume_id == id || v.volume_name == name);
    let v = candidates.next()?;
    (candidates.next().is_none()
        && v.volume_id == id
        && v.volume_name == name
        && v.status == "online"
        && v.free_bytes <= v.total_bytes
        && v.total_bytes <= i64::MAX as u64)
        .then_some(v)
}

impl Registration {
    fn members(&self, db: &Connection) -> Result<Vec<Member>, String> {
        require_coresan(&self.store_type)?;
        identity(&self.mount_source, &self.mount_path)?;
        if self.name.trim().is_empty() || self.cluster_id.is_empty() || !self.mount_opts.is_empty()
        {
            return Err(
                "Supply a datastore name and cluster. CoreSAN takes no mount options.".into(),
            );
        }
        let mut stmt = db
            .prepare(
                "SELECT id,address,agent_token,san_node_id,status FROM hosts
             WHERE cluster_id=?1 AND san_enabled=1 ORDER BY id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([&self.cluster_id], |r| {
                Ok((
                    Member {
                        host: r.get(0)?,
                        address: r.get(1)?,
                        token: r.get(2)?,
                        node: r.get(3)?,
                    },
                    r.get::<_, String>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut nodes = HashSet::new();
        let mut members = vec![];
        for row in rows {
            let (m, status) = row.map_err(|e| e.to_string())?;
            if self
                .host_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(&m.host))
            {
                continue;
            }
            if status != "online" || m.node.is_empty() || !nodes.insert(m.node.clone()) {
                return Err("Every selected host needs a distinct, online CoreSAN node".into());
            }
            members.push(m);
        }
        if members.is_empty()
            || self
                .host_ids
                .as_ref()
                .is_some_and(|ids| ids.len() != members.len())
        {
            return Err("Select distinct CoreSAN hosts registered in this cluster".into());
        }
        Ok(members)
    }

    pub async fn register(&self, state: &ClusterState, user: i64) -> Result<String, String> {
        let members = {
            let db = state.db.lock().map_err(|_| "Inventory unavailable")?;
            self.members(&db)?
        };
        let observed = futures::future::try_join_all(members.iter().map(|m| async move {
            let client = NodeClient::for_migration(&m.address, &m.token)?;
            let status = client
                .get_status()
                .await
                .map_err(|_| format!("Host {} did not respond", m.host))?;
            if status.node_id != m.host {
                return Err("Host identity changed".to_string());
            }
            let v = status
                .san
                .as_ref()
                .and_then(|san| volume(san, &m.node, &self.mount_source, &self.mount_path))
                .ok_or_else(|| {
                    format!(
                        "Host {} cannot confirm this online CoreSAN volume and name",
                        m.host
                    )
                })?;
            Ok((v.total_bytes as i64, v.free_bytes as i64))
        }))
        .await?;
        let mut db = state.db.lock().map_err(|_| "Inventory unavailable")?;
        let tx = db.transaction().map_err(|e| e.to_string())?;
        if self.members(&tx)? != members {
            return Err(
                "Host registration changed during CoreSAN validation. Refresh and retry.".into(),
            );
        }
        let id = DatastoreService::create(
            &tx,
            &self.name,
            &self.store_type,
            &self.mount_source,
            &self.mount_opts,
            &self.mount_path,
            &self.cluster_id,
        )?;
        for (m, (total, free)) in members.iter().zip(observed) {
            tx.execute("INSERT INTO datastore_hosts
                (datastore_id,host_id,san_node_id,mounted,mount_status,total_bytes,free_bytes,last_check)
                VALUES (?1,?2,?3,1,'mounted',?4,?5,datetime('now'))",
                params![id,m.host,m.node,total,free]).map_err(|e|e.to_string())?;
        }
        DatastoreService::recalculate_capacity(&tx, &id).map_err(|e| e.to_string())?;
        AuditService::log(
            &tx,
            user,
            "datastore.create",
            "datastore",
            &id,
            Some(&self.name),
        );
        EventService::log(
            &tx,
            "info",
            "datastore",
            &format!("CoreSAN datastore '{}' registered", self.name),
            Some("datastore"),
            Some(&id),
            None,
        );
        tx.commit().map_err(|e| e.to_string())?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests;
