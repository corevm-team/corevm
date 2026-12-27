//! One shared ledger per host. Only the broker that reconciled prior workers
//! can construct this owner. Never keep its mutex across process or socket I/O.
use super::{control, Binding, ExitEvidence, Key};
use libcorevm::gpu::{
    booking::{
        ledger::{Error as LedgerError, Ledger, SavedReservation, SessionCheckpoint},
        update_order::{Error as OrderError, UpdateOrder},
        Booking, Reader,
    },
    cvb1::{Error, Rejection},
};
use std::{
    io,
    os::unix::net::UnixListener,
    process::Command,
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

pub(crate) struct HostWorkers(Mutex<Ledger>);

// Scoped to one authenticated child. Only the controller thread advances
// the ledger. The pipe reader never takes the host lock or waits for I/O
// on the control connection.
pub(super) struct Updates {
    order: Mutex<UpdateOrder>,
    changed: Condvar,
}

impl Updates {
    pub(super) fn new(binding: Binding) -> Self {
        Self {
            order: Mutex::new(UpdateOrder::new(binding)),
            changed: Condvar::new(),
        }
    }

    pub(super) fn group(&self, reader: &Reader) -> Option<()> {
        let result = self.order.lock().ok()?.group(reader, Instant::now());
        self.changed.notify_one();
        result.ok()
    }

    pub(super) fn close(&self) -> bool {
        let ok = self
            .order
            .lock()
            .is_ok_and(|mut order| order.close().is_ok());
        self.changed.notify_one();
        ok
    }

    fn wait<'a>(
        &self,
        order: MutexGuard<'a, UpdateOrder>,
        deadline: Instant,
    ) -> Result<MutexGuard<'a, UpdateOrder>, Error> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::Unconfirmed(io::ErrorKind::TimedOut));
        }
        self.changed
            .wait_timeout(order, left)
            .map(|(guard, _)| guard)
            .map_err(|_| Error::Closed)
    }
}

pub(crate) struct SessionControl<'a> {
    host: &'a HostWorkers,
    owner: &'a Binding,
    connection: &'a mut control::Control,
    updates: &'a Updates,
    timeout: Duration,
    failed: bool,
}

impl SessionControl<'_> {
    pub(crate) fn update(&mut self, key: Key, budget: Booking) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Closed);
        }
        // The host may have reserved less than the worker's entire pool.
        // Project both totals while locked, then release the lock before I/O.
        let projection = self
            .host
            .lock()
            .map(|l| l.check_update(self.owner, key, budget));
        match projection {
            Ok(Ok(_)) => {}
            Ok(Err(LedgerError::TimeExceeded)) => {
                return Err(Error::Rejected(Rejection::WeightExceeded))
            }
            Ok(Err(LedgerError::VramExceeded)) => {
                return Err(Error::Rejected(Rejection::PoolExceeded))
            }
            Ok(Err(LedgerError::Overflow)) => return Err(Error::Rejected(Rejection::Overflow)),
            Ok(Err(LedgerError::StaleGeneration)) => {
                return Err(Error::Rejected(Rejection::StaleGeneration))
            }
            Ok(Err(LedgerError::InvalidPlan)) => return Err(Error::InvalidInput),
            _ => {
                self.failed = true;
                self.updates.close();
                self.connection.abort();
                return Err(Error::Closed);
            }
        }
        let result = self.confirm(key, budget);
        if matches!(result, Err(Error::Unconfirmed(_) | Error::Closed)) {
            self.failed = true;
            self.updates.close();
            self.connection.abort();
        }
        result
    }

    fn confirm(&mut self, key: Key, budget: Booking) -> Result<(), Error> {
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or(Error::InvalidInput)?;
        let conflict = |reason| {
            Error::Unconfirmed(match reason {
                OrderError::Expired => io::ErrorKind::TimedOut,
                _ => io::ErrorKind::InvalidData,
            })
        };
        // The socket may connect before the corresponding OPEN has been
        // consumed. Do not send an update for an unobserved connection.
        let mut order = self.updates.order.lock().map_err(|_| Error::Closed)?;
        loop {
            match order.begin(key, budget, deadline, Instant::now()) {
                Ok(()) => break,
                Err(OrderError::Unchanged) => return Ok(()),
                Err(OrderError::Retired) => {
                    return Err(Error::Rejected(Rejection::StaleGeneration))
                }
                Err(OrderError::Inactive) => order = self.updates.wait(order, deadline)?,
                Err(e) => return Err(conflict(e)),
            }
        }
        drop(order);
        let reply = self.connection.update(key, budget, deadline);
        let mut order = self.updates.order.lock().map_err(|_| Error::Closed)?;
        let verified = order.reply(reply.map(|()| (key, budget)), Instant::now());
        if let Err(e @ Error::Unconfirmed(_)) = reply {
            return Err(e);
        }
        verified.map_err(conflict)?;
        reply?;
        loop {
            // A positive ACK and an exact marked session group are both
            // necessary. Release the host ledger before sleeping.
            {
                let mut ledger = self.host.lock().map_err(|_| Error::Closed)?;
                if order
                    .commit(&mut ledger, Instant::now())
                    .map_err(conflict)?
                    .is_some()
                {
                    return Ok(());
                }
            }
            order = self.updates.wait(order, deadline)?;
        }
    }
}

