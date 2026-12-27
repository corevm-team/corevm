//! Local metadata before target OPEN. No lease, data read or peer fallback.
use crate::storage::chunk::deterministic_file_id;
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LocalDisk {
    pub node_id: String,
    pub volume_id: String,
    pub rel_path: String,
    pub file_id: i64,
    pub size_bytes: u64,
}

/// Pass the local read connection and the independently expected target node.
/// None means there is no exact usable binding. Database errors propagate.
#[cfg(test)]
pub(crate) fn lookup(
    db: &Connection,
    expected_node: &str,
    volume_id: &str,
    rel_path: &str,
) -> rusqlite::Result<Option<LocalDisk>> {
    lookup_reusing(db, &mut None, expected_node, volume_id, rel_path)
}

fn lookup_reusing<'db>(
    db: &'db Connection,
    prepared: &mut Option<rusqlite::Statement<'db>>,
    expected_node: &str,
    volume_id: &str,
    rel_path: &str,
) -> rusqlite::Result<Option<LocalDisk>> {
    if expected_node.trim().is_empty()
        || !uuid::Uuid::parse_str(volume_id)
            .is_ok_and(|v| !v.is_nil() && v.to_string() == volume_id)
        || rel_path.len() > 4096
        || rel_path.split('/').any(|p| {
            matches!(p, "" | "." | "..") || p.trim() != p || p.chars().any(char::is_control)
        })
    {
        return Ok(None);
    }
    // One statement keeps registration, online status and file in one snapshot.
    // The volume and path are unique together, even without any chunk rows.
    // Prepare only after validation, including for the first path of a batch.
    let stmt = match prepared {
        Some(stmt) => stmt,
        None => prepared.insert(db.prepare(
            "SELECT n.value, v.id, f.rel_path, f.id, f.size_bytes
             FROM node_settings n JOIN volumes v ON v.id=?2
             JOIN file_map f ON f.volume_id=v.id AND f.rel_path=?3
             WHERE n.key='node_id' AND n.value=?1 AND v.status='online'
               AND f.id=?4 AND f.id>0 AND f.size_bytes>0",
        )?),
    };
    stmt.query_row(
        params![
            expected_node,
            volume_id,
            rel_path,
            deterministic_file_id(volume_id, rel_path)
        ],
        |row| {
            Ok(LocalDisk {
                node_id: row.get(0)?,
                volume_id: row.get(1)?,
                rel_path: row.get(2)?,
                file_id: row.get(3)?,
                size_bytes: row.get(4)?,
            })
        },
    )
    .optional()
}

