use super::*;
use libcorevm::gpu::{
    booking::{release::Key, Booking},
    cvb1::{Client, Error},
};
use std::os::fd::AsRawFd;

const FIRST: Key = Key {
    process: 17,
    vm: 7,
    vm_generation: 51,
    generation: 1,
};
const LIMIT: Booking = Booking {
    percent: 35,
    bytes: 2 << 30,
};
const TIMEOUT: Duration = Duration::from_secs(3);

#[test]
fn cvb1_exact_bytes_one_pending_and_uncertain_responses() {
    for reply in [
        &b""[..],
        b"OK",
        b"OK\r\n",
        b"ERR unknown\n",
        b"OK\nOK\n",
        &[b'x'; 32],
    ] {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(socket, 17, TIMEOUT).unwrap();
        assert_eq!(client.finish(), Err(Error::NoPending));
        assert_eq!(
            client.begin(
                Key {
                    process: 18,
                    ..FIRST
                },
                LIMIT
            ),
            Err(Error::InvalidInput)
        );
        client.begin(FIRST, LIMIT).unwrap();
        assert_eq!(client.update(FIRST, LIMIT), Err(Error::Pending));
        let mut record = [0; 36];
        peer.read_exact(&mut record).unwrap();
        assert_eq!(
            record,
            [
                67, 86, 66, 49, 7, 0, 0, 0, 0, 0, 0, 0, 51, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 35, 0,
                0, 0, 0, 0, 0, 128, 0, 0, 0, 0
            ]
        );
        peer.write_all(reply).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        assert!(matches!(client.finish(), Err(Error::Unconfirmed(_))));
        assert_eq!(client.begin(FIRST, LIMIT), Err(Error::Closed));
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn cvb1_unanswered_request_expires_without_retry() {
    let (socket, _peer) = UnixStream::pair().unwrap();
    let mut client = Client::new(socket, 17, Duration::from_millis(30)).unwrap();
    assert!(matches!(
        client.update(FIRST, LIMIT),
        Err(Error::Unconfirmed(_))
    ));
    assert_eq!(client.update(FIRST, LIMIT), Err(Error::Closed));
}

#[test]
fn cvb1_unread_ack_stays_with_ended_session_after_reconnect() {
    let cfg = Config::parse("7@51:20:4294967296:cap:/a").unwrap();
    let (mut first, stream) = socket_pair();
    let (mut next, reopen) = socket_pair();
    let reopen = std::sync::Mutex::new(Some(reopen));
    let (socket, worker) = UnixStream::pair().unwrap();
    let fd = socket.as_raw_fd();
    let mut client = Client::new(socket, 17, TIMEOUT).unwrap();
    let control = sessions::Control::new(worker, cfg.limit, std::slice::from_ref(&cfg)).unwrap();
    let (tx, rx) = mpsc::channel();
    let task = thread::spawn(move || {
        let mut pool = Scheduler::new(cfg.limit).unwrap();
        serve(
            &mut pool,
            Some(control),
            vec![cfg],
            vec![stream],
            1,
            move |_| Ok(reopen.lock().unwrap().take().unwrap()),
            |_| Ok(()),
            |_, _, f| Ok((invert(f), 250)),
            |m| tx.send(m).unwrap(),
        )
        .unwrap();
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
    });
    send(&mut first, 1);
    receive(&mut first, 1);
    client.begin(FIRST, LIMIT).unwrap();
    // Wait for the worker's ACK without consuming it. Client owns the live fd.
    let mut ready = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: a single valid pollfd for the duration of this call.
    assert_eq!(unsafe { libc::poll(&mut ready, 1, 3000) }, 1);
    assert_eq!(ready.revents, libc::POLLIN);
    drop(first);
    send(&mut next, 2);
    receive(&mut next, 2);
    let late = rx.recv_timeout(TIMEOUT).unwrap();
    let key = Key {
        generation: 2,
        ..FIRST
    };
    let budget = Booking {
        percent: 15,
        bytes: 1 << 30,
    };
    assert_eq!(client.begin(key, budget), Err(Error::Pending));
    assert_eq!(client.finish(), Ok((FIRST, LIMIT)));
    assert_eq!(client.update(key, budget), Ok((key, budget)));
    drop(next);
    task.join().unwrap();
    let last = rx.recv_timeout(TIMEOUT).unwrap();
    for (m, k, b) in [(late, FIRST, LIMIT), (last, key, budget)] {
        let r = libcorevm::gpu::booking::release::Release::parse(17, &format!("{m}\n"))
            .unwrap()
            .unwrap();
        assert_eq!((r.key, r.percent, r.limit_bytes), (k, b.percent, b.bytes));
    }
}

/// Invoked by the server integration test as a child, with stderr piped.
#[test]
#[ignore = "requires a private COREVM_CVB1_SOCKET listener"]
fn external_cpu_worker() {
    let path = PathBuf::from(std::env::var_os("COREVM_CVB1_SOCKET").expect("control path"));
    assert!(path.is_absolute());
    let pin = socket_identity(&path).unwrap();
    let socket = connect_broker(&path).unwrap();
    assert_eq!(socket_identity(&path).unwrap(), pin);
    let configs = vec![
        Config::parse("1@41:20:4294967296:cap:/a").unwrap(),
        Config::parse("2@42:60:2147483648:weighted:/b").unwrap(),
    ];
    let (mut a, one) = socket_pair();
    let (mut b, two) = socket_pair();
    let (notify, updates) = mpsc::sync_channel(2);
    let mut control = sessions::Control::new(socket, 6 << 30, &configs).unwrap();
    control.fixture_updates = Some(notify);
    let guests = thread::spawn(move || {
        send(&mut a, 11);
        receive(&mut a, 11);
        send(&mut b, 12);
        receive(&mut b, 12);
        for _ in 0..2 {
            updates.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        send(&mut a, 13);
        receive(&mut a, 13);
        send(&mut b, 14);
        receive(&mut b, 14);
    });
    let mut pool = Scheduler::new(6 << 30).unwrap();
    let mut reports = Vec::new();
    let outcome = serve(
        &mut pool,
        Some(control),
        configs,
        vec![one, two],
        0,
        |_| unreachable!(),
        |_| Ok(()),
        |_, _, pixels| Ok((invert(pixels), 1_000_000)),
        |m| reports.push(m),
    );
    guests.join().unwrap();
    outcome.unwrap();
    assert_eq!(reports.len(), 2);
    for m in reports {
        assert_eq!((m.frames, m.delivered, m.discarded), (2, 2, 0));
    }
    assert_eq!((pool.used_bytes(), pool.reserved_bytes()), (0, 0));
}

#[test]
fn server_owned_socket_drives_cpu_child() {
    use libcorevm::gpu::{
        booking::{release::Session, Binding, Reader, Record},
        cvb1::Rejection::*,
    };
    use std::{
        io::BufReader,
        os::unix::{fs::DirBuilderExt, net::UnixListener},
        process::{Command, Stdio},
    };

    struct Lab(PathBuf, Option<std::process::Child>);
    impl Drop for Lab {
        fn drop(&mut self) {
            if let Some(child) = self.1.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = fs::remove_file(self.0.join("ctl"));
            let _ = fs::remove_dir(&self.0);
        }
    }

    let dir = std::env::temp_dir().join(format!("cvb1-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let mut lab = Lab(dir, None);
    let path = lab.0.join("ctl");
    let listener = UnixListener::bind(&path).unwrap();
    lab.1 = Some(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "worker::tests::cvb1::external_cpu_worker",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("COREVM_CVB1_SOCKET", &path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the listener and single pollfd remain live during this call.
    assert_eq!(unsafe { libc::poll(&mut fd, 1, 3000) }, 1);
    let (stream, _) = listener.accept().unwrap();
    let mut broker = Client::new(stream, 17, TIMEOUT).unwrap();
    let a = Key {
        vm: 1,
        vm_generation: 41,
        ..FIRST
    };
    let b = Key {
        vm: 2,
        vm_generation: 42,
        ..FIRST
    };
    for (key, percent, bytes, reason) in [
        (FIRST, 20, 1 << 30, Inactive),
        (Key { generation: 2, ..a }, 20, 1 << 30, StaleGeneration),
        (a, 0, 1 << 30, InvalidBudget),
        (a, 41, 4 << 30, WeightExceeded),
        (a, 20, (4 << 30) + 1, PoolExceeded),
        (a, 20, PAYLOAD - 1, LimitExceeded),
        (a, 20, u64::MAX, Overflow),
    ] {
        assert_eq!(
            broker.update(key, Booking { percent, bytes }),
            Err(Error::Rejected(reason))
        );
    }
    let one = Booking {
        percent: 20,
        bytes: 3 << 30,
    };
    let two = Booking {
        percent: 80,
        bytes: 2 << 30,
    };
    for (key, budget) in [(a, one), (b, two)] {
        assert_eq!(broker.update(key, budget), Ok((key, budget)));
    }
    // Hold control open until the worker has emitted both final reports.
    let child = lab.1.as_mut().unwrap();
    let mut pipe = BufReader::new(child.stderr.take().unwrap());
    let mut reader = Reader::new(Binding {
        host: "lab".into(),
        bdf: "0000:01:00.0".into(),
        inventory_generation: 9,
        process_generation: 17,
        limits: Booking {
            percent: 100,
            bytes: 6 << 30,
        },
    })
    .unwrap();
    let mut sessions = [a, b].map(|key| Session::new(key).unwrap());
    loop {
        match reader.read_next(&mut pipe, &mut sessions).unwrap() {
            Record::Booking(s) => {
                let expected = match s.seq {
                    1..=3 => (80, 6 << 30),
                    4 => (80, 5 << 30),
                    5..=7 => (100, 5 << 30),
                    _ => panic!("unexpected booking"),
                };
                assert_eq!((s.booked.percent, s.booked.bytes), expected);
            }
            Record::Released(_) => (),
            Record::Eof { last } => {
                assert_eq!(last.unwrap().seq, 7);
                break;
            }
        }
    }
    assert!(child.wait().unwrap().success());
    lab.1.take();
    for (session, budget) in sessions.iter().zip([one, two]) {
        let r = session.final_report().unwrap();
        assert_eq!(
            (r.percent, r.limit_bytes, r.delivered, r.discarded),
            (budget.percent, budget.bytes, 2, 0)
        );
    }
}
