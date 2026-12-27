//! Single owner of the launcher's CVB1 connection. A positive reply is
//! evidence of an update only for this process and this exact session.
use super::{pool::Updates, Binding, ExitEvidence, Key, Release};
use libcorevm::gpu::{
    booking::Booking,
    cvb1::{Client, Error},
    ffi::check_worker_peer,
};
use std::{
    io,
    os::unix::net::UnixListener,
    process::Command,
    time::{Duration, Instant},
};

pub(crate) struct Control {
    client: Client,
    limits: Booking,
    expected: Vec<(Key, Option<Booking>)>,
    uncertain: bool,
}

impl Control {
    pub(super) fn new(client: Client, limits: Booking, keys: &[Key]) -> Self {
        Self {
            client,
            limits,
            expected: keys.iter().copied().map(|k| (k, None)).collect(),
            uncertain: false,
        }
    }

    pub(super) fn abort(&mut self) {
        self.uncertain = true;
        self.client.interrupt_handle().shutdown();
    }

    pub(super) fn failed(&self) -> bool {
        self.uncertain
    }

    pub(super) fn update(
        &mut self,
        key: Key,
        budget: Booking,
        deadline: Instant,
    ) -> Result<(), Error> {
        if self.uncertain {
            return Err(Error::Closed);
        }
        let (_, last) = self
            .expected
            .iter_mut()
            .find(|(k, _)| *k == key)
            .ok_or(Error::InvalidInput)?;
        if budget.percent > self.limits.percent || budget.bytes > self.limits.bytes {
            return Err(Error::InvalidInput);
        }
        match self.client.update_before(key, budget, deadline) {
            Ok((confirmed, value)) if confirmed == key && value == budget => {
                *last = Some(value);
                Ok(())
            }
            Err(error @ Error::Rejected(_)) => Err(error),
            other => {
                self.uncertain = true;
                Err(other
                    .err()
                    .unwrap_or(Error::Unconfirmed(io::ErrorKind::InvalidData)))
            }
        }
    }

    pub(super) fn matches(&self, reports: &[Release]) -> bool {
        !self.uncertain
            && reports.len() == self.expected.len()
            && self.expected.iter().zip(reports).all(|((key, budget), r)| {
                *key == r.key
                    && budget.is_none_or(|b| (b.percent, b.bytes) == (r.percent, r.limit_bytes))
            })
    }
}

/// The broker binds a private listener before starting the child. Keep the
/// connection alive until exit even if the caller has no more updates.
pub(super) fn supervise_controlled(
    command: &mut Command,
    binding: Binding,
    plan: &[(Key, Booking)],
    listener: UnixListener,
    timeout: Duration,
    drive: impl FnOnce(&mut Control, &Updates),
) -> io::Result<ExitEvidence> {
    let process = binding.process_generation;
    let limits = binding.limits;
    let deadline = Instant::now()
        .checked_add(timeout)
        .filter(|_| !timeout.is_zero())
        .ok_or(io::ErrorKind::InvalidInput)?;
    listener.set_nonblocking(true)?;
    let keys: Vec<_> = plan.iter().map(|(key, _)| *key).collect();
    let keys = keys.as_slice();
    let updates = Updates::new(binding.clone());
    let order = &updates;
    super::run(
        command,
        binding,
        keys,
        Some((plan, order)),
        move |pid, observation| {
            let socket = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if observation.lock().unwrap().failed {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        std::thread::sleep(left.min(Duration::from_millis(1)));
                    }
                    Err(e) => return Err(e),
                }
            };
            check_worker_peer(&socket, pid as i32).map_err(|_| io::ErrorKind::PermissionDenied)?;
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut control = Control::new(Client::new(socket, process, timeout)?, limits, keys);
            observation.lock().unwrap().attach(&control.client)?;
            drive(&mut control, order);
            Ok(Some(control))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    #[test]
    fn lost_reply_holds_the_entire_plan() {
        let (socket, worker) = UnixStream::pair().unwrap();
        let key = Key {
            process: 17,
            vm: 1,
            vm_generation: 41,
            generation: 1,
        };
        let budget = Booking {
            percent: 35,
            bytes: 2 << 30,
        };
        let mut control = Control {
            client: Client::new(socket, 17, Duration::from_secs(1)).unwrap(),
            limits: Booking {
                percent: 100,
                bytes: 6 << 30,
            },
            expected: vec![(key, Some(budget))],
            uncertain: false,
        };
        let mut report = crate::vm::gpu_worker::tests::sample_report();
        assert!(control.matches(&[report]));
        report.limit_bytes += 1;
        assert!(!control.matches(&[report]));
        report.limit_bytes -= 1;
        drop(worker);
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(matches!(
            control.update(key, budget, deadline),
            Err(Error::Unconfirmed(_))
        ));
        assert_eq!(control.update(key, budget, deadline), Err(Error::Closed));
        assert!(!control.matches(&[report]));
    }
}
