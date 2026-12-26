use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, Weak,
};

#[derive(Default, Debug)]
pub(super) struct Metrics {
    pub vm: u64,
    pub generation: u32,
    pub vm_generation: u64,
    pub frames: u64,
    pub gpu_ns: u128,
    pub throttled: u64,
    pub high_water: usize,
    pub discarded: u64,
    pub reason: &'static str,
    pub pool_used: u64,
    pub pool_reserved: u64,
}

struct Session<B> {
    config: Config,
    pending: VecDeque<Frame>,
    output: SyncSender<Reply>,
    failed: Arc<AtomicBool>,
    allocation: Allocation,
    buffers: B,
    metrics: Metrics,
    released: Option<SyncSender<()>>,
}

enum Event {
    Open(Config, u32, SyncSender<Reply>, Arc<AtomicBool>),
    Frame(u64, Frame),
    End(u64, &'static str, SyncSender<()>),
}

// Keep only weak references. A completed generation must not leave a
// descriptor behind while another client is idle or reconnecting.
#[derive(Default)]
struct Stop {
    state: Mutex<(bool, BTreeMap<u64, Weak<UnixStream>>)>,
    wake: Condvar,
}
impl Stop {
    fn abort(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        for stream in state.1.values().filter_map(Weak::upgrade) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.wake.notify_all();
    }
    fn wait(&self, release: Instant) -> bool {
        let mut state = self.state.lock().unwrap();
        while !state.0 {
            let delay = release.saturating_duration_since(Instant::now());
            if delay.is_zero() {
                return true;
            }
            state = self.wake.wait_timeout(state, delay).unwrap().0;
        }
        false
    }
}

// One reader owns the connection generation. Closing its response queue
// drains the writer before a subsequent generation may submit anything.
fn connection(
    c: &Config,
    generation: u32,
    channel: Channel,
    input: &SyncSender<Event>,
    stop: Arc<Stop>,
) -> Result<(), String> {
    let vm = c.vm;
    let depth = if c.mode == Mode::Cap { 1 } else { DEPTH };
    let (credits, available) = mpsc::sync_channel(depth);
    let (output, results) = mpsc::sync_channel::<Reply>(depth);
    for _ in 0..depth {
        credits.send(()).unwrap();
    }
    let Channel {
        reader: mut read,
        writer: mut socket,
        shutdown,
    } = channel;
    let shutdown = shutdown.map(Arc::new);
    {
        let mut state = stop.state.lock().unwrap();
        if state.0 {
            return Err("Worker stopped".into());
        }
        if let Some(stream) = &shutdown {
            state.1.insert(vm, Arc::downgrade(stream));
        }
    }
    let failed = Arc::new(AtomicBool::new(false));
    let failure = failed.clone();
    let writer = thread::Builder::new()
        .name(format!("vgpu-out-{vm}"))
        .spawn(move || {
            let mut delivered = 0u64;
            for reply in results {
                if !stop.wait(reply.release) {
                    break;
                }
                if socket.write_all(&reply.data).is_err() {
                    failure.store(true, Ordering::Release);
                    break;
                }
                delivered += 1;
                let _ = credits.send(());
            }
            if let Some(stream) = shutdown {
                let _ = stream.shutdown(Shutdown::Both);
            }
            delivered
        })
        .map_err(|e| e.to_string())?;
    let mut output = Some(output);
    let mut backpressure = 0u64;
    let result = (|| -> Result<_, String> {
        let reason = loop {
            match available.try_recv() {
                Ok(()) => {}
                Err(mpsc::TryRecvError::Disconnected) => break "write_error",
                Err(mpsc::TryRecvError::Empty) => {
                    backpressure += 1;
                    if available.recv().is_err() {
                        break "write_error";
                    }
                }
            }
            if failed.load(Ordering::Acquire) {
                break "write_error";
            }
            let frame = match next_request(&mut read) {
                Ok(Some(f)) => Box::new(f),
                Ok(None) => break "eof",
                Err(e) => {
                    break match e.kind() {
                        std::io::ErrorKind::InvalidData => "invalid_opcode",
                        std::io::ErrorKind::UnexpectedEof => "truncated",
                        _ => "read_error",
                    }
                }
            };
            if let Some(tx) = output.take() {
                input
                    .send(Event::Open(c.clone(), generation, tx, failed.clone()))
                    .map_err(|_| "Worker stopped")?;
            }
            input
                .send(Event::Frame(vm, frame))
                .map_err(|_| "Worker stopped")?;
        };
        if output.is_none() {
            let (ack, done) = mpsc::sync_channel(1);
            input
                .send(Event::End(vm, reason, ack))
                .map_err(|_| "Worker stopped")?;
            done.recv().map_err(|_| "Worker stopped")?;
        }
        Ok(reason)
    })();
    drop(output);
    let delivered = writer.join().map_err(|_| "Writer failed")?;
    let reason = result?;
    let reason = if failed.load(Ordering::Acquire) {
        "write_error"
    } else {
        reason
    };
    eprintln!("vgpu_delivery vm={vm} generation={generation} delivered={delivered} credit_waits={backpressure} reason={reason}");
    Ok(())
}

pub(super) fn serve<B>(
    pool: &mut Scheduler,
    configs: Vec<Config>,
    streams: Vec<Channel>,
    reconnects: u16,
    reopen: impl Fn(&Config) -> Result<Channel, String> + Send + Sync + 'static,
    allocate: impl FnMut(u64) -> Result<B, String>,
    render: impl FnMut(u64, &B, &[u8; PIXELS]) -> Result<(Vec<u8>, u64), String>,
    report: impl FnMut(Metrics),
) -> Result<(), String> {
    if pool.reserved_bytes() != 0 || configs.len() != streams.len() {
        return Err("Expected dedicated empty pool and one channel per session".into());
    }
    let stop = Arc::new(Stop::default());
    let mut readers = Vec::new();
    // A Vulkan backend can also unwind. Never resume the pool in that
    // case. Clean up the connection threads before propagating the panic.
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
            let (input, events) = mpsc::sync_channel(configs.len() * (DEPTH + 2));
            let reopen = Arc::new(reopen);
            for (c, first) in configs.into_iter().zip(streams) {
                let input = input.clone();
                let reopen = reopen.clone();
                let stop = stop.clone();
                readers.push(
                    thread::Builder::new()
                        .name(format!("vgpu-in-{}", c.vm))
                        .spawn(move || {
                            connection(&c, 1, first, &input, stop.clone())?;
                            for generation in 2..=u32::from(reconnects) + 1 {
                                if stop.state.lock().unwrap().0 {
                                    break;
                                }
                                let stream = reopen(&c)
                                    .map_err(|e| format!("vm={} reconnect: {e}", c.vm))?;
                                connection(&c, generation, stream, &input, stop.clone())?;
                            }
                            Ok::<_, String>(())
                        })
                        .map_err(|e| e.to_string())?,
                );
            }
            drop(input);
            process(pool, events, allocate, render, report)
        }));
    // Drop queues and buffers before waking blocked readers and writers.
    // Always join every connection, preserving the original backend error.
    if !matches!(result, Ok(Ok(()))) {
        pool.close();
        stop.abort();
    }
    let mut outcome = Ok(());
    for reader in readers {
        let joined = reader
            .join()
            .unwrap_or_else(|_| Err("Reader failed".into()));
        outcome = outcome.and(joined);
    }
    match result {
        Ok(engine) => engine.and(outcome),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn process<B>(
    pool: &mut Scheduler,
    events: mpsc::Receiver<Event>,
    mut allocate: impl FnMut(u64) -> Result<B, String>,
    mut render: impl FnMut(u64, &B, &[u8; PIXELS]) -> Result<(Vec<u8>, u64), String>,
    mut report: impl FnMut(Metrics),
) -> Result<(), String> {
    let mut sessions: BTreeMap<u64, Session<B>> = BTreeMap::new();
    let mut detached = BTreeMap::new();
    loop {
        let first = if sessions
            .values()
            .all(|s| s.pending.is_empty() && s.released.is_none())
        {
            match events.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            }
        } else {
            None
        };
        for event in first.into_iter().chain(events.try_iter()) {
            match event {
                Event::Open(config, generation, output, failed) => {
                    let vm = config.vm;
                    let vm_generation = config.epoch.unwrap_or_default();
                    if let Some(prior) = detached.remove(&vm) {
                        schedule(pool.reattach(prior))?;
                    } else {
                        schedule(pool.register(vm, config.percent, config.limit))?;
                    }
                    let allocation = schedule(pool.allocate(vm, PAYLOAD))?;
                    let buffers = allocate(vm)?;
                    sessions.insert(
                        vm,
                        Session {
                            config,
                            output,
                            failed,
                            buffers,
                            allocation,
                            released: None,
                            pending: VecDeque::new(),
                            metrics: Metrics {
                                vm,
                                vm_generation,
                                generation,
                                ..Default::default()
                            },
                        },
                    );
                }
                Event::Frame(vm, frame) => {
                    let s = sessions.get_mut(&vm).ok_or("Stale frame")?;
                    s.pending.push_back(frame);
                    s.metrics.high_water = s.metrics.high_water.max(s.pending.len());
                }
                Event::End(vm, reason, ack) => {
                    let s = sessions.get_mut(&vm).ok_or("Stale EOF")?;
                    s.metrics.reason = reason;
                    s.released = Some(ack);
                }
            }
        }
        let mut ended = Vec::new();
        for (&vm, s) in &mut sessions {
            if s.failed.load(Ordering::Acquire) || !matches!(s.metrics.reason, "" | "eof") {
                s.metrics.discarded += s.pending.len() as u64;
                s.pending.clear();
            }
            schedule(pool.set_ready(vm, !s.pending.is_empty()))?;
            if !s.metrics.reason.is_empty() && s.pending.is_empty() {
                ended.push(vm);
            }
        }
        for vm in ended {
            let Session {
                buffers,
                allocation,
                mut metrics,
                output,
                released,
                ..
            } = sessions.remove(&vm).unwrap();
            // The synchronous backend has already waited for readback. The
            // writer owns only CPU bytes, never the resources reclaimed here.
            drop(buffers);
            schedule(pool.free(vm, allocation))?;
            detached.insert(vm, schedule(pool.detach(vm))?);
            metrics.pool_used = pool.used_bytes();
            metrics.pool_reserved = pool.reserved_bytes();
            eprintln!("vgpu_release vm={} generation={} frames={} gpu_ns={} throttled={} queue_peak={} discarded={} reason={} pool_used_bytes={} pool_reserved_bytes={} vm_generation={}",
                metrics.vm,metrics.generation,metrics.frames,metrics.gpu_ns,metrics.throttled,metrics.high_water,metrics.discarded,metrics.reason,metrics.pool_used,metrics.pool_reserved,metrics.vm_generation);
            report(metrics);
            drop(output);
            let _ = released.unwrap().send(());
        }
        let Some(ticket) = schedule(pool.dispatch())? else {
            continue;
        };
        let vm = ticket.vm();
        let s = sessions.get_mut(&vm).unwrap();
        let frame = s.pending.pop_front().unwrap();
        let started = Instant::now();
        let (data, ns) = render(vm, &s.buffers, &frame)?;
        if data.len() != PIXELS {
            return Err("Invalid GPU output length".into());
        }
        schedule(pool.complete(ticket, ns))?;
        let delay = match s.config.mode {
            Mode::Cap => interval(ns, s.config.percent)?,
            Mode::Weighted => Duration::ZERO,
        };
        let release = started.checked_add(delay).ok_or("Clock overflow")?;
        s.metrics.frames += 1;
        s.metrics.gpu_ns = schedule(pool.usage(vm))?.gpu_ns;
        if release > Instant::now() {
            s.metrics.throttled += 1;
        }
        match s.output.try_send(Reply { data, release }) {
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                return Err("Session credit invariant violated".into())
            }
        }
        eprintln!("vm={vm} generation={} mode={:?} percent={} limit_bytes={} used_bytes={PAYLOAD} gpu_ns={ns} total_gpu_ns={} min_interval_ns={} frames={} throttled={} queued={}",
            s.metrics.generation,s.config.mode,s.config.percent,s.config.limit,s.metrics.gpu_ns,delay.as_nanos(),s.metrics.frames,s.metrics.throttled,s.pending.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_ingress_until_response() {
        for (mode, depth) in [(Mode::Cap, 1), (Mode::Weighted, DEPTH)] {
            let cfg = Config {
                vm: 1,
                epoch: None,
                mode,
                limit: PAYLOAD,
                percent: 10,
                path: PathBuf::new(),
            };
            let mut wire = Vec::new();
            for _ in 0..=depth {
                wire.extend_from_slice(b"CVG1");
                wire.extend_from_slice(&[21; PIXELS]);
            }
            let channel = Channel {
                reader: Box::new(std::io::Cursor::new(wire)),
                writer: Box::new(std::io::sink()),
                shutdown: None,
            };
            let (input, events) = mpsc::sync_channel(10);
            let reader = thread::spawn(move || {
                connection(&cfg, 1, channel, &input, Arc::default()).unwrap()
            });
            let next = || events.recv_timeout(Duration::from_secs(2)).unwrap();
            let Event::Open(_, _, output, _) = next() else {
                panic!("missing session")
            };
            for _ in 0..depth {
                assert!(matches!(next(), Event::Frame(1, _)));
            }
            assert!(matches!(
                events.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            let credit = || {
                output
                    .send(Reply {
                        data: vec![0; PIXELS],
                        release: Instant::now(),
                    })
                    .unwrap()
            };
            credit();
            assert!(matches!(next(), Event::Frame(1, _)));
            for _ in 0..depth {
                credit();
            }
            let Event::End(1, "eof", released) = next() else {
                panic!("missing EOF")
            };
            drop(output);
            released.send(()).unwrap();
            reader.join().unwrap();
        }
    }
}
