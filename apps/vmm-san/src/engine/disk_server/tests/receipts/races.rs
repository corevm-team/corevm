use super::*;
use crate::api::receipts::{finish, scan, source_manifest, Request, ScanRequest};
use crate::engine::verified::Generation;
use std::sync::Barrier;

fn disks(test: impl FnOnce(&CoreSanState, &Arc<CoreSanState>, &mut DiskSession, Request)) {
    let (_a, mut src, _rx) = fixture();
    let (_b, mut dst, _ry) = fixture();
    identify(&mut src, "source");
    identify(&mut dst, "target");
    link(&src, "target", "http://target.invalid");
    link(&dst, "source", "http://source.invalid");
    let seed = |state: &CoreSanState| {
        let mut disk = open(state);
        disk.write(state, 0, b"original").unwrap();
        disk.flush(state).unwrap();
        disk
    };
    let mut disk = seed(&src);
    let target = seed(&dst);
    target.release(&dst);
    drop(target);
    let request = serde_json::from_value(json!({"checkpoint_id":"checkpoint-1",
        "source_node":"source","target_node":"target","volume_id":"v",
        "rel_path":"disk","file_id":disk.file_id}))
    .unwrap();
    test(&src, &dst, &mut disk, request);
}

// Pause the worker between its initial snapshot and final publication.
// Joining before assertions also propagates worker errors without sleeping.
fn interleave<T: Send, U: Send>(
    prepare: impl FnOnce() -> T + Send,
    change: impl FnOnce(),
    publish: impl FnOnce(T) -> U + Send,
) -> U {
    let gate = Barrier::new(2);
    std::thread::scope(|s| {
        let worker = s.spawn(|| {
            let input = std::panic::catch_unwind(std::panic::AssertUnwindSafe(prepare));
            gate.wait();
            gate.wait();
            publish(input.unwrap())
        });
        gate.wait();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(change));
        gate.wait();
        result.unwrap();
        worker.join().unwrap()
    })
}

#[test]
fn delayed_seal_cannot_replace_newer_flush() {
    disks(|src, dst, disk, request| {
        let old = source_manifest(src, request.clone()).unwrap().0;
        let mut newer = None;
        let late = interleave(
            || scan(dst, ScanRequest::Seal(&old)),
            || {
                disk.flush(src).unwrap();
                let m = source_manifest(src, request).unwrap().0;
                let initial = scan(dst, ScanRequest::Seal(&m)).unwrap();
                let receipt = finish(dst, m.clone(), None, initial).unwrap().0;
                newer = Some((m, receipt));
            },
            |s| finish(dst, old.clone(), None, s.unwrap()),
        );
        assert!(late.is_err());
        let (m, r) = newer.unwrap();
        let checked = scan(dst, ScanRequest::Verify(&r)).unwrap();
        assert!(finish(dst, m, Some(r), checked).is_ok());
    })
}

#[test]
fn verify_rechecks_the_receipt_after_scanning_unchanged_bytes() {
    disks(|src, dst, disk, request| {
        let m = source_manifest(src, request.clone()).unwrap().0;
        let first = scan(dst, ScanRequest::Seal(&m)).unwrap();
        let old = finish(dst, m.clone(), None, first).unwrap().0;
        let checked = scan(dst, ScanRequest::Verify(&old)).unwrap();
        disk.flush(src).unwrap();
        let fresh = source_manifest(src, request).unwrap().0;
        let second = scan(dst, ScanRequest::Seal(&fresh)).unwrap();
        let current = finish(dst, fresh.clone(), None, second).unwrap().0;
        assert!(finish(dst, m, Some(old), checked).is_err());
        let checked = scan(dst, ScanRequest::Verify(&current)).unwrap();
        assert_eq!(
            finish(dst, fresh, Some(current.clone()), checked)
                .unwrap()
                .0,
            current
        );
    });
}

fn shrink_restore(state: &CoreSanState) {
    state
        .db
        .write()
        .execute_batch(
            "UPDATE file_map SET size_bytes=0;
        UPDATE file_map SET size_bytes=8;",
        )
        .unwrap();
}

#[test]
fn truncate_restore_invalidates_pinned_receipt_and_scan() {
    disks(|src, dst, _, request| {
        let m = source_manifest(src, request).unwrap().0;
        let initial = scan(dst, ScanRequest::Seal(&m)).unwrap();
        let r = finish(dst, m.clone(), None, initial).unwrap().0;
        let late = interleave(
            || scan(dst, ScanRequest::Seal(&m)),
            || shrink_restore(dst),
            |s| finish(dst, m.clone(), None, s.unwrap()),
        );
        assert!(late.is_err());
        assert!(scan(dst, ScanRequest::Verify(&r)).is_err());
    })
}

