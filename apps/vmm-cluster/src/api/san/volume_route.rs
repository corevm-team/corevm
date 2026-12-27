//! Keep volume operations inside one inventory domain, including during registration changes.
use super::{san_err, AppError, ClusterState, SanClient, StatusCode};
use crate::services::storage_wizard;
use rusqlite::Connection;
use serde::Deserialize;
use vmm_core::cluster::CoreSanNodeStatus;

#[derive(Default, Deserialize)]
pub struct VolumeQuery {
    pub cluster_id: Option<String>,
    /// A named selection comes from the registered datastore picker.
    pub volume_name: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Endpoint {
    pub host_id: String,
    pub hostname: String,
    pub san_address: String,
    pub(super) node: String,
    cluster: String,
    registration: Option<String>,
}

fn db_error(e: rusqlite::Error) -> AppError {
    AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn stale() -> AppError {
    AppError(
        StatusCode::CONFLICT,
        "CoreSAN volume or host registration changed. Refresh the cluster inventory.".into(),
    )
}

fn select_cluster() -> AppError {
    AppError(StatusCode::BAD_REQUEST, "Select a CoreSAN cluster.".into())
}

impl VolumeQuery {
    pub(super) fn registered_name(&self) -> Result<&str, AppError> {
        self.volume_name
            .as_deref()
            .filter(|_| self.cluster_id.is_some())
            .ok_or_else(|| {
                AppError(
                    StatusCode::BAD_REQUEST,
                    "Select a registered CoreSAN volume and cluster.".into(),
                )
            })
    }

    fn cluster(&self, db: &Connection) -> Result<String, AppError> {
        match &self.cluster_id {
            Some(id) if !id.trim().is_empty() => Ok(id.clone()),
            Some(_) => Err(select_cluster()),
            None if self.volume_name.is_some() => Err(select_cluster()),
            // Single-cluster administration may also access unregistered volumes.
            // Count offline clusters too: outages must never redirect an operation.
            None => db
                .query_row(
                    "SELECT CASE WHEN COUNT(*)=1 THEN MIN(id) END FROM clusters",
                    [],
                    |r| r.get::<_, Option<String>>(0),
                )
                .map_err(db_error)?
                .ok_or_else(select_cluster),
        }
    }

    fn registration(
        &self,
        db: &Connection,
        cluster: &str,
        id: Option<&str>,
    ) -> Result<Option<String>, AppError> {
        if let Some(id) = id {
            storage_wizard::volume_id(id).map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
        }
        let Some(name) = &self.volume_name else {
            return Ok(None);
        };
        let source = format!("coresan://{}", id.ok_or_else(stale)?);
        let path = format!("/vmm/san/{name}");
        storage_wizard::identity(&source, &path)
            .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
        // A name collision is ambiguous even if one of the UUIDs still matches.
        let registration: Option<String> = db
            .query_row(
                "SELECT CASE WHEN COUNT(*)=1 THEN MAX(CASE WHEN store_type='coresan'
                AND status='online' AND mount_source=?2 AND mount_path=?3 AND mount_opts=''
                THEN id END) END
             FROM datastores WHERE cluster_id=?1 AND (mount_source=?2 OR mount_path=?3)",
                [cluster, &source, &path],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        registration.map(Some).ok_or_else(stale)
    }

    pub(super) fn hosts(
        &self,
        state: &ClusterState,
        id: Option<&str>,
    ) -> Result<Vec<Endpoint>, AppError> {
        let db = state.db.lock().map_err(|_| {
            AppError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Inventory unavailable".into(),
            )
        })?;
        self.select_hosts(&db, id)
    }

    /// The unregistered administration view can omit unavailable nodes.
    /// Check the full enabled roster after HTTP, under the same inventory lock.
    pub(super) fn backend_coverage(
        &self,
        state: &ClusterState,
        id: &str,
        queried: &[Endpoint],
    ) -> Result<bool, AppError> {
        let db = state.db.lock().map_err(|_| stale())?;
        let current = self.select_hosts(&db, Some(id))?;
        if current != queried {
            return Err(stale());
        }
        let enabled: usize = db
            .query_row(
                "SELECT COUNT(*) FROM hosts WHERE cluster_id=?1 AND san_enabled=1",
                [&current.first().ok_or_else(stale)?.cluster],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        let mut nodes = std::collections::HashSet::new();
        Ok(current.len() == enabled && current.iter().all(|h| nodes.insert(&h.node)))
    }

    fn select_hosts(&self, db: &Connection, id: Option<&str>) -> Result<Vec<Endpoint>, AppError> {
        let cluster = self.cluster(db)?;
        let registration = self.registration(db, &cluster, id)?;
        let mut stmt = db.prepare(
            "SELECT h.id,h.hostname,h.san_address,h.san_node_id FROM hosts h
             LEFT JOIN datastore_hosts m ON m.host_id=h.id AND m.datastore_id=?2
             WHERE h.cluster_id=?1 AND h.san_enabled=1 AND h.status='online'
             AND h.san_address!='' AND h.san_node_id!=''
             AND (?2 IS NULL OR (m.mounted=1 AND m.mount_status='mounted' AND m.san_node_id=h.san_node_id))
             ORDER BY h.id"
        ).map_err(db_error)?;
        let hosts = stmt
            .query_map(rusqlite::params![cluster, registration], |r| {
                Ok(Endpoint {
                    host_id: r.get(0)?,
                    hostname: r.get(1)?,
                    san_address: r.get(2)?,
                    node: r.get(3)?,
                    cluster: cluster.clone(),
                    registration: registration.clone(),
                })
            })
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        if let Some(store) = &registration {
            let (mounted, enabled): (usize, usize) = db
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM datastore_hosts WHERE datastore_id=?1),
                            (SELECT COUNT(*) FROM hosts WHERE cluster_id=?2 AND san_enabled=1)",
                    [store, &cluster],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_error)?;
            let mut nodes = std::collections::HashSet::new();
            if hosts.len() != mounted
                || mounted != enabled
                || !hosts.iter().all(|h| nodes.insert(&h.node))
            {
                return Err(stale());
            }
        }
        if hosts.is_empty() {
            return Err(AppError(
                StatusCode::SERVICE_UNAVAILABLE,
                "No online CoreSAN host in this cluster.".into(),
            ));
        }
        Ok(hosts)
    }

