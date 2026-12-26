#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Eof,
    WriteError,
    ReadError,
    InvalidOpcode,
    Truncated,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Framing,
    Fields,
    Number,
    Identity,
    Reason,
    Counters,
    Conflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub process: u64,
    pub vm: u64,
    pub vm_generation: u64,
    pub generation: u32,
}

impl Key {
    pub(crate) fn check(self) -> Result<Self, Error> {
        // --reconnect accepts a u16 count in addition to the first stream.
        if self.process == 0
            || self.vm == 0
            || self.vm_generation == 0
            || !(1..=65536).contains(&self.generation)
        {
            return Err(Error::Identity);
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Release {
    pub key: Key,
    pub reason: Reason,
    pub frames: u64,
    pub delivered: u64,
    pub discarded: u64,
    pub gpu_ns: u128,
    pub throttled: u64,
    pub queue_peak: u8,
    pub percent: u8,
    pub limit_bytes: u64,
    pub pool_used_bytes: u64,
    pub pool_reserved_bytes: u64,
}

fn number<T: std::str::FromStr>(s: &str) -> Result<T, Error> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Number);
    }
    s.parse().map_err(|_| Error::Number)
}

impl Release {
    /// One bounded, LF-terminated stderr line. Other log types return None.
    /// Call on the original stream before putting the record on a queue.
    pub fn parse(process: u64, line: &str) -> Result<Option<Self>, Error> {
        if line.split_ascii_whitespace().next() != Some("vgpu_release") {
            return Ok(None);
        }
        let line = line.strip_suffix('\n').ok_or(Error::Framing)?;
        if line.len() > 512 || !line.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) {
            return Err(Error::Framing);
        }
        let mut fields = std::collections::BTreeMap::new();
        for pair in line.split_ascii_whitespace().skip(1) {
            let (k, v) = pair.split_once('=').ok_or(Error::Fields)?;
            if fields.insert(k, v).is_some() {
                return Err(Error::Fields);
            }
        }
        let mut take = |k: &str| fields.remove(k).ok_or(Error::Fields);
        let r = Self {
            key: Key {
                process,
                vm: number(take("vm")?)?,
                vm_generation: number(take("vm_generation")?)?,
                generation: number(take("generation")?)?,
            }
            .check()?,
            reason: match take("reason")? {
                "eof" => Reason::Eof,
                "write_error" => Reason::WriteError,
                "read_error" => Reason::ReadError,
                "invalid_opcode" => Reason::InvalidOpcode,
                "truncated" => Reason::Truncated,
                _ => return Err(Error::Reason),
            },
            frames: number(take("frames")?)?,
            delivered: number(take("delivered")?)?,
            discarded: number(take("discarded")?)?,
            gpu_ns: number(take("gpu_ns")?)?,
            throttled: number(take("throttled")?)?,
            queue_peak: number(take("queue_peak")?)?,
            percent: number(take("percent")?)?,
            limit_bytes: number(take("limit_bytes")?)?,
            pool_used_bytes: number(take("pool_used_bytes")?)?,
            pool_reserved_bytes: number(take("pool_reserved_bytes")?)?,
        };
        if !fields.is_empty() {
            return Err(Error::Fields);
        }
        if r.delivered > r.frames
            || r.throttled > r.frames
            || r.pool_used_bytes > r.pool_reserved_bytes
            || !(1..=100).contains(&r.percent)
            || r.limit_bytes < 32800
            || !(1..=4).contains(&r.queue_peak)
            || r.gpu_ns < u128::from(r.frames)
            || r.gpu_ns > u128::from(r.frames) * u128::from(u64::MAX)
            || (r.reason == Reason::Eof && (r.delivered != r.frames || r.discarded != 0))
        {
            return Err(Error::Counters);
        }
        Ok(Some(r))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Stale,
    Duplicate,
}

/// One entry per authorized assignment. Change the key only from the
/// broker's lifecycle, never from a received report. Keep this entry and
/// commit external accounting under the same lock or transaction.
#[derive(Debug)]
pub struct Session {
    key: Key,
    final_report: Option<Release>,
}

impl Session {
    pub fn new(key: Key) -> Result<Self, Error> {
        Ok(Self {
            key: key.check()?,
            final_report: None,
        })
    }

    pub fn key(&self) -> Key {
        self.key
    }

    pub fn finish(&mut self, report: Release) -> Result<Outcome, Error> {
        if report.key != self.key {
            return Ok(Outcome::Stale);
        }
        match self.final_report {
            Some(prior) if prior == report => Ok(Outcome::Duplicate),
            Some(_) => Err(Error::Conflict),
            None => {
                self.final_report = Some(report);
                Ok(Outcome::Applied)
            }
        }
    }

    pub fn final_report(&self) -> Option<&Release> {
        self.final_report.as_ref()
    }
}