#[test]
fn zero_write_without_version_bump_invalidates_source_flush() {
    disks(|src, _, disk, request| {
        let id = disk.file_id;
        let stale = interleave(
            || source_manifest(src, request.clone()),
            || {
                chunk::write_chunk_data(&src.db.write(), id, 0, &[0; 8], "v", "source", 8, "")
                    .unwrap();
            },
            |first| {
                first.unwrap();
                source_manifest(src, request.clone())
            },
        );
        assert!(stale.is_err());
        assert!(disk.read(src, 0, 8).is_err());
        assert!(disk.flush(src).is_err());
    })
}

#[test]
fn dirty_flush_cannot_overwrite_concurrent_write() {
    disks(|src, _, disk, _| {
        let id = disk.file_id;
        disk.write(src, 1, b"x").unwrap();
        let result = interleave(
            || (),
            || {
                chunk::write_chunk_data(&src.db.write(), id, 0, b"external", "v", "source", 8, "")
                    .unwrap();
            },
            |_| disk.flush(src),
        );
        assert!(result.is_err());
    })
}

#[test]
fn repair_rejects_truncate_restore_during_fetch() {
    disks(|_, dst, disk, _| {
        let id = chunk::deterministic_chunk_id(disk.file_id, 0);
        let installed = interleave(
            || Generation::load(&dst.db.read(), id),
            || shrink_restore(dst),
            |g| g.unwrap().install(dst, "b", b"original"),
        );
        assert!(installed.is_err());
    })
}

#[test]
fn same_content_repair_requires_fresh_scan() {
    disks(|src, dst, disk, request| {
        let id = chunk::deterministic_chunk_id(disk.file_id, 0);
        let m = source_manifest(src, request).unwrap().0;
        let initial = scan(dst, ScanRequest::Seal(&m)).unwrap();
        let r = finish(dst, m.clone(), None, initial).unwrap().0;
        let late = interleave(
            || scan(dst, ScanRequest::Verify(&r)),
            || {
                let g = Generation::load(&dst.db.read(), id).unwrap();
                g.install(dst, "b", b"original").unwrap();
            },
            |s| finish(dst, m.clone(), Some(r.clone()), s.unwrap()),
        );
        assert!(late.is_err());
        let checked = scan(dst, ScanRequest::Verify(&r)).unwrap();
        assert!(finish(dst, m, Some(r), checked).is_ok());
    })
}

#[test]
fn same_version_metadata_cannot_redirect_confirmed_repair() {
    disks(|src, dst, _, request| {
        let m = source_manifest(src, request).unwrap().0;
        let initial = scan(dst, ScanRequest::Seal(&m)).unwrap();
        let r = finish(dst, m.clone(), None, initial).unwrap().0;
        let result = interleave(
            || scan(dst, ScanRequest::Verify(&r)),
            || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let changed = runtime.block_on(crate::api::chunks::sync_file_meta(
                    source_headers(dst),
                    axum::extract::State(dst.clone()),
                    axum::Json(json!({
                        "volume_id":"v","rel_path":"disk","size_bytes":8,"version":1,
                        "chunk_count":1,"chunk_size_bytes":8,"pending_chunks":[[0,"0".repeat(64)]]
                    })),
                ));
                assert_eq!(changed.unwrap_err().0, axum::http::StatusCode::CONFLICT);
            },
            |s| finish(dst, m.clone(), Some(r.clone()), s.unwrap()),
        );
        assert!(result.is_ok());
    })
}

#[tokio::test]
async fn quorum_change_after_fetch_blocks_normal_repair_publication() {
    let mut p = Pair::new().await;
    p.disk.write(&p.src, 0, b"original").unwrap();
    p.disk.flush(&p.src).unwrap();
    assert_eq!(p.transfer(None).await, 1);
    let id = chunk::deterministic_chunk_id(p.disk.file_id, 0);
    let g = Generation::load(&p.dst.db.read(), id).unwrap();
    let path = p.path(0);
    fs::write(&path, b"damaged!").unwrap();
    assert_eq!(p.dst.db.write().execute(
        "UPDATE chunk_replicas SET state='error' WHERE chunk_id=?1 AND backend_id='b' AND node_id='target'",
        [id]).unwrap(),1);
    let client = PeerClient::new(SECRET);
    for mode in [QuorumStatus::Fenced, QuorumStatus::Sanitizing] {
        let copy = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            g.fetch(&client, &p.dst, "source"),
        )
        .await
        .unwrap()
        .unwrap();
        let before = p.dst.db.write().total_changes();
        *p.dst.quorum_status.write().unwrap() = mode;
        assert_eq!(
            copy.install(&p.dst, &g, "b", false).unwrap_err(),
            "repair fenced"
        );
        assert_eq!(fs::read(&path).unwrap(), b"damaged!");
        let db = p.dst.db.write();
        assert_eq!(db.total_changes(), before);
        let (status, intents): (String, i64) = db
            .query_row(
                "SELECT state,(SELECT COUNT(*) FROM repair_intents_v1) FROM chunk_replicas
            WHERE chunk_id=?1 AND backend_id='b' AND node_id='target'",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "error");
        assert_eq!(intents, 0);
        *p.dst.quorum_status.write().unwrap() = QuorumStatus::Active;
    }
}
