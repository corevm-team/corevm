use super::*;
use libcorevm::gpu::ffi::broker::{corevm_gpu_cvg1_plan, Budget, PREFIX_BYTES};
use std::os::unix::{fs::DirBuilderExt, net::UnixListener};

fn budget(handle: u64, generation: u64, percent: u32, limit_bytes: u64, mode: u32) -> Budget {
    Budget {
        handle,
        generation,
        percent,
        limit_bytes,
        mode,
    }
}

#[test]
fn abi_rejects_whole_plan_without_partial_output() {
    let a = budget(1, 11, 20, PAYLOAD, 0);
    let b = budget(2, 12, 80, PAYLOAD, 1);
    for (second, code) in [
        (Budget { handle: 1, ..b }, -17),
        (Budget { generation: 0, ..b }, -16),
        (Budget { percent: 81, ..b }, -18),
        (Budget { percent: 0, ..b }, -16),
        (Budget { percent: 257, ..b }, -16),
        (Budget { mode: 2, ..b }, -16),
        (
            Budget {
                limit_bytes: PAYLOAD - 1,
                ..b
            },
            -20,
        ),
        (
            Budget {
                limit_bytes: PAYLOAD + 1,
                ..b
            },
            -19,
        ),
        (
            Budget {
                limit_bytes: u64::MAX,
                ..b
            },
            -21,
        ),
    ] {
        let mut out = [[0xab; PREFIX_BYTES]; 2];
        assert_eq!(
            unsafe { corevm_gpu_cvg1_plan(2 * PAYLOAD, [a, second].as_ptr(), 2, out.as_mut_ptr()) },
            code
        );
        assert_eq!(out, [[0xab; PREFIX_BYTES]; 2]);
    }
    assert!(Config::parse("1@0:20:4294967296:cap:/vm").is_err());
}

