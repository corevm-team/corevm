//! Datastore management service — cluster-wide storage authority.
//!
//! Bind existing CoreSAN volumes without modifying storage on the nodes.

use rusqlite::Connection;
use serde::Serialize;

pub struct DatastoreService;

#[derive(Debug, Serialize, Clone)]
pub struct DatastoreInfo {
    pub id: String,
    pub name: String,
    pub store_type: String,
    pub mount_source: String,
    pub mount_opts: String,
    pub mount_path: String,
    pub cluster_id: String,
    pub total_bytes: i64,
    pub free_bytes: i64,
    pub status: String,
    pub host_mounts: Vec<DatastoreHostMount>,
    pub created_at: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct DatastoreHostMount {
    pub host_id: String,
    pub hostname: String,
    pub mounted: bool,
    pub mount_status: String,
    pub total_bytes: i64,
    pub free_bytes: i64,
}

impl DatastoreService {
    pub fn list(db: &Connection) -> Result<Vec<DatastoreInfo>, String> {
        let mut stmt = db
            .prepare(
                "SELECT id, name, store_type, mount_source, mount_opts, mount_path, \
                    cluster_id, total_bytes, free_bytes, status, created_at \
             FROM datastores ORDER BY name",
            )
            .map_err(|e| e.to_string())?;

        let mut datastores: Vec<DatastoreInfo> = stmt
            .query_map([], |row| {
                Ok(DatastoreInfo {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    store_type: row.get(2)?,
                    mount_source: row.get(3)?,
                    mount_opts: row.get(4)?,
                    mount_path: row.get(5)?,
                    cluster_id: row.get(6)?,
                    total_bytes: row.get(7)?,
                    free_bytes: row.get(8)?,
                    status: row.get(9)?,
                    created_at: row.get(10)?,
                    host_mounts: Vec::new(),
                })
            })
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .collect();

        // Load host mounts for each datastore
        for ds in &mut datastores {
            ds.host_mounts = Self::get_host_mounts(db, &ds.id)?;
        }
        Ok(datastores)
    }

    pub fn get(db: &Connection, id: &str) -> Result<DatastoreInfo, String> {
        let mut ds = db
            .query_row(
                "SELECT id, name, store_type, mount_source, mount_opts, mount_path, \
                    cluster_id, total_bytes, free_bytes, status, created_at \
             FROM datastores WHERE id = ?1",
                rusqlite::params![id],
                |row| {
                    Ok(DatastoreInfo {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        store_type: row.get(2)?,
                        mount_source: row.get(3)?,
                        mount_opts: row.get(4)?,
                        mount_path: row.get(5)?,
                        cluster_id: row.get(6)?,
                        total_bytes: row.get(7)?,
                        free_bytes: row.get(8)?,
                        status: row.get(9)?,
                        created_at: row.get(10)?,
                        host_mounts: Vec::new(),
                    })
                },
            )
            .map_err(|_| "Datastore not found".to_string())?;

        ds.host_mounts = Self::get_host_mounts(db, &ds.id)?;
        Ok(ds)
    }

