use super::*;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

async fn allocate(
    state: &Arc<CoreSanState>,
    volume: &str,
    body: Value,
) -> Result<Value, StatusCode> {
    crate::api::files::allocate_disk(
        State(state.clone()),
        Path(volume.to_owned()),
        Json(serde_json::from_value(body).unwrap()),
    )
    .await
    .map(|Json(value)| value)
    .map_err(|(status, _)| status)
}

#[tokio::test]
async fn allocate_disk_pins_volume_and_never_resizes() {
    let (_dir, state, mut events) = fixture();
    *state.quorum_status.write().unwrap() = QuorumStatus::Solo;
    state
        .db
        .write()
        .execute_batch(
            "
        UPDATE backends SET claimed_disk_id='fixture', free_bytes=4294967296;
        UPDATE volumes SET name='former',chunk_size_bytes=4194304;
        UPDATE volumes SET name='test';
        INSERT INTO volumes(id,name) VALUES ('old','deleted');
        DELETE FROM volumes WHERE id='old';
        INSERT INTO volumes(id,name) VALUES ('replacement','deleted');
    ",
        )
        .unwrap();
    let request =
        |name: &str, size: u64| json!({"path":"vm.raw","size_gb":size,"expected_volume_name":name});
    let before = state.db.write().total_changes();
    for (id, name, status) in [
        ("old", "deleted", StatusCode::NOT_FOUND),
        ("missing", "test", StatusCode::NOT_FOUND),
        ("v", "former", StatusCode::CONFLICT),
        ("v", "Test", StatusCode::CONFLICT),
        ("v", "", StatusCode::CONFLICT),
    ] {
        assert_eq!(allocate(&state, id, request(name, 2)).await, Err(status));
    }
    assert_eq!(state.db.write().total_changes(), before);
    assert!(events.try_recv().is_err());

    let created = allocate(&state, "v", request("test", 2)).await.unwrap();
    assert_eq!(created["size_bytes"], 2147483648u64);
    let id = chunk::deterministic_file_id("v", "vm.raw");
    let event = events.try_recv().unwrap();
    assert_eq!((event.file_id, event.version), (id, 1));
    {
        let db = state.db.write();
        db.execute(
            "INSERT INTO file_chunks(id,file_id,chunk_index,offset_bytes,size_bytes,sha256)
            VALUES (17,?1,0,0,8,'preserve')",
            [id],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO chunk_replicas(chunk_id,backend_id,node_id,state)
            VALUES (17,'b','local','synced');
            UPDATE volumes SET max_size_bytes=2147483648 WHERE id='v';",
        )
        .unwrap();
    }
    let snapshot = || {
        let db = state.db.read();
        db.query_row(
        "SELECT f.size_bytes,f.version,f.chunk_count,f.content_tag,i.instance_id,c.sha256,r.state
         FROM file_map f JOIN file_instances_v1 i ON i.file_id=f.id
         JOIN file_chunks c ON c.file_id=f.id JOIN chunk_replicas r ON r.chunk_id=c.id WHERE f.id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                    row.get::<_, Vec<u8>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        ).unwrap()
    };
    let original = snapshot();
    assert_eq!((original.0, original.1, original.2), (2 << 30, 1, 512));
    let before = state.db.write().total_changes();
    for size in [1, 2, 3] {
        assert_eq!(
            allocate(&state, "v", request("test", size)).await,
            Err(StatusCode::CONFLICT)
        );
        assert_eq!(snapshot(), original);
    }
    assert_eq!(state.db.write().total_changes(), before);
    let legacy = json!({"path":"legacy.raw","size_gb":1});
    assert_eq!(
        allocate(&state, "v", legacy.clone()).await,
        Err(StatusCode::BAD_REQUEST)
    );
    state
        .db
        .write()
        .execute_batch("UPDATE volumes SET max_size_bytes=0; UPDATE backends SET free_bytes=0;")
        .unwrap();
    assert_eq!(
        allocate(&state, "v", legacy.clone()).await,
        Err(StatusCode::BAD_REQUEST)
    );
    assert_eq!(
        state
            .db
            .read()
            .query_row(
                "SELECT COUNT(*) FROM file_map WHERE rel_path='legacy.raw'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert!(events.try_recv().is_err());
    state
        .db
        .write()
        .execute("UPDATE backends SET free_bytes=1073741824", [])
        .unwrap();
    assert!(allocate(&state, "v", legacy.clone()).await.is_ok());
    assert_eq!(
        allocate(&state, "v", legacy).await,
        Err(StatusCode::CONFLICT)
    );
    assert_eq!(events.try_recv().unwrap().rel_path, "legacy.raw");
    assert!(events.try_recv().is_err());
    assert_eq!(snapshot(), original);
}

#[tokio::test]
async fn allocate_disk_reports_only_committed_capacity() {
    use crate::api::{files, volumes};
    let (_dir, state, _rx) = fixture();
    state
        .db
        .write()
        .execute_batch(
            "
        UPDATE volumes SET local_raid='mirror', chunk_size_bytes=4194304;
        UPDATE backends SET claimed_disk_id='fixture',total_bytes=4294967296,free_bytes=3221225472;
        INSERT INTO backends(id,node_id,path,total_bytes,free_bytes,claimed_disk_id)
          VALUES ('mirror','local','fixture-mirror',3221225472,2147483648,'mirror'),
                 ('other','local','unclaimed',1073741824,0,'');
    ",
        )
        .unwrap();
    let map = || files::chunk_map(State(state.clone()), Path("v".into()));
    assert_eq!(map().await.unwrap().0.used_bytes, 0);
    for size in [3, 2] {
        let result = allocate(
            &state,
            "v",
            json!({"path":"new","size_gb":size,"expected_volume_name":"test"}),
        )
        .await;
        if size == 3 {
            assert_eq!(result, Err(StatusCode::BAD_REQUEST));
            assert_eq!(map().await.unwrap().0.used_bytes, 0);
        } else {
            result.unwrap();
        }
    }
    let map = map().await.unwrap().0;
    assert_eq!((map.used_bytes, map.total_chunks), (2u64 << 30, 0));
    let detail = volumes::get(State(state.clone()), Path("v".into()))
        .await
        .unwrap()
        .0;
    let list = volumes::list(State(state.clone())).await.unwrap().0;
    for vol in [&detail, &list[0]] {
        assert_eq!(
            (vol.backend_count, vol.total_bytes, vol.free_bytes),
            (2, 3u64 << 30, 2u64 << 30)
        );
    }
}

#[tokio::test]
async fn allocate_disk_commit_failure_rolls_back_without_replication() {
    let (_dir, state, mut events) = fixture();
    // Fail at COMMIT, after the new file and its instance have been inserted.
    state.db.write().execute_batch("
        UPDATE backends SET claimed_disk_id='fixture',free_bytes=2147483648;
        CREATE TABLE commit_fault (missing TEXT REFERENCES volumes(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER reject_create AFTER INSERT ON file_map BEGIN
            INSERT INTO commit_fault VALUES ('missing-volume');
        END;
    ").unwrap();
    let request = json!({"path":"retry","size_gb":1,"expected_volume_name":"test"});
    assert_eq!(
        allocate(&state, "v", request.clone()).await,
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    );
    assert!(events.try_recv().is_err());
    {
        let db = state.db.write();
        assert!(db.is_autocommit());
        assert_eq!(
            db.query_row(
                "SELECT (SELECT COUNT(*) FROM file_map),
            (SELECT COUNT(*) FROM file_instances_v1), (SELECT COUNT(*) FROM commit_fault)",
                [],
                |r| Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?
                ))
            )
            .unwrap(),
            (1, 1, 0)
        );
        db.execute_batch("DROP TRIGGER reject_create;").unwrap();
    }
    allocate(&state, "v", request).await.unwrap();
    assert_eq!(events.try_recv().unwrap().rel_path, "retry");
    assert!(events.try_recv().is_err());
}

#[test]
fn allocate_disk_serializes_distinct_names_at_quota_and_preserves_partial_tail() {
    use std::sync::Barrier;
    let (_dir, state, mut events) = fixture();
    const GIB: u64 = 1 << 30;
    const CHUNK: u64 = 3072;
    state
        .db
        .write()
        .execute_batch(
            "
        UPDATE volumes SET max_size_bytes=2147483648,chunk_size_bytes=3072;
        UPDATE file_map SET size_bytes=1073741824;
        UPDATE backends SET claimed_disk_id='fixture',free_bytes=4294967296;
    ",
        )
        .unwrap();

    // Each request fits alone. Only one can fit alongside the existing disk.
    let gate = Barrier::new(2);
    let create = |path: &'static str| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        gate.wait();
        runtime.block_on(allocate(
            &state,
            "v",
            json!({
                "path":path,"size_gb":1,"expected_volume_name":"test"
            }),
        ))
    };
    let (a, b) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| create("one.raw"));
        let b = create("two.raw");
        (worker.join().unwrap(), b)
    });
    let winner = match (a, b) {
        (Ok(_), Err(StatusCode::BAD_REQUEST)) => "one.raw",
        (Err(StatusCode::BAD_REQUEST), Ok(_)) => "two.raw",
        other => panic!("unexpected allocation results: {other:?}"),
    };
    let event = events.try_recv().unwrap();
    assert_eq!(event.rel_path, winner);
    assert!(events.try_recv().is_err());
    let id = chunk::deterministic_file_id("v", winner);
    let db = state.db.write();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*),SUM(size_bytes) FROM file_map WHERE volume_id='v'",
            [],
            |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u64>(1)?))
        )
        .unwrap(),
        (2, 2 * GIB)
    );
    assert_eq!(
        db.query_row("SELECT chunk_count FROM file_map WHERE id=?1", [id], |r| {
            r.get::<_, u64>(0)
        })
        .unwrap(),
        GIB.div_ceil(CHUNK)
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM file_chunks", [], |r| r
            .get::<_, u64>(0))
            .unwrap(),
        0
    );

    // Touch only the last byte. The physical buffer is padded, the logical
    // tail must stop at EOF and no intervening sparse chunks are materialized.
    chunk::write_chunk_data(&db, id, GIB - 1, b"x", "v", "local", CHUNK, "stripe").unwrap();
    let tail = db
        .query_row(
            "SELECT fc.chunk_index,fc.offset_bytes,fc.size_bytes,f.size_bytes
        FROM file_chunks fc JOIN file_map f ON f.id=fc.file_id WHERE f.id=?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, u64>(2)?,
                    r.get::<_, u64>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(tail, (GIB / CHUNK, GIB - GIB % CHUNK, GIB % CHUNK, GIB));
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM file_chunks", [], |r| r
            .get::<_, u64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        chunk::read_chunk_data(&db, id, GIB - 2, 2, "v", "local", CHUNK).unwrap(),
        b"\0x"
    );
}