impl HostWorkers {
    /// Host identity and both generation counters come from the trusted owner.
    /// Compare the independent list of per-session budgets with the saved
    /// plans before allowing a new worker. The caller must obtain both from
    /// the same reconciled inventory. Missing evidence is not an empty list.
    pub(crate) fn reconciled(
        host: String,
        inventory: u64,
        previous: u64,
        outstanding: &[SessionCheckpoint<'_>],
        saved: &[SavedReservation<'_>],
    ) -> Result<Self, LedgerError> {
        let ledger = Ledger::restore_checked(host, inventory, previous, saved, outstanding)?;
        Ok(Self(Mutex::new(ledger)))
    }

    fn lock(&self) -> io::Result<MutexGuard<'_, Ledger>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("GPU ledger unavailable"))
    }

    pub(crate) fn held(&self, bdf: &str) -> io::Result<Option<(Binding, Booking)>> {
        Ok(self
            .lock()?
            .held(bdf)
            .map(|(owner, total)| (owner.clone(), total)))
    }

    pub(crate) fn supervise(
        &self,
        command: &mut Command,
        binding: Binding,
        plan: &[(Key, Booking)],
        listener: UnixListener,
        timeout: Duration,
        drive: impl FnOnce(&mut SessionControl<'_>),
    ) -> io::Result<ExitEvidence> {
        self.lock()?.reserve(&binding, plan).map_err(|reason| {
            let kind = if reason == LedgerError::Occupied {
                io::ErrorKind::WouldBlock
            } else {
                io::ErrorKind::InvalidInput
            };
            io::Error::new(kind, format!("GPU reservation rejected ({reason:?})"))
        })?;
        let mut synchronized = false;
        let result = control::supervise_controlled(
            command,
            binding.clone(),
            plan,
            listener,
            timeout,
            |connection, updates| {
                let mut control = SessionControl {
                    host: self,
                    owner: &binding,
                    connection,
                    updates,
                    timeout,
                    failed: false,
                };
                drive(&mut control);
                synchronized = !control.failed;
            },
        );
        let evidence = result.as_ref().ok();
        let settled = self.lock()?.settle(
            &binding,
            synchronized && evidence.is_some_and(|e| e.status.success()),
            evidence.and_then(|e| e.last_booking.as_ref()),
            evidence.and_then(|e| e.releases.as_deref()),
        );
        let mut exit = result?;
        if settled.is_err() {
            exit.releases = None;
        }
        Ok(exit)
    }
}

#[test]
fn host_limits_stop_both_overbookings_before_the_worker_socket() {
    use libcorevm::gpu::cvb1::Client;
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };

    const GIB: u64 = 1 << 30;
    let budget = |percent, bytes| Booking { percent, bytes };
    let host = HostWorkers::reconciled("lab".into(), 5, 16, &[], &[]).unwrap();
    let binding = Binding {
        host: "lab".into(),
        bdf: "0000:01:00.0".into(),
        inventory_generation: 5,
        process_generation: 17,
        limits: budget(70, 5 * GIB),
    };
    let key = Key {
        process: 17,
        vm: 1,
        vm_generation: 41,
        generation: 1,
    };
    let other = Key {
        vm: 2,
        vm_generation: 42,
        ..key
    };
    let next = Key {
        generation: 2,
        ..key
    };
    let plan = [
        (key, budget(20, 2 * GIB)),
        (next, budget(20, 2 * GIB)),
        (other, budget(40, 2 * GIB)),
    ];
    host.lock().unwrap().reserve(&binding, &plan).unwrap();
    let (client, mut peer) = UnixStream::pair().unwrap();
    let mut connection = control::Control::new(
        Client::new(client, 17, Duration::from_secs(2)).unwrap(),
        budget(100, 8 * GIB),
        &[key, next, other],
    );
    let updates = Updates::new(binding.clone());
    let mut reader = Reader::new_strict(binding.clone()).unwrap();
    let mut expected =
        [key, next, other].map(|key| libcorevm::gpu::booking::release::Session::new(key).unwrap());
    let mut group = |seq: u64, generation: u32, percent: u8, gib: u64, event: &str| {
        let bytes = gib * GIB;
        let mut wire = String::new();
        if event == "update" {
            wire.push_str(&format!("vgpu_update vm=1 vm_generation=41 generation={generation} percent={percent} limit_bytes={bytes}\n"));
        }
        wire.push_str(&format!("vgpu_session seq={seq} index=1 count=2 vm=1 vm_generation=41 generation={generation} percent={percent} limit_bytes={bytes}\n"));
        wire.push_str(&format!("vgpu_session seq={seq} index=2 count=2 vm=2 vm_generation=42 generation=0 percent=40 limit_bytes={}\n", 2 * GIB));
        wire.push_str(&format!(
            "vgpu_booking booked_percent={} booked_bytes={} seq={seq} event={event}\n",
            percent + 40,
            bytes + 2 * GIB
        ));
        reader
            .read_next(&mut wire.as_bytes(), &mut expected)
            .unwrap();
        updates.group(&reader).unwrap();
    };
    group(1, 0, 20, 2, "start");
    group(2, 2, 20, 2, "open vm=1 vm_generation=41 generation=2");
    let mut session = SessionControl {
        host: &host,
        owner: &binding,
        connection: &mut connection,
        updates: &updates,
        timeout: Duration::from_secs(2),
        failed: false,
    };
    // An unchanged assignment consumes neither an ACK nor a worker event.
    session.update(next, budget(20, 2 * GIB)).unwrap();
    assert_eq!(
        session.update(key, budget(31, 2 * GIB)),
        Err(Error::Rejected(Rejection::WeightExceeded))
    );
    assert_eq!(
        session.update(key, budget(20, 3 * GIB + 1)),
        Err(Error::Rejected(Rejection::PoolExceeded))
    );
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        host.held(&binding.bdf).unwrap().unwrap().1,
        budget(60, 4 * GIB)
    );

    peer.set_nonblocking(false).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut wire = [0; 36];
            peer.read_exact(&mut wire).unwrap();
            assert_eq!(&wire[..4], b"CVB1");
            assert_eq!(&wire[20..24], &next.generation.to_le_bytes());
            assert_eq!(&wire[24..28], &30u32.to_le_bytes());
            assert_eq!(&wire[28..], &(3 * GIB).to_le_bytes());
            assert_eq!(
                host.held(&binding.bdf).unwrap().unwrap().1,
                budget(60, 4 * GIB)
            );
            peer.write_all(b"OK\n").unwrap();
            group(3, 2, 30, 3, "update");
        });
        session.update(next, budget(30, 3 * GIB)).unwrap();
    });
    assert_eq!(
        session.update(key, budget(20, 2 * GIB)),
        Err(Error::Rejected(Rejection::StaleGeneration))
    );
    assert!(!session.failed);
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(updates.close());
    assert_eq!(host.held(&binding.bdf).unwrap().unwrap().1, binding.limits);
}
