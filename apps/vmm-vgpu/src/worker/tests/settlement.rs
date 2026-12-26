//! Consumer contract tests. No production server or registry access.
use super::*;
use sessions::Metrics;

use release::{Error, Key, Outcome, Release, Session};

fn decode(process: u64, m: &Metrics) -> Release {
    Release::parse(process, &format!("{m}\n")).unwrap().unwrap()
}

#[test]
fn delayed_release_cannot_retire_reused_vm_handle() {
    // Capture a real final report, but defer its consumption until the
    // replacement has already completed its first request.
    let mut old = config(7, Mode::Weighted);
    old.epoch = Some(51);
    let (mut client, stream) = socket_pair();
    send(&mut client, 11);
    client.shutdown(Shutdown::Write).unwrap();
    let mut held = None;
    let mut pool = Scheduler::new(old.limit).unwrap();
    serve(
        &mut pool,
        None,
        vec![old],
        vec![stream],
        0,
        |_| unreachable!(),
        |_| Ok(()),
        |_, _, f| Ok((invert(f), 250)),
        |m| assert!(held.replace(m).is_none()),
    )
    .unwrap();
    receive(&mut client, 11);
    let late = held.unwrap();
    let queued = decode(10, &late);
    assert_eq!(
        queued.key,
        Key {
            process: 10,
            vm: 7,
            vm_generation: 51,
            generation: 1
        }
    );
    assert_eq!(
        (late.percent, late.limit_bytes, late.delivered),
        (20, 4 << 30, 1)
    );
    assert_eq!((late.pool_reserved, late.pool_used), (0, 0));

    let mut replacement = config(7, Mode::Cap);
    replacement.epoch = Some(52);
    replacement.percent = 35;
    replacement.limit = 2 << 30;
    let (mut client, stream) = socket_pair();
    let task = thread::spawn(move || {
        let mut pool = Scheduler::new(replacement.limit).unwrap();
        let mut report = None;
        serve(
            &mut pool,
            None,
            vec![replacement],
            vec![stream],
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |_, _, f| Ok((invert(f), 350)),
            |m| assert!(report.replace(m).is_none()),
        )
        .unwrap();
        report.unwrap()
    });
    send(&mut client, 21);
    receive(&mut client, 21);

    let mut active = Session::new(Key {
        process: 11,
        vm: 7,
        vm_generation: 52,
        generation: 1,
    })
    .unwrap();
    assert_eq!(active.finish(queued), Ok(Outcome::Stale));
    assert_eq!(active.finish(decode(11, &late)), Ok(Outcome::Stale));
    assert!(active.final_report().is_none());
    send(&mut client, 22);
    receive(&mut client, 22);
    drop(client);
    let end = task.join().unwrap();
    assert_eq!(
        (end.frames, end.delivered, end.gpu_ns, end.reason),
        (2, 2, 700, "eof")
    );
    assert_eq!((end.percent, end.limit_bytes), (35, 2 << 30));
    assert_eq!((end.pool_reserved, end.pool_used), (0, 0));
    assert_eq!(active.finish(decode(10, &end)), Ok(Outcome::Stale));
    let current = decode(11, &end);
    assert_eq!(active.finish(current), Ok(Outcome::Applied));
    assert_eq!(active.finish(current), Ok(Outcome::Duplicate));
    assert_eq!(active.finish(queued), Ok(Outcome::Stale));
    assert_eq!(active.final_report(), Some(&current));
}