/// Resolve the entire reserved order in one local read snapshot or return none.
pub(crate) fn lookup_batch<'a>(
    db: &mut Connection,
    expected_node: &str,
    disks: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> rusqlite::Result<Option<Vec<LocalDisk>>> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let mut result = Vec::new();
    let mut prepared = None;
    for (volume, path) in disks {
        let Some(disk) = lookup_reusing(&tx, &mut prepared, expected_node, volume, path)? else {
            return Ok(None);
        };
        result.push(disk);
    }
    drop(prepared);
    tx.commit()?;
    Ok((!result.is_empty()).then_some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    const NODE: &str = "11111111-2222-4333-8444-555555555555";
    const VOL: &str = "abcdef01-2222-4333-8444-555555555555";
    const PATH: &str = "vm/ä.raw";

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        populate(&db);
        db
    }

    fn populate(db: &Connection) {
        crate::db::init(db).unwrap();
        db.execute_batch("CREATE TABLE node_settings(key TEXT PRIMARY KEY,value TEXT NOT NULL)")
            .unwrap();
        db.execute("INSERT INTO node_settings VALUES('node_id',?1)", [NODE])
            .unwrap();
        db.execute(
            "INSERT INTO volumes(id,name,status) VALUES(?1,'alias','online')",
            [VOL],
        )
        .unwrap();
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path,size_bytes,protection_status)
            VALUES(?1,?2,?3,9007199254740993,'protected')",
            params![deterministic_file_id(VOL, PATH), VOL, PATH],
        )
        .unwrap();
    }

    #[test]
    fn protected_and_thin_use_exact_logical_size() {
        let db = fixture();
        let thin = "vm/thin.raw";
        let id = deterministic_file_id(VOL, thin);
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path,size_bytes,chunk_count)
            VALUES(?1,?2,?3,1073741824,256)",
            params![id, VOL, thin],
        )
        .unwrap();
        db.execute(
            "INSERT INTO thin_allocations_v1(file_id,allocation_id,origin) VALUES(?1,?2,0)",
            params![id, "22222222-2222-4333-8444-555555555555"],
        )
        .unwrap();
        db.execute_batch("PRAGMA query_only=ON").unwrap();
        let before = db.total_changes();
        for (path, size) in [(PATH, 9007199254740993u64), (thin, 1073741824)] {
            assert_eq!(
                lookup(&db, NODE, VOL, path).unwrap(),
                Some(LocalDisk {
                    node_id: NODE.into(),
                    volume_id: VOL.into(),
                    rel_path: path.into(),
                    file_id: deterministic_file_id(VOL, path),
                    size_bytes: size,
                })
            );
        }
        assert_eq!(db.total_changes(), before);
    }

    #[test]
    fn offline_replaced_or_unregistered_node_has_no_binding() {
        let db = fixture();
        db.execute_batch("UPDATE volumes SET status='offline'")
            .unwrap();
        assert_eq!(lookup(&db, NODE, VOL, PATH).unwrap(), None);
        db.execute_batch(
            "UPDATE volumes SET status='online'; UPDATE node_settings SET value='replacement'",
        )
        .unwrap();
        assert_eq!(lookup(&db, NODE, VOL, PATH).unwrap(), None);
        db.execute_batch("DELETE FROM node_settings").unwrap();
        assert_eq!(lookup(&db, NODE, VOL, PATH).unwrap(), None);
    }

    #[test]
    fn missing_path_wrong_volume_or_inconsistent_file_is_rejected() {
        let db = fixture();
        for (vol, path) in [
            (VOL, "vm/missing.raw"),
            (VOL, "vm//ä.raw"),
            (VOL, "/vm/ä.raw"),
            ("alias", PATH),
            (NODE, PATH),
        ] {
            assert_eq!(lookup(&db, NODE, vol, path).unwrap(), None);
        }
        db.execute("UPDATE file_map SET size_bytes=0", []).unwrap();
        assert_eq!(lookup(&db, NODE, VOL, PATH).unwrap(), None);
        db.execute("DELETE FROM file_map", []).unwrap();
        assert_eq!(lookup(&db, NODE, VOL, PATH).unwrap(), None);
        db.execute(
            "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(?1,?2,?3,1)",
            params![deterministic_file_id(VOL, "another"), VOL, PATH],
        )
        .unwrap();
        assert_eq!(lookup(&db, NODE, VOL, PATH).unwrap(), None);
        db.execute_batch("DROP TABLE node_settings").unwrap();
        assert!(lookup(&db, NODE, VOL, PATH).is_err());
    }
    #[test]
    fn batch_six_rebinds_volume_and_requires_last_path() {
        let mut db = fixture();
        let other = "abcdef02-2222-4333-8444-555555555555";
        db.execute(
            "INSERT INTO volumes(id,name,status) VALUES(?1,'second','online')",
            [other],
        )
        .unwrap();
        let paths = [
            (VOL, PATH),
            (other, PATH),
            (VOL, "b"),
            (other, "b"),
            (VOL, "c"),
            (other, "c"),
        ];
        for (i, &(vol, path)) in paths.iter().enumerate().skip(1) {
            db.execute(
                "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(?1,?2,?3,?4)",
                params![deterministic_file_id(vol, path), vol, path, i],
            )
            .unwrap();
        }
        db.execute_batch("PRAGMA query_only=ON").unwrap();
        let mut missing = paths;
        missing[5].1 = "missing";
        assert_eq!(lookup_batch(&mut db, NODE, missing).unwrap(), None);
        assert!(db.is_autocommit());
        let rows = lookup_batch(&mut db, NODE, paths).unwrap().unwrap();
        assert_eq!(rows.len(), paths.len());
        for (i, (row, (vol, path))) in rows.iter().zip(paths).enumerate() {
            assert_eq!(row.volume_id, vol);
            assert_eq!(row.rel_path, path);
            assert_eq!(row.file_id, deterministic_file_id(vol, path));
            assert_eq!(
                row.size_bytes,
                if i == 0 { 9007199254740993 } else { i as u64 }
            );
        }
    }

    #[test]
    fn batch_missing_second_returns_nothing() {
        let mut db = fixture();
        db.execute_batch("PRAGMA query_only=ON").unwrap();
        assert_eq!(
            lookup_batch(&mut db, NODE, [(VOL, PATH), (VOL, "missing")]).unwrap(),
            None
        );
        assert!(db.is_autocommit());
    }

    #[test]
    fn batch_keeps_one_wal_snapshot_across_competing_commit() {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let path = std::env::current_dir()
            .unwrap()
            .join(format!(".san-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let dir = Scratch(path);
        let path = dir.0.join("pair.db");
        let writer = Connection::open(&path).unwrap();
        populate(&writer);
        let second = "vm/second.raw";
        writer
            .execute(
                "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(?1,?2,?3,77)",
                params![deterministic_file_id(VOL, second), VOL, second],
            )
            .unwrap();
        let mut reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA query_only=ON").unwrap();
        let pair = [(VOL, PATH), (VOL, second)];
        // The second iterator step occurs after the first SELECT pins the WAL view.
        let requests = pair.into_iter().inspect(|&(_, path)| {
            if path == second {
                assert_eq!(
                    writer
                        .execute(
                            "UPDATE file_map SET size_bytes=88 WHERE rel_path=?1",
                            [second]
                        )
                        .unwrap(),
                    1
                );
            }
        });
        let old = lookup_batch(&mut reader, NODE, requests).unwrap().unwrap();
        assert_eq!(old.len(), 2);
        assert_eq!(old[0].rel_path, PATH);
        assert_eq!(old[1].rel_path, second);
        assert_eq!(old[1].size_bytes, 77);
        let current = lookup_batch(&mut reader, NODE, pair).unwrap().unwrap();
        assert_eq!(current[1].size_bytes, 88);
    }
}
