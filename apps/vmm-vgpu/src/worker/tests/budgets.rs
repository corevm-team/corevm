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
    ] {
        let capacity = records.iter().map(|r| r.limit_bytes).sum();
        let mut prefixes = [[0; PREFIX_BYTES]; 2];
        assert_eq!(
            unsafe { corevm_gpu_cvg1_plan(capacity, records.as_ptr(), 2, prefixes.as_mut_ptr()) },
            0
        );
        let mut configs = Vec::new();
        let mut channels = Vec::new();
        let mut peers = Vec::new();
        let mut listeners = Vec::new();
        for (row, r) in prefixes.iter().zip(records) {
            let prefix = std::ffi::CStr::from_bytes_until_nul(row)
                .unwrap()
                .to_str()
                .unwrap();
            let path = dir.0.join(r.generation.to_string());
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
                    send(&mut client, i);
                }
                client.shutdown(Shutdown::Write).unwrap();
                for i in 0..8 {
                    receive(&mut client, i);
                }
                if r.mode == 1 {
                    assert!(start.elapsed() >= interval(20_000, r.percent as u8).unwrap() * 8);
                }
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
            configs,
            channels,
            0,
            |_| unreachable!(),
            |_| Ok(()),
            |_, _, f| Ok((invert(f), 20_000)),
            |m| ended.push(m),
        )
        .unwrap();
        for peer in peers {
            peer.join().unwrap();
        }
        assert_eq!(ended.len(), 2);
        for m in ended {
            assert_eq!(
                (m.vm_generation, m.generation, m.frames, m.gpu_ns),
                (records[m.vm as usize - 1].generation, 1, 8, 160_000)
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