// Each dispatch consumes the same synthetic 300 ns. All three weights
// divide 300, so normalized service increments are exact in fixed point.
#[test]
fn bounded_wait_during_joins_idle_and_reentry() {
    const WEIGHT: [u8; 3] = [10, 30, 60];
    const LIMIT: [u64; 3] = [PAYLOAD, 1 << 30, 3 << 30];
    const Q: u64 = 300;
    let mut pool = Scheduler::new(LIMIT.iter().sum()).unwrap();
    let mut allocations = [None; 3];
    let mut wait = [0u64; 3];
    let mut peak = [0u64; 3];
    let mut now = 0;
    for (phase, ready) in [
        [true, false, false],
        [true, true, false],
        [true, true, true],
        [true, false, true],
        [true, true, true],
        [false, true, true],
        [true, true, true],
    ]
    .into_iter()
    .enumerate()
    {
        for i in 0..3 {
            let vm = i as u64 + 1;
            if ready[i] && allocations[i].is_none() {
                pool.register(vm, WEIGHT[i], LIMIT[i]).unwrap();
                allocations[i] = Some(pool.allocate(vm, PAYLOAD).unwrap());
            }
            if allocations[i].is_some() {
                pool.set_ready(vm, ready[i]).unwrap();
                let usage = pool.usage(vm).unwrap();
                assert_eq!((usage.limit_bytes, usage.used_bytes), (LIMIT[i], PAYLOAD));
            }
            if !ready[i] {
                wait[i] = 0;
            }
        }
        let mut count = [0u64; 3];
        for _ in 0..1260 {
            let ticket = pool.dispatch().unwrap().unwrap();
            let chosen = ticket.vm() as usize - 1;
            assert!(ready[chosen]);
            count[chosen] += 1;
            pool.complete(ticket, Q).unwrap();
            now += Q;
            for i in 0..3 {
                if ready[i] && chosen != i {
                    wait[i] += Q;
                    peak[i] = peak[i].max(wait[i]);
                    // Include the unfinished tail at phase boundaries.
                    let bound: u64 = (0..3)
                        .filter(|&j| j != i)
                        .map(|j| u64::from(WEIGHT[j] / WEIGHT[i]) + 1)
                        .sum();
                    assert!(wait[i] <= bound * Q, "phase={phase} vm={i} wait={wait:?}");
                } else {
                    wait[i] = 0;
                }
            }
        }
        let total: u64 = (0..3)
            .filter(|&i| ready[i])
            .map(|i| u64::from(WEIGHT[i]))
            .sum();
        for i in 0..3 {
            let expected = if ready[i] {
                1260 * u64::from(WEIGHT[i]) / total
            } else {
                0
            };
            assert!(
                count[i].abs_diff(expected) <= 2,
                "phase={phase} count={count:?}"
            );
        }
        eprintln!("synthetic phase={phase} ready={ready:?} dispatches={count:?} peak_wait_ns={peak:?} now_ns={now}");
    }
    for (i, id) in allocations.into_iter().enumerate() {
        let vm = i as u64 + 1;
        pool.set_ready(vm, false).unwrap();
        pool.free(vm, id.unwrap()).unwrap();
        pool.unregister(vm).unwrap();
    }
    assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
}

#[test]
fn reconnect_and_restart_do_not_reuse_a_completion() {
    let mut m = Metrics {
        vm: 7,
        vm_generation: 91,
        generation: 1,
        percent: 20,
        limit_bytes: PAYLOAD,
        frames: 2,
        delivered: 1,
        reason: "write_error",
        gpu_ns: u128::from(u64::MAX) + 1,
        high_water: 2,
        ..Default::default()
    };
    let first = decode(17, &m);
    assert_eq!(first.reason, release::Reason::WriteError);
    assert_eq!(first.gpu_ns, m.gpu_ns);
    m.generation = 2;
    let second = decode(17, &m);
    let mut before_restart = Session::new(second.key).unwrap();
    assert_eq!(before_restart.finish(first), Ok(Outcome::Stale));
    assert_eq!(before_restart.finish(second), Ok(Outcome::Applied));
    // Same VM, new process, first connection again. Identical payload to
    // the old first connection; only the authenticated stream differs.
    m.generation = 1;
    let mut after_restart = Session::new(Key {
        process: 18,
        ..first.key
    })
    .unwrap();
    for stale in [
        first,
        second,
        Release {
            key: Key {
                process: 18,
                generation: 2,
                ..first.key
            },
            ..second
        },
    ] {
        assert_eq!(after_restart.finish(stale), Ok(Outcome::Stale));
    }
    let fresh = decode(18, &m);
    assert_eq!(after_restart.finish(fresh), Ok(Outcome::Applied));
    m.delivered = 0;
    assert_eq!(after_restart.finish(decode(18, &m)), Err(Error::Conflict));
    assert_eq!(after_restart.final_report(), Some(&fresh));
}

#[test]
fn incomplete_or_inconsistent_release_is_not_a_completion() {
    let line="vgpu_release vm=7 generation=1 frames=1 gpu_ns=250 throttled=0 queue_peak=1 discarded=0 reason=eof pool_used_bytes=0 pool_reserved_bytes=0 vm_generation=51 percent=20 limit_bytes=4294967296 delivered=1\n";
    assert!(Release::parse(1, line).unwrap().is_some());
    assert_eq!(
        Release::parse(1, "vgpu_delivery vm=7 generation=1\n"),
        Ok(None)
    );
    assert_eq!(Release::parse(0, line), Err(Error::Identity));
    for (from, to) in [
        ("\n", ""),
        ("\n", " vm=7\n"),
        ("\n", " bogus=1\n"),
        (" vm=7", ""),
        ("vm_generation=51", "vm_generation=0"),
        (" generation=1", " generation=65537"),
        ("vm=7", "vm=+7"),
        ("percent=20", "percent=101"),
        ("gpu_ns=250", "gpu_ns=0"),
        ("reason=eof", "reason=unknown"),
        ("delivered=1", "delivered=0"),
        ("delivered=1", "delivered=2"),
        ("limit_bytes=4294967296", "limit_bytes=18446744073709551616"),
    ] {
        assert!(
            Release::parse(1, &line.replace(from, to)).is_err(),
            "{from} {to}"
        );
    }
}
