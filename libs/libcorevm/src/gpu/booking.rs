//! Read-only consumer of a single authenticated worker stderr stream.
//! Bind once at launch. Never relabel delayed lines with the current inventory.
//! Totals describe reservations, never physical availability or release evidence.
pub mod ledger;
pub mod release;
mod strict;
pub mod update_order;
pub use strict::SessionBudget;

use super::{ffi::broker::REQUIRED_BYTES, valid_bdf};
use std::io::{self, BufRead, ErrorKind};

/// Maximum record size including LF, shared by booking and release diagnostics.
pub const RECORD_BYTES: usize = 513;

/// Read a single physical line from a blocking, buffered worker stderr pipe.
/// Dispatch the returned line to both consumers. Never drop the BufReader
/// between calls. EOF inside a record is an error, even for a partial tag.
/// Oversized records are discarded through LF without retaining their tail.
/// Retire the stream on I/O failure, including WouldBlock.
pub fn read_record<'a>(
    input: &mut impl BufRead,
    buffer: &'a mut [u8; RECORD_BYTES],
) -> io::Result<Option<&'a str>> {
    let mut used = 0;
    let mut oversized = false;
    loop {
        let chunk = match input.fill_buf() {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            result => result?,
        };
        if chunk.is_empty() {
            return if used == 0 && !oversized {
                Ok(None)
            } else {
                Err(ErrorKind::UnexpectedEof.into())
            };
        }
        let lf = chunk.iter().position(|&b| b == b'\n');
        let n = lf.map_or(chunk.len(), |i| i + 1);
        oversized |= n > buffer.len() - used;
        if !oversized {
            buffer[used..used + n].copy_from_slice(&chunk[..n]);
            used += n;
        }
        input.consume(n);
        if lf.is_some() {
            if oversized {
                return Err(ErrorKind::InvalidData.into());
            }
            return std::str::from_utf8(&buffer[..used])
                .map(Some)
                .map_err(|_| ErrorKind::InvalidData.into());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Booking {
    pub percent: u8,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub host: String,
    pub bdf: String,
    pub inventory_generation: u64,
    pub process_generation: u64,
    /// Trusted independent ceilings for this plan, supplied at launch.
    pub limits: Booking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Start,
    Update,
    Unused {
        vm: u64,
        vm_generation: u64,
    },
    Open {
        vm: u64,
        vm_generation: u64,
        generation: u32,
    },
    Finish {
        vm: u64,
        vm_generation: u64,
        generation: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub binding: Binding,
    pub seq: u64,
    pub booked: Booking,
    pub event: Event,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Binding,
    Framing,
    Fields,
    Limits,
    Gap,
    Closed,
    Stale,
    Conflict,
}

/// One reader per worker. On EOF retire this reader and treat its last
/// observation as historical. Keep outstanding releases unresolved.
pub struct Reader {
    binding: Binding,
    last: Option<Snapshot>,
    closed: bool,
    strict: Option<strict::State>,
}

fn number(value: &str) -> Result<u64, Error> {
    if !value.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Error::Fields);
    }
    value.parse().map_err(|_| Error::Fields)
}

impl Reader {
    pub fn new(binding: Binding) -> Result<Self, Error> {
        if binding.host.is_empty()
            || binding.host.trim() != binding.host
            || binding.host.chars().any(char::is_control)
            || !valid_bdf(&binding.bdf)
            || binding.inventory_generation == 0
            || binding.process_generation == 0
            || !(1..=100).contains(&binding.limits.percent)
            || binding.limits.bytes < REQUIRED_BYTES
        {
            return Err(Error::Binding);
        }
        Ok(Self {
            binding,
            last: None,
            closed: false,
            strict: None,
        })
    }

    /// Feed one bounded line including LF before asynchronous dispatch.
    /// Other diagnostics and exact repeats return None. Errors leave the
    /// previous observation intact. Sequence gaps never acknowledge a release.
    pub fn ingest(&mut self, line: &str) -> Result<Option<&Snapshot>, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        // Strict observations require the whole group and authorized keys.
        if self.strict.is_some() {
            return Err(Error::Conflict);
        }
        let Some(snapshot) = self.parse_booking(line)? else {
            return Ok(None);
        };
        self.last = Some(snapshot);
        Ok(self.last.as_ref())
    }

    fn parse_booking(&self, line: &str) -> Result<Option<Snapshot>, Error> {
        if line.split_ascii_whitespace().next() != Some("vgpu_booking") {
            return Ok(None);
        }
        let line = line.strip_suffix('\n').ok_or(Error::Framing)?;
        if line.len() >= RECORD_BYTES || !line.bytes().all(|c| c.is_ascii_graphic() || c == b' ') {
            return Err(Error::Framing);
        }
        let mut words = line
            .strip_prefix("vgpu_booking ")
            .ok_or(Error::Fields)?
            .split(' ');
        let mut take = |prefix: &str| {
            words
                .next()
                .and_then(|w| w.strip_prefix(prefix))
                .ok_or(Error::Fields)
        };
        let percent = u8::try_from(number(take("booked_percent=")?)?).map_err(|_| Error::Limits)?;
        let bytes = number(take("booked_bytes=")?)?;
        let seq = number(take("seq=")?)?;
        let kind = take("event=")?;
        if seq == 0 || (seq == 1) != (kind == "start") {
            return Err(Error::Fields);
        }
        let event = match kind {
            "start" => Event::Start,
            "update" => Event::Update,
            "unused" | "open" | "finish" => {
                let vm = number(take("vm=")?)?;
                let vm_generation = number(take("vm_generation=")?)?;
                if vm == 0 || vm_generation == 0 {
                    return Err(Error::Fields);
                }
                if kind == "unused" {
                    Event::Unused { vm, vm_generation }
                } else {
                    let generation = number(take("generation=")?)?;
                    if !(1..=65536).contains(&generation) {
                        return Err(Error::Fields);
                    }
                    let generation = generation as u32;
                    if kind == "open" {
                        Event::Open {
                            vm,
                            vm_generation,
                            generation,
                        }
                    } else {
                        Event::Finish {
                            vm,
                            vm_generation,
                            generation,
                        }
                    }
                }
            }
            _ => return Err(Error::Fields),
        };
        if words.next().is_some() {
            return Err(Error::Fields);
        }
        if percent > self.binding.limits.percent
            || bytes > self.binding.limits.bytes
            || (percent == 0 && (bytes != 0 || kind != "unused"))
            || (percent != 0 && bytes < REQUIRED_BYTES)
        {
            return Err(Error::Limits);
        }
        let booked = Booking { percent, bytes };
        if let Some(last) = &self.last {
            if seq < last.seq {
                return Err(Error::Stale);
            }
            if seq == last.seq {
                if self.strict.is_some() {
                    return Err(Error::Conflict);
                }
                return if last.booked == booked && last.event == event {
                    Ok(None)
                } else {
                    Err(Error::Conflict)
                };
            }
        }
        if self.last.as_ref().map_or(0, |s| s.seq).checked_add(1) != Some(seq) {
            return Err(Error::Gap);
        }
        Ok(Some(Snapshot {
            binding: self.binding.clone(),
            seq,
            booked,
            event,
        }))
    }
}

