//! One shared ledger per host. Only the broker that reconciled prior workers
//! can construct this owner. Never keep its mutex across process or socket I/O.
use super::{control, Binding, ExitEvidence, Key};
use libcorevm::gpu::{
    booking::{
        ledger::{Error as LedgerError, Ledger, SavedReservation},
        Booking,
    },
    cvb1::{Error, Rejection},
};
use std::{
    io,
    os::unix::net::UnixListener,
    process::Command,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

pub(crate) struct HostWorkers(Mutex<Ledger>);

pub(crate) struct SessionControl<'a> {
    host: &'a HostWorkers,
    owner: &'a Binding,
    connection: &'a mut control::Control,
    ordinal: u64,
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
                return Err(Error::Closed);
            }
        }
        if let Err(error) = self.connection.update(key, budget) {
            self.failed = matches!(error, Error::Unconfirmed(_) | Error::Closed);
            return Err(error);
        }
        let next = self.ordinal.checked_add(1);
        if let (Some(n), Ok(mut ledger)) = (next, self.host.lock()) {
            if ledger.ack(self.owner, n, key, budget).is_ok() {
                self.ordinal = n;
                return Ok(());
            }
        }
        self.failed = true;
        Err(Error::Unconfirmed(io::ErrorKind::InvalidData))
    }
}

impl HostWorkers {
    /// Host identity and both generation counters come from the trusted owner.
    /// Compare the independent list of outstanding bindings with the saved
    /// plans before allowing a new worker. The caller must obtain both from
    /// the same reconciled inventory. Missing evidence is not an empty list.
    pub(crate) fn reconciled(
        host: String,
        inventory: u64,
        previous: u64,
        outstanding: &[Binding],
        saved: &[SavedReservation<'_>],
    ) -> Result<Self, LedgerError> {
        if outstanding.len() != saved.len() {
            return Err(LedgerError::Unconfirmed);
        }
        let ledger = Ledger::restore(host, inventory, previous, saved)?;
        let mut seen = std::collections::BTreeSet::new();
        for owner in outstanding {
            if !seen.insert(&owner.bdf) || ledger.held(&owner.bdf).map(|p| p.0) != Some(owner) {
                return Err(LedgerError::Unconfirmed);
            }
        }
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
        let keys: Vec<_> = plan.iter().map(|(key, _)| *key).collect();
        let mut synchronized = false;
        let result = control::supervise_controlled(
            command,
            binding.clone(),
            &keys,
            listener,
            timeout,
            |connection| {
                let mut control = SessionControl {
                    host: self,
                    owner: &binding,
                    connection,
                    ordinal: 0,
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
    let mut session = SessionControl {
        host: &host,
        owner: &binding,
        connection: &mut connection,
        ordinal: 0,
        failed: false,
    };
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
    assert_eq!(session.ordinal, 0);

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
    assert_eq!(session.ordinal, 1);
    assert_eq!(host.held(&binding.bdf).unwrap().unwrap().1, binding.limits);
}
