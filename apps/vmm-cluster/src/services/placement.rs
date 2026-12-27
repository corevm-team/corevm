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

/// Cluster image rows are optional and use datastore-relative paths.
/// A known attachment must not disappear when only VmConfig is forwarded.
pub(crate) fn check_disk_assignments(
    db: &Connection,
    cluster: &str,
    vm: &str,
    config: &serde_json::Value,
) -> Result<(), String> {
    use vmm_core::cluster::ColdImageSlot;
    let images = cold_images(config)?;
    // Keep mount and relative path separate. A different datastore name can
    // refer to the same CoreSAN file, even after the old store went offline.
    let mut paths = Vec::new();
    for &(slot, path) in &images {
        let (name, rel) = slot.split(path)?;
        paths.push((format!("/vmm/san/{name}"), rel));
    }
    let paths = serde_json::json!(paths).to_string();
    let unavailable = |_: rusqlite::Error| "Disk inventory unavailable".to_string();
    let mut stmt = db
        .prepare(
            "WITH slots AS (
                 SELECT value->>0 AS root, value->>1 AS rel FROM json_each(?3)
             )
             SELECT i.vm_id, d.cluster_id, d.store_type, d.mount_path || '/' || i.path, i.format
             FROM disk_images i LEFT JOIN datastores d ON d.id = i.datastore_id
             WHERE i.vm_id = ?1 OR (d.cluster_id = ?2 AND
                 d.mount_path || '/' || i.path IN (SELECT root || '/' || rel FROM slots))
             UNION ALL
             SELECT i.vm_id, d.cluster_id, d.store_type, s.root || '/' || s.rel, i.format
             FROM slots s
             JOIN datastores configured ON configured.cluster_id = ?2 AND configured.mount_path = s.root
             JOIN datastores d ON d.cluster_id = ?2 AND d.mount_path <> s.root
                  AND d.mount_source = configured.mount_source COLLATE NOCASE
             JOIN disk_images i ON i.datastore_id = d.id AND i.path = s.rel
             WHERE configured.store_type = 'coresan' AND d.store_type = 'coresan' AND i.vm_id IS NOT ?1",
        )
        .map_err(unavailable)?;
    let mut rows = stmt
        .query(rusqlite::params![vm, cluster, paths])
        .map_err(unavailable)?;
    let mut seen = std::collections::BTreeSet::new();
    while let Some(row) = rows.next().map_err(unavailable)? {
        let owner: Option<String> = row.get(0).map_err(unavailable)?;
        let path: String = row.get(3).map_err(unavailable)?;
        let Some((slot, _)) = images.iter().find(|(_, p)| *p == path) else {
            return Err("Disk inventory: assigned disk missing from the VM slots".into());
        };
        if row.get::<_, String>(1).map_err(unavailable)? != cluster
            || row.get::<_, String>(2).map_err(unavailable)? != "coresan"
        {
            return Err(format!(
                "{slot:?}: assigned disk is outside the cluster CoreSAN inventory"
            ));
        }
        if owner.as_deref().is_some_and(|id| id != vm) {
            return Err(format!("{slot:?}: disk assigned to another VM"));
        }
        if *slot == ColdImageSlot::Iso && owner.is_some() {
            return Err("Iso: image registered as a writable VM disk".into());
        }
        if row.get::<_, String>(4).map_err(unavailable)? != "raw" {
            return Err(format!(
                "{slot:?}: only raw CoreSAN images have a verified direct UDS backend"
            ));
        }
        if !seen.insert(path) {
            return Err(format!("{slot:?}: ambiguous disk inventory"));
        }
    }
    Ok(())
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

#[test]
fn foreign_disk_assignment_follows_coresan_volume_across_mount_names() {
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch(
        "INSERT INTO clusters(id,name) VALUES('c','test');
         INSERT INTO vms(id,name,cluster_id,config_json) VALUES
            ('v','current','c','{}'),('other','other','c','{}');
         INSERT INTO datastores(id,name,cluster_id,mount_path,store_type,mount_source,status) VALUES
            ('d','current','c','/vmm/san/current','coresan','coresan://abcdef01-1122-4334-8112-123456789012','online'),
            ('old','previous','c','/vmm/san/previous','coresan','coresan://abcdef01-1122-4334-8112-123456789012','offline');
         INSERT INTO disk_images(id,name,datastore_id,path,vm_id)
            VALUES('disk','foreign','old','dir/root.raw','other');",
    ).unwrap();
    let config = serde_json::json!({"disk_images":["","","/vmm/san/current/dir/root.raw"]});
    let check = || check_disk_assignments(&db, "c", "v", &config);
    let conflict = || assert_eq!(check().unwrap_err(), "Disk(2): disk assigned to another VM");
    conflict();
    db.execute(
        "UPDATE datastores SET mount_source='coresan://ABCDEF01-1122-4334-8112-123456789012'
         WHERE id='old'",
        [],
    )
    .unwrap();
    conflict();
    // ON DELETE SET NULL can leave a registered image without a VM.
    // Its format still matters if a new name points to the same file.
    db.execute("UPDATE disk_images SET vm_id=NULL,format='qcow2'", [])
        .unwrap();
    assert!(check().unwrap_err().contains("only raw CoreSAN images"));
    db.execute("UPDATE disk_images SET format='raw'", [])
        .unwrap();
    check().unwrap();
    db.execute("UPDATE disk_images SET vm_id='other'", [])
        .unwrap();
    for path in ["elsewhere/root.raw", "dir/Root.raw"] {
        db.execute("UPDATE disk_images SET path=?1", [path])
            .unwrap();
        check().unwrap();
    }
    db.execute_batch(
        "UPDATE disk_images SET path='dir/root.raw';
         UPDATE datastores SET mount_source='coresan://abcdef02-1122-4334-8112-123456789012'
         WHERE id='old';",
    )
    .unwrap();
    check().unwrap();
    db.execute("UPDATE disk_images SET datastore_id='d'", [])
        .unwrap();
    conflict();
    db.execute("UPDATE disk_images SET vm_id='v'", []).unwrap();
    check().unwrap();
}
