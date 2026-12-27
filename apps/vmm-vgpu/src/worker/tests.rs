use super::*;
use std::io::Read;

fn run(
    policy: Scheduler,
    configs: Vec<Config>,
    streams: Vec<Channel>,
    mut render: impl FnMut(u64, &[u8; PIXELS]) -> Result<(Vec<u8>, u64), String>,
) -> Result<(), String> {
    let mut pool = Scheduler::new(policy.reserved_bytes()).unwrap();
    serve(
        &mut pool,
        None,
        configs,
        streams,
        0,
        |_| unreachable!(),
        |_| Ok(()),
        |vm, _, frame| render(vm, frame),
        |_| {},
    )?;
    assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
    Ok(())
}

fn config(vm: u64, mode: Mode) -> Config {
    Config {
        vm,
        epoch: None,
        mode,
        limit: 4 << 30,
        percent: 20,
        path: PathBuf::new(),
    }
}

fn pair() -> (Channel, Channel) {
    let (a, b) = std::io::pipe().unwrap();
    let (c, d) = std::io::pipe().unwrap();
    (
        Channel {
            reader: Box::new(a),
            writer: Box::new(d),
            shutdown: None,
        },
        Channel {
            reader: Box::new(c),
            writer: Box::new(b),
            shutdown: None,
        },
    )
}

fn client(channel: Channel, tag: u8, count: usize) {
    let Channel {
        reader: mut stream,
        writer: mut write,
        ..
    } = channel;
    let send = thread::spawn(move || {
        for n in 0..count {
            write.write_all(b"CVG1").unwrap();
            write.write_all(&[tag + n as u8; PIXELS]).unwrap();
        }
    });
    for n in 0..count {
        let mut frame = [0; PIXELS];
        stream.read_exact(&mut frame).unwrap();
        assert!(frame.chunks_exact(4).all(|p| {
            let v = tag + n as u8;
            p == [!v, !v, !v, v]
        }));
    }
    send.join().unwrap();
}

fn invert(frame: &[u8; PIXELS]) -> Vec<u8> {
    frame
        .iter()
        .enumerate()
        .map(|(i, &v)| if i % 4 == 3 { v } else { !v })
        .collect()
}

#[test]
fn validate_before_connecting() {
    assert!(Config::parse("1:20:4294967296:cap:/tmp/broker").is_ok());
    assert!(Config::parse("1:20:4294967296:other:/tmp/broker").is_err());
    assert!(Config::parse("1:20:4294967296:weighted:relative").is_err());
    assert!(reserve(8 << 30, &[config(1, Mode::Cap), config(1, Mode::Weighted)]).is_err());
    assert!(reserve(4 << 30, &[config(1, Mode::Cap), config(2, Mode::Weighted)]).is_err());
    let mut c = config(1, Mode::Weighted);
    c.limit = PAYLOAD - 1;
    assert!(reserve(4 << 30, &[c]).is_err());
    assert_eq!(interval(1, 30).unwrap().as_nanos(), 4);
    assert!(interval(u64::MAX, 1).is_err());
    assert!(interval(0, 20).is_err());
}

#[test]
fn pipelined_isolation_and_pacing() {
    let configs = vec![
        config(1, Mode::Cap),
        config(2, Mode::Weighted),
        config(3, Mode::Weighted),
    ];
    let pool = reserve(12 << 30, &configs).unwrap();
    let (a, sa) = pair();
    let (b, sb) = pair();
    let (mut malformed, sc) = pair();
    malformed.writer.write_all(b"CVG2").unwrap();
    let first = thread::spawn(move || client(a, 10, 5));
    let second = thread::spawn(move || client(b, 100, 60));
    let mut starts = Vec::new();
    let before = Instant::now();
    run(pool, configs, vec![sa, sb, sc], |vm, frame| {
        if vm == 1 {
            starts.push(Instant::now());
            assert!(frame[0] < 100);
        } else {
            assert_eq!(vm, 2);
            assert!(frame[0] >= 100);
        }
        Ok((invert(frame), 2_000_000))
    })
    .unwrap();
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(starts.len(), 5);
    assert!(before.elapsed() >= Duration::from_millis(50));
    for pair in starts.windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_millis(9));
    }
}

#[test]
fn lost_measurement_stops_worker() {
    let (mut client, stream) = pair();
    let send = thread::spawn(move || {
        client.writer.write_all(b"CVG1").unwrap();
        client.writer.write_all(&[7; PIXELS]).unwrap();
    });
    let configs = vec![config(1, Mode::Cap)];
    let err = run(
        reserve(4 << 30, &configs).unwrap(),
        configs,
        vec![stream],
        |_, frame| Ok((invert(frame), 0)),
    )
    .unwrap_err();
    send.join().unwrap();
    assert!(err.contains("MissingMeasurement"));
}

