//! One authenticated worker, one serialized control channel. Call group after
//! every strict Booking, starting with the independently verified start plan.
//! Serialize transitions only. Never hold a lock while reading, sending,
//! waiting or reaping. Supply fresh monotonic times inside the critical section.
//! On failure keep the reservation quarantined. No method approves release.
use super::{ledger::Ledger, release::Key, Binding, Booking, Event, Reader, SessionBudget};
use crate::gpu::cvb1;
use std::time::Instant;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Busy,
    Inactive,
    Retired,
    Unchanged,
    Expired,
    Conflict,
    Closed,
}

struct Pending {
    key: Key,
    value: Booking,
    deadline: Instant,
    ack: bool,
    seen: bool,
}

pub struct UpdateOrder {
    binding: Binding,
    seq: u64,
    ordinal: u64,
    // At most MAX_SESSIONS entries. Finished connections remain in the plan.
    rows: Vec<(SessionBudget, bool)>,
    pending: Option<Pending>,
    closed: bool,
}

impl UpdateOrder {
    pub fn new(binding: Binding) -> Self {
        Self {
            binding,
            seq: 0,
            ordinal: 0,
            rows: Vec::new(),
            pending: None,
            closed: false,
        }
    }

    /// Mandatory on EOF, stream error, cancellation or lost control channel.
    /// The caller handles normal process exit separately. An outstanding
    /// request at EOF makes even an otherwise clean exit inconclusive.
    pub fn close(&mut self) -> Result<(), Error> {
        let incomplete = self.closed || self.pending.is_some() || self.seq == 0;
        self.closed = true;
        if incomplete {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    fn fail<T>(&mut self, error: Error) -> Result<T, Error> {
        self.closed = true;
        Err(error)
    }

    /// Arm a timer at begin even if neither channel subsequently wakes.
    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if self.pending.as_ref().is_some_and(|p| now >= p.deadline) {
            return self.fail(Error::Expired);
        }
        Ok(())
    }

    /// After Ledger::check_update, before any socket write. Local refusals
    /// send nothing and consume no ordinal. Treat Unchanged as a local skip.
    pub fn begin(
        &mut self,
        key: Key,
        value: Booking,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), Error> {
        self.tick(now)?;
        if self.pending.is_some() {
            return Err(Error::Busy);
        }
        if deadline <= now {
            return Err(Error::Expired);
        }
        // A missing OPEN can still arrive. A completed connection can
        // never reopen under the same generation.
        if self.rows.iter().any(|(r, active)| {
            key.process == self.binding.process_generation
                && (r.vm, r.vm_generation) == (key.vm, key.vm_generation)
                && (r.generation > key.generation || (r.generation == key.generation && !active))
        }) {
            return Err(Error::Retired);
        }
        let Some((r, _)) = self.rows.iter().find(|(r, active)| {
            *active
                && key.process == self.binding.process_generation
                && (r.vm, r.vm_generation, r.generation)
                    == (key.vm, key.vm_generation, key.generation)
        }) else {
            return Err(Error::Inactive);
        };
        if r.budget == value {
            return Err(Error::Unchanged);
        }
        self.pending = Some(Pending {
            key,
            value,
            deadline,
            ack: false,
            seen: false,
        });
        Ok(())
    }

    /// Feed Client::finish exactly once. An explicit rejection without
    /// observation cancels the comparison. Preserve the client result for
    /// the caller. All indeterminate outcomes retire this worker's gate.
    pub fn reply(
        &mut self,
        result: Result<(Key, Booking), cvb1::Error>,
        now: Instant,
    ) -> Result<(), Error> {
        self.tick(now)?;
        match (&mut self.pending, result) {
            (Some(p), Ok(pair)) if !p.ack && pair == (p.key, p.value) => p.ack = true,
            (Some(p), Err(cvb1::Error::Rejected(_))) if !p.ack && !p.seen => self.pending = None,
            _ => return self.fail(Error::Conflict),
        }
        Ok(())
    }

    /// Consume the strict reader's current committed group exactly once.
    /// The reader has already validated all non-update transitions and sums.
    pub fn group(&mut self, reader: &Reader, now: Instant) -> Result<(), Error> {
        self.tick(now)?;
        let (Some(s), Some(rows)) = (reader.last_booking(), reader.session_rows()) else {
            return self.fail(Error::Conflict);
        };
        if reader.closed || s.binding != self.binding || self.seq.checked_add(1) != Some(s.seq) {
            return self.fail(Error::Conflict);
        }
        if s.event == Event::Update {
            let Some(p) = &mut self.pending else {
                return self.fail(Error::Conflict);
            };
            // Strict reader already checked that only this active row changed.
            if p.seen || reader.last_update() != Some((p.key, p.value)) {
                return self.fail(Error::Conflict);
            }
            p.seen = true;
        }
        self.rows = rows
            .iter()
            .map(|r| {
                let active = match s.event {
                    Event::Open { vm, .. } if r.vm == vm => true,
                    Event::Finish { vm, .. } if r.vm == vm => false,
                    _ => self.rows.iter().any(|(old, open)| old.vm == r.vm && *open),
                };
                (*r, active)
            })
            .collect();
        self.seq = s.seq;
        Ok(())
    }

    /// Try after either input. Some(n) is the new ledger ordinal only.
    /// The ledger mutation is in-memory and performs no I/O.
    pub fn commit(&mut self, ledger: &mut Ledger, now: Instant) -> Result<Option<u64>, Error> {
        self.tick(now)?;
        let Some(p) = &self.pending else {
            return Ok(None);
        };
        if !p.ack || !p.seen {
            return Ok(None);
        }
        let Some(n) = self.ordinal.checked_add(1) else {
            return self.fail(Error::Conflict);
        };
        if ledger.ack(&self.binding, n, p.key, p.value).is_err() {
            return self.fail(Error::Conflict);
        }
        self.ordinal = n;
        self.pending = None;
        Ok(Some(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::booking::{release::Session, Record};
    use std::time::Duration;
    const K: Key = Key {
        process: 17,
        vm: 1,
        vm_generation: 41,
        generation: 1,
    };
    const J: Key = Key {
        vm: 2,
        vm_generation: 42,
        ..K
    };
    const BASE: Booking = Booking {
        percent: 20,
        bytes: 40000,
    };
    const A: Booking = Booking {
        percent: 30,
        ..BASE
    };
    const Z: Booking = Booking { bytes: 50000, ..A };
    struct Test {
        gate: UpdateOrder,
        ledger: Ledger,
        reader: Reader,
        sessions: [Session; 2],
        now: Instant,
        end: Instant,
    }
    impl Test {
        fn new() -> Self {
            let b = Binding {
                host: "lab".into(),
                bdf: "0000:01:00.0".into(),
                inventory_generation: 1,
                process_generation: 17,
                limits: Booking {
                    percent: 80,
                    bytes: 100000,
                },
            };
            let mut ledger = Ledger::new("lab".into(), 1, 0).unwrap();
            ledger.reserve(&b, &[(K, BASE), (J, BASE)]).unwrap();
            let now = Instant::now();
            let mut t = Self {
                gate: UpdateOrder::new(b.clone()),
                ledger,
                reader: Reader::new_strict(b).unwrap(),
                sessions: [K, J].map(|k| Session::new(k).unwrap()),
                now,
                end: now + Duration::from_secs(2),
            };
            for e in [
                "start",
                "open vm=1 vm_generation=41 generation=1",
                "open vm=2 vm_generation=42 generation=1",
            ] {
                t.feed(e, BASE, BASE).unwrap();
            }
            t
        }
        fn feed(&mut self, event: &str, a: Booking, b: Booking) -> Result<(), Error> {
            let prefix = if event == "update" {
                let (k, v) = if b != BASE { (J, b) } else { (K, a) };
                format!(
                    "vgpu_update vm={} vm_generation={} generation=1 percent={} limit_bytes={}\n",
                    k.vm, k.vm_generation, v.percent, v.bytes
                )
            } else {
                String::new()
            };
            self.feed_with_prefix(prefix, event, a, b)
        }
        fn feed_with_prefix(
            &mut self,
            mut line: String,
            event: &str,
            a: Booking,
            b: Booking,
        ) -> Result<(), Error> {
            let seq = self.gate.seq + 1;
            for (k, v) in [(K, a), (J, b)] {
                let g = u32::from(seq > k.vm);
                line+=&format!("vgpu_session seq={seq} index={} count=2 vm={} vm_generation={} generation={g} percent={} limit_bytes={}\n",k.vm,k.vm,k.vm_generation,v.percent,v.bytes);
            }
            line += &format!(
                "vgpu_booking booked_percent={} booked_bytes={} seq={seq} event={event}\n",
                a.percent + b.percent,
                a.bytes + b.bytes
            );
            if !matches!(
                self.reader
                    .read_next(&mut line.as_bytes(), &mut self.sessions),
                Ok(Record::Booking(_))
            ) {
                let _ = self.gate.close();
                return Err(Error::Conflict);
            }
            self.gate.group(&self.reader, self.now)
        }
        fn start(&mut self, v: Booking) {
            self.gate.begin(K, v, self.end, self.now).unwrap();
        }
        fn assert_blocked(&mut self) {
            assert_eq!(
                self.gate.commit(&mut self.ledger, self.now),
                Err(Error::Closed)
            );
            assert_eq!(self.gate.reply(Ok((K, A)), self.now), Err(Error::Closed));
            assert_eq!(
                self.gate.begin(K, A, self.end, self.now),
                Err(Error::Closed)
            );
            assert_eq!(
                self.ledger.held("0000:01:00.0").unwrap().1,
                Booking {
                    percent: 40,
                    bytes: 80000
                }
            );
        }
    }
    #[test]
    fn both_orders_one_slot_and_two_ordinals() {
        for first in [true, false] {
            let mut t = Test::new();
            for (n, v) in [(1, A), (2, Z)] {
                t.start(v);
                for ack in [first, !first] {
                    assert_eq!(t.gate.begin(J, A, t.end, t.now), Err(Error::Busy));
                    if ack {
                        t.gate.reply(Ok((K, v)), t.now).unwrap()
                    } else {
                        t.feed("update", v, BASE).unwrap()
                    }
                    assert_eq!(
                        t.gate.commit(&mut t.ledger, t.now),
                        Ok((ack != first).then_some(n))
                    );
                }
            }
            assert_eq!(t.gate.seq, 5);
            assert_eq!(
                t.ledger.held("0000:01:00.0").unwrap().1,
                Booking {
                    percent: 50,
                    bytes: 90000
                }
            );
        }
    }
    #[test]
    fn wrong_target_or_intermediate_value_stops_before_same_final_budget() {
        for (a, b) in [
            (BASE, A),
            (Z, BASE),
            (Booking { percent: 21, ..A }, BASE),
            (BASE, BASE),
        ] {
            let mut t = Test::new();
            t.start(A);
            t.gate.reply(Ok((K, A)), t.now).unwrap();
            assert_eq!(t.feed("update", a, b), Err(Error::Conflict));
            t.assert_blocked();
        }
    }
    #[test]
    fn late_rejected_group_cannot_satisfy_another_vm_with_identical_target() {
        for ack_first in [false, true] {
            let mut t = Test::new();
            t.start(Z);
            t.gate
                .reply(Err(cvb1::Error::Rejected(cvb1::Rejection::Busy)), t.now)
                .unwrap();
            t.gate.begin(J, Z, t.end, t.now).unwrap();
            if ack_first {
                t.gate.reply(Ok((J, Z)), t.now).unwrap();
                assert_eq!(t.gate.commit(&mut t.ledger, t.now), Ok(None));
            }
            // Structurally valid group for K, with exactly J's requested values.
            assert_eq!(t.feed("update", Z, BASE), Err(Error::Conflict));
            assert_eq!(t.reader.last_update(), Some((K, Z)));
            assert_eq!(t.reader.observed_budget(J), Some(BASE));
            assert_eq!(t.gate.reply(Ok((J, Z)), t.now), Err(Error::Closed));
            assert_eq!(t.gate.ordinal, 0);
            t.assert_blocked();
        }
    }

    #[test]
    fn exact_ack_and_unambiguous_rejection() {
        for pair in [
            (J, A),
            (Key { process: 18, ..K }, A),
            (
                Key {
                    vm_generation: 42,
                    ..K
                },
                A,
            ),
            (Key { generation: 2, ..K }, A),
            (K, Z),
            (K, BASE),
        ] {
            let mut t = Test::new();
            t.start(A);
            assert_eq!(t.gate.reply(Ok(pair), t.now), Err(Error::Conflict));
            t.assert_blocked();
        }
        let nack = Err(cvb1::Error::Rejected(cvb1::Rejection::Busy));
        let mut t = Test::new();
        t.start(A);
        t.gate.reply(nack, t.now).unwrap();
        t.start(Z);
        t.feed("update", Z, BASE).unwrap();
        t.gate.reply(Ok((K, Z)), t.now).unwrap();
        assert_eq!(t.gate.commit(&mut t.ledger, t.now), Ok(Some(1)));
        let mut t = Test::new();
        t.start(A);
        t.feed("update", A, BASE).unwrap();
        assert!(t.gate.reply(nack, t.now).is_err());
        t.assert_blocked();
    }
    #[test]
    fn missing_ack_eof_duplicates_and_deadlines_are_terminal() {
        for case in 0..9 {
            let mut t = Test::new();
            t.start(A);
            if case != 4 {
                t.feed("update", A, BASE).unwrap()
            }
            if case >= 4 {
                t.gate.reply(Ok((K, A)), t.now).unwrap()
            }
            match case {
                0 => assert!(t
                    .gate
                    .reply(
                        Err(cvb1::Error::Unconfirmed(std::io::ErrorKind::BrokenPipe)),
                        t.now
                    )
                    .is_err()),
                1 | 5 => assert!(t.gate.close().is_err()),
                2 => assert_eq!(t.gate.reply(Ok((K, A)), t.end), Err(Error::Expired)),
                3 => assert_eq!(t.gate.tick(t.end), Err(Error::Expired)),
                4 => {
                    t.now = t.end;
                    assert_eq!(t.feed("update", A, BASE), Err(Error::Expired))
                }
                6 => assert_eq!(t.gate.commit(&mut t.ledger, t.end), Err(Error::Expired)),
                7 => assert!(t.gate.reply(Ok((K, A)), t.now).is_err()),
                _ => assert!(t.feed("update", A, BASE).is_err()),
            }
            t.assert_blocked();
        }
    }
    #[test]
    fn retired_connection_is_refused_locally_without_blocking_its_peer() {
        let mut t = Test::new();
        t.feed("finish vm=1 vm_generation=41 generation=1", BASE, BASE)
            .unwrap();
        assert_eq!(t.gate.begin(K, A, t.end, t.now), Err(Error::Retired));
        assert_eq!(t.gate.begin(J, BASE, t.end, t.now), Err(Error::Unchanged));
        assert!(t.gate.pending.is_none());
    }

    #[test]
    fn local_skip_leaves_no_pending_request_and_unsolicited_update_is_terminal() {
        let mut t = Test::new();
        for key in [K, J] {
            assert_eq!(t.gate.begin(key, BASE, t.end, t.now), Err(Error::Unchanged));
            assert!(t.gate.pending.is_none());
            assert_eq!(t.gate.ordinal, 0);
        }
        // A well-formed group for a real change is still unsolicited.
        assert_eq!(t.feed("update", A, BASE), Err(Error::Conflict));
        assert!(t.reader.last_update().is_some());
        t.assert_blocked();
    }

    #[test]
    fn late_ok_after_reopen_never_credits_the_successor() {
        let next = Key { generation: 2, ..K };
        for late_group in [None, Some(1), Some(2)] {
            let b = Binding {
                host: "lab".into(),
                bdf: "0000:01:00.0".into(),
                inventory_generation: 1,
                process_generation: 17,
                limits: Booking {
                    percent: 80,
                    bytes: 100000,
                },
            };
            let mut ledger = Ledger::new("lab".into(), 1, 0).unwrap();
            ledger.reserve(&b, &[(K, BASE), (next, BASE)]).unwrap();
            let mut gate = UpdateOrder::new(b.clone());
            let mut reader = Reader::new_strict(b.clone()).unwrap();
            let mut sessions = [K, next].map(|key| Session::new(key).unwrap());
            let now = Instant::now();
            let end = now + Duration::from_secs(2);
            let mut wire = String::new();
            for (seq, g, event) in [
                (1, 0, "start"),
                (2, 1, "open"),
                (3, 1, "finish"),
                (4, 2, "open"),
            ] {
                let suffix = if g == 0 {
                    String::new()
                } else {
                    format!(" vm=1 vm_generation=41 generation={g}")
                };
                wire+=&format!("vgpu_session seq={seq} index=1 count=1 vm=1 vm_generation=41 generation={g} percent=20 limit_bytes=40000\nvgpu_booking booked_percent=20 booked_bytes=40000 seq={seq} event={event}{suffix}\n");
                if seq == 3 {
                    wire+="vgpu_release vm=1 generation=1 frames=1 gpu_ns=100 throttled=0 queue_peak=1 discarded=0 reason=eof pool_used_bytes=0 pool_reserved_bytes=0 vm_generation=41 percent=20 limit_bytes=40000 delivered=1\n";
                }
            }
            if let Some(g) = late_group {
                wire+=&format!("vgpu_update vm=1 vm_generation=41 generation={g} percent=30 limit_bytes=50000\nvgpu_session seq=5 index=1 count=1 vm=1 vm_generation=41 generation={g} percent=30 limit_bytes=50000\nvgpu_booking booked_percent=30 booked_bytes=50000 seq=5 event=update\n");
            }
            let mut pipe = wire.as_bytes();
            for seq in 1..=4 {
                let Record::Booking(s) = reader.read_next(&mut pipe, &mut sessions).unwrap() else {
                    panic!()
                };
                assert_eq!(s.seq, seq);
                gate.group(&reader, now).unwrap();
                if seq == 2 {
                    gate.begin(K, Z, end, now).unwrap();
                }
                if seq == 3 {
                    assert!(
                        matches!(reader.read_next(&mut pipe,&mut sessions),Ok(Record::Released(r)) if r.key==K)
                    );
                }
            }
            assert_eq!(gate.begin(next, Z, end, now), Err(Error::Busy));
            gate.reply(Ok((K, Z)), now).unwrap();
            assert_eq!(gate.commit(&mut ledger, now), Ok(None));
            match (late_group, reader.read_next(&mut pipe, &mut sessions)) {
                (None, Ok(Record::Eof { .. })) | (Some(1), Err(_)) => {
                    assert_eq!(gate.close(), Err(Error::Closed))
                }
                (Some(2), Ok(Record::Booking(_))) => {
                    assert_eq!(gate.group(&reader, now), Err(Error::Conflict))
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(gate.commit(&mut ledger, now), Err(Error::Closed));
            assert_eq!(gate.ordinal, 0);
            assert_eq!(reader.observed_budget(K), Some(BASE));
            assert!(sessions[1].final_report().is_none());
            assert_eq!(ledger.held(&b.bdf), Some((&b, BASE)));
        }
    }

    #[test]
    fn client_socket_success_and_loss_after_group() {
        use std::{
            io::{Read, Write},
            os::unix::net::UnixStream,
        };
        for lost in [false, true] {
            let mut t = Test::new();
            let (socket, mut worker) = UnixStream::pair().unwrap();
            let timeout = Duration::from_secs(2);
            worker.set_read_timeout(Some(timeout)).unwrap();
            worker.set_write_timeout(Some(timeout)).unwrap();
            let mut client = cvb1::Client::new(socket, K.process, timeout).unwrap();
            t.start(A);
            client.begin(K, A).unwrap();
            let mut request = [0; 36];
            worker.read_exact(&mut request).unwrap();
            assert_eq!(&request[..4], b"CVB1");
            t.feed("update", A, BASE).unwrap();
            if !lost {
                worker.write_all(b"OK\n").unwrap()
            }
            drop(worker);
            let result = t.gate.reply(client.finish(), Instant::now());
            if lost {
                assert!(result.is_err());
                t.assert_blocked();
            } else {
                result.unwrap();
                assert_eq!(t.gate.commit(&mut t.ledger, Instant::now()), Ok(Some(1)));
            }
        }
    }
}
