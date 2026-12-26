//! Exercise the private FFI challenge without creating a VM or exposing new APIs.
use super::*;
use libcorevm::{devices::virtio_gpu::cvg1, gpu::ffi::Error};
use release::{Key, Outcome, Reason, Release, Session};

#[allow(dead_code)]
#[path = "../../../../../libs/libcorevm/src/gpu/ffi/socket.rs"]
mod socket;

#[test]
fn verified_then_abandoned_before_first_guest_frame() {
    let (host, stream) = socket_pair();
    let mut cfg = config(7, Mode::Cap);
    cfg.epoch = Some(51);
    cfg.limit = PAYLOAD;
    cfg.percent = 100;
    let task = thread::spawn(move || {
        let mut pool = Scheduler::new(PAYLOAD).unwrap();
        let mut lines = Vec::new();
        serve(
            &mut pool,
            None,
            vec![cfg],
            vec![stream],
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |_, _, pixels| Ok((invert(pixels), 250)),
            |m| lines.push(format!("{m}\n")),
        )
        .unwrap();
        assert_eq!((pool.used_bytes(), pool.reserved_bytes()), (0, 0));
        pool.register(8, 100, PAYLOAD).unwrap();
        let id = pool.allocate(8, PAYLOAD).unwrap();
        pool.free(8, id).unwrap();
        pool.unregister(8).unwrap();
        assert_eq!(lines.len(), 1);
        lines.pop().unwrap()
    });

    socket::probe(&host, std::process::id() as i32, Duration::from_secs(5)).unwrap();
    drop(host);
    let line = task.join().unwrap();
    let record = Release::parse(10, &line).unwrap().unwrap();
    let key = Key {
        process: 10,
        vm: 7,
        vm_generation: 51,
        generation: 1,
    };
    assert_eq!(record.key, key);
    assert_eq!(record.reason, Reason::Eof);
    // One charged probe, zero guest frames. EOF is not a VM-start receipt.
    assert_eq!(
        (
            record.frames,
            record.delivered,
            record.discarded,
            record.gpu_ns
        ),
        (1, 1, 0, 250)
    );
    assert_eq!((record.pool_used_bytes, record.pool_reserved_bytes), (0, 0));
    let mut session = Session::new(key).unwrap();
    assert_eq!(session.finish(record), Ok(Outcome::Applied));
    assert_eq!(session.finish(record), Ok(Outcome::Duplicate));
    let mut next = Session::new(Key {
        vm_generation: 52,
        ..key
    })
    .unwrap();
    assert_eq!(next.finish(record), Ok(Outcome::Stale));
    assert!(next.final_report().is_none());
}

