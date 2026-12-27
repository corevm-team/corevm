use super::*;
use std::os::fd::AsRawFd;

// Test exactly these socket descriptions, even with other tests opening FDs.
fn identity(channel: &Channel) -> PathBuf {
    let fd = channel.shutdown.as_ref().unwrap().as_raw_fd();
    fs::read_link(format!("/proc/self/fd/{fd}")).unwrap()
}

fn released(sockets: &[PathBuf]) {
    for entry in fs::read_dir("/proc/self/fd").unwrap().flatten() {
        if let Ok(target) = fs::read_link(entry.path()) {
            assert!(!sockets.contains(&target), "leaked {target:?}");
        }
    }
}

#[test]
fn fatal_boundaries_close_idle_and_active_peers_and_retire_ledger() {
    use libcorevm::gpu::scheduler::Error;
    use std::sync::Arc;
    for failure in [
        "PoolExceeded",
        "LimitExceeded",
        "buffers",
        "render",
        "Invalid GPU output length",
        "MissingMeasurement",
        "Pacing overflow",
    ] {
        let (mut client, stream) = socket_pair();
        let (mut idle, other) = socket_pair();
        let ids = [identity(&stream), identity(&other)];
        send(&mut client, 7);
        let mut cfg = config(1, Mode::Cap);
        cfg.limit = match failure {
            "PoolExceeded" => (8 << 30) + 1,
            "LimitExceeded" => PAYLOAD - 1,
            _ => 1 << 30,
        };
        let mut pool = Scheduler::new(8 << 30).unwrap();
        let resource = Arc::new(());
        let err = serve(
            &mut pool,
            None,
            vec![cfg, config(2, Mode::Weighted)],
            vec![stream, other],
            0,
            |_| unreachable!(),
            |_| {
                if failure == "buffers" {
                    Err(failure.into())
                } else {
                    Ok(resource.clone())
                }
            },
            |_, _, f| match failure {
                "render" => Err(failure.into()),
                "Invalid GPU output length" => Ok((vec![], 1)),
                "MissingMeasurement" => Ok((invert(f), 0)),
                "Pacing overflow" => Ok((invert(f), u64::MAX)),
                _ => panic!("unexpected submission"),
            },
            |_| panic!("unexpected success"),
        )
        .unwrap_err();
        assert!(err.contains(failure), "{err}");
        assert_eq!(Arc::strong_count(&resource), 1);
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
        assert_eq!(pool.register(1, 1, PAYLOAD), Err(Error::Closed));
        for peer in [&mut client, &mut idle] {
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
        released(&ids);
    }
}

#[test]
fn abandoned_broker_and_failed_reopen_return_every_descriptor() {
    for wire in [&b""[..], b"CV", b"CVG1partial", b"CVG1"] {
        let (mut client, stream) = socket_pair();
        let id = identity(&stream);
        client.write_all(wire).unwrap();
        let verified = wire == b"CVG1";
        if verified {
            client.write_all(&[5; PIXELS]).unwrap();
        }
        client.shutdown(Shutdown::Write).unwrap();
        let mut pool = Scheduler::new(4 << 30).unwrap();
        let mut releases = 0;
        let error = serve(
            &mut pool,
            None,
            vec![config(1, Mode::Weighted)],
            vec![stream],
            1,
            |_| Err("listener gone".into()),
            |_| {
                assert!(verified);
                Ok(())
            },
            |_, _, f| Ok((invert(f), 100)),
            |m| {
                assert_eq!(m.frames, 1);
                releases += 1;
            },
        )
        .unwrap_err();
        assert!(error.contains("listener gone"));
        assert_eq!(releases, usize::from(verified));
        if verified {
            receive(&mut client, 5);
        }
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
        released(&[id]);
    }
}

#[test]
fn full_listener_fails_promptly_and_drops_prior_connections() {
    use std::os::unix::{fs::DirBuilderExt, net::UnixListener};
    let dir = std::env::temp_dir().join(format!("cvg-full-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = Dir(dir);
    let paths = [dir.0.join("first"), dir.0.join("full")];
    let first = UnixListener::bind(&paths[0]).unwrap();
    let full = UnixListener::bind(&paths[1]).unwrap();
    assert_eq!(unsafe { libc::listen(full.as_raw_fd(), 0) }, 0);
    let queued = connect_broker(&paths[1]).unwrap();
    let channels = paths
        .iter()
        .map(Channel::open)
        .collect::<std::io::Result<Vec<_>>>();
    assert_eq!(
        channels.err().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let (mut peer, _) = first.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    drop(queued);
    drop(full.accept().unwrap());
    assert!(Channel::open(&paths[1]).is_ok());
}

#[test]
fn backend_unwind_interrupts_prior_cooldown_without_reuse() {
    let (mut client, stream) = socket_pair();
    let (mut second, peer) = socket_pair();
    let ids = [identity(&stream), identity(&peer)];
    let mut pool = Scheduler::new(8 << 30).unwrap();
    send(&mut client, 7);
    let start = Instant::now();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        serve(
            &mut pool,
            None,
            vec![config(1, Mode::Cap), config(2, Mode::Weighted)],
            vec![stream, peer],
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |vm, _, f| {
                if vm == 1 {
                    send(&mut second, 8);
                    Ok((invert(f), 2_000_000_000))
                } else {
                    panic!("simulated backend panic");
                }
            },
            |_| unreachable!(),
        )
    }));
    assert_eq!(
        outcome.unwrap_err().downcast_ref::<&str>(),
        Some(&"simulated backend panic")
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
    assert!(pool.register(1, 1, PAYLOAD).is_err());
    released(&ids);
}

#[test]
fn lost_control_mid_record_closes_active_session() {
    let (mut client, stream) = socket_pair();
    let id = identity(&stream);
    let mut cfg = config(1, Mode::Cap);
    cfg.epoch = Some(41);
    let (mut broker, controller) = UnixStream::pair().unwrap();
    let control =
        sessions::Control::new(controller, cfg.limit, std::slice::from_ref(&cfg)).unwrap();
    let mut pool = Scheduler::new(cfg.limit).unwrap();
    let peer = thread::spawn(move || {
        send(&mut client, 7);
        receive(&mut client, 7);
        broker.write_all(b"CVB1").unwrap();
        // An incomplete control request does not stall the data path.
        send(&mut client, 8);
        receive(&mut client, 8);
        drop(broker);
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    });
    let outcome = serve(
        &mut pool,
        Some(control),
        vec![cfg],
        vec![stream],
        0,
        |_| unreachable!(),
        |_| Ok(()),
        |_, _, frame| Ok((invert(frame), 100_000)),
        |_| unreachable!(),
    );
    peer.join().unwrap();
    assert_eq!(outcome.unwrap_err(), "Broker control disconnected");
    assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
    assert!(pool.register(1, 1, PAYLOAD).is_err());
    released(&[id]);
}

#[test]
fn weighted_eof_before_last_write_still_reports_lost_reply() {
    // Force the last write to fail only after the reader has seen EOF and
    // the engine has retired its buffers. No scheduling assumptions.
    struct Buffers(mpsc::Sender<()>);
    impl Drop for Buffers {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    struct LateFailure(mpsc::Receiver<()>);
    impl Write for LateFailure {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            self.0.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let (release, retired) = mpsc::channel();
    let mut wire = b"CVG1".to_vec();
    wire.extend_from_slice(&[9; PIXELS]);
    let channel = Channel {
        reader: Box::new(std::io::Cursor::new(wire)),
        writer: Box::new(LateFailure(retired)),
        shutdown: None,
    };
    let mut pool = Scheduler::new(4 << 30).unwrap();
    let mut reports = Vec::new();
    serve(
        &mut pool,
        None,
        vec![config(9, Mode::Weighted)],
        vec![channel],
        0,
        |_| unreachable!(),
        |_| Ok(Buffers(release.clone())),
        |_, _, f| Ok((invert(f), 500)),
        |m| reports.push(m),
    )
    .unwrap();
    assert_eq!(reports.len(), 1);
    let m = &reports[0];
    assert_eq!(
        (m.reason, m.frames, m.delivered, m.gpu_ns),
        ("write_error", 1, 0, 500)
    );
    assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
}

#[test]
fn exhausted_output_credits_during_policy_update_and_close() {
    // All credits remain held until the broker commits the budget change.
    struct Blocked(mpsc::Receiver<()>);
    impl Write for Blocked {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            self.0.recv_timeout(Duration::from_secs(5)).unwrap();
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut cfg = config(8, Mode::Weighted);
    cfg.epoch = Some(51);
    let capacity = cfg.limit;
    let (mut client, mut channel) = socket_pair();
    let (fail, gate) = mpsc::channel();
    channel.writer = Box::new(Blocked(gate));
    let (ready, full) = mpsc::channel();
    use libcorevm::gpu::{
        booking::{release::Key, Booking},
        cvb1::{Client, Error, Rejection},
    };
    let (broker, stream) = UnixStream::pair().unwrap();
    let mut control_client = Client::new(broker, 10, Duration::from_secs(5)).unwrap();
    let control = sessions::Control::new(stream, capacity, std::slice::from_ref(&cfg)).unwrap();
    let task = thread::spawn(move || {
        let mut pool = Scheduler::new(capacity).unwrap();
        let mut reports = Vec::new();
        let mut count = 0;
        serve(
            &mut pool,
            Some(control),
            vec![cfg],
            vec![channel],
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |_, _, f| {
                count += 1;
                if count == DEPTH {
                    ready.send(()).unwrap();
                }
                Ok((invert(f), 100))
            },
            |m| reports.push(m),
        )
        .unwrap();
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
        // Reuse every byte and every percentage point in the same ledger.
        pool.register(9, 100, capacity).unwrap();
        let id = pool.allocate(9, capacity).unwrap();
        pool.free(9, id).unwrap();
        pool.unregister(9).unwrap();
        reports
    });
    for i in 0..DEPTH {
        send(&mut client, i as u8);
    }
    full.recv_timeout(Duration::from_secs(5)).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let key = Key {
        process: 10,
        vm: 8,
        vm_generation: 51,
        generation: 1,
    };
    let limit = |bytes| Booking { percent: 35, bytes };
    let initial = limit(2 << 30);
    assert_eq!(control_client.update(key, initial), Ok((key, initial)));
    // No output credit has returned. Keep the time share fixed while
    // shrinking to the exact live allocation, then try one byte less.
    let exact = limit(PAYLOAD);
    assert_eq!(control_client.update(key, exact), Ok((key, exact)));
    assert_eq!(
        control_client.update(key, limit(PAYLOAD - 1)),
        Err(Error::Rejected(Rejection::LimitExceeded))
    );
    fail.send(()).unwrap();
    let reports = task.join().unwrap();
    assert_eq!(reports.len(), 1);
    let report = release::Release::parse(10, &format!("{}\n", reports[0]))
        .unwrap()
        .unwrap();
    assert_eq!(report.reason, release::Reason::WriteError);
    assert_eq!(
        (report.frames, report.delivered, report.gpu_ns),
        (DEPTH as u64, 0, 100 * DEPTH as u128)
    );
    assert_eq!((report.percent, report.limit_bytes), (35, PAYLOAD));
    assert_eq!((report.pool_used_bytes, report.pool_reserved_bytes), (0, 0));
}
