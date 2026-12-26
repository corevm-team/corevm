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