    pub(super) async fn client(
        &self,
        state: &ClusterState,
        id: Option<&str>,
        host: Option<&str>,
    ) -> Result<(SanClient, String), AppError> {
        let hosts = self.hosts(state, id)?;
        let target = hosts
            .iter()
            .find(|h| host.is_none_or(|wanted| wanted == h.host_id))
            .ok_or_else(stale)?;
        let client = SanClient::new(&target.san_address);
        let raw = tokio::time::timeout(std::time::Duration::from_secs(10), client.get_status())
            .await
            .map_err(|_| {
                AppError(
                    StatusCode::GATEWAY_TIMEOUT,
                    "CoreSAN status timed out".into(),
                )
            })?
            .map_err(san_err)?;
        let san: CoreSanNodeStatus =
            serde_json::from_value(raw).map_err(|_| san_err("Invalid CoreSAN status".into()))?;
        if !san.running || san.node_id != target.node {
            return Err(stale());
        }
        if let Some(id) = id {
            if let Some(name) = &self.volume_name {
                storage_wizard::volume(
                    &san,
                    &target.node,
                    &format!("coresan://{id}"),
                    &format!("/vmm/san/{name}"),
                )
                .ok_or_else(stale)?;
            } else if san.volumes.iter().filter(|v| v.volume_id == id).count() != 1 {
                return Err(stale());
            }
        }
        // Never hold the inventory lock during HTTP. If a heartbeat replaced the
        // host, address, node or registration while probing, discard the result.
        if self.hosts(state, id)? != hosts {
            return Err(stale());
        }
        Ok((client, target.host_id.clone()))
    }
}

#[cfg(test)]
mod tests;
