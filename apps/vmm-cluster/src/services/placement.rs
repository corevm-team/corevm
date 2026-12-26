//! CoreSAN inventory is a prerequisite. It never proves an actual UDS binding.
use rusqlite::Connection;
use vmm_core::cluster::{cold_images, cold_inventory, ColdMount, ColdSanGrant, ColdSanImage};

pub(crate) fn check_firmware(config: &serde_json::Value) -> Result<(), &'static str> {
    // Older inventories can omit firmware. The typed agent also verifies
    // the actual source configuration before the controller requests stop.
    let Some(value) = config.get("bios_type") else {
        return Ok(());
    };
    let bios = serde_json::from_value(value.clone()).map_err(|_| "Invalid VM firmware type")?;
    vmm_core::cluster::check_cold_firmware(&bios, config["uuid"].as_str().unwrap_or_default())
}

pub fn shared_storage(
    db: &Connection,
    cluster: &str,
    source: &str,
    target: &str,
    config: &serde_json::Value,
) -> Result<(), String> {
    image_mounts(db, cluster, source, target, config)?;
    // The HA signature carries neither a task nor trusted runtime evidence.
    Err(MISSING_PROOF.into())
}

pub(super) const MISSING_PROOF: &str =
    "CoreSAN UDS proof and verified target receipt are required for every slot";
pub(super) type ProofProvider =
    fn(&str, &str, &str, &str, &[ColdSanImage]) -> Result<ColdSanGrant, String>;

// No network I/O under the inventory lock. A trusted provider must pin the
// actual VM/slot OPEN and revalidate the target without acquiring a writer.
pub(super) fn runtime_proof(
    _: &str,
    _: &str,
    _: &str,
    _: &str,
    _: &[ColdSanImage],
) -> Result<ColdSanGrant, String> {
    Err(MISSING_PROOF.into())
}

pub(super) fn host_bindings(
    db: &Connection,
    cluster: &str,
    source: &str,
    target: &str,
) -> Result<(String, String), String> {
    let (a,b):(String,String)=db.query_row(
        "SELECT a.san_node_id,b.san_node_id FROM hosts a JOIN hosts b ON a.cluster_id=b.cluster_id
         WHERE a.cluster_id=?1 AND a.id=?2 AND b.id=?3 AND a.id<>b.id
         AND a.san_enabled=1 AND b.san_enabled=1 AND a.san_node_id<>b.san_node_id",
        [cluster,source,target],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|_|"Two distinct registered CoreSAN hosts are required")?;
    if [&a, &b]
        .iter()
        .any(|id| id.is_empty() || id.trim() != id.as_str() || id.chars().any(char::is_control))
    {
        return Err("Missing or invalid CoreSAN host identity".into());
    }
    Ok((a, b))
}