#[test]
fn allocate_disk_concurrent_retries_after_lost_response_preserve_disk() {
    use axum::response::IntoResponse;
    use std::sync::Barrier;

    let (_dir, state, mut events) = fixture();
    state
        .db
        .write()
        .execute_batch(
            "UPDATE volumes SET chunk_size_bytes=4194304, max_size_bytes=1073741824;
         UPDATE backends SET claimed_disk_id='fixture', free_bytes=1073741824;",
        )
        .unwrap();
    let gate = Barrier::new(2);
    let send = |name: &str, concurrent: bool| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let body = serde_json::from_value(json!({
                "path":"retry.raw", "size_gb":1, "expected_volume_name":name
            }))
            .unwrap();
            if concurrent {
                gate.wait();
            }
            let response = crate::api::files::allocate_disk(
                State(state.clone()),
                Path("v".into()),
                Json(body),
            )
            .await
            .into_response();
            let status = response.status();
            // The first allocation committed, but its response never reached the caller.
            if status.is_success() {
                return (status, None);
            }
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            (status, Some(body))
        })
    };
    assert_eq!(send("test", false), (StatusCode::OK, None));
    assert_eq!(events.try_recv().unwrap().rel_path, "retry.raw");
    let before = state.db.write().total_changes();
    let replies = std::thread::scope(|scope| {
        let worker = scope.spawn(|| send("test", true));
        [send("test", true), worker.join().unwrap()]
    });
    for (status, body) in replies {
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body.unwrap().as_ref(), b"Disk already exists");
    }
    let (status, body) = send("former", false);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body.unwrap().as_ref(), b"Volume name changed");
    assert_eq!(state.db.write().total_changes(), before);
    assert!(events.try_recv().is_err());
}
