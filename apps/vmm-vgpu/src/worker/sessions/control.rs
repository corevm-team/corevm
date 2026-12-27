//! Dedicated trusted broker stream. Never parse control records on CVG1.
//! One bounded request at a time, serialized between dispatches.
use super::*;
use libcorevm::gpu::booking::Booking;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;

pub(in crate::worker) struct Control {
    stream: UnixStream,
    sequence: u64,
    // Includes disconnected clients so a change cannot steal a reconnect slot.
    pub(super) policy: Scheduler,
    // Last opened connection. Zero denotes a pre-open reservation only.
    allocations: BTreeMap<(u64, u64), (Allocation, u32)>,
    request: [u8; 36],
    received: usize,
    response: Vec<u8>,
    #[cfg(test)]
    pub(in crate::worker) fixture_updates: Option<SyncSender<()>>,
}

impl Control {
    pub(in crate::worker) fn new(
        stream: UnixStream,
        capacity: u64,
        configs: &[Config],
    ) -> Result<Self, String> {
        stream.set_nonblocking(true).map_err(|e| e.to_string())?;
        let (policy, mut ids) = reserve_plan(capacity, configs)?;
        let mut allocations = BTreeMap::new();
        for c in configs {
            let epoch = c.epoch.ok_or("Missing VM generation")?;
            allocations.insert(
                (c.vm, epoch),
                (ids.remove(&c.vm).ok_or("Unknown reservation")?, 0),
            );
        }
        Ok(Self {
            stream,
            sequence: 0,
            policy,
            allocations,
            request: [0; 36],
            received: 0,
            response: Vec::new(),
            #[cfg(test)]
            fixture_updates: None,
        })
    }

    // One immutable borrow of the plan between commands. Include pre-open
    // and reconnect slots even when the execution pool is completely idle.
    fn snapshot(&self, seq: u64) -> Result<(Booking, String), String> {
        use std::fmt::Write as _;
        let mut rows = String::new();
        let count = self.allocations.len();
        let mut percent = 0u8;
        let mut bytes = 0u64;
        for (i, (&(vm, epoch), &(_, generation))) in self.allocations.iter().enumerate() {
            let usage = schedule(self.policy.usage(vm))?;
            writeln!(rows, "vgpu_session seq={seq} index={} count={count} vm={vm} vm_generation={epoch} generation={generation} percent={} limit_bytes={}", i+1, usage.weight, usage.limit_bytes)
                .expect("format into String");
            percent = percent.checked_add(usage.weight).ok_or("Weight overflow")?;
            bytes = bytes
                .checked_add(usage.limit_bytes)
                .ok_or("Byte overflow")?;
        }
        if percent > 100 || bytes != self.policy.reserved_bytes() {
            return Err("Inconsistent worker reservation".into());
        }
        Ok((Booking { percent, bytes }, rows))
    }

    #[cfg(test)]
    fn booking(&self) -> Result<Booking, String> {
        self.snapshot(self.sequence).map(|(total, _)| total)
    }

    pub(super) fn opened(&mut self, vm: u64, epoch: u64, generation: u32) -> Result<(), String> {
        let (_, prior) = self
            .allocations
            .get_mut(&(vm, epoch))
            .ok_or("Unknown reservation")?;
        if generation <= *prior {
            return Err("Stale connection".into());
        }
        *prior = generation;
        self.log_booking(format_args!(
            "open vm={vm} vm_generation={epoch} generation={generation}"
        ))
    }

    // Sequence numbers order complete observations on this worker stream only.
    // Reconnects retain the plan, so equal totals must still advance the sequence.
    pub(super) fn log_booking(&mut self, event: std::fmt::Arguments<'_>) -> Result<(), String> {
        self.emit_booking("", event)
    }