#[test]
#[ignore = "requires Vulkan software ICD and timestamp support"]
fn lavapipe_sessions() {
    use wgpu::*;
    let instance = Instance::new(InstanceDescriptor {
        backends: Backends::VULKAN,
        ..Default::default()
    });
    let adapter = instance
        .enumerate_adapters(Backends::VULKAN)
        .into_iter()
        .find(|a| a.get_info().device_type == DeviceType::Cpu)
        .expect("CPU Vulkan adapter");
    let gpu = crate::Vulkan::new(adapter).unwrap();
    let configs = vec![config(1, Mode::Weighted), config(2, Mode::Cap)];
    let pool = reserve(8 << 30, &configs).unwrap();
    let buffers = [gpu.buffers().unwrap(), gpu.buffers().unwrap()];
    let (a, sa) = pair();
    let (b, sb) = pair();
    let first = thread::spawn(move || client(a, 7, 10));
    let second = thread::spawn(move || client(b, 151, 10));
    run(pool, configs, vec![sa, sb], |vm, frame| {
        gpu.render(&buffers[vm as usize - 1], frame)
    })
    .unwrap();
    first.join().unwrap();
    second.join().unwrap();
}

#[test]
fn single_defaults_and_host_overrides() {
    let parse = |s: &str| Single::parse(s.split_whitespace().map(str::to_owned));
    for (args, pct, limit, mode) in [
        ("", 20, 4 << 30, Mode::Weighted),
        (
            "--percent 35 --limit-bytes 2147483648 --pool-bytes 8589934592 --mode cap",
            35,
            2 << 30,
            Mode::Cap,
        ),
        (
            "--pool-bytes 17179869184 --limit-bytes 12884901888 --percent 100",
            100,
            12 << 30,
            Mode::Weighted,
        ),
        (
            "--limit-bytes 32800 --percent 1",
            1,
            PAYLOAD,
            Mode::Weighted,
        ),
    ] {
        let s = parse(args).unwrap();
        let u = s.pool.usage(1).unwrap();
        assert_eq!(
            (u.weight, u.limit_bytes, u.used_bytes, s.config.mode),
            (pct, limit, PAYLOAD, mode)
        );
        let before = Instant::now();
        let (_, ns) = s.execute(|| Ok((vec![0; PIXELS], 1_000_000))).unwrap();
        if mode == Mode::Cap {
            assert!(before.elapsed() >= interval(ns, pct).unwrap());
        }
    }
    for bad in [
        "--percent 0",
        "--percent 101",
        "--mode bad",
        "--pool-bytes 1024",
        "--limit-bytes 32799",
        "--percent 2 --percent 3",
        "--limit-bytes",
        "--unknown 1",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn independent_host_budgets() {
    let a = Config::parse("11:15:2147483648:cap:/run/test/a").unwrap();
    let b = Config::parse("23:65:6442450944:weighted:/run/test/b").unwrap();
    let pool = reserve(8 << 30, &[a, b]).unwrap();
    assert_eq!(pool.reserved_bytes(), 8 << 30);
    assert_eq!(pool.used_bytes(), 2 * PAYLOAD);
    assert_eq!(pool.usage(11).unwrap().weight, 15);
    assert_eq!(pool.usage(23).unwrap().limit_bytes, 6 << 30);
}

#[test]
fn rejected_policy_identifies_offender_before_render() {
    for (pct, limit, code) in [
        (81, 1 << 30, "WeightExceeded"),
        (40, 5 << 30, "PoolExceeded"),
        (0, 1 << 30, "InvalidBudget"),
        (40, PAYLOAD - 1, "LimitExceeded"),
    ] {
        let mut bad = config(71, Mode::Cap);
        bad.percent = pct;
        bad.limit = limit;
        let err = reserve(8 << 30, &[config(31, Mode::Weighted), bad])
            .err()
            .unwrap();
        assert!(err.contains("vm=71 generation=0"));
        assert!(err.ends_with(&format!("violations=1 reason={code}")));
        // The CLI must reject the entire plan before looking up any endpoint.
        let args = [
            "test".into(),
            (8u64 << 30).to_string(),
            "--control".into(),
            "/missing/control".into(),
            "31@1:20:4294967296:weighted:/missing/first".into(),
            format!("71@2:{pct}:{limit}:cap:/missing/second"),
        ];
        assert_eq!(start(args.into_iter()).unwrap_err(), err);
    }
}

fn socket_pair() -> (UnixStream, Channel) {
    let (a, b) = UnixStream::pair().unwrap();
    a.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    a.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
    b.set_write_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    (
        a,
        Channel {
            reader: Box::new(b.try_clone().unwrap()),
            writer: Box::new(b.try_clone().unwrap()),
            shutdown: Some(b),
        },
    )
}

fn send(stream: &mut UnixStream, tag: u8) {
    stream.write_all(b"CVG1").unwrap();
    stream.write_all(&[tag; PIXELS]).unwrap();
}

fn receive(stream: &mut UnixStream, tag: u8) {
    let mut response = [0; PIXELS];
    stream.read_exact(&mut response).unwrap();
    assert_eq!(response.as_slice(), invert(&[tag; PIXELS]));
}

#[test]
fn partial_abort_relogin_and_resource_return_while_peer_is_busy() {
    use std::sync::{Arc, Mutex};
    let mut a = config(7, Mode::Cap);
    a.percent = 10;
    a.limit = 1 << 30;
    let mut b = config(9, Mode::Weighted);
    b.percent = 75;
    b.limit = 3 << 30;
    let mut pool = Scheduler::new(4 << 30).unwrap();
    let (mut client_a, sa) = socket_pair();
    let (mut client_b, sb) = socket_pair();
    let (mut new_a, sa2) = socket_pair();
    let (new_b, sb2) = socket_pair();
    drop(new_b);
    let next = Mutex::new(BTreeMap::from([(7, sa2), (9, sb2)]));
    let live = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
    struct Resource(u64, Arc<Mutex<std::collections::BTreeSet<u64>>>);
    impl Drop for Resource {
        fn drop(&mut self) {
            assert!(self.1.lock().unwrap().remove(&self.0));
        }
    }
    let clients = thread::spawn(move || {
        send(&mut client_b, 99);
        receive(&mut client_b, 99);
        send(&mut client_a, 1);
        receive(&mut client_a, 1);
        client_a.write_all(b"CVG1short").unwrap();
        client_a.shutdown(Shutdown::Write).unwrap();
        assert_eq!(client_a.read(&mut [0]).unwrap(), 0);
        send(&mut new_a, 42);
        receive(&mut new_a, 42);
        drop(new_a);
        send(&mut client_b, 100);
        receive(&mut client_b, 100);
    });
    let mut reports = Vec::new();
    serve(
        &mut pool,
        None,
        vec![a, b],
        vec![sa, sb],
        1,
        move |c| Ok(next.lock().unwrap().remove(&c.vm).unwrap()),
        |vm| {
            assert!(live.lock().unwrap().insert(vm));
            Ok(Resource(vm, live.clone()))
        },
        |vm, r, f| {
            assert_eq!(vm, r.0);
            Ok((invert(f), 1_000_000))
        },
        |m| reports.push(m),
    )
    .unwrap();
    clients.join().unwrap();
    assert!(live.lock().unwrap().is_empty());
    assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (0, 0));
    let first = reports
        .iter()
        .find(|m| m.vm == 7 && m.generation == 1)
        .unwrap();
    assert_eq!(
        (first.vm, first.generation, first.reason),
        (7, 1, "truncated")
    );
    assert_eq!((first.pool_reserved, first.pool_used), (3 << 30, PAYLOAD));
    let second = reports
        .iter()
        .find(|r| r.vm == 7 && r.generation == 2)
        .unwrap();
    assert_eq!((second.frames, second.gpu_ns), (1, 1_000_000));
    let other = reports.iter().find(|r| r.vm == 9).unwrap();
    assert_eq!(
        (other.frames, other.gpu_ns, other.throttled),
        (2, 2_000_000, 0)
    );
}

#[test]
fn aborted_capped_reply_cannot_bypass_cooldown() {
    let (mut first, stream) = socket_pair();
    let (mut second, replacement) = socket_pair();
    let mut pool = Scheduler::new(4 << 30).unwrap();
    let (started, wait) = mpsc::sync_channel(1);
    let client = thread::spawn(move || {
        send(&mut first, 12);
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(first);
        send(&mut second, 21);
        receive(&mut second, 21);
    });
    let slot = std::sync::Mutex::new(Some(replacement));
    let mut times = Vec::new();
    let mut reports = Vec::new();
    serve(
        &mut pool,
        None,
        vec![config(3, Mode::Cap)],
        vec![stream],
        1,
        move |_| Ok(slot.lock().unwrap().take().unwrap()),
        |_| Ok(()),
        |_, _, f| {
            times.push(Instant::now());
            if f[0] == 12 {
                started.send(()).unwrap();
            }
            Ok((invert(f), 8_000_000))
        },
        |s| reports.push(s),
    )
    .unwrap();
    client.join().unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].reason, "write_error");
    assert_eq!(reports[1].generation, 2);
    assert!(times[1] - times[0] >= Duration::from_millis(39));
    assert_eq!(pool.used_bytes(), 0);
}

