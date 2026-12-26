//! Resolve each VM image against the most specific configured mount.
//! A nested local/unavailable mount shadows any shared ancestor.
use rusqlite::Connection;
use std::path::{Component, Path};
use vmm_core::cluster::ColdMount;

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
    image_mounts(db, cluster, source, target, config).map(|_| ())
}

pub(super) fn image_mounts(
    db: &Connection,
    cluster: &str,
    source: &str,
    target: &str,
    config: &serde_json::Value,
) -> Result<Vec<ColdMount>, String> {
    check_firmware(config)?;
    let mut stmt = db.prepare(
        "SELECT d.mount_path, d.store_type, COALESCE(d.status='online' AND a.mounted=1 AND a.mount_status='mounted',0),
                COALESCE(b.mounted=1 AND b.mount_status='mounted',0), d.mount_source
         FROM datastores d
         LEFT JOIN datastore_hosts a ON a.datastore_id=d.id AND a.host_id=?2
         LEFT JOIN datastore_hosts b ON b.datastore_id=d.id AND b.host_id=?3
         WHERE d.cluster_id=?1"
    ).map_err(|e| e.to_string())?;
    let mounts = stmt
        .query_map([cluster, source, target], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)? && r.get::<_, bool>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let mut roots = Vec::new();
    for (slot, image) in config["disk_images"]
        .as_array()
        .ok_or("Missing disk list")?
        .iter()
        .enumerate()
    {
        let path = image.as_str().ok_or("Invalid disk path")?;
        if !path.is_empty() {
            if slot >= 5 {
                return Err(format!("Unsupported disk slot {slot}"));
            }
            roots.push(check_image(path, &mounts)?);
        }
    }
    if roots.is_empty() {
        return Err("No shared VM disks".into());
    }
    if config.get("iso_image").is_some_and(|v| !v.is_string()) {
        return Err("Invalid ISO path".into());
    }
    if let Some(iso) = config["iso_image"].as_str().filter(|s| !s.is_empty()) {
        roots.push(check_image(iso, &mounts)?);
    }
    Ok(roots)
}

fn check_image(
    image: &str,
    mounts: &[(String, String, bool, String)],
) -> Result<ColdMount, String> {
    // manager::start_vm opens these disks and ISOs by volume name over
    // CoreSAN UDS first. A mount (even an NFS mount at the same path)
    // cannot identify the object that the guest would actually open.
    if image.starts_with("/vmm/san/") {
        return Err("CoreSAN direct I/O requires verified volume and file identity".into());
    }
    let path = Path::new(image);
    let valid = |p: &Path| p.is_absolute() && !p.components().any(|c| c == Component::ParentDir);
    let mut matches: Vec<_> = mounts
        .iter()
        .filter(|(root, _, _, _)| {
            let root = Path::new(root);
            valid(root) && root.parent().is_some() && path.starts_with(root)
        })
        .collect();
    matches.sort_by_key(|m| std::cmp::Reverse(Path::new(&m.0).components().count()));
    if let Some((root, kind, true, source)) = matches.first().copied() {
        if valid(path)
            && path != Path::new(root)
            && !matches
                .get(1)
                .is_some_and(|m| Path::new(&m.0) == Path::new(root))
            && matches!(kind.as_str(), "nfs" | "cephfs" | "glusterfs" | "coresan")
        {
            return Ok((root.clone(), source.clone(), kind.clone()));
        }
    }
    Err(format!("Image is not on verified shared storage: {image}"))
}

#[test]
fn placement_requires_every_image_on_both_hosts() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE datastores(id,cluster_id,mount_path,store_type,mount_source,status DEFAULT 'online');
        CREATE TABLE datastore_hosts(datastore_id,host_id,mounted,mount_status DEFAULT 'mounted');
        INSERT INTO datastores(id,cluster_id,mount_path,store_type,mount_source) VALUES(1,'c','/shared','nfs','server:/export'),(2,'c','/shared/private','nfs','server:/export');
        INSERT INTO datastore_hosts(datastore_id,host_id,mounted) VALUES(1,'a',1),(1,'b',1),(2,'a',1);").unwrap();
    let check = |images| {
        shared_storage(
            &db,
            "c",
            "a",
            "b",
            &serde_json::json!({"disk_images":images}),
        )
    };
    assert!(check(vec!["/shared/a", "/shared/b"]).is_ok());
    for bad in [
        "/shared2/b",
        "/shared/../local",
        "/shared/private/b",
        "relative",
    ] {
        assert!(check(vec!["/shared/a", bad]).is_err());
    }
    assert!(check(vec![]).is_err());
    assert!(shared_storage(
        &db,
        "c",
        "a",
        "b",
        &serde_json::json!({"disk_images":["/shared/a"],"iso_image":"/local/boot.iso"})
    )
    .is_err());
    assert!(check(vec!["/shared/a", "", "", "", "", "/shared/z"]).is_err());
    db.execute_batch("UPDATE datastore_hosts SET mount_status='error' WHERE host_id='b'")
        .unwrap();
    assert!(check(vec!["/shared/a"]).is_err());
    db.execute_batch(
        "UPDATE datastore_hosts SET mount_status='mounted';
         UPDATE datastores SET status='offline' WHERE id=2;
         INSERT INTO datastore_hosts(datastore_id,host_id,mounted) VALUES(2,'b',1);",
    )
    .unwrap();
    assert!(check(vec!["/shared/private/a"]).is_err());
    assert!(check(vec!["/shared/a"]).is_ok());
}

#[test]
fn mount_identity_cannot_authorize_a_different_uds_backend() {
    let mounts = vec![("/vmm".into(), "nfs".into(), true, "host:/export".into())];
    for image in ["/vmm/san/volume/disk.raw", "/vmm/san/volume/setup.iso"] {
        assert!(check_image(image, &mounts).unwrap_err().contains("CoreSAN"));
    }
    assert!(check_image("/vmm/sandbox/disk.raw", &mounts).is_ok());
}
