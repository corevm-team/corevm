//! Single-use local inventory before OPEN. No disk session or lease.
use super::*;
use tokio::net::UnixStream;
use tokio::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(2);

fn allowed(uid: u32, pid: Option<i32>) -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    uid == unsafe { libc::geteuid() } && pid.is_some_and(|p| p > 0)
}

pub(super) async fn serve(
    state: Arc<CoreSanState>,
    volume: &str,
    stream: &mut UnixStream,
    mut header: [u8; SanRequestHeader::SIZE],
) {
    // One deadline for the rest of the header, body, lookup and response.
    let deadline = Instant::now() + DEADLINE;
    let lookup_deadline = deadline - Duration::from_millis(100);
    let result = tokio::time::timeout_at(lookup_deadline, async {
        let cred = stream.peer_cred().map_err(|_| SanStatus::ErrLeaseDenied)?;
        if !allowed(cred.uid(), cred.pid()) {
            return Err(SanStatus::ErrLeaseDenied);
        }
        stream
            .read_exact(&mut header[8..])
            .await
            .map_err(|_| SanStatus::ErrProtocol)?;
        let h = SanRequestHeader::from_bytes(&header);
        if h.file_id != 0
            || h.offset != 0
            || h.flags != 0
            || !(1..=INSPECT_LIMIT).contains(&(h.size as usize))
        {
            return Err(SanStatus::ErrProtocol);
        }
        let mut payload = vec![0; h.size as usize];
        stream
            .read_exact(&mut payload)
            .await
            .map_err(|_| SanStatus::ErrProtocol)?;
        let request: InspectRequest =
            serde_json::from_slice(&payload).map_err(|_| SanStatus::ErrProtocol)?;
        if !(1..=6).contains(&request.disks.len())
            || request.disks[0].volume_id != volume
            || request
                .disks
                .iter()
                .enumerate()
                .any(|(i, d)| request.disks[..i].contains(d))
            || serde_json::to_vec(&request).map_err(|_| SanStatus::ErrProtocol)? != payload
        {
            return Err(SanStatus::ErrProtocol);
        }
        tokio::task::spawn_blocking(move || lookup(&state, request, lookup_deadline))
            .await
            .map_err(|_| SanStatus::ErrIo)?
    })
    .await
    .unwrap_or(Err(SanStatus::ErrProtocol));
    // Reserve the final 100 ms for a header-only error on a stalled request.
    let _ = tokio::time::timeout_at(deadline, async {
        match result {
            Ok(bytes) => {
                send_response(stream, SanResponseHeader::ok(bytes.len() as u32), &bytes).await
            }
            Err(status) => send_response(stream, SanResponseHeader::err(status), &[]).await,
        }
    })
    .await;
}