#[test]
fn two_broker_listeners_preserve_changed_ffi_budgets_and_generations() {
    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("cvg-plan-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let dir = Dir(dir);
    for records in [
        [budget(1, 11, 20, 4 << 30, 1), budget(2, 12, 80, 2 << 30, 0)],
        [budget(1, 21, 65, 5 << 30, 0), budget(2, 22, 35, 1 << 30, 1)],
        [budget(1, 31, 1, PAYLOAD, 1), budget(2, 32, 99, PAYLOAD, 1)],
        // Reorder the same handles. Neither budget nor routing may be
        // inferred from a row index. Exercise full-width decimal values.
        [
            budget(2, u64::MAX - 1, 43, PAYLOAD, 0),
            budget(1, u64::MAX, 57, u64::MAX - PAYLOAD, 1),
        ],
    ] {
        let capacity = records.iter().map(|r| r.limit_bytes).sum();
        let mut prefixes = [[0; PREFIX_BYTES]; 2];
        assert_eq!(
            unsafe { corevm_gpu_cvg1_plan(capacity, records.as_ptr(), 2, prefixes.as_mut_ptr()) },
            0
        );
        // Retry with a changed generation and one excess unit. A rejected
        // plan must not even partially replace the valid prefix array.
        let original = prefixes;
        for (extra_percent, extra_byte, code) in [
            (1, 0, -18),
            (0, 1, if capacity == u64::MAX { -21 } else { -19 }),
        ] {
            let mut next = records;
            next[0].generation += 1;
            next[0].percent += extra_percent;
            next[0].limit_bytes += extra_byte;
            assert_eq!(
                unsafe { corevm_gpu_cvg1_plan(capacity, next.as_ptr(), 2, prefixes.as_mut_ptr()) },
                code
            );
            assert_eq!(prefixes, original);
        }
        let mut configs = Vec::new();
        let mut channels = Vec::new();
        let mut peers = Vec::new();
        let mut listeners = Vec::new();
        let (a_tx, a_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();
        for ((row, r), (tx, rx)) in prefixes
            .iter()
            .zip(records)
            .zip([(a_tx, b_rx), (b_tx, a_rx)])
        {
            let prefix = std::ffi::CStr::from_bytes_until_nul(row)
                .unwrap()
                .to_str()
                .unwrap();
            let path = dir.0.join(format!("{:x}", r.generation));
            let c = Config::parse(&format!("{prefix}{}", path.display())).unwrap();
            assert_eq!(
                (
                    c.vm,
                    c.epoch,
                    c.percent as u32,
                    c.limit,
                    c.mode == Mode::Cap
                ),
                (
                    r.handle,
                    Some(r.generation),
                    r.percent,
                    r.limit_bytes,
                    r.mode == 1
                )
            );
            let listener = UnixListener::bind(&path).unwrap();
            channels.push(pinned(&c, endpoint(&c).unwrap()).unwrap());
            let (mut client, _) = listener.accept().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            listeners.push(listener);
            configs.push(c);
            peers.push(thread::spawn(move || {
                let start = Instant::now();
                for i in 0..8 {
                    send(&mut client, r.handle as u8 * 32 + i);
                }
                for i in 0..8 {
                    receive(&mut client, r.handle as u8 * 32 + i);
                }
                if r.mode == 1 {
                    assert!(start.elapsed() >= interval(20_000, r.percent as u8).unwrap() * 8);
                }
                // Keep both sessions live until both sets of replies arrived.
                tx.send(()).unwrap();
                rx.recv_timeout(Duration::from_secs(3)).unwrap();
                client.shutdown(Shutdown::Write).unwrap();
                assert_eq!(client.read(&mut [0]).unwrap(), 0);
            }));
        }
        let policy = reserve(capacity, &configs).unwrap();
        assert_eq!(policy.reserved_bytes(), capacity);
        for r in records {
            let usage = policy.usage(r.handle).unwrap();
            assert_eq!(
                (usage.limit_bytes, usage.weight as u32),
                (r.limit_bytes, r.percent)
            );
        }
        let mut pool = Scheduler::new(capacity).unwrap();
        let mut ended = Vec::new();
        serve(
            &mut pool,
            None,
            configs,
            channels,
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |vm, _, f| {
                assert_eq!(u64::from(f[0] / 32), vm);
                Ok((invert(f), 20_000))
            },
            |m| ended.push(m),
        )
        .unwrap();
        for peer in peers {
            peer.join().unwrap();
        }
        assert_eq!(ended.len(), 2);
        // Writer completion order may differ from the ledger release order.
        ended.sort_by_key(|m| std::cmp::Reverse(m.pool_used));
        let remaining = records.iter().find(|r| r.handle != ended[0].vm).unwrap();
        assert_eq!(
            (ended[0].pool_used, ended[0].pool_reserved),
            (PAYLOAD, remaining.limit_bytes)
        );
        assert_eq!((ended[1].pool_used, ended[1].pool_reserved), (0, 0));
        assert_eq!(ended[1].vm, remaining.handle);
        for m in ended {
            let record = records.iter().find(|r| r.handle == m.vm).unwrap();
            assert_eq!(
                (u32::from(m.percent), m.limit_bytes),
                (record.percent, record.limit_bytes)
            );
            assert_eq!(
                (m.vm_generation, m.generation, m.frames, m.gpu_ns),
                (record.generation, 1, 8, 160_000)
            );
        }
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
    }
}

// Deterministic two-queue simulation. Measured service is synthetic and
// unequal. Include the last cooldown when checking completed cap windows.
#[test]
fn measured_service_shares_caps_and_idle_time() {
    for (mode, weights, wait) in [
        (Mode::Weighted, [20, 80], [0, 0]),
        (Mode::Weighted, [65, 35], [0, 0]),
        (Mode::Weighted, [20, 80], [3000, 0]),
        (Mode::Cap, [20, 40], [0, 0]),
        (Mode::Cap, [35, 55], [2000, 3000]),
    ] {
        let mut pool = Scheduler::new(6 << 30).unwrap();
        let mut due = [0u64; 2];
        let mut busy = [0u64; 2];
        let mut now = 0;
        for i in 0..2 {
            pool.register(i as u64, weights[i], (4 - i as u64 * 2) << 30)
                .unwrap();
        }
        for _ in 0..20_000 {
            now = now.max(*due.iter().min().unwrap());
            for i in 0..2 {
                pool.set_ready(i as u64, now >= due[i]).unwrap();
            }
            let ticket = pool.dispatch().unwrap().unwrap();
            let i = ticket.vm() as usize;
            let ns = [100, 200][i];
            let period = if mode == Mode::Cap {
                interval(ns, weights[i]).unwrap().as_nanos() as u64
            } else {
                ns
            };
            due[i] = now + period + wait[i];
            now += ns;
            busy[i] += ns;
            pool.complete(ticket, ns).unwrap();
        }
        let elapsed = if mode == Mode::Cap {
            now.max(due[0]).max(due[1])
        } else {
            now
        };
        let total = busy[0] + busy[1];
        assert!(total <= elapsed);
        for i in 0..2 {
            assert_eq!(pool.usage(i as u64).unwrap().gpu_ns, busy[i] as u128);
            if mode == Mode::Cap {
                assert!(busy[i] * 100 <= elapsed * u64::from(weights[i]));
            } else if wait == [0, 0] {
                assert!((busy[i] * 100).abs_diff(total * u64::from(weights[i])) <= 200 * 100);
            }
        }
        if mode == Mode::Weighted {
            assert_eq!(elapsed, total);
            if wait[0] != 0 {
                assert!(busy[0] * 100 < total * 5);
            }
        } else if wait == [0, 0] {
            assert!(total * 100 >= elapsed * 59);
        } else {
            assert!(total * 100 < elapsed * 15);
        }
        eprintln!("synthetic mode={mode:?} weights={weights:?} wait_ns={wait:?} busy_ns={busy:?} elapsed_ns={elapsed} utilization_bp={}",total*10000/elapsed);
    }
}

// Wall-clock complement to the deterministic scheduler test. Queue starvation
// and OS wakeup delays are real here. Report shares only during overlap.
#[test]
fn concurrent_socket_load() {
    const N: u8 = 64;
    let service = [Duration::from_micros(300), Duration::from_micros(600)];
    for (mode, weights, wait) in [
        (Mode::Weighted, [20, 80], [0, 0]),
        (Mode::Weighted, [65, 35], [0, 0]),
        (Mode::Weighted, [20, 80], [3000, 0]),
        (Mode::Cap, [20, 40], [0, 0]),
        (Mode::Cap, [35, 55], [2000, 3000]),
    ] {
        let mut clients = Vec::new();
        let mut streams = Vec::new();
        let mut configs = Vec::new();
        for i in 0..2 {
            let mut cfg = config(i as u64 + 1, mode);
            cfg.percent = weights[i];
            cfg.limit = [4 << 30, 2 << 30][i];
            configs.push(cfg);
            let (mut client, channel) = socket_pair();
            streams.push(channel);
            let tag = move |k: u8| k + 100 * i as u8;
            let depth = if wait[i] > 0 { 1 } else { 4 };
            let submitted = Instant::now();
            for k in 0..depth {
                send(&mut client, tag(k));
            }
            clients.push(thread::spawn(move || {
                for k in 0..N {
                    receive(&mut client, tag(k));
                    if mode == Mode::Cap {
                        let period = interval(service[i].as_nanos() as u64, weights[i]).unwrap();
                        assert!(submitted.elapsed() >= period * (u32::from(k) + 1));
                    }
                    if k + depth < N {
                        thread::sleep(Duration::from_micros(wait[i]));
                        send(&mut client, tag(k + depth));
                    }
                }
                Instant::now()
            }));
        }
        let mut trace = Vec::new();
        let mut pool = Scheduler::new(6 << 30).unwrap();
        serve(
            &mut pool,
            None,
            configs,
            streams,
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |vm, _, frame| {
                let i = vm as usize - 1;
                trace.push((i, Instant::now()));
                thread::sleep(service[i]);
                Ok((invert(frame), service[i].as_nanos() as u64))
            },
            |m| assert_eq!(m.frames, u64::from(N)),
        )
        .unwrap();
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
        let ends: Vec<_> = clients.into_iter().map(|t| t.join().unwrap()).collect();
        let mut first = trace[0].1;
        let mut last = *ends.iter().min().unwrap();
        for i in 0..2 {
            let times: Vec<_> = trace
                .iter()
                .filter_map(|&(id, t)| (id == i).then_some(t))
                .collect();
            assert_eq!(times.len(), N as usize);
            first = first.max(times[0]);
            last = last.min(times[times.len() - 1]);
        }
        assert!(first < last, "no overlapping requests");
        let mut busy = [0u128; 2];
        for &(i, t) in &trace {
            if first <= t && t < last {
                busy[i] += service[i].as_nanos();
            }
        }
        let elapsed = (last - first).as_nanos();
        let total = busy[0] + busy[1];
        assert!(total <= elapsed);
        eprintln!("socket mode={mode:?} weights={weights:?} wait_us={wait:?} busy_ns={busy:?} elapsed_ns={elapsed} utilization_bp={} first_share_bp={}",total*10000/elapsed,busy[0]*10000/total);
    }
}

#[test]
fn live_change_is_atomic_and_preserves_service() {
    use libcorevm::gpu::scheduler::Error;
    let mut pool = Scheduler::new(u64::MAX).unwrap();
    pool.register(1, 20, 2 * PAYLOAD).unwrap();
    pool.register(2, 70, PAYLOAD).unwrap();
    let allocation = pool.allocate(1, PAYLOAD).unwrap();
    pool.set_ready(1, true).unwrap();
    let t = pool.dispatch().unwrap().unwrap();
    assert_eq!(pool.reconfigure(1, 10, PAYLOAD), Err(Error::Busy));
    pool.complete(t, 17).unwrap();
    let before = pool.usage(1).unwrap();
    for (pct, limit, error) in [
        (25, PAYLOAD - 1, Error::LimitExceeded),
        (31, PAYLOAD, Error::WeightExceeded),
        (25, u64::MAX, Error::Overflow),
    ] {
        assert_eq!(pool.reconfigure(1, pct, limit), Err(error));
        assert_eq!(pool.usage(1).unwrap(), before);
        assert_eq!(
            (pool.reserved_bytes(), pool.used_bytes()),
            (3 * PAYLOAD, PAYLOAD)
        );
    }
    pool.reconfigure(1, 30, PAYLOAD).unwrap();
    assert_eq!(pool.usage(1).unwrap().gpu_ns, 17);
    assert_eq!(pool.reserved_bytes(), 2 * PAYLOAD);
    assert_eq!(pool.allocate(1, 1), Err(Error::LimitExceeded));
    pool.free(1, allocation).unwrap();
}

#[test]
fn live_broker_updates_are_generation_bound() {
    use libcorevm::gpu::{
        booking::{release::Key, Booking},
        cvb1::{Client, Error::Rejected, Rejection::*},
    };
    use std::sync::Mutex;
    let mut a = config(1, Mode::Cap);
    a.epoch = Some(41);
    let mut b = config(2, Mode::Weighted);
    b.epoch = Some(42);
    b.percent = 60;
    b.limit = 2 << 30;
    let configs = vec![a, b];
    let capacity = 6 << 30;
    let (mut client, one) = socket_pair();
    let (mut other, two) = socket_pair();
    let (mut next, new_one) = socket_pair();
    let (unused, new_two) = socket_pair();
    drop(unused);
    let slots = Mutex::new(BTreeMap::from([(1, new_one), (2, new_two)]));
    let (broker, stream) = UnixStream::pair().unwrap();
    let mut broker = Client::new(broker, 17, Duration::from_secs(3)).unwrap();
    let control = sessions::Control::new(stream, capacity, &configs).unwrap();
    let worker = thread::spawn(move || {
        let mut pool = Scheduler::new(capacity).unwrap();
        let mut reports = Vec::new();
        serve(
            &mut pool,
            Some(control),
            configs,
            vec![one, two],
            1,
            move |cfg| Ok(slots.lock().unwrap().remove(&cfg.vm).unwrap()),
            |_| Ok(()),
            |_, _, f| Ok((invert(f), 1_000_000)),
            |m| reports.push(m),
        )
        .unwrap();
        assert_eq!((pool.used_bytes(), pool.reserved_bytes()), (0, 0));
        reports
    });
    let mut update = |vm,
                      vm_generation,
                      generation,
                      percent,
                      bytes,
                      expected: Result<(), libcorevm::gpu::cvb1::Error>| {
        let key = Key {
            process: 17,
            vm,
            vm_generation,
            generation,
        };
        let budget = Booking { percent, bytes };
        assert_eq!(broker.update(key, budget), expected.map(|()| (key, budget)));
    };
    send(&mut client, 11);
    receive(&mut client, 11);
    // A configured but not yet active peer retains its admission headroom.
    update(1, 41, 1, 41, 3 << 30, Err(Rejected(WeightExceeded)));
    update(1, 41, 1, 30, (4 << 30) + 1, Err(Rejected(PoolExceeded)));
    send(&mut other, 12);
    receive(&mut other, 12);
    update(1, 41, 1, 10, 3 << 30, Ok(()));
    update(2, 42, 1, 90, 3 << 30, Ok(()));
    update(1, 41, 1, 5, PAYLOAD - 1, Err(Rejected(LimitExceeded)));
    update(1, 41, 1, 11, PAYLOAD, Err(Rejected(WeightExceeded)));
    update(1, 41, 1, 5, (3 << 30) + 1, Err(Rejected(PoolExceeded)));
    update(1, 40, 1, 1, PAYLOAD, Err(Rejected(StaleGeneration)));
    let start = Instant::now();
    for tag in 13..16 {
        send(&mut client, tag);
        receive(&mut client, tag);
    }
    assert!(start.elapsed() >= Duration::from_millis(30));
    drop(client);
    send(&mut next, 16);
    receive(&mut next, 16);
    update(1, 41, 1, 2, PAYLOAD, Err(Rejected(StaleGeneration)));
    update(1, 41, 2, 10, PAYLOAD, Ok(()));
    update(1, 41, 2, 1, PAYLOAD - 1, Err(Rejected(LimitExceeded)));
    send(&mut next, 17);
    receive(&mut next, 17);
    drop((next, other));
    let reports = worker.join().unwrap();
    assert_eq!(reports.len(), 3);
    for m in reports {
        let expected = match (m.vm, m.generation) {
            (1, 1) => (10, 3 << 30, 4_000_000),
            (1, 2) => (10, PAYLOAD, 2_000_000),
            (2, 1) => (90, 3 << 30, 1_000_000),
            _ => panic!("unexpected generation"),
        };
        assert_eq!((m.percent, m.limit_bytes, m.gpu_ns), expected);
    }
}

#[test]
fn server_plan_admission_edges() {
    assert_eq!((MAX_SESSIONS, PAYLOAD), (32, 32_800));
    let mut rows = Vec::new();
    for count in 0..=33 {
        let capacity = PAYLOAD * count.max(1);
        let plan = reserve(capacity, &rows);
        if count == 0 || count == 33 {
            assert_eq!(plan.err().unwrap(), "Expected 1..32 sessions");
        } else {
            let pool = plan.unwrap();
            assert_eq!(
                (pool.reserved_bytes(), pool.used_bytes()),
                (capacity, capacity)
            );
            assert!(reserve(capacity - 1, &rows)
                .err()
                .unwrap()
                .ends_with("PoolExceeded"));
        }
        let mut row = config(count + 1, Mode::Weighted);
        row.limit = PAYLOAD;
        row.percent = 1;
        rows.push(row);
    }
    for percent in [0, 1, 100, 101] {
        let mut row = config(1, Mode::Cap);
        row.percent = percent;
        row.limit = PAYLOAD;
        let result = reserve(PAYLOAD, std::slice::from_ref(&row));
        if matches!(percent, 1 | 100) {
            assert_eq!(result.unwrap().usage(1).unwrap().weight, percent);
            row.limit -= 1;
            assert!(reserve(PAYLOAD, &[row])
                .err()
                .unwrap()
                .ends_with("LimitExceeded"));
        } else {
            assert!(result.err().unwrap().ends_with("InvalidBudget"));
        }
    }
}

#[test]
fn vram_only_update_preserves_measured_time_and_pending_cap() {
    let mut cfg = config(1, Mode::Cap);
    cfg.epoch = Some(41);
    let (mut client, stream) = socket_pair();
    let (mut broker, control) = UnixStream::pair().unwrap();
    broker
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut request = broker.try_clone().unwrap();
    let controller =
        sessions::Control::new(control, cfg.limit, std::slice::from_ref(&cfg)).unwrap();
    let worker = thread::spawn(move || {
        let mut pool = Scheduler::new(cfg.limit).unwrap();
        let mut reports = Vec::new();
        serve(
            &mut pool,
            Some(controller),
            vec![cfg],
            vec![stream],
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |_, _, frame| {
                if frame[0] == 1 {
                    // Queue the command during render. The next poll runs after
                    // complete() and after the writer received its deadline.
                    let mut record = b"CVB1".to_vec();
                    record.extend(1u64.to_le_bytes());
                    record.extend(41u64.to_le_bytes());
                    record.extend(1u32.to_le_bytes());
                    record.extend(20u32.to_le_bytes());
                    record.extend((2u64 << 30).to_le_bytes());
                    request.write_all(&record).unwrap();
                    Ok((invert(frame), 100_000_000))
                } else {
                    Ok((invert(frame), 1_000_000))
                }
            },
            |m| reports.push(m),
        )
        .unwrap();
        reports
    });
    let started = Instant::now();
    send(&mut client, 1);
    let mut ack = [0; 3];
    broker.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"OK\n");
    let cooldown = interval(100_000_000, 20).unwrap();
    assert!(
        started.elapsed() < cooldown,
        "update must overlap the pending cap"
    );
    receive(&mut client, 1);
    assert!(started.elapsed() >= cooldown);
    send(&mut client, 2);
    receive(&mut client, 2);
    drop(client);
    let reports = worker.join().unwrap();
    assert_eq!(reports.len(), 1);
    let m = &reports[0];
    assert_eq!(
        (m.percent, m.limit_bytes, m.gpu_ns),
        (20, 2 << 30, 101_000_000)
    );
}