/// CoreSAN inventory only. Callers must independently establish per-slot UDS,
/// target verification and exclusive writer authority before activation.
pub(crate) fn image_mounts(
    db: &Connection,
    cluster: &str,
    source: &str,
    target: &str,
    config: &serde_json::Value,
) -> Result<Vec<ColdMount>, String> {
    check_firmware(config)?;
    let images = cold_images(config)?;
    let (a, b) = host_bindings(db, cluster, source, target)?;
    let mut stmt=db.prepare(
        "SELECT d.mount_path,d.mount_source,d.store_type,d.status,d.mount_opts,
                COALESCE(a.san_node_id=?4 AND b.san_node_id=?5 AND
                 a.mounted=1 AND b.mounted=1 AND a.mount_status='mounted' AND b.mount_status='mounted',0)
         FROM datastores d
         LEFT JOIN datastore_hosts a ON a.datastore_id=d.id AND a.host_id=?2
         LEFT JOIN datastore_hosts b ON b.datastore_id=d.id AND b.host_id=?3
         WHERE d.cluster_id=?1").map_err(|e|e.to_string())?;
    let stores = stmt
        .query_map([cluster, source, target, &a, &b], |r| {
            Ok((
                (
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ),
                r.get::<_, String>(3)? == "online"
                    && r.get::<_, String>(4)?.is_empty()
                    && r.get::<_, bool>(5)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let mut roots = Vec::new();
    for (slot, path) in images {
        let (name, _) = slot.split(path)?;
        let expected = format!("/vmm/san/{name}");
        let mut matching = stores.iter().filter(|((root, _, _), _)| {
            let mount = std::path::Path::new(root);
            mount.starts_with(&expected) && std::path::Path::new(path).starts_with(mount)
        });
        let Some((root, true)) = matching.next() else {
            return Err(format!(
                "CoreSAN {slot:?}: missing online volume registration on both hosts"
            ));
        };
        if matching.next().is_some() || root.0 != expected {
            return Err(format!("CoreSAN {slot:?}: ambiguous or shadowed volume"));
        }
        roots.push(root.clone());
    }
    cold_inventory(config, &roots)?;
    Ok(roots)
}

#[test]
fn rejects_local_mixed_and_foreign_storage_even_with_forged_evidence() {
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch("INSERT INTO clusters(id,name) VALUES('c','test');
        INSERT INTO hosts(id,hostname,address,cluster_id,agent_token,san_enabled,san_node_id)
        VALUES('a','a','a','c','t',1,'san-a'),('b','b','b','c','t',1,'san-b');
        INSERT INTO datastores(id,name,cluster_id,mount_path,store_type,mount_source,status)
        VALUES('d','demo','c','/vmm/san/demo','coresan','coresan://11223344-1122-4334-8112-123456789012','online');
        INSERT INTO datastore_hosts(datastore_id,host_id,san_node_id,mounted,mount_status) VALUES('d','a','san-a',1,'mounted'),('d','b','san-b',1,'mounted');").unwrap();
    let config =
        serde_json::json!({"disk_images":["/vmm/san/demo/a","","/vmm/san/demo/b"],"verified":true});
    assert_eq!(
        shared_storage(&db, "c", "a", "b", &config).unwrap_err(),
        MISSING_PROOF
    );
    for host in ["a", "b"] {
        for changed in ["", " ", "new-registration"] {
            db.execute(
                "UPDATE hosts SET san_node_id=?1 WHERE id=?2",
                [changed, host],
            )
            .unwrap();
            assert!(image_mounts(&db, "c", "a", "b", &config).is_err());
            db.execute(
                "UPDATE hosts SET san_node_id='san-'||id WHERE id=?1",
                [host],
            )
            .unwrap();
            db.execute(
                "UPDATE datastore_hosts SET san_node_id=?1 WHERE host_id=?2",
                [changed, host],
            )
            .unwrap();
            assert!(image_mounts(&db, "c", "a", "b", &config).is_err());
            db.execute(
                "UPDATE datastore_hosts SET san_node_id='san-'||host_id WHERE host_id=?1",
                [host],
            )
            .unwrap();
        }
    }
    assert!(image_mounts(&db, "c", "a", "b", &config).is_ok());
    for kind in ["local", "nfs", "cephfs", "glusterfs", "vsan"] {
        db.execute("UPDATE datastores SET store_type=?1", [kind])
            .unwrap();
        assert!(image_mounts(&db, "c", "a", "b", &config).is_err());
    }
    db.execute_batch("UPDATE datastores SET store_type='coresan'")
        .unwrap();
    for path in [
        "/tmp/disk",
        "/vmm/san/demo/../other",
        "/vmm/san/demo//disk",
        "/vmm/san/missing/disk",
    ] {
        let mut bad = config.clone();
        bad["disk_images"][2] = path.into();
        assert!(image_mounts(&db, "c", "a", "b", &bad)
            .unwrap_err()
            .contains("Disk(2)"));
        let mut bad = config.clone();
        bad["iso_image"] = path.into();
        assert!(image_mounts(&db, "c", "a", "b", &bad)
            .unwrap_err()
            .contains("Iso"));
    }
    db.execute_batch("UPDATE datastores SET mount_source='coresan://localhost:7443'")
        .unwrap();
    assert!(image_mounts(&db, "c", "a", "b", &config).is_err());
}
