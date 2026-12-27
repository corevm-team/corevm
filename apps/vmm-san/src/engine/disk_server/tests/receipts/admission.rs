use super::*;
use std::io::{ErrorKind, Read};
use std::os::fd::FromRawFd;
use tokio::time::{timeout, Duration};

// Watch only the temporary fixture's first chunk. A status alone cannot
// distinguish admission failure from a 503 caused by file I/O.
fn watch(path: &std::path::Path, events: u32) -> fs::File {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: check the new descriptor and transfer ownership exactly once.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    let file = unsafe { fs::File::from_raw_fd(fd) };
    // SAFETY: file owns fd and name is NUL-terminated for this call.
    assert!(unsafe { libc::inotify_add_watch(fd, name.as_ptr(), events) } >= 0);
    file
}

async fn closed(file: &mut fs::File) {
    loop {
        match file.read(&mut [0; 256]) {
            Ok(n) if n > 0 => return,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(1)).await
            }
            other => panic!("unexpected watch result: {other:?}"),
        }
    }
}

#[tokio::test]
async fn http_seal_and_verify_share_scan_slot_per_file() {
    let mut p = Pair::new().await;
    let pin = p.seed().await;
    let id = chunk::deterministic_file_id("v", "other");
    p.src
        .db
        .write()
        .execute(
            "INSERT INTO file_map(id,volume_id,rel_path) VALUES (?1,'v','other')",
            [id],
        )
        .unwrap();
    let mut disk = DiskSession::open(&p.src, "v", "other".into()).unwrap();
    disk.write(&p.src, 0, b"other123").unwrap();
    disk.flush(&p.src).unwrap();
    assert_eq!(
        crate::engine::push_replicator::push_pending(
            &p.src,
            &PeerClient::new(SECRET),
            id,
            "target",
            &p.target.url,
            None
        )
        .await
        .unwrap(),
        1
    );
    let mut query = p.query.clone();
    query["file_id"] = json!(id);
    query["rel_path"] = json!("other");
    let other = p.source.post("confirm", &query).await.unwrap();

    let mut first = watch(&p.path(0), libc::IN_CLOSE_NOWRITE);
    let other_path = chunk::chunk_path(p.target_dir.0.to_str().unwrap(), "v", id, 0);
    let mut second = watch(&other_path, libc::IN_CLOSE_NOWRITE);
    // Pause only finish. The real VERIFY owns its slot through this commit.
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    let dst = p.dst.clone();
    let holder = tokio::task::spawn_blocking(move || {
        let _guard = dst.db.write();
        locked.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(15)).unwrap();
    });
    ready.await.unwrap();
    let busy = |op: &str, body: &Value| {
        let req = reqwest::Client::new()
            .post(format!("{}/api/replication/v1/{op}", p.target.url))
            .header(PEER_SECRET_HEADER, SECRET)
            .json(body);
        async move {
            let response = req.send().await.unwrap();
            assert_eq!(response.status().as_u16(), 503);
            assert_eq!(response.text().await.unwrap(), "receipt scan busy");
        }
    };
    timeout(Duration::from_secs(10), async {
        let contenders = async {
            closed(&mut first).await;
            let mut probe = watch(&p.path(0), libc::IN_OPEN | libc::IN_ACCESS);
            let checks = async {
                tokio::join!(busy("seal", &pin["manifest"]), busy("verify", &pin));
                closed(&mut second).await;
                assert_eq!(
                    probe.read(&mut [0; 256]).unwrap_err().kind(),
                    ErrorKind::WouldBlock
                );
                resume.send(()).unwrap();
            };
            let (verified, ()) = tokio::join!(p.target.post("verify", &other), checks);
            assert_eq!(verified.unwrap(), other);
        };
        let (original, ()) = tokio::join!(p.target.post("verify", &pin), contenders);
        assert_eq!(original.unwrap(), pin);
    })
    .await
    .unwrap();
    holder.await.unwrap();
    assert_eq!(p.target.post("seal", &pin["manifest"]).await.unwrap(), pin);
    assert_eq!(p.target.post("verify", &pin).await.unwrap(), pin);
    disk.release(&p.src);
}
