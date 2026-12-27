//! One shared ledger per host. Only the broker that reconciled prior workers
//! can construct this owner. Never keep its mutex across process or socket I/O.
use super::{control, Binding, ExitEvidence, Key};
use libcorevm::gpu::{
    booking::{
        ledger::{Error as LedgerError, Ledger},
        Booking,
    },
    cvb1::Error,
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
        // The channel checks the exact key and both limits. A rejected request
        // leaves the plan intact. An uncertain reply invalidates exit evidence.
        self.connection.update(key, budget)?;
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
    /// A process restart alone does not establish a clean inventory.
    pub(crate) fn reconciled(
        host: String,
        inventory: u64,
        previous: u64,
    ) -> Result<Self, LedgerError> {
        Ok(Self(Mutex::new(Ledger::new(host, inventory, previous)?)))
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
