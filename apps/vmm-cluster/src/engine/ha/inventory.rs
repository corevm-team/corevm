//! Per-host diagnostics for stopped VMs and target selection. Registration
//! can exclude a host but never substitutes for the live slot -> UDS binding.
use super::{fencing, Value};
use rusqlite::Connection;
use std::{collections::BTreeMap, path::Path};
use vmm_core::cluster::{cold_inventory, ColdImageSlot, ColdMount, ColdSanImage};

#[derive(Default, PartialEq)]
pub(super) struct Inventory {
    pub images: Vec<ColdSanImage>,
    pub blocked: BTreeMap<usize, &'static str>,
}

impl Inventory {
    pub fn load(db: &Connection, config: &Value, host: Option<&str>) -> rusqlite::Result<Self> {
        let mut stmt = db.prepare(
            "SELECT d.mount_path,d.mount_source,d.store_type,
                    COALESCE(d.status='online' AND d.mount_opts='' AND a.mounted=1 AND
                        a.mount_status='mounted' AND h.san_enabled=1 AND h.san_node_id=a.san_node_id
                        AND trim(h.san_node_id)<>'',0)
             FROM hosts h JOIN datastores d ON h.cluster_id=d.cluster_id
             LEFT JOIN datastore_hosts a ON a.datastore_id=d.id AND a.host_id=h.id WHERE h.id=?1",
        )?;
        let stores = stmt
            .query_map([host], |r| {
                Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<(ColdMount, bool)>>>()?;
        let mut inventory = Self::default();
        for (slot, path) in fencing::inspect(config).disks {
            match resolve(slot, path, &stores) {
                Ok(image) => inventory.images.push(image),
                Err(why) => {
                    inventory.blocked.insert(slot, why);
                }
            }
        }
        Ok(inventory)
    }
}

fn resolve(
    slot: usize,
    path: &str,
    stores: &[(ColdMount, bool)],
) -> Result<ColdSanImage, &'static str> {
    let disk = ColdImageSlot::Disk(slot);
    let (volume, _) = disk.split(path).map_err(|_| "CoreSAN UDS path required")?;
    let root = format!("/vmm/san/{volume}");
    let mut matching = stores.iter().filter(|((mount, _, _), _)| {
        let p = Path::new(mount);
        p.starts_with(&root) && Path::new(path).starts_with(p)
    });
    let Some((store, true)) = matching.next() else {
        return Err("CoreSAN volume registration missing or offline");
    };
    if matching.next().is_some() || store.0 != root {
        return Err("Ambiguous CoreSAN volume registration");
    }
    // Validate the canonical volume UUID and source using the shared contract.
    let mut paths = vec![""; slot + 1];
    paths[slot] = path;
    cold_inventory(
        &serde_json::json!({"disk_images":paths}),
        std::slice::from_ref(store),
    )
    .ok()
    .and_then(|mut images| images.pop())
    .ok_or("Invalid CoreSAN volume ID or backend")
}