#[test]
fn overloaded_nonreader_does_not_block_peer() {
    let (mut slow, sa) = socket_pair();
    let (mut fast, sb) = socket_pair();
    let mut pool = Scheduler::new(8 << 30).unwrap();
    let (pressure, go) = mpsc::sync_channel(1);
    let flood = thread::spawn(move || {
        slow.set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        for n in 0..200 {
            if slow
                .write_all(b"CVG1")
                .and_then(|_| slow.write_all(&[n; PIXELS]))
                .is_err()
            {
                return;
            }
        }
        panic!("unbounded input");
    });
    let client = thread::spawn(move || {
        go.recv_timeout(Duration::from_secs(3)).unwrap();
        for n in 0..10 {
            send(&mut fast, n);
            receive(&mut fast, n);
        }
    });
    let mut slow_count = 0;
    let mut reports = Vec::new();
    serve(
        &mut pool,
        None,
        vec![config(1, Mode::Weighted), config(2, Mode::Cap)],
        vec![sa, sb],
        0,
        |_| unreachable!(),
        |_| Ok(()),
        |vm, _, f| {
            if vm == 1 {
                slow_count += 1;
                if slow_count == 4 {
                    pressure.send(()).unwrap();
                }
            }
            Ok((invert(f), 100_000))
        },
        |s| reports.push(s),
    )
    .unwrap();
    flood.join().unwrap();
    client.join().unwrap();
    let slow = reports.iter().find(|r| r.vm == 1).unwrap();
    let fast = reports.iter().find(|r| r.vm == 2).unwrap();
    assert!(slow.high_water <= DEPTH);
    assert!(slow.frames < 200);
    assert_eq!(fast.frames, 10);
    assert_eq!(fast.high_water, 1);
    assert_eq!(fast.discarded, 0);
    assert_eq!((pool.used_bytes(), pool.reserved_bytes()), (0, 0));
}

