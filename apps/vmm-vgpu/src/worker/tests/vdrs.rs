use super::*;
use std::cell::Cell;

fn cfg(vm: u64) -> Config {
    Config::parse_vdrs(&format!("{vm}@42:/private/{vm}")).unwrap()
}

#[test]
fn validate_dynamic_plan_before_adapter_selection() {
    for s in [
        "1:/x",
        "1@0:/x",
        "0@42:/x",
        "1@42:relative",
        "1@42:20:32800:cap:/x",
    ] {
        assert!(Config::parse_vdrs(s).is_err());
    }
    assert!(reserve(PAYLOAD - 1, &[cfg(1)]).is_err());
    assert!(reserve(PAYLOAD, &[cfg(1), cfg(1)]).is_err());
    assert!(reserve(PAYLOAD * 2, &[cfg(1), config(2, Mode::Cap)]).is_err());
    assert!(start(
        [
            "unused",
            "32800",
            "--vdrs",
            "--control",
            "/private/control",
            "1@2:/a"
        ]
        .map(String::from)
        .into_iter()
    )
    .unwrap_err()
    .contains("excludes"));
    let p = reserve(PAYLOAD, &[cfg(1), cfg(2)]).unwrap();
    assert_eq!((p.reserved_bytes(), p.used_bytes()), (0, 0));
}

struct Backing<'a>(&'a Cell<bool>);
impl Drop for Backing<'_> {
    fn drop(&mut self) {
        assert!(self.0.replace(false));
    }
}

#[test]
fn two_live_connections_alternate_bursts_on_one_frame_pool() {
    let (mut a, x) = socket_pair();
    let (mut b, y) = socket_pair();
    let clients = thread::spawn(move || {
        for tag in 1..=4 {
            send(&mut a, tag);
            receive(&mut a, tag);
        }
        for tag in 5..=8 {
            send(&mut b, tag);
            receive(&mut b, tag);
        }
        for tag in 9..=12 {
            send(&mut a, tag);
            send(&mut b, tag + 10);
        }
        for tag in 9..=12 {
            receive(&mut a, tag);
            receive(&mut b, tag + 10);
        }
        drop(a);
        send(&mut b, 23);
        receive(&mut b, 23);
    });
    let mut p = worker_pool(PAYLOAD, true).unwrap();
    let live = Cell::new(false);
    let mut results = BTreeMap::new();
    serve(
        &mut p,
        None,
        vec![cfg(1), cfg(2)],
        vec![x, y],
        0,
        |_| unreachable!(),
        |_| {
            assert!(!live.replace(true));
            Ok(Backing(&live))
        },
        |vm, _, frame| {
            assert!(live.get());
            Ok((invert(frame), vm * 10))
        },
        |m| {
            assert_eq!(
                (
                    m.pool_used,
                    m.pool_reserved,
                    m.discarded,
                    m.vm_generation,
                    m.generation
                ),
                (0, 0, 0, 42, 1)
            );
            assert_eq!(m.reason, "eof");
            assert!(results
                .insert(m.vm, (m.frames, m.delivered, m.gpu_ns))
                .is_none());
        },
    )
    .unwrap();
    clients.join().unwrap();
    assert!(!live.get());
    assert_eq!(results, BTreeMap::from([(1, (8, 8, 80)), (2, (9, 9, 180))]));
    assert_eq!((p.used_bytes(), p.reserved_bytes()), (0, 0));
    for vm in [1, 2] {
        assert!(p.usage(vm).is_err());
    }
}

#[test]
fn failed_render_retires_dynamic_pool() {
    let (mut a, x) = socket_pair();
    send(&mut a, 1);
    let mut p = worker_pool(PAYLOAD, true).unwrap();
    let live = Cell::new(false);
    let err = serve(
        &mut p,
        None,
        vec![cfg(1)],
        vec![x],
        0,
        |_| unreachable!(),
        |_| {
            live.set(true);
            Ok(Backing(&live))
        },
        |_, _, _| Err("render".into()),
        |_| panic!("unexpected release"),
    )
    .unwrap_err();
    assert_eq!(err, "render");
    assert!(!live.get());
    assert_eq!((p.used_bytes(), p.reserved_bytes()), (0, 0));
    assert!(p.register_vdrs(1).is_err());
}

