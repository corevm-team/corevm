//! Optional granular observations on the original authenticated stderr stream.
use super::{
    number,
    release::{Key, Release, Session},
    Binding, Booking, Error, Event, Reader, Snapshot, REQUIRED_BYTES,
};
use crate::gpu::ffi::broker::MAX_SESSIONS;
use std::collections::{BTreeMap, BTreeSet};

/// One reserved VM. Generation zero means no connection has opened yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionBudget {
    pub vm: u64,
    pub vm_generation: u64,
    pub generation: u32,
    pub budget: Booking,
}

impl SessionBudget {
    fn id(&self) -> (u64, u64, u32) {
        (self.vm, self.vm_generation, self.generation)
    }
}

#[derive(Default)]
pub(super) struct State {
    rows: Vec<SessionBudget>,
    update: Option<SessionBudget>,
    history: BTreeMap<(u64, u64, u32), Booking>,
    pub(super) awaiting: Option<Key>,
}

impl Reader {
    /// Require grouped session telemetry from the first record. Use only
    /// read_next with the same authorized session table throughout. Any
    /// stream error retires this reader. Never fall back on partial evidence.
    pub fn new_strict(binding: Binding) -> Result<Self, Error> {
        let mut reader = Self::new(binding)?;
        reader.strict = Some(State::default());
        Ok(reader)
    }

    /// Last complete group. Some(&[]) denotes an explicit final unused group.
    /// Observations are historical, never ACKs or permission to free resources.
    pub fn session_rows(&self) -> Option<&[SessionBudget]> {
        self.last.as_ref()?;
        Some(&self.strict.as_ref()?.rows)
    }

    /// Only for the current complete update group. Compare with the single
    /// outstanding controller request. This observation is not a CVB1 ACK.
    pub fn last_update(&self) -> Option<(Key, Booking)> {
        if self.closed {
            return None;
        }
        let row = self.strict.as_ref()?.update?;
        Some((
            Key {
                process: self.binding.process_generation,
                vm: row.vm,
                vm_generation: row.vm_generation,
                generation: row.generation,
            },
            row.budget,
        ))
    }

    /// Most recent observed budget for this exact opened connection, including
    /// earlier generations. No inference about unobserved successor sessions.
    pub fn observed_budget(&self, key: Key) -> Option<Booking> {
        if key.process != self.binding.process_generation {
            return None;
        }
        self.strict
            .as_ref()?
            .history
            .get(&(key.vm, key.vm_generation, key.generation))
            .copied()
    }
}

#[derive(Default)]
pub(super) struct Group {
    marker: Option<SessionBudget>,
    seq: u64,
    count: usize,
    rows: Vec<SessionBudget>,
}

impl Group {
    pub(super) fn pending(&self) -> bool {
        self.marker.is_some() || !self.rows.is_empty()
    }

    pub(super) fn consume(&mut self, line: &str) -> Result<bool, Error> {
        let marker = match line.split_ascii_whitespace().next() {
            Some("vgpu_update") if !self.pending() => true,
            Some("vgpu_session") => false,
            Some("vgpu_booking") => return Ok(false),
            _ if self.pending() => return Err(Error::Gap),
            _ => return Ok(false),
        };
        let prefix = if marker {
            "vgpu_update "
        } else {
            "vgpu_session "
        };
        let mut words = line
            .strip_suffix('\n')
            .ok_or(Error::Framing)?
            .strip_prefix(prefix)
            .ok_or(Error::Fields)?
            .split(' ');
        let mut take = |name: &str| {
            number(
                words
                    .next()
                    .and_then(|s| s.strip_prefix(name))
                    .ok_or(Error::Fields)?,
            )
        };
        let header = if marker {
            None
        } else {
            Some((
                take("seq=")?,
                take("index=")?,
                usize::try_from(take("count=")?).map_err(|_| Error::Limits)?,
            ))
        };
        let vm = take("vm=")?;
        let vm_generation = take("vm_generation=")?;
        let generation = take("generation=")?;
        let percent = take("percent=")?;
        let bytes = take("limit_bytes=")?;
        if words.next().is_some() || vm == 0 || vm_generation == 0 || generation > 65536 {
            return Err(Error::Fields);
        }
        if !(1..=100).contains(&percent) || bytes < REQUIRED_BYTES {
            return Err(Error::Limits);
        }
        let row = SessionBudget {
            vm,
            vm_generation,
            generation: generation as u32,
            budget: Booking {
                percent: percent as u8,
                bytes,
            },
        };
        let Some((seq, index, count)) = header else {
            if generation == 0 {
                return Err(Error::Fields);
            }
            self.marker = Some(row);
            return Ok(true);
        };
        if !(1..=MAX_SESSIONS).contains(&count) {
            return Err(Error::Limits);
        }
        if index != self.rows.len() as u64 + 1
            || self.rows.len() >= count
            || (!self.rows.is_empty() && (seq != self.seq || count != self.count))
            || self.rows.last().is_some_and(|r| r.vm >= vm)
        {
            return Err(Error::Conflict);
        }
        self.seq = seq;
        self.count = count;
        self.rows.push(row);
        Ok(true)
    }
}