    pub(super) fn create(
        db: &Connection,
        name: &str,
        store_type: &str,
        mount_source: &str,
        mount_opts: &str,
        mount_path: &str,
        cluster_id: &str,
    ) -> Result<String, String> {
        super::storage_wizard::require_coresan(store_type)?;
        super::storage_wizard::identity(mount_source, mount_path)?;
        let exists:bool=db.query_row(
            "SELECT EXISTS(SELECT 1 FROM datastores WHERE cluster_id=?1 AND (mount_source=?2 OR mount_path=?3))",
            [cluster_id,mount_source,mount_path], |r|r.get(0)).map_err(|e|e.to_string())?;
        if exists || !mount_opts.is_empty() {
            return Err("CoreSAN volume already registered or conflicting path or options".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        db.execute(
            "INSERT INTO datastores (id, name, store_type, mount_source, mount_opts, mount_path, cluster_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![&id, name, store_type, mount_source, mount_opts, mount_path, cluster_id],
        ).map_err(|e| {
            if e.to_string().contains("UNIQUE") { "Datastore name already exists".into() }
            else { e.to_string() }
        })?;
        Ok(id)
    }

    pub fn delete(db: &Connection, id: &str) -> Result<(), String> {
        Self::require_registered(db, id)?;
        let disk_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM disk_images WHERE datastore_id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if disk_count > 0 {
            return Err(format!(
                "Cannot delete datastore: {} disk images still present",
                disk_count
            ));
        }

        let affected = db
            .execute(
                "DELETE FROM datastores WHERE id = ?1",
                rusqlite::params![id],
            )
            .map_err(|e| e.to_string())?;
        if affected == 0 {
            Err("Datastore not found".into())
        } else {
            Ok(())
        }
    }

    fn require_registered(db: &Connection, id: &str) -> Result<(), String> {
        let kind: String = db
            .query_row("SELECT store_type FROM datastores WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .map_err(|_| "Datastore not found")?;
        if kind != "coresan" {
            return Err("Legacy datastores are read-only".into());
        }
        Ok(())
    }

    pub fn update(
        db: &Connection,
        id: &str,
        name: Option<&str>,
        mount_source: Option<&str>,
        mount_opts: Option<&str>,
        mount_path: Option<&str>,
    ) -> Result<(), String> {
        Self::require_registered(db, id)?;
        let current = Self::get(db, id)?;
        if mount_source.is_some_and(|s| s != current.mount_source)
            || mount_path.is_some_and(|s| s != current.mount_path)
            || mount_opts.is_some_and(|s| s != current.mount_opts)
        {
            return Err("The registered CoreSAN volume binding is immutable".into());
        }
        if let Some(v) = name {
            if v.trim().is_empty() {
                return Err("Datastore name is required".into());
            }
            db.execute("UPDATE datastores SET name=?1 WHERE id=?2", [v, id])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// The legacy 'mounted' column now records a matching online volume in the
    /// CoreSAN inventory. It is never a proof of an open disk or writer authority.
    pub fn observe(
        db: &Connection,
        host: &str,
        san: Option<&vmm_core::cluster::CoreSanNodeStatus>,
    ) -> rusqlite::Result<()> {
        let tx = db.unchecked_transaction()?;
        let mut stmt = tx.prepare(
            "SELECT d.id,d.mount_source,d.mount_path,m.san_node_id,d.cluster_id=h.cluster_id
             FROM datastore_hosts m JOIN datastores d ON d.id=m.datastore_id
             JOIN hosts h ON h.id=m.host_id
             WHERE m.host_id=?1 AND d.store_type='coresan'",
        )?;
        let bindings = stmt
            .query_map([host], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (id, source, path, node, same_cluster) in bindings {
            let v = san
                .filter(|_| same_cluster)
                .and_then(|s| super::storage_wizard::volume(s, &node, &source, &path));
            let (total, free) = v.map_or((0, 0), |v| (v.total_bytes as i64, v.free_bytes as i64));
            tx.execute(
                "UPDATE datastore_hosts SET mounted=?1,
                mount_status=CASE WHEN ?1 THEN 'mounted' ELSE 'error' END,
                total_bytes=?2,free_bytes=?3,last_check=datetime('now')
                WHERE datastore_id=?4 AND host_id=?5",
                rusqlite::params![v.is_some(), total, free, id, host],
            )?;
            Self::recalculate_capacity(&tx, &id)?;
        }
        tx.commit()
    }

    pub(super) fn recalculate_capacity(db: &Connection, id: &str) -> rusqlite::Result<()> {
        // A shared volume has one capacity. Never add duplicate observations
        // or use another node's larger estimate during a partial outage.
        db.execute("UPDATE datastores SET (total_bytes,free_bytes,status)=(
          SELECT COALESCE(MIN(total_bytes),0), COALESCE(MIN(free_bytes),0),
            CASE WHEN MIN(mounted)=1 THEN 'online' WHEN MAX(mounted)=1 THEN 'degraded' ELSE 'offline' END
          FROM datastore_hosts WHERE datastore_id=?1) WHERE id=?1 AND store_type='coresan'",[id])?;
        Ok(())
    }

    fn get_host_mounts(
        db: &Connection,
        datastore_id: &str,
    ) -> Result<Vec<DatastoreHostMount>, String> {
        let mut stmt = db.prepare(
            "SELECT dh.host_id, h.hostname, dh.mounted, dh.mount_status, dh.total_bytes, dh.free_bytes \
             FROM datastore_hosts dh \
             JOIN hosts h ON dh.host_id = h.id \
             WHERE dh.datastore_id = ?1"
        ).map_err(|e| e.to_string())?;

        let mounts = stmt
            .query_map(rusqlite::params![datastore_id], |row| {
                Ok(DatastoreHostMount {
                    host_id: row.get(0)?,
                    hostname: row.get(1)?,
                    mounted: row.get::<_, i32>(2)? != 0,
                    mount_status: row.get(3)?,
                    total_bytes: row.get(4)?,
                    free_bytes: row.get(5)?,
                })
            })
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .collect();
        Ok(mounts)
    }
}