#[test]
fn never_opened_client_returns_policy_only_after_final_eof() {
    use std::io::{BufRead, BufReader};
    use std::sync::Mutex;

    for (reconnects, gone) in [(0, false), (1, false), (1, true)] {
        let mut idle = config(7, Mode::Cap);
        idle.epoch = Some(51);
        idle.percent = 35;
        idle.limit = 2 << 30;
        let mut live = config(8, Mode::Weighted);
        live.epoch = Some(52);
        live.percent = 65;
        live.limit = PAYLOAD;
        let capacity = idle.limit + live.limit;
        let configs = vec![idle, live];
        let (mut client, stream) = socket_pair();
        let (unused, waiting) = socket_pair();
        let (retry, waiting_again) = socket_pair();
        let (done, final_live) = socket_pair();
        drop(done);
        let (resumed, reopened) = mpsc::channel();
        let slots = Mutex::new(BTreeMap::from([(7, waiting_again), (8, final_live)]));
        let (mut broker, socket) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let control = sessions::Control::new(socket, capacity, &configs).unwrap();
        let worker = thread::spawn(move || {
            let mut pool = Scheduler::new(capacity).unwrap();
            let mut reports = Vec::new();
            let result = serve(
                &mut pool,
                Some(control),
                configs,
                vec![waiting, stream],
                reconnects,
                move |c| {
                    if c.vm == 7 {
                        if gone {
                            return Err("listener gone".into());
                        }
                        resumed.send(()).unwrap();
                    }
                    Ok(slots.lock().unwrap().remove(&c.vm).unwrap())
                },
                |vm| {
                    assert_eq!(vm, 8);
                    Ok(())
                },
                |_, _, pixels| Ok((invert(pixels), 250)),
                |m| reports.push(m),
            );
            if gone {
                assert_eq!(result.unwrap_err(), "vm=7 reconnect: listener gone");
            } else {
                result.unwrap();
            }
            assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
            reports
        });
        let mut replies = BufReader::new(broker.try_clone().unwrap());
        let mut update = |percent: u32, limit: u64| {
            let mut request = b"CVB1".to_vec();
            request.extend(8u64.to_le_bytes());
            request.extend(52u64.to_le_bytes());
            request.extend(1u32.to_le_bytes());
            request.extend(percent.to_le_bytes());
            request.extend(limit.to_le_bytes());
            broker.write_all(&request).unwrap();
            let mut reply = String::new();
            assert!(replies.read_line(&mut reply).unwrap() > 0);
            reply
        };
        send(&mut client, 11);
        receive(&mut client, 11);
        assert_eq!(update(66, PAYLOAD), "ERR WeightExceeded\n");
        assert_eq!(update(65, PAYLOAD + 1), "ERR PoolExceeded\n");
        drop(unused);
        if reconnects == 1 && !gone {
            reopened.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(update(100, capacity), "ERR WeightExceeded\n");
        }
        drop(retry);
        // EOF and control use independent streams. Wait for the worker's ACK.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let reply = update(100, capacity);
            if reply == "OK\n" {
                break;
            }
            assert_eq!(reply, "ERR WeightExceeded\n");
            assert!(
                Instant::now() < deadline,
                "unused plan still holds capacity"
            );
        }
        send(&mut client, 12);
        receive(&mut client, 12);
        drop(client);
        let reports = worker.join().unwrap();
        assert_eq!(reports.len(), 1);
        let m = &reports[0];
        assert_eq!(
            (m.vm, m.frames, m.percent, m.limit_bytes),
            (8, 2, 100, capacity)
        );
    }
}

#[test]
fn lost_control_before_rejected_reconnect_never_opens_unused_key() {
    let configs = [
        Config::parse("7@51:35:2147483648:cap:/idle").unwrap(),
        Config::parse("8@52:65:2147483648:weighted:/live").unwrap(),
    ];
    let (idle, waiting) = socket_pair();
    let (mut live, stream) = socket_pair();
    let (mut broker, socket) = UnixStream::pair().unwrap();
    broker
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let closed = broker.try_clone().unwrap();
    let control = sessions::Control::new(socket, 4 << 30, &configs).unwrap();
    let task = thread::spawn(move || {
        let mut pool = Scheduler::new(4 << 30).unwrap();
        let error = serve(
            &mut pool,
            Some(control),
            configs.to_vec(),
            vec![waiting, stream],
            1,
            move |cfg| {
                assert_eq!(cfg.vm, 7);
                closed.shutdown(Shutdown::Both).unwrap();
                Err("reconnect denied".into())
            },
            |vm| {
                assert_eq!(vm, 8);
                Ok(())
            },
            |_, _, pixels| Ok((invert(pixels), 250)),
            |_| panic!("no session was confirmed closed"),
        )
        .unwrap_err();
        assert_eq!(error, "Broker control disconnected");
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
    });
    send(&mut live, 1);
    receive(&mut live, 1);
    let mut record = b"CVB1".to_vec();
    record.extend(8u64.to_le_bytes());
    record.extend(52u64.to_le_bytes());
    record.extend(1u32.to_le_bytes());
    record.extend(60u32.to_le_bytes());
    record.extend((2u64 << 30).to_le_bytes());
    broker.write_all(&record).unwrap();
    let mut ack = [0; 3];
    broker.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"OK\n");
    drop(idle);
    task.join().unwrap();
    assert_eq!(live.read(&mut [0]).unwrap(), 0);
}