#[test]
fn same_private_listener_three_generations_and_replacement_rejected() {
    use std::os::unix::{fs::DirBuilderExt, net::UnixListener};
    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    // Keep Unix socket paths short even with an external Cargo target directory.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("vgpu-{}-{nonce}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let dir = Dir(dir);
    let mut c = config(8, Mode::Cap);
    c.path = dir.0.join("vm");
    c.percent = 25;
    c.limit = PAYLOAD;
    let listener = UnixListener::bind(&c.path).unwrap();
    let pin = endpoint(&c).unwrap();
    let first = pinned(&c, pin).unwrap();
    let client = thread::spawn(move || {
        for tag in [7, 19, 201] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let start = Instant::now();
            for n in 0..3 {
                send(&mut stream, tag + n);
            }
            stream.shutdown(Shutdown::Write).unwrap();
            for n in 0..3 {
                receive(&mut stream, tag + n);
            }
            assert!(start.elapsed() >= Duration::from_millis(12));
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        }
    });
    let mut pool = Scheduler::new(PAYLOAD).unwrap();
    let mut releases = Vec::new();
    serve(
        &mut pool,
        None,
        vec![c.clone()],
        vec![first],
        2,
        move |cfg| pinned(cfg, pin),
        |_| Ok(()),
        |_, _, f| Ok((invert(f), 1_000_000)),
        |s| releases.push(s),
    )
    .unwrap();
    client.join().unwrap();
    assert_eq!(releases.len(), 3);
    for (i, s) in releases.iter().enumerate() {
        assert_eq!(
            (s.vm, s.generation, s.frames, s.gpu_ns),
            (8, i as u32 + 1, 3, 3_000_000)
        );
        assert_eq!((s.high_water, s.pool_used, s.pool_reserved), (1, 0, 0));
    }
    let replacement = dir.0.join("replacement");
    let _other = UnixListener::bind(&replacement).unwrap();
    fs::rename(replacement, &c.path).unwrap();
    assert!(pinned(&c, pin).is_err());
}

mod booking;
mod budgets;
mod cvb1;
mod lifecycle;
mod native;
mod prestart;
mod settlement;

mod vdrs;