impl State {
    pub(super) fn check_release(&self, r: &Release) -> Result<(), Error> {
        if self.awaiting != Some(r.key)
            || self
                .history
                .get(&(r.key.vm, r.key.vm_generation, r.key.generation))
                != Some(&Booking {
                    percent: r.percent,
                    bytes: r.limit_bytes,
                })
        {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub(super) fn commit(
        &mut self,
        g: Group,
        s: &Snapshot,
        expected: &[Session],
    ) -> Result<(), Error> {
        if self.awaiting.is_some() || g.count != g.rows.len() || (g.pending() && g.seq != s.seq) {
            return Err(Error::Gap);
        }
        if g.marker.is_some() != (s.event == Event::Update) {
            return Err(Error::Conflict);
        }
        let mut total = Booking {
            percent: 0,
            bytes: 0,
        };
        for r in &g.rows {
            total.percent = total
                .percent
                .checked_add(r.budget.percent)
                .ok_or(Error::Limits)?;
            total.bytes = total
                .bytes
                .checked_add(r.budget.bytes)
                .ok_or(Error::Limits)?;
        }
        if total != s.booked {
            return Err(Error::Limits);
        }
        let authorized = |r: &SessionBudget| {
            let mut matching = expected.iter().filter(|x| {
                let k = x.key();
                k.process == s.binding.process_generation
                    && (k.vm, k.vm_generation, k.generation) == r.id()
            });
            match (matching.next(), matching.next()) {
                (Some(x), None) => Ok(x),
                _ => Err(Error::Conflict),
            }
        };
        let mut awaiting = None;
        match s.event {
            Event::Start => {
                let mut keys = BTreeSet::new();
                let mut slots = BTreeSet::new();
                for x in expected {
                    let k = x.key();
                    if k.process != s.binding.process_generation
                        || x.final_report().is_some()
                        || !keys.insert((k.vm, k.vm_generation, k.generation))
                    {
                        return Err(Error::Conflict);
                    }
                    slots.insert((k.vm, k.vm_generation));
                }
                if !slots
                    .into_iter()
                    .eq(g.rows.iter().map(|r| (r.vm, r.vm_generation)))
                    || g.rows.iter().any(|r| r.generation != 0)
                {
                    return Err(Error::Conflict);
                }
            }
            Event::Unused { vm, vm_generation } => {
                let mut remaining = self.rows.clone();
                remaining.retain(|r| r.id() != (vm, vm_generation, 0));
                if remaining.len() + 1 != self.rows.len() || remaining != g.rows {
                    return Err(Error::Conflict);
                }
            }
            Event::Open {
                vm,
                vm_generation,
                generation,
            } => {
                let mut next = self.rows.clone();
                let row = next
                    .iter_mut()
                    .find(|r| (r.vm, r.vm_generation) == (vm, vm_generation))
                    .ok_or(Error::Conflict)?;
                if row.generation >= generation
                    || (row.generation != 0 && authorized(row)?.final_report().is_none())
                {
                    return Err(Error::Conflict);
                }
                row.generation = generation;
                if authorized(row)?.final_report().is_some() || next != g.rows {
                    return Err(Error::Conflict);
                }
            }
            Event::Finish {
                vm,
                vm_generation,
                generation,
            } => {
                if self.rows != g.rows {
                    return Err(Error::Conflict);
                }
                let row = g
                    .rows
                    .iter()
                    .find(|r| r.id() == (vm, vm_generation, generation))
                    .ok_or(Error::Conflict)?;
                let session = authorized(row)?;
                if session.final_report().is_some() {
                    return Err(Error::Conflict);
                }
                awaiting = Some(session.key());
            }
            Event::Update => {
                if self.rows.len() != g.rows.len() {
                    return Err(Error::Conflict);
                }
                // Local no-ops never reach CVB1. Require exactly one delta,
                // even if another live VM already has the requested limits.
                let marker = g.marker.ok_or(Error::Gap)?;
                let mut changed = false;
                for (prior, row) in self.rows.iter().zip(&g.rows) {
                    if prior.id() != row.id() {
                        return Err(Error::Conflict);
                    }
                    if prior.budget != row.budget {
                        if *row != marker || authorized(row)?.final_report().is_some() {
                            return Err(Error::Conflict);
                        }
                        changed = true;
                    }
                }
                if !changed {
                    return Err(Error::Conflict);
                }
            }
        }
        for r in &g.rows {
            if r.generation != 0 {
                self.history.insert(r.id(), r.budget);
            }
        }
        self.update = g.marker;
        self.rows = g.rows;
        self.awaiting = awaiting;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::booking::{ReadError, Record};
    use std::io::{BufReader, ErrorKind};

    fn binding() -> Binding {
        Binding {
            host: "lab".into(),
            bdf: "0000:01:00.0".into(),
            inventory_generation: 9,
            process_generation: 17,
            limits: Booking {
                percent: 70,
                bytes: 200000,
            },
        }
    }

    fn session(vm: u64, generation: u32) -> Session {
        Session::new(Key {
            process: 17,
            vm,
            vm_generation: vm + 40,
            generation,
        })
        .unwrap()
    }

    fn row(seq: u64, generation: u32, bytes: u64) -> String {
        format!("vgpu_session seq={seq} index=1 count=1 vm=1 vm_generation=41 generation={generation} percent=20 limit_bytes={bytes}\n")
    }

    fn group(seq: u64, generation: u32, bytes: u64, event: &str) -> String {
        let mut data = row(seq, generation, bytes);
        data +=
            &format!("vgpu_booking booked_percent=20 booked_bytes={bytes} seq={seq} event={event}");
        if matches!(event, "open" | "finish") {
            data += &format!(" vm=1 vm_generation=41 generation={generation}");
        }
        data.push('\n');
        data
    }

    const RELEASE: &str = "vgpu_release vm=1 generation=1 frames=1 gpu_ns=100 throttled=0 queue_peak=1 discarded=0 reason=eof pool_used_bytes=0 pool_reserved_bytes=0 vm_generation=41 percent=20 limit_bytes=40000 delivered=1\n";
    const EMPTY: &str =
        "vgpu_booking booked_percent=0 booked_bytes=0 seq=2 event=unused vm=1 vm_generation=41\n";

    #[test]
    fn reconnect_retains_evidence_and_never_completes_the_next_session() {
        let wire = group(1, 0, 40000, "start")
            + &group(2, 1, 40000, "open")
            + &group(3, 1, 40000, "finish")
            + RELEASE
            + &group(4, 2, 40000, "open")
            + "vgpu_update vm=1 vm_generation=41 generation=2 percent=20 limit_bytes=50000\n"
            + &group(5, 2, 50000, "update");
        for size in [1, 7, 4096] {
            let mut reader = Reader::new_strict(binding()).unwrap();
            let mut input = BufReader::with_capacity(size, wire.as_bytes());
            let mut sessions = [session(1, 1), session(1, 2)];
            for seq in 1..=5 {
                let Record::Booking(s) = reader.read_next(&mut input, &mut sessions).unwrap()
                else {
                    panic!()
                };
                assert_eq!(s.seq, seq);
                if seq == 3 {
                    assert!(sessions[0].final_report().is_none());
                    assert!(matches!(
                        reader.read_next(&mut input, &mut sessions),
                        Ok(Record::Released(_))
                    ));
                }
            }
            assert!(matches!(
                reader.read_next(&mut input, &mut sessions),
                Ok(Record::Eof { last: Some(_) })
            ));
            assert_eq!(
                reader.observed_budget(sessions[0].key()).unwrap().bytes,
                40000
            );
            assert_eq!(
                reader.observed_budget(sessions[1].key()).unwrap().bytes,
                50000
            );
            assert_eq!(
                reader.observed_budget(Key {
                    process: 18,
                    ..sessions[0].key()
                }),
                None
            );
            assert_eq!(
                reader.observed_budget(Key {
                    vm_generation: 42,
                    ..sessions[0].key()
                }),
                None
            );
            assert!(sessions[1].final_report().is_none());
        }
    }

    #[test]
    fn only_a_matching_unused_can_commit_an_empty_group() {
        let start = group(1, 0, 40000, "start");
        let mut sessions = [session(1, 1)];
        for end in [
            EMPTY.to_string(),
            EMPTY.replace("vm=1", "vm=2"),
            EMPTY.replace("unused", "update"),
            EMPTY.replace("bytes=0", "bytes=1"),
        ] {
            let wire = start.clone() + &end;
            let mut input = wire.as_bytes();
            let mut reader = Reader::new_strict(binding()).unwrap();
            assert!(reader.session_rows().is_none());
            reader.read_next(&mut input, &mut sessions).unwrap();
            assert_eq!(reader.session_rows().unwrap()[0].generation, 0);
            let result = reader.read_next(&mut input, &mut sessions);
            if end == EMPTY {
                assert!(matches!(result, Ok(Record::Booking(_))));
                assert_eq!(reader.session_rows(), Some([].as_slice()));
                assert!(matches!(
                    reader.read_next(&mut input, &mut sessions),
                    Ok(Record::Eof { .. })
                ));
            } else {
                assert!(result.is_err());
                assert_eq!(reader.session_rows().unwrap().len(), 1);
            }
            assert!(sessions[0].final_report().is_none());
        }
    }

    #[test]
    fn truncated_group_at_every_boundary_never_replaces_start() {
        let start = group(1, 0, 40000, "start");
        let open = group(2, 1, 40000, "open");
        for end in 1..open.len() {
            let wire = start.clone() + &open[..end];
            let mut input = wire.as_bytes();
            let mut reader = Reader::new_strict(binding()).unwrap();
            let mut sessions = [session(1, 1)];
            reader.read_next(&mut input, &mut sessions).unwrap();
            assert_eq!(
                reader.read_next(&mut input, &mut sessions),
                Err(ReadError::Io(ErrorKind::UnexpectedEof))
            );
            assert_eq!(reader.last_booking().unwrap().seq, 1);
            assert_eq!(reader.observed_budget(sessions[0].key()), None);
            assert_eq!(
                reader.read_next(&mut input, &mut sessions),
                Err(ReadError::Booking(Error::Closed))
            );
        }
    }

    #[test]
    fn exact_order_count_membership_and_totals_required() {
        let first = row(1, 0, 40000).replace("count=1", "count=2");
        let second = first
            .replace("index=1", "index=2")
            .replace("vm=1", "vm=2")
            .replace("=41 ", "=42 ");
        let end = "vgpu_booking booked_percent=40 booked_bytes=80000 seq=1 event=start\n";
        let good = format!("{first}{second}{end}");
        let mut sessions = [session(1, 1), session(2, 1)];
        let mut reader = Reader::new_strict(binding()).unwrap();
        reader
            .read_next(&mut good.as_bytes(), &mut sessions)
            .unwrap();
        assert_eq!(reader.session_rows().unwrap().len(), 2);
        for bad in [
            format!("{first}{end}"),
            format!("{second}{first}{end}"),
            format!("{first}{second}{second}{end}"),
            format!("{first}unexpected\n{second}{end}"),
            good.replace("index=2", "index=1"),
            good.replace("vm=2", "vm=1"),
            good.replace("vm_generation=42", "vm_generation=99"),
            good.replace("count=2", "count=33"),
            good.replacen("seq=1", "seq=2", 1),
            good.replace("80000", "79999"),
            good.replace("percent=40", "percent=39"),
            good.replace("40000", "18446744073709551615"),
            good.replace("40000\n", "40000 extra=1\n"),
            good.replace("start\n", "start extra=1\n"),
            good.replace("generation=0", "generation=1"),
        ] {
            let mut reader = Reader::new_strict(binding()).unwrap();
            assert!(
                reader
                    .read_next(&mut bad.as_bytes(), &mut sessions)
                    .is_err(),
                "{bad}"
            );
            assert!(reader.session_rows().is_none());
            assert!(reader.last_booking().is_none());
        }
    }

    #[test]
    fn stale_reconnect_changed_limits_and_conflicting_release_are_rejected() {
        let start = group(1, 0, 40000, "start") + &group(2, 1, 40000, "open");
        for bad in [
            group(3, 2, 40000, "open"),
            group(3, 1, 50000, "finish"),
            group(3, 2, 40000, "update"),
            group(2, 1, 40000, "open"),
            RELEASE.to_string(),
            group(3, 1, 40000, "finish") + &RELEASE.replace("40000", "50000"),
            group(3, 1, 40000, "finish") + &group(4, 2, 40000, "open"),
        ] {
            let wire = start.clone() + &bad;
            let mut input = wire.as_bytes();
            let mut reader = Reader::new_strict(binding()).unwrap();
            let mut sessions = [session(1, 1), session(1, 2)];
            while let Ok(record) = reader.read_next(&mut input, &mut sessions) {
                assert!(matches!(record, Record::Booking(_)));
            }
            assert!(sessions.iter().all(|s| s.final_report().is_none()));
            assert_eq!(
                reader.observed_budget(sessions[0].key()).unwrap().bytes,
                40000
            );
            assert_eq!(reader.observed_budget(sessions[1].key()), None);
        }
    }

    #[test]
    fn eof_before_start_or_between_finish_and_release_is_incomplete() {
        let wire = group(1, 0, 40000, "start")
            + &group(2, 1, 40000, "open")
            + &group(3, 1, 40000, "finish");
        for (mut input, count) in [("".as_bytes(), 0), (wire.as_bytes(), 3)] {
            let mut reader = Reader::new_strict(binding()).unwrap();
            let mut sessions = [session(1, 1)];
            for _ in 0..count {
                assert!(matches!(
                    reader.read_next(&mut input, &mut sessions),
                    Ok(Record::Booking(_))
                ));
            }
            assert_eq!(
                reader.read_next(&mut input, &mut sessions),
                Err(ReadError::Io(ErrorKind::UnexpectedEof))
            );
            assert!(sessions[0].final_report().is_none());
            assert_eq!(
                reader.last_booking().map(|s| s.seq),
                (count != 0).then_some(count)
            );
        }
    }

    #[test]
    fn old_stream_requires_legacy_reader() {
        let old = "vgpu_booking booked_percent=20 booked_bytes=40000 seq=1 event=start\n";
        let mut sessions = [session(1, 1)];
        let mut legacy = Reader::new(binding()).unwrap();
        assert!(matches!(
            legacy.read_next(&mut old.as_bytes(), &mut sessions),
            Ok(Record::Booking(_))
        ));
        assert_eq!(legacy.session_rows(), None);
        let mut strict = Reader::new_strict(binding()).unwrap();
        assert!(strict.ingest(old).is_err());
        assert!(strict
            .read_next(&mut old.as_bytes(), &mut sessions)
            .is_err());
        assert_eq!(strict.last_booking(), None);
    }

    fn pair(seq: u64, bytes: u64, event: &str) -> String {
        let a = row(seq, u32::from(seq >= 2), bytes).replace("count=1", "count=2");
        let b = row(seq, u32::from(seq >= 3), 50000).replace(
            "index=1 count=1 vm=1 vm_generation=41",
            "index=2 count=2 vm=2 vm_generation=42",
        );
        format!(
            "{a}{b}vgpu_booking booked_percent=40 booked_bytes={} seq={seq} event={event}\n",
            bytes + 50000
        )
    }

    const MARKER: &str =
        "vgpu_update vm=1 vm_generation=41 generation=1 percent=20 limit_bytes=50000\n";

    fn opened_pair() -> (Reader, [Session; 2]) {
        let mut reader = Reader::new_strict(binding()).unwrap();
        let mut sessions = [session(1, 1), session(2, 1)];
        let wire = pair(1, 40000, "start")
            + &pair(2, 40000, "open vm=1 vm_generation=41 generation=1")
            + &pair(3, 40000, "open vm=2 vm_generation=42 generation=1");
        let mut input = wire.as_bytes();
        for _ in 1..=3 {
            reader.read_next(&mut input, &mut sessions).unwrap();
            assert_eq!(reader.last_update(), None);
        }
        (reader, sessions)
    }

    #[test]
    fn exact_marker_commits_once_even_when_final_budgets_are_equal() {
        let (mut reader, mut sessions) = opened_pair();
        let wire = MARKER.to_owned() + &pair(4, 50000, "update") + &pair(5, 40000, "update");
        let mut input = BufReader::with_capacity(1, wire.as_bytes());
        reader.read_next(&mut input, &mut sessions).unwrap();
        assert_eq!(
            reader.last_update(),
            Some((
                sessions[0].key(),
                Booking {
                    percent: 20,
                    bytes: 50000
                }
            ))
        );
        assert!(reader.read_next(&mut input, &mut sessions).is_err());
        assert_eq!(reader.last_update(), None);
        assert_eq!(reader.last_booking().unwrap().seq, 4);
    }

    #[test]
    fn broken_or_misdirected_marker_never_changes_history() {
        let update = pair(4, 50000, "update");
        let wrong = MARKER.replace("vm=1 vm_generation=41", "vm=2 vm_generation=42");
        let noop = pair(4, 40000, "update");
        for bad in [
            update.clone(),
            wrong.clone() + &update,
            wrong + &noop,
            MARKER.to_owned() + MARKER + &update,
            MARKER.replace("=41 ", "=42 ") + &update,
            MARKER.replace("generation=1 ", "generation=2 ") + &update,
            MARKER.replace("generation=1 ", "generation=0 ") + &update,
            MARKER.replace("20 ", "21 ") + &update,
            MARKER.replace("50000", "49999") + &update,
            MARKER.replace("50000", "50000 extra=1") + &update,
            MARKER.to_owned(),
            MARKER.to_owned() + RELEASE,
            MARKER.to_owned() + &pair(4, 40000, "finish vm=1 vm_generation=41 generation=1"),
            MARKER.to_owned() + &row(4, 1, 50000),
            MARKER.to_owned() + "diagnostic\n" + &update,
            update.replace("vgpu_booking", &format!("{MARKER}vgpu_booking")),
        ] {
            let (mut reader, mut sessions) = opened_pair();
            assert!(
                reader
                    .read_next(&mut bad.as_bytes(), &mut sessions)
                    .is_err(),
                "{bad}"
            );
            assert_eq!(reader.last_booking().unwrap().seq, 3);
            assert_eq!(
                reader.observed_budget(sessions[0].key()).unwrap().bytes,
                40000
            );
            assert_eq!(reader.last_update(), None);
            assert!(sessions.iter().all(|s| s.final_report().is_none()));
            assert_eq!(
                reader.read_next(&mut update.as_bytes(), &mut sessions),
                Err(ReadError::Booking(Error::Closed))
            );
        }
    }
}
