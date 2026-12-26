//! Blocking CVB1 controller for one authenticated worker control socket.
//! No request IDs exist on this stream. Never share or clone its descriptor.
use super::booking::{release::Key, Booking};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Protocol,
    Inactive,
    StaleGeneration,
    InvalidBudget,
    UnknownVm,
    Busy,
    WeightExceeded,
    PoolExceeded,
    LimitExceeded,
    Overflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidInput,
    Pending,
    NoPending,
    Rejected(Rejection),
    /// The worker might have applied the change. Retire the channel and
    /// reconcile this exact session before changing any reservation.
    Unconfirmed(ErrorKind),
    Closed,
}

pub struct Client {
    socket: UnixStream,
    process: u64,
    timeout: Duration,
    pending: Option<(Key, Booking, Instant)>,
    closed: bool,
}

impl Client {
    /// Take exclusive ownership of the broker end of the --control connection.
    pub fn new(socket: UnixStream, process: u64, timeout: Duration) -> io::Result<Self> {
        if process == 0 || timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        socket.set_nonblocking(false)?;
        Ok(Self {
            socket,
            process,
            timeout,
            pending: None,
            closed: false,
        })
    }

    /// Returns only the matching confirmed key and absolute limits.
    pub fn update(&mut self, key: Key, budget: Booking) -> Result<(Key, Booking), Error> {
        self.begin(key, budget)?;
        self.finish()
    }

    /// Sending alone never confirms a booking. Finish before the deadline.
    pub fn begin(&mut self, key: Key, budget: Booking) -> Result<(), Error> {
        self.begin_with(key, budget, Instant::now, UnixStream::write)
    }

    fn remaining(&mut self, deadline: Instant, now: Instant) -> Result<Duration, Error> {
        let left = deadline.saturating_duration_since(now);
        if left.is_zero() {
            return Err(self.retire(ErrorKind::TimedOut));
        }
        Ok(left)
    }