/// Only Released proves a session ended. Neither EOF nor a session end
/// proves process exit. The controller must reap its own child separately.
#[derive(Debug, PartialEq, Eq)]
pub enum Record {
    Booking(Snapshot),
    Released(release::Release),
    Eof { last: Option<Snapshot> },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    Io(ErrorKind),
    Booking(Error),
    Release(release::Error),
    UnexpectedSession,
}

impl Reader {
    /// Historical only, including after a truncated line or a sequence gap.
    pub fn last_booking(&self) -> Option<&Snapshot> {
        self.last.as_ref()
    }

    /// Keep one reader, buffered pipe and authorized session table together
    /// for the whole process generation. Never construct sessions from input.
    /// Hold the reader on a dedicated thread, not under a global registry lock.
    pub fn read_next(
        &mut self,
        input: &mut impl BufRead,
        expected: &mut [release::Session],
    ) -> Result<Record, ReadError> {
        if self.closed {
            return Err(ReadError::Booking(Error::Closed));
        }
        let result = self.next_record(input, expected);
        if self.strict.is_some() && result.is_err() {
            self.closed = true;
        }
        result
    }

    fn next_record(
        &mut self,
        input: &mut impl BufRead,
        expected: &mut [release::Session],
    ) -> Result<Record, ReadError> {
        let mut group = strict::Group::default();
        let mut buf = [0; RECORD_BYTES];
        loop {
            let line = match read_record(input, &mut buf) {
                Ok(Some(line)) => line,
                Ok(None) => {
                    self.closed = true;
                    if self.strict.as_ref().is_some_and(|state| {
                        self.last.is_none() || group.pending() || state.awaiting.is_some()
                    }) {
                        return Err(ReadError::Io(ErrorKind::UnexpectedEof));
                    }
                    return Ok(Record::Eof {
                        last: self.last.clone(),
                    });
                }
                Err(e) => {
                    self.closed = true;
                    return Err(ReadError::Io(e.kind()));
                }
            };
            if self.strict.is_some() && group.consume(line).map_err(ReadError::Booking)? {
                continue;
            }
            if let Some(snapshot) = self.parse_booking(line).map_err(ReadError::Booking)? {
                if let Some(state) = &mut self.strict {
                    state
                        .commit(group, &snapshot, expected)
                        .map_err(ReadError::Booking)?;
                }
                self.last = Some(snapshot.clone());
                return Ok(Record::Booking(snapshot));
            }
            let Some(report) = release::Release::parse(self.binding.process_generation, line)
                .map_err(ReadError::Release)?
            else {
                continue;
            };
            let mut matching = expected.iter_mut().filter(|s| s.key() == report.key);
            let session = matching.next().ok_or(ReadError::UnexpectedSession)?;
            if matching.next().is_some() {
                return Err(ReadError::UnexpectedSession);
            }
            if let Some(state) = &mut self.strict {
                state.check_release(&report).map_err(ReadError::Booking)?;
            }
            match session.finish(report).map_err(ReadError::Release)? {
                release::Outcome::Applied => {
                    if let Some(state) = &mut self.strict {
                        state.awaiting = None;
                    }
                    return Ok(Record::Released(report));
                }
                release::Outcome::Duplicate => continue,
                release::Outcome::Stale => return Err(ReadError::UnexpectedSession),
            }
        }
    }
}