#[test]
fn reconnect_releases_backing_and_starts_new_measurement() {
    let (mut a, x) = socket_pair();
    let (mut b, y) = socket_pair();
    let next = std::sync::Mutex::new(Some(y));
    let clients = thread::spawn(move || {
        send(&mut a, 1);
        receive(&mut a, 1);
        drop(a);
        send(&mut b, 2);
        receive(&mut b, 2);
    });
    let mut p = worker_pool(PAYLOAD, true).unwrap();
    let mut seen = Vec::new();
    serve(
        &mut p,
        None,
        vec![cfg(7)],
        vec![x],
        1,
        move |_| Ok(next.lock().unwrap().take().unwrap()),
        |_| Ok(()),
        |_, _, frame| Ok((invert(frame), frame[0] as u64)),
        |m| {
            seen.push((
                m.vm,
                m.vm_generation,
                m.generation,
                m.gpu_ns,
                m.pool_used,
                m.delivered,
            ))
        },
    )
    .unwrap();
    clients.join().unwrap();
    assert_eq!(seen, [(7, 42, 1, 1, 0, 1), (7, 42, 2, 2, 0, 1)]);
    assert!(p.usage(7).is_err());
}

#[test]
fn full_pool_hands_off_before_idle_client_reads_and_accepts_it_again() {
    // The reader asks for another opcode only after queuing the previous
    // Event::Frame. Synchronize on that boundary, not on socket write timing.
    struct Queued(Box<dyn Read + Send>, usize, Option<SyncSender<()>>);
    impl Read for Queued {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1 == 4 + PIXELS {
                if let Some(tx) = self.2.take() {
                    tx.send(()).unwrap();
                }
            }
            let n = self.0.read(buf)?;
            self.1 += n;
            Ok(n)
        }
    }

    // Hold A's first response inside its writer until B has made progress.
    struct Gate(Box<dyn Write + Send>, Option<mpsc::Receiver<()>>);
    impl Write for Gate {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Some(rx) = self.1.take() {
                rx.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            self.0.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    let (mut a, mut x) = socket_pair();
    let (mut b, mut y) = socket_pair();
    let (busy, started) = mpsc::sync_channel(1);
    let (queued, waiting) = mpsc::sync_channel(1);
    let (resume, gate) = mpsc::sync_channel(1);
    y.reader = Box::new(Queued(y.reader, 0, Some(queued)));
    x.writer = Box::new(Gate(x.writer, Some(gate)));
    let clients = thread::spawn(move || {
        send(&mut a, 1);
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        for tag in [2, 3] {
            send(&mut b, tag);
            receive(&mut b, tag);
        }
        resume.send(()).unwrap();
        receive(&mut a, 1);
        send(&mut a, 4);
        receive(&mut a, 4);
        send(&mut b, 5);
        receive(&mut b, 5);
    });
    let mut pool = worker_pool(PAYLOAD, true).unwrap();
    let live = Cell::new(false);
    let mut order = Vec::new();
    let mut releases = BTreeMap::new();
    serve(
        &mut pool,
        None,
        vec![cfg(1), cfg(2)],
        vec![x, y],
        0,
        |_| unreachable!(),
        |_| {
            assert!(!live.replace(true));
            Ok(Backing(&live))
        },
        |vm, _, frame| {
            assert!(live.get());
            order.push((vm, frame[0]));
            if frame[0] == 1 {
                busy.send(()).unwrap();
                waiting.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            Ok((invert(frame), 10))
        },
        |m| {
            assert_eq!(
                (m.reason, m.discarded, m.pool_used, m.pool_reserved),
                ("eof", 0, 0, 0)
            );
            assert!(releases
                .insert(m.vm, (m.generation, m.frames, m.delivered))
                .is_none());
        },
    )
    .unwrap();
    clients.join().unwrap();
    assert_eq!(order, [(1, 1), (2, 2), (2, 3), (1, 4), (2, 5)]);
    assert_eq!(releases, BTreeMap::from([(1, (1, 2, 2)), (2, (1, 3, 3))]));
    assert!(!live.get());
    assert_eq!((pool.used_bytes(), pool.reserved_bytes()), (0, 0));
    assert_eq!(pool.vdrs_capacity(), Some(PAYLOAD));
    for vm in [1, 2] {
        assert!(pool.usage(vm).is_err());
    }
}

#[test]
fn long_idle_cannot_buy_a_burst_on_return() {
    let mut pool = worker_pool(PAYLOAD, true).unwrap();
    for vm in [1, 2] {
        pool.register_vdrs(vm).unwrap();
    }
    // The returning VM wins ties by ID. Even then it may not run twice
    // before the continuously ready peer receives its next equal-cost turn.
    pool.set_ready(1, true).unwrap();
    let first = pool.dispatch().unwrap().unwrap();
    pool.complete(first, 10).unwrap();
    pool.set_ready(1, false).unwrap();
    pool.set_ready(2, true).unwrap();
    for _ in 0..4096 {
        let t = pool.dispatch().unwrap().unwrap();
        assert_eq!(t.vm(), 2);
        pool.complete(t, 10).unwrap();
    }
    pool.set_ready(1, true).unwrap();
    for expected in [1, 2, 1, 2, 1, 2] {
        let t = pool.dispatch().unwrap().unwrap();
        assert_eq!(t.vm(), expected);
        pool.complete(t, 10).unwrap();
    }
}