    fn begin_with(
        &mut self,
        key: Key,
        budget: Booking,
        now: impl Fn() -> Instant,
        mut write: impl FnMut(&mut UnixStream, &[u8]) -> io::Result<usize>,
    ) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if self.pending.is_some() {
            return Err(Error::Pending);
        }
        if key.process != self.process || key.check().is_err() {
            return Err(Error::InvalidInput);
        }
        let deadline = now().checked_add(self.timeout).ok_or(Error::InvalidInput)?;
        let mut wire = [0; 36];
        wire[..4].copy_from_slice(b"CVB1");
        wire[4..12].copy_from_slice(&key.vm.to_le_bytes());
        wire[12..20].copy_from_slice(&key.vm_generation.to_le_bytes());
        wire[20..24].copy_from_slice(&key.generation.to_le_bytes());
        wire[24..28].copy_from_slice(&u32::from(budget.percent).to_le_bytes());
        wire[28..].copy_from_slice(&budget.bytes.to_le_bytes());
        // Each syscall gets only the remainder of the same absolute budget.
        // Socket timeouts alone cannot account for rounding or descheduling.
        let mut unsent = &wire[..];
        while !unsent.is_empty() {
            let left = self.remaining(deadline, now())?;
            self.socket
                .set_write_timeout(Some(left))
                .map_err(|e| self.retire(e.kind()))?;
            self.remaining(deadline, now())?;
            let result = write(&mut self.socket, unsent);
            self.remaining(deadline, now())?;
            match result {
                Ok(0) => return Err(self.retire(ErrorKind::WriteZero)),
                Ok(n) => unsent = &unsent[n..],
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.retire(e.kind())),
            }
        }
        self.pending = Some((key, budget, deadline));
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(Key, Booking), Error> {
        self.finish_with(Instant::now, UnixStream::read)
    }

    fn finish_with(
        &mut self,
        now: impl Fn() -> Instant,
        mut read: impl FnMut(&mut UnixStream, &mut [u8]) -> io::Result<usize>,
    ) -> Result<(Key, Booking), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        let (key, budget, deadline) = self.pending.take().ok_or(Error::NoPending)?;
        let mut buf = [0; 32];
        let mut used = 0;
        loop {
            let remaining = self.remaining(deadline, now())?;
            self.socket
                .set_read_timeout(Some(remaining))
                .map_err(|e| self.retire(e.kind()))?;
            self.remaining(deadline, now())?;
            let result = read(&mut self.socket, &mut buf[used..]);
            self.remaining(deadline, now())?;
            match result {
                Ok(0) => return Err(self.retire(ErrorKind::UnexpectedEof)),
                Ok(n) => used += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.retire(e.kind())),
            }
            if buf[..used].contains(&b'\n') {
                break;
            }
            if used == buf.len() {
                return Err(self.retire(ErrorKind::InvalidData));
            }
        }
        use Rejection::*;
        let reason = match &buf[..used] {
            b"OK\n" => return Ok((key, budget)),
            b"ERR Protocol\n" => Protocol,
            b"ERR Inactive\n" => Inactive,
            b"ERR StaleGeneration\n" => StaleGeneration,
            b"ERR InvalidBudget\n" => InvalidBudget,
            b"ERR UnknownVm\n" => UnknownVm,
            b"ERR Busy\n" => Busy,
            b"ERR WeightExceeded\n" => WeightExceeded,
            b"ERR PoolExceeded\n" => PoolExceeded,
            b"ERR LimitExceeded\n" => LimitExceeded,
            b"ERR Overflow\n" => Overflow,
            _ => return Err(self.retire(ErrorKind::InvalidData)),
        };
        Err(Error::Rejected(reason))
    }

    fn retire(&mut self, kind: ErrorKind) -> Error {
        self.closed = true;
        let _ = self.socket.shutdown(Shutdown::Both);
        Error::Unconfirmed(kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const KEY: Key = Key {
        process: 1,
        vm: 7,
        vm_generation: 41,
        generation: 1,
    };
    const BUDGET: Booking = Booking {
        percent: 35,
        bytes: 2 << 30,
    };
    const LIMIT: Duration = Duration::from_secs(2);
    const TICK: Duration = Duration::from_nanos(1);

    fn pair() -> (Client, UnixStream) {
        let (socket, peer) = UnixStream::pair().unwrap();
        (Client::new(socket, KEY.process, LIMIT).unwrap(), peer)
    }

    fn retired(client: &mut Client, mut peer: UnixStream) {
        assert_eq!(client.finish(), Err(Error::Closed));
        assert_eq!(client.update(KEY, BUDGET), Err(Error::Closed));
        peer.set_nonblocking(true).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn fragmented_ok_must_return_strictly_before_original_deadline() {
        for elapsed in [LIMIT - TICK, LIMIT, LIMIT + TICK] {
            let (mut client, mut peer) = pair();
            let start = Instant::now();
            let clock = Cell::new(start);
            client
                .begin_with(
                    KEY,
                    BUDGET,
                    || clock.get(),
                    |socket, buf| {
                        let sent = socket.write(buf)?;
                        clock.set(start + LIMIT / 2);
                        Ok(sent)
                    },
                )
                .unwrap();
            let mut request = [0; 36];
            peer.read_exact(&mut request).unwrap();
            peer.write_all(b"OK\n").unwrap();
            let mut calls = 0;
            let response = client.finish_with(
                || clock.get(),
                |socket, buf| {
                    let n = socket.read(&mut buf[..1])?;
                    calls += 1;
                    if calls == 3 {
                        clock.set(start + elapsed);
                    }
                    Ok(n)
                },
            );
            assert_eq!(calls, 3);
            if elapsed < LIMIT {
                assert_eq!(response, Ok((KEY, BUDGET)));
            } else {
                assert_eq!(response, Err(Error::Unconfirmed(ErrorKind::TimedOut)));
                retired(&mut client, peer);
            }
        }
    }

    #[test]
    fn partial_writes_share_deadline_and_retire_even_after_last_byte() {
        for late_call in [1, 2] {
            let (mut client, mut peer) = pair();
            let start = Instant::now();
            let clock = Cell::new(start);
            let mut calls = 0;
            let result = client.begin_with(
                KEY,
                BUDGET,
                || clock.get(),
                |socket, buf| {
                    calls += 1;
                    let n = if calls == 1 { 9 } else { buf.len() };
                    let sent = socket.write(&buf[..n])?;
                    clock.set(
                        start
                            + if calls == late_call {
                                LIMIT + TICK
                            } else {
                                LIMIT / 2
                            },
                    );
                    Ok(sent)
                },
            );
            assert_eq!(result, Err(Error::Unconfirmed(ErrorKind::TimedOut)));
            assert_eq!(calls, late_call);
            let mut data = Vec::new();
            peer.read_to_end(&mut data).unwrap();
            assert_eq!(data.len(), if late_call == 1 { 9 } else { 36 });
            retired(&mut client, peer);
        }
    }
}