    fn emit_booking(&mut self, marker: &str, event: std::fmt::Arguments<'_>) -> Result<(), String> {
        let seq = self
            .sequence
            .checked_add(1)
            .ok_or("Booking sequence exhausted")?;
        let (Booking { percent, bytes }, rows) = self.snapshot(seq)?;
        self.sequence = seq;
        // A session reader can log vgpu_delivery concurrently. Keep the
        // marker, rows and commit under one stderr lock after snapshotting.
        eprintln!(
            "{marker}{rows}vgpu_booking booked_percent={percent} booked_bytes={bytes} seq={seq} event={event}"
        );
        Ok(())
    }

    // A configured slot owns a logical payload even before the first Open.
    pub(super) fn release_unused(&mut self, vm: u64, epoch: u64) -> Result<(), String> {
        // A failed reopen can wake the event loop after its last control read.
        // Observe a pending hangup even with unread command bytes, without
        // consuming another command or changing its order against this event.
        let mut fd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: one live pollfd, borrowing the stream for this synchronous call.
        if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if fd.revents != 0 {
            return Err("Broker control disconnected".into());
        }
        let (id, _) = self
            .allocations
            .remove(&(vm, epoch))
            .ok_or("Unknown reservation")?;
        schedule(self.policy.free(vm, id))?;
        schedule(self.policy.unregister(vm))?;
        self.log_booking(format_args!("unused vm={vm} vm_generation={epoch}"))
    }

    pub(super) fn poll<B>(
        &mut self,
        pool: &mut Scheduler,
        sessions: &mut BTreeMap<u64, Session<B>>,
    ) -> Result<(), String> {
        // The external CPU fixture accepts a command immediately after
        // connect. Hold it in the socket until both simulated VMs are open.
        #[cfg(test)]
        if self.fixture_updates.is_some() && sessions.len() < self.allocations.len() {
            return Ok(());
        }
        if self.response.is_empty() {
            match self.stream.read(&mut self.request[self.received..]) {
                Ok(0) => return Err("Broker control disconnected".into()),
                Ok(n) => self.received += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    return Ok(())
                }
                Err(e) => return Err(e.to_string()),
            }
            if self.received < self.request.len() {
                return Ok(());
            }
            self.received = 0;
            self.response = match self.apply(pool, sessions) {
                Ok(marker) => {
                    // An inconsistent snapshot is fatal, never NACK a committed update.
                    self.emit_booking(&marker, format_args!("update"))?;
                    #[cfg(test)]
                    if let Some(notify) = &self.fixture_updates {
                        notify.try_send(()).map_err(|_| "CPU fixture stopped")?;
                    }
                    b"OK\n".to_vec()
                }
                Err(reason) => format!("ERR {reason}\n").into_bytes(),
            };
        }
        match self.stream.write(&self.response) {
            Ok(0) => return Err("Broker response failed".into()),
            Ok(n) => {
                self.response.drain(..n);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => (),
            Err(e) => return Err(e.to_string()),
        }
        Ok(())
    }