fn lookup(
    state: &CoreSanState,
    request: InspectRequest,
    deadline: Instant,
) -> Result<Vec<u8>, SanStatus> {
    let paths = request
        .disks
        .iter()
        .map(|d| (d.volume_id.as_str(), d.rel_path.as_str()));
    let rows = {
        // A queued spawn_blocking closure can start after its caller timed out.
        if Instant::now() >= deadline {
            return Err(SanStatus::ErrProtocol);
        }
        let mut reader = state.db.try_inspect_read().ok_or(SanStatus::ErrIo)?;
        if Instant::now() >= deadline {
            return Err(SanStatus::ErrProtocol);
        }
        crate::services::local_disk::lookup_batch(&mut reader, &state.node_id, paths)
            .map_err(|_| SanStatus::ErrIo)?
            .ok_or(SanStatus::ErrNotFound)?
    };
    let node_id = rows.first().ok_or(SanStatus::ErrNotFound)?.node_id.clone();
    let disks = rows
        .into_iter()
        .map(|d| InspectedDisk {
            volume_id: d.volume_id,
            rel_path: d.rel_path,
            file_id: d.file_id,
            size_bytes: d.size_bytes,
        })
        .collect();
    let bytes =
        serde_json::to_vec(&InspectReply { node_id, disks }).map_err(|_| SanStatus::ErrIo)?;
    if bytes.len() > INSPECT_LIMIT {
        return Err(SanStatus::ErrProtocol);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;
    const NODE: &str = "11111111-2222-4333-8444-555555555555";
    const A: &str = "aaaaaaaa-2222-4333-8444-555555555555";
    const B: &str = "bbbbbbbb-2222-4333-8444-555555555555";
    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn fixture() -> (Dir, Arc<CoreSanState>) {
        let dir = Dir(std::env::current_dir()
            .unwrap()
            .join(format!(".san-test-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir(&dir.0).unwrap();
        let db = crate::state::DbPool::new(&dir.0.join("test.sqlite")).unwrap();
        {
            let conn = db.write();
            crate::db::init(&conn).unwrap();
            crate::load_or_create_node_id(&conn);
            conn.execute(
                "UPDATE node_settings SET value=?1 WHERE key='node_id'",
                [NODE],
            )
            .unwrap();
            for vol in [A, B] {
                conn.execute(
                    "INSERT INTO volumes(id,name,status) VALUES(?1,?1,'online')",
                    [vol],
                )
                .unwrap();
                conn.execute("INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(?1,?2,'image',9007199254740993)",params![chunk::deterministic_file_id(vol,"image"),vol]).unwrap();
            }
        }
        let state = CoreSanState {
            db,
            node_id: NODE.into(),
            write_tx: crate::engine::push_replicator::channel().0,
            peers: Default::default(),
            config: Default::default(),
            config_path: None,
            receipt_scans: Default::default(),
            disk_writers: Default::default(),
            hostname: String::new(),
            started_at: std::time::Instant::now(),
            quorum_status: std::sync::RwLock::new(QuorumStatus::Active),
            is_leader: Default::default(),
        };
        (dir, Arc::new(state))
    }

    fn payload(vols: &[&str]) -> Vec<u8> {
        serde_json::to_vec(&InspectRequest {
            disks: vols
                .iter()
                .map(|v| InspectPath {
                    volume_id: v.to_string(),
                    rel_path: "image".into(),
                })
                .collect(),
        })
        .unwrap()
    }
    fn header(size: usize) -> SanRequestHeader {
        SanRequestHeader {
            magic: REQUEST_MAGIC,
            cmd: SanCommand::Inspect as u32,
            file_id: 0,
            offset: 0,
            size: size as u32,
            flags: 0,
        }
    }
    async fn call(
        s: &Arc<CoreSanState>,
        h: SanRequestHeader,
        data: &[u8],
        expected: SanStatus,
    ) -> Vec<u8> {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(&h.to_bytes()).await.unwrap();
        client.write_all(data).await.unwrap();
        let task = tokio::spawn(handle_connection(s.clone(), A.into(), server));
        let mut bytes = Vec::new();
        timeout(
            DEADLINE + Duration::from_secs(1),
            client.read_to_end(&mut bytes),
        )
        .await
        .unwrap()
        .unwrap();
        task.await.unwrap().unwrap();
        let size = bytes.len() - SanResponseHeader::SIZE;
        let reply = if expected == SanStatus::Ok {
            SanResponseHeader::ok(size as u32)
        } else {
            assert_eq!(size, 0);
            SanResponseHeader::err(expected)
        };
        assert_eq!(&bytes[..SanResponseHeader::SIZE], &reply.to_bytes());
        bytes.split_off(SanResponseHeader::SIZE)
    }
    #[test]
    fn inspect_pool_skips_busy_first_and_wraps() {
        let (_dir, s) = fixture();
        let data = payload(&[A, B]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // One complete round puts the cursor back at the first held reader.
        let mut held: Vec<_> = (0..crate::state::READ_POOL_SIZE)
            .map(|_| s.db.read())
            .collect();
        drop(held.pop().unwrap());
        let reply = rt.block_on(call(&s, header(data.len()), &data, SanStatus::Ok));
        let result: InspectReply = serde_json::from_slice(&reply).unwrap();
        assert_eq!(result.disks.len(), 2);
        // Reclaim the last slot and leave only slot 0 free behind the cursor.
        held.push(s.db.try_inspect_read().unwrap());
        drop(held.remove(0));
        rt.block_on(call(&s, header(data.len()), &data, SanStatus::Ok));
    }

    #[test]
    fn inspect_pool_full_returns_io_and_recovers() {
        let (_dir, s) = fixture();
        let data = payload(&[A]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let held: Vec<_> = (0..crate::state::READ_POOL_SIZE)
            .map(|_| s.db.read())
            .collect();
        rt.block_on(call(&s, header(data.len()), &data, SanStatus::ErrIo));
        // Distinguish an expired job from a pool miss: check before acquisition.
        let request = serde_json::from_slice(&data).unwrap();
        assert_eq!(
            lookup(&s, request, Instant::now()),
            Err(SanStatus::ErrProtocol)
        );
        drop(held);
        let expired = serde_json::from_slice(&data).unwrap();
        assert_eq!(
            lookup(&s, expired, Instant::now()),
            Err(SanStatus::ErrProtocol)
        );
        rt.block_on(call(&s, header(data.len()), &data, SanStatus::Ok));
    }

    #[tokio::test]
    async fn ordered_single_use_without_lease() {
        let (_dir, s) = fixture();
        let before = s.db.write().total_changes();
        let data = payload(&[A, B]);
        let bytes = call(&s, header(data.len()), &data, SanStatus::Ok).await;
        let reply = InspectReply {
            node_id: NODE.into(),
            disks: [A, B]
                .into_iter()
                .map(|v| InspectedDisk {
                    volume_id: v.into(),
                    rel_path: "image".into(),
                    file_id: chunk::deterministic_file_id(v, "image"),
                    size_bytes: 9007199254740993,
                })
                .collect(),
        };
        assert_eq!(bytes, serde_json::to_vec(&reply).unwrap());
        assert_eq!(before, s.db.write().total_changes());
        assert!(s.disk_writers.is_empty());
        s.db.write()
            .execute("UPDATE volumes SET status='offline' WHERE id=?1", [B])
            .unwrap();
        call(&s, header(data.len()), &data, SanStatus::ErrNotFound).await;
    }

    #[tokio::test]
    async fn rejects_invalid_frames_and_noncanonical_requests() {
        let (_dir, s) = fixture();
        let mut spaced = payload(&[A]);
        spaced.push(b' ');
        for data in [
            payload(&[]),
            payload(&[B, A]),
            payload(&[A, A]),
            spaced,
            b"{".to_vec(),
        ] {
            call(&s, header(data.len()), &data, SanStatus::ErrProtocol).await;
        }
        for h in [
            header(0),
            header(INSPECT_LIMIT + 1),
            SanRequestHeader {
                flags: 1,
                ..header(1)
            },
            SanRequestHeader {
                offset: 1,
                ..header(1)
            },
            SanRequestHeader {
                file_id: 1,
                ..header(1)
            },
        ] {
            call(&s, h, &[], SanStatus::ErrProtocol).await;
        }
    }

    #[tokio::test]
    async fn requires_real_credentials_and_first_command() {
        let (_dir, s) = fixture();
        let uid = unsafe { libc::geteuid() };
        assert!(!allowed(uid.wrapping_add(1), Some(1)));
        for pid in [None, Some(0), Some(-1)] {
            assert!(!allowed(uid, pid));
        }
        let (mut c, server) = tokio::io::duplex(128);
        c.write_all(&header(1).to_bytes()).await.unwrap();
        handle_stream(s.clone(), A.into(), None, server)
            .await
            .unwrap();
        let mut reply = Vec::new();
        c.read_to_end(&mut reply).await.unwrap();
        assert_eq!(
            reply,
            SanResponseHeader::err(SanStatus::ErrProtocol).to_bytes()
        );
        let (mut c, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_connection(s, A.into(), server));
        for (cmd, body) in [
            (SanCommand::Open, &b"image"[..]),
            (SanCommand::Close, &[][..]),
            (SanCommand::Inspect, &[][..]),
        ] {
            let h = SanRequestHeader {
                cmd: cmd as u32,
                ..header(if cmd == SanCommand::Inspect {
                    1
                } else {
                    body.len()
                })
            };
            c.write_all(&h.to_bytes()).await.unwrap();
            c.write_all(body).await.unwrap();
            let mut raw = [0; SanResponseHeader::SIZE];
            c.read_exact(&mut raw).await.unwrap();
            let expected = match cmd {
                SanCommand::Open => SanResponseHeader::ok(8),
                SanCommand::Close => SanResponseHeader::ok(0),
                _ => SanResponseHeader::err(SanStatus::ErrProtocol),
            };
            assert_eq!(raw, expected.to_bytes());
            if cmd == SanCommand::Open {
                assert_eq!(
                    c.read_i64_le().await.unwrap(),
                    chunk::deterministic_file_id(A, "image")
                );
            }
        }
        assert_eq!(
            c.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn bounded_inventory_and_reply() {
        let (_dir, s) = fixture();
        let mut paths = Vec::new();
        for n in 0..7 {
            let path = format!("image-{n}");
            s.db.write()
                .execute(
                    "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(?1,?2,?3,1)",
                    params![chunk::deterministic_file_id(A, &path), A, path],
                )
                .unwrap();
            paths.push(InspectPath {
                volume_id: A.into(),
                rel_path: path,
            });
        }
        let mut req = InspectRequest { disks: paths };
        let seven = serde_json::to_vec(&req).unwrap();
        call(&s, header(seven.len()), &seven, SanStatus::ErrProtocol).await;
        req.disks.pop();
        let six = serde_json::to_vec(&req).unwrap();
        call(&s, header(six.len()), &six, SanStatus::Ok).await;
        // Escaped quotes enlarge the wire payload while paths stay below 4096 bytes.
        for (i, d) in req.disks.iter_mut().enumerate() {
            d.rel_path = format!("{}{}", i, "\"".repeat(2690));
            s.db.write()
                .execute(
                    "INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES(?1,?2,?3,1)",
                    params![chunk::deterministic_file_id(A, &d.rel_path), A, d.rel_path],
                )
                .unwrap();
        }
        let data = serde_json::to_vec(&req).unwrap();
        assert!(data.len() <= INSPECT_LIMIT);
        call(&s, header(data.len()), &data, SanStatus::ErrProtocol).await;
    }

    #[tokio::test]
    async fn partial_body_times_out_and_closes() {
        let (_dir, s) = fixture();
        call(&s, header(30), b"{", SanStatus::ErrProtocol).await;
    }
}
