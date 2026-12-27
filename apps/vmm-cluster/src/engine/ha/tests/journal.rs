//! Published controller schema. All writes are confined to a disposable
//! fixture before reopening the snapshot through a read-only connection.
use super::*;

pub(super) fn reopened(setup: impl FnOnce(&Connection), inspect: impl FnOnce(&Connection)) {
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch(
        "INSERT INTO clusters(id,name) VALUES('c','cluster');
        INSERT INTO hosts(id,hostname,address,cluster_id,agent_token)
        VALUES('a','a','a','c','t'),('b','b','b','c','t');
        INSERT INTO vms(id,name,cluster_id,host_id,state,config_json)
        VALUES('vm','guest','c','a','running','{}');
        INSERT INTO vm_ha_policy(vm_id,mode) VALUES('vm','ram_mirror');",
    )
    .unwrap();
    setup(&db);
    let path = std::env::temp_dir().join(format!("ha-upgrade-{}.sqlite", uuid::Uuid::new_v4()));
    db.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    drop(db);
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let cleanup = Cleanup(path);
    // Run the controller's normal upgrade path first. Optional journals
    // must not be manufactured as a side effect of opening the store.
    let upgraded =
        Connection::open_with_flags(&cleanup.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap();
    crate::db::init(&upgraded).unwrap();
    assert!(!upgraded
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='migration_stop_checkpoints')",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    drop(upgraded);
    let db = Connection::open_with_flags(&cleanup.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    db.execute_batch("PRAGMA query_only=ON").unwrap();
    inspect(&db);
    assert_eq!(db.total_changes(), 0);
}

pub(super) fn reserve(db: &Connection) {
    db.execute_batch("CREATE TABLE IF NOT EXISTS ha_generation_history (
            volume TEXT NOT NULL, object_id TEXT NOT NULL, generation INTEGER NOT NULL CHECK(generation>0),
            digest TEXT NOT NULL, operation TEXT NOT NULL, PRIMARY KEY(volume,object_id)) STRICT;
        INSERT INTO ha_generation_history VALUES('','vm',3,'checkpoint','restore');").unwrap();
}

#[test]
fn upgrade_reopen_before_first_reservation_and_after_task_loss() {
    reopened(
        |_| {},
        |db| {
            let p = Policy::load(db, "vm").unwrap().unwrap();
            assert!(!p.busy && !p.recovery_needs_review);
            assert!(p.close_hold.is_none());
        },
    );
    reopened(reserve, |db| {
        let p = Policy::load(db, "vm").unwrap().unwrap();
        assert!(p.busy && p.recovery_needs_review);
        assert!(p.close_hold.is_none());
        assert!(!orphaned_reservation(db, "other").unwrap());
    });
}