    fn apply<B>(
        &mut self,
        pool: &mut Scheduler,
        sessions: &mut BTreeMap<u64, Session<B>>,
    ) -> Result<String, String> {
        let r = &self.request;
        if &r[..4] != b"CVB1" {
            return Err("Protocol".into());
        }
        let vm = u64::from_le_bytes(r[4..12].try_into().unwrap());
        let epoch = u64::from_le_bytes(r[12..20].try_into().unwrap());
        let connection = u32::from_le_bytes(r[20..24].try_into().unwrap());
        let percent = u32::from_le_bytes(r[24..28].try_into().unwrap())
            .try_into()
            .map_err(|_| "InvalidBudget")?;
        let limit = u64::from_le_bytes(r[28..36].try_into().unwrap());
        let s = sessions.get_mut(&vm).ok_or("Inactive")?;
        if s.config.epoch != Some(epoch)
            || s.metrics.generation != connection
            || !self.allocations.contains_key(&(vm, epoch))
        {
            return Err("StaleGeneration".into());
        }
        if s.released.is_some() || s.failed.load(Ordering::Acquire) {
            return Err("Inactive".into());
        }

        // All configured sessions have the same fixed payload. The active
        // ledger is a subset. No other thread touches either ledger.
        self.policy
            .reconfigure(vm, percent, limit)
            .map_err(|e| format!("{e:?}"))?;
        if let Err(error) = pool.reconfigure(vm, percent, limit) {
            self.policy
                .reconfigure(vm, s.config.percent, s.config.limit)
                .expect("restore previous policy");
            return Err(format!("{error:?}"));
        }
        s.config.percent = percent;
        s.config.limit = limit;
        Ok(format!("vgpu_update vm={vm} vm_generation={epoch} generation={connection} percent={percent} limit_bytes={limit}\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_status_preserves_binding_and_checks_limits_independently() {
        use libcorevm::gpu::booking::{Binding, Error, Event, Reader};
        let binding = Binding {
            host: "lab".into(),
            bdf: "0000:01:00.0".into(),
            inventory_generation: 9,
            process_generation: 17,
            limits: Booking {
                percent: 35,
                bytes: 2 << 30,
            },
        };
        let mut reader = Reader::new(binding.clone()).unwrap();
        let start = "vgpu_booking booked_percent=35 booked_bytes=2147483648 seq=1 event=start\n";
        let snapshot = reader.ingest(start).unwrap().unwrap().clone();
        assert_eq!(snapshot.binding, binding);
        assert_eq!(snapshot.booked, binding.limits);
        assert_eq!(reader.ingest(start), Ok(None));
        let update = "vgpu_booking booked_percent=20 booked_bytes=2147483648 seq=2 event=update\n";
        for bad in [
            update.replace("=20 ", "=36 "),
            update.replace("2147483648", "2147483649"),
        ] {
            assert_eq!(reader.ingest(&bad), Err(Error::Limits));
        }
        assert_eq!(reader.ingest(update.trim_end()), Err(Error::Framing));
        assert_eq!(
            reader.ingest(&update.replace("event=", "seq=3 event=")),
            Err(Error::Fields)
        );
        assert_eq!(
            reader.ingest(&update.replace("event=", "host=other event=")),
            Err(Error::Fields)
        );
        assert_eq!(reader.ingest("vgpu_release vm=7\n"), Ok(None));
        assert_eq!(
            reader.ingest(update).unwrap().unwrap().booked,
            Booking {
                percent: 20,
                bytes: 2 << 30
            }
        );
        assert_eq!(
            reader.ingest(&update.replace("=20 ", "=21 ")),
            Err(Error::Conflict)
        );
        assert_eq!(reader.ingest(start), Err(Error::Stale));
        let end = "vgpu_booking booked_percent=0 booked_bytes=0 seq=3 event=unused vm=1 vm_generation=42\n";
        assert_eq!(
            reader.ingest(end).unwrap().unwrap().event,
            Event::Unused {
                vm: 1,
                vm_generation: 42
            }
        );
        let mut restarted = Reader::new(Binding {
            process_generation: 18,
            ..binding.clone()
        })
        .unwrap();
        let next = restarted.ingest(start).unwrap().unwrap();
        assert_ne!(next.binding, snapshot.binding);
        assert_eq!(next.seq, 1);
        for bad in [
            Binding {
                host: String::new(),
                ..binding.clone()
            },
            Binding {
                bdf: "GPU 0".into(),
                ..binding.clone()
            },
            Binding {
                inventory_generation: 0,
                ..binding.clone()
            },
            Binding {
                process_generation: 0,
                ..binding
            },
        ] {
            assert!(matches!(Reader::new(bad), Err(Error::Binding)));
        }
    }

    fn session(a: Config, allocation: Allocation) -> BTreeMap<u64, Session<()>> {
        BTreeMap::from([(
            a.vm,
            Session {
                config: a,
                pending: VecDeque::new(),
                output: mpsc::sync_channel(1).0,
                failed: Arc::new(AtomicBool::new(false)),
                backing: Some((allocation, ())),
                metrics: Metrics {
                    generation: 1,
                    ..Default::default()
                },
                released: None,
            },
        )])
    }

    #[test]
    fn session_rows_are_ordered_and_follow_policy_across_reconnect() {
        let configs = [
            Config::parse("8@52:60:2147483648:weighted:/b").unwrap(),
            Config::parse("7@51:20:4294967296:cap:/a").unwrap(),
        ];
        let (peer, socket) = UnixStream::pair().unwrap();
        let mut c = Control::new(socket, 6 << 30, &configs).unwrap();
        let (total, start) = c.snapshot(1).unwrap();
        assert_eq!(
            total,
            Booking {
                percent: 80,
                bytes: 6 << 30
            }
        );
        assert_eq!(start, concat!(
            "vgpu_session seq=1 index=1 count=2 vm=7 vm_generation=51 generation=0 percent=20 limit_bytes=4294967296\n",
            "vgpu_session seq=1 index=2 count=2 vm=8 vm_generation=52 generation=0 percent=60 limit_bytes=2147483648\n"
        ));
        c.log_booking(format_args!("start")).unwrap();
        c.opened(7, 51, 1).unwrap();
        c.policy.reconfigure(7, 35, 3 << 30).unwrap();
        c.log_booking(format_args!("update")).unwrap();
        c.opened(7, 51, 2).unwrap();
        assert!(c.opened(7, 51, 1).is_err());
        assert_eq!(c.sequence, 4);
        c.release_unused(8, 52).unwrap();
        let (total, rows) = c.snapshot(5).unwrap();
        assert_eq!(
            total,
            Booking {
                percent: 35,
                bytes: 3 << 30
            }
        );
        assert_eq!(rows,"vgpu_session seq=5 index=1 count=1 vm=7 vm_generation=51 generation=2 percent=35 limit_bytes=3221225472\n");
        drop(peer);
    }

    #[test]
    fn booking_sequence_cannot_wrap_or_cross_process_boundaries() {
        let plan = [Config::parse("1@41:20:4294967296:cap:/a").unwrap()];
        let make = || Control::new(UnixStream::pair().unwrap().0, 4 << 30, &plan).unwrap();
        let mut old = make();
        old.sequence = u64::MAX - 1;
        old.log_booking(format_args!("update")).unwrap();
        assert_eq!(
            old.log_booking(format_args!("update")).unwrap_err(),
            "Booking sequence exhausted"
        );
        assert_eq!(old.sequence, u64::MAX);
        let mut new = make();
        new.log_booking(format_args!("start")).unwrap();
        assert_eq!(new.sequence, 1);
        assert_eq!(new.booking(), old.booking());
    }

    #[test]
    fn overlapping_start_generations_do_not_credit_the_successor_twice() {
        for (before, after) in [("weighted", "cap"), ("cap", "weighted")] {
            let old = Config::parse(&format!("1@41:40:4294967296:{before}:/old")).unwrap();
            let new = Config::parse(&format!("1@42:40:4294967296:{after}:/new")).unwrap();
            let peer = Config::parse("2@51:60:2147483648:weighted:/peer").unwrap();
            let capacity = 6 << 30;
            assert!(reserve(capacity, &[old.clone(), new.clone()])
                .err()
                .unwrap()
                .contains("DuplicateVm"));

            // Different worker streams may overlap even though a single plan
            // cannot register the same VM twice. Both begin at connection 1.
            let (_old_client, old_stream) = UnixStream::pair().unwrap();
            let mut prior = Control::new(old_stream, capacity, &[old]).unwrap();
            let (mut client, stream) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let configs = [new.clone(), peer.clone()];
            let mut current = Control::new(stream, capacity, &configs).unwrap();
            let (mut pool, mut ids) = reserve_plan(capacity, &configs).unwrap();
            let mut active = session(new, ids.remove(&1).unwrap());
            active.extend(session(peer, ids.remove(&2).unwrap()));

            let expected = Booking {
                percent: 80,
                bytes: capacity,
            };
            for epoch in [42u64, 41, 42] {
                let percent = if epoch == 42 { 20u32 } else { 1 };
                let mut record = b"CVB1".to_vec();
                record.extend(1u64.to_le_bytes());
                record.extend(epoch.to_le_bytes());
                record.extend(1u32.to_le_bytes());
                record.extend(percent.to_le_bytes());
                record.extend((4u64 << 30).to_le_bytes());
                client.write_all(&record).unwrap();
                current.poll(&mut pool, &mut active).unwrap();
                let reply = if epoch == 42 {
                    "OK\n"
                } else {
                    "ERR StaleGeneration\n"
                };
                let mut response = vec![0; reply.len()];
                client.read_exact(&mut response).unwrap();
                assert_eq!(response, reply.as_bytes());
                assert_eq!(current.booking().unwrap(), expected);
                assert_eq!(pool.usage(1).unwrap().limit_bytes, 4 << 30);
                assert_eq!(pool.usage(2).unwrap().weight, 60);
                assert_eq!(active[&1].config.mode, configs[0].mode);
            }
            assert_eq!(
                prior.booking().unwrap(),
                Booking {
                    percent: 40,
                    bytes: 4 << 30
                }
            );
            prior.release_unused(1, 41).unwrap();
            assert!(prior.release_unused(1, 41).is_err());
            assert_eq!(
                prior.booking().unwrap(),
                Booking {
                    percent: 0,
                    bytes: 0
                }
            );
            assert!(current.release_unused(1, 41).is_err());
            assert_eq!(current.booking().unwrap(), expected);
        }
    }

    #[test]
    fn lost_control_cannot_publish_unused_slot_after_hangup() {
        let cfg = Config::parse("7@51:35:2147483648:cap:/idle").unwrap();
        let (mut client, stream) = UnixStream::pair().unwrap();
        let mut controller = Control::new(stream, cfg.limit, &[cfg]).unwrap();
        controller.log_booking(format_args!("start")).unwrap();
        let before = controller.booking().unwrap();
        client.write_all(b"CVB1").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            controller.release_unused(7, 51).unwrap_err(),
            "Broker control disconnected"
        );
        assert_eq!(controller.sequence, 1);
        assert_eq!(controller.booking().unwrap(), before);
        assert_eq!(controller.policy.used_bytes(), PAYLOAD);
    }

    #[test]
    fn cvb1_control_rejections_from_bad_magic_and_scheduler_guards() {
        use libcorevm::gpu::{
            booking::release::Key,
            cvb1::{Client, Error, Rejection},
        };
        // The normal dispatcher serializes updates between complete frames.
        // Inject otherwise unreachable guard states only in this unit fixture.
        let cfg = Config::parse("1@41:20:4294967296:cap:/a").unwrap();
        let configs = std::slice::from_ref(&cfg);
        let (socket, mut relay) = UnixStream::pair().unwrap();
        let (mut peer, worker) = UnixStream::pair().unwrap();
        let mut controller = Control::new(worker, cfg.limit, configs).unwrap();
        let (mut pool, mut ids) = reserve_plan(cfg.limit, configs).unwrap();
        let mut active = session(cfg, ids.remove(&1).unwrap());
        let timeout = Duration::from_secs(2);
        relay.set_read_timeout(Some(timeout)).unwrap();
        peer.set_read_timeout(Some(timeout)).unwrap();
        let mut client = Client::new(socket, 17, timeout).unwrap();
        let key = Key {
            process: 17,
            vm: 1,
            vm_generation: 41,
            generation: 1,
        };
        let budget = Booking {
            percent: 20,
            bytes: 3 << 30,
        };
        let initial = controller.booking().unwrap();
        let mut missing = Scheduler::new(4 << 30).unwrap();
        pool.set_ready(1, true).unwrap();
        let ticket = pool.dispatch().unwrap().unwrap();
        for reason in [Rejection::Protocol, Rejection::Busy, Rejection::UnknownVm] {
            client.begin(key, budget).unwrap();
            let mut request = [0; 36];
            relay.read_exact(&mut request).unwrap();
            if reason == Rejection::Protocol {
                request[0] = 0;
            }
            peer.write_all(&request).unwrap();
            let ledger = if reason == Rejection::UnknownVm {
                &mut missing
            } else {
                &mut pool
            };
            controller.poll(ledger, &mut active).unwrap();
            let mut response = [0; 32];
            let n = format!("ERR {reason:?}\n").len();
            peer.read_exact(&mut response[..n]).unwrap();
            relay.write_all(&response[..n]).unwrap();
            assert_eq!(client.finish(), Err(Error::Rejected(reason)));
            assert_eq!(controller.booking().unwrap(), initial);
            assert_eq!(controller.sequence, 0);
        }
        pool.cancel(ticket).unwrap();
        client.begin(key, budget).unwrap();
        let mut request = [0; 36];
        relay.read_exact(&mut request).unwrap();
        peer.write_all(&request).unwrap();
        controller.poll(&mut pool, &mut active).unwrap();
        let mut response = [0; 3];
        peer.read_exact(&mut response).unwrap();
        relay.write_all(&response).unwrap();
        assert_eq!(client.finish(), Ok((key, budget)));
        assert_eq!(controller.booking().unwrap(), budget);
    }

    #[test]
    fn rejected_time_only_change_keeps_plan_for_next_vram_only_update() {
        let a = Config::parse("1@41:20:4294967296:cap:/a").unwrap();
        let b = Config::parse("2@42:60:2147483648:weighted:/b").unwrap();
        let configs = [a.clone(), b.clone()];
        let (mut client, stream) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut controller = Control::new(stream, 6 << 30, &configs).unwrap();
        let (mut pool, mut ids) = reserve_plan(6 << 30, &configs).unwrap();
        let mut active = session(a, ids.remove(&1).unwrap());
        active.extend(session(b, ids.remove(&2).unwrap()));
        let peer = pool.usage(2).unwrap();
        controller.log_booking(format_args!("start")).unwrap();
        let initial = controller.booking().unwrap();
        assert_eq!(
            initial,
            Booking {
                percent: 80,
                bytes: 6 << 30
            }
        );

        for (percent, bytes, reply, seq) in [
            (41u32, 4u64 << 30, "ERR WeightExceeded\n", 1),
            (20, 3 << 30, "OK\n", 2),
        ] {
            let mut record = b"CVB1".to_vec();
            record.extend(1u64.to_le_bytes());
            record.extend(41u64.to_le_bytes());
            record.extend(1u32.to_le_bytes());
            record.extend(percent.to_le_bytes());
            record.extend(bytes.to_le_bytes());
            client.write_all(&record).unwrap();
            controller.poll(&mut pool, &mut active).unwrap();
            let mut response = vec![0; reply.len()];
            client.read_exact(&mut response).unwrap();
            assert_eq!(response, reply.as_bytes());
            assert_eq!(controller.sequence, seq);
            let plan = controller.booking().unwrap();
            assert_eq!(
                plan,
                Booking {
                    percent: initial.percent,
                    bytes: bytes + peer.limit_bytes
                }
            );
            assert_eq!(pool.reserved_bytes(), plan.bytes);
            assert_eq!(pool.used_bytes(), 2 * PAYLOAD);
            assert_eq!(pool.usage(2).unwrap(), peer);
            assert_eq!(controller.policy.usage(2).unwrap(), peer);
            let usage = pool.usage(1).unwrap();
            assert_eq!(controller.policy.usage(1).unwrap(), usage);
            assert_eq!((usage.weight, usage.limit_bytes), (20, bytes));
            assert_eq!(
                (active[&1].config.percent, active[&1].config.limit),
                (20, bytes)
            );
        }
    }

    #[test]
    fn vram_overbooking_keeps_published_booking_and_active_usage() {
        let cfg = Config::parse("1@41:20:4294967296:cap:/a").unwrap();
        let limit = cfg.limit;
        let configs = std::slice::from_ref(&cfg);
        let (mut client, stream) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut controller = Control::new(stream, limit, configs).unwrap();
        let (mut pool, mut ids) = reserve_plan(limit, configs).unwrap();
        let mut active = session(cfg, ids.remove(&1).unwrap());
        pool.set_ready(1, true).unwrap();
        let ticket = pool.dispatch().unwrap().unwrap();
        pool.complete(ticket, 100_000_000).unwrap();
        let usage = pool.usage(1).unwrap();
        assert_eq!((usage.used_bytes, usage.gpu_ns), (PAYLOAD, 100_000_000));
        controller.opened(1, 41, 1).unwrap();
        let published = controller.booking().unwrap();
        assert_eq!(
            published,
            Booking {
                percent: 20,
                bytes: limit
            }
        );

        let mut record = b"CVB1".to_vec();
        record.extend(1u64.to_le_bytes());
        record.extend(41u64.to_le_bytes());
        record.extend(1u32.to_le_bytes());
        record.extend(20u32.to_le_bytes());
        record.extend((limit + 1).to_le_bytes());
        client.write_all(&record).unwrap();
        controller.poll(&mut pool, &mut active).unwrap();
        let mut response = [0; b"ERR PoolExceeded\n".len()];
        client.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"ERR PoolExceeded\n");
        assert_eq!(controller.sequence, 1);
        assert_eq!(controller.booking().unwrap(), published);
        assert_eq!(pool.usage(1).unwrap(), usage);
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (limit, PAYLOAD));
        assert_eq!(active[&1].config.limit, limit);
    }

    #[test]
    fn booking_tracks_one_plan_across_updates_and_unused_slots() {
        let a = Config::parse("1@41:20:4294967296:cap:/a").unwrap();
        let b = Config::parse("2@42:60:2147483648:weighted:/b").unwrap();
        let (mut client, stream) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut controller = Control::new(stream, 8 << 30, &[a.clone(), b]).unwrap();
        let initial = Booking {
            percent: 80,
            bytes: 6 << 30,
        };
        assert_eq!(controller.booking().unwrap(), initial);
        let (mut pool, mut ids) = reserve_plan(8 << 30, std::slice::from_ref(&a)).unwrap();
        let mut active = session(a, ids.remove(&1).unwrap());
        for (epoch, percent, reply) in [
            (40u64, 35u32, "ERR StaleGeneration\n"),
            (41, 41, "ERR WeightExceeded\n"),
            (41, 35, "OK\n"),
        ] {
            let mut record = b"CVB1".to_vec();
            record.extend(1u64.to_le_bytes());
            record.extend(epoch.to_le_bytes());
            record.extend(1u32.to_le_bytes());
            record.extend(percent.to_le_bytes());
            record.extend((3u64 << 30).to_le_bytes());
            client.write_all(&record[..28]).unwrap();
            controller.poll(&mut pool, &mut active).unwrap();
            assert_eq!(controller.booking().unwrap(), initial);
            assert_eq!(controller.sequence, 0);
            client.write_all(&record[28..]).unwrap();
            controller.poll(&mut pool, &mut active).unwrap();
            let mut response = vec![0; reply.len()];
            client.read_exact(&mut response).unwrap();
            assert_eq!(response, reply.as_bytes());
            if reply.starts_with("ERR") {
                assert_eq!(controller.booking().unwrap(), initial);
            }
        }
        assert_eq!(controller.sequence, 1);
        let updated = Booking {
            percent: 95,
            bytes: 5 << 30,
        };
        assert_eq!(controller.booking().unwrap(), updated);
        pool.free(1, active.remove(&1).unwrap().backing.unwrap().0)
            .unwrap();
        pool.detach(1).unwrap();
        assert_eq!(pool.reserved_bytes(), 0);
        assert_eq!(controller.booking().unwrap(), updated);
        controller.release_unused(2, 42).unwrap();
        assert_eq!(
            controller.booking().unwrap(),
            Booking {
                percent: 35,
                bytes: 3 << 30
            }
        );
    }
}
