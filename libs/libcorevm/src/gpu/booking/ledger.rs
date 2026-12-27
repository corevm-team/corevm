//! Volatile accounting for one trusted host. Serialize access in the controller.
//! Construct only after reconciling prior processes. Missing entries say nothing
//! about physical availability. No timeout, restart or Drop releases a plan.
use super::{
    release::{Key, Reason, Release},
    Binding, Booking, Event, Reader, Snapshot,
};
use crate::gpu::ffi::broker::{MAX_SESSIONS, REQUIRED_BYTES};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidBinding,
    StaleInventory,
    StaleProcess,
    StaleGeneration,
    Occupied,
    InvalidPlan,
    Duplicate,
    Overflow,
    TimeExceeded,
    VramExceeded,
    Unconfirmed,
}

/// Trusted controller input for one outstanding reservation. The original
/// plan covers every authorized connection. ACKs are positive replies only,
/// in channel order, with the original 1-based ordinal, key and absolute value.
#[derive(Debug, Clone, Copy)]
pub struct SavedReservation<'a> {
    pub binding: &'a Binding,
    pub original: &'a [(Key, Booking)],
    pub acks: &'a [(u64, Key, Booking)],
    /// Independently stored checkpoint to detect incomplete replay.
    pub confirmed_ordinal: u64,
    pub confirmed_total: Booking,
    /// Set for an ambiguous exit, unresolved update or previous quarantine.
    pub uncertain: bool,
}

/// Independent controller evidence for one outstanding card at a specific
/// ACK ordinal. Include every authorized connection, even completed ones.
/// Future reconnects carry the last inherited budget. Do not derive this
/// checkpoint from the replay input being checked.
#[derive(Debug, Clone, Copy)]
pub struct SessionCheckpoint<'a> {
    pub binding: &'a Binding,
    pub confirmed_ordinal: u64,
    pub sessions: &'a [(Key, Booking)],
    pub uncertain: bool,
}

#[derive(Debug)]
struct Plan {
    binding: Binding,
    total: Booking,
    sessions: BTreeMap<(u64, u32), (Key, Booking)>,
    acknowledgements: u64,
    latest: BTreeMap<u64, u32>,
    uncertain: bool,
    restored: bool,
}

impl Plan {
    fn projected(&self, key: Key, value: Booking) -> Result<Booking, Error> {
        if self.restored || self.uncertain || self.acknowledgements == u64::MAX {
            return Err(Error::Unconfirmed);
        }
        if self
            .latest
            .get(&key.vm)
            .is_some_and(|&g| key.generation < g)
        {
            return Err(Error::StaleGeneration);
        }
        let id = (key.vm, key.generation);
        let &(expected, old) = self.sessions.get(&id).ok_or(Error::InvalidPlan)?;
        if expected != key || !(1..=100).contains(&value.percent) || value.bytes < REQUIRED_BYTES {
            return Err(Error::InvalidPlan);
        }
        // Replace a single VM's share. Only commit after checking both sums.
        let percent = self
            .total
            .percent
            .checked_sub(old.percent)
            .and_then(|n| n.checked_add(value.percent))
            .ok_or(Error::Overflow)?;
        if percent > self.binding.limits.percent {
            return Err(Error::TimeExceeded);
        }
        let bytes = self
            .total
            .bytes
            .checked_sub(old.bytes)
            .and_then(|n| n.checked_add(value.bytes))
            .ok_or(Error::Overflow)?;
        if bytes > self.binding.limits.bytes {
            return Err(Error::VramExceeded);
        }
        Ok(Booking { percent, bytes })
    }

    fn apply_ack(&mut self, ordinal: u64, key: Key, value: Booking) -> Result<Booking, Error> {
        if self.acknowledgements.checked_add(1) != Some(ordinal) {
            return Err(Error::Unconfirmed);
        }
        let total = match self.projected(key, value) {
            // A stale request can be declined locally. A positive reply for
            // that request contradicts the confirmed worker generation.
            Err(Error::StaleGeneration) => return Err(Error::Unconfirmed),
            result => result?,
        };
        let id = (key.vm, key.generation);
        // Worker Event::Open inherits the current policy on reconnect.
        // Earlier connections retain their own terminal limits.
        for (_, (_, budget)) in self.sessions.range_mut(id..=(key.vm, u32::MAX)) {
            *budget = value;
        }
        self.latest.insert(key.vm, key.generation);
        self.acknowledgements = ordinal;
        self.total = total;
        Ok(self.total)
    }

    fn complete(&self, last: &Snapshot, reports: &[Release]) -> bool {
        let Event::Finish {
            vm,
            vm_generation,
            generation,
        } = last.event
        else {
            return false;
        };
        if last.booked != self.total
            // One start, one open/finish pair per connection and one update per OK.
            || last.seq.checked_sub(1 + 2 * self.sessions.len() as u64) != Some(self.acknowledgements)
            || reports.len() != self.sessions.len()
            || !self
                .sessions
                .get(&(vm, generation))
                .is_some_and(|(k, _)| k.vm_generation == vm_generation)
        {
            return false;
        }
        let mut seen = BTreeSet::new();
        // Reports are in authorization order. The last pool depletion may
        // precede other writers finishing their deliveries.
        reports.iter().all(|r| {
            let id = (r.key.vm, r.key.generation);
            let budget = Booking {
                percent: r.percent,
                bytes: r.limit_bytes,
            };
            seen.insert(id)
                && self.sessions.get(&id) == Some(&(r.key, budget))
                && r.reason == Reason::Eof
                && r.frames > 0
                && r.delivered == r.frames
                && r.discarded == 0
                && r.pool_used_bytes <= r.pool_reserved_bytes
                && r.pool_reserved_bytes <= self.binding.limits.bytes
        }) && reports.iter().any(|r| r.pool_reserved_bytes == 0)
    }
}

#[derive(Debug)]
pub struct Ledger {
    host: String,
    inventory: u64,
    last_process: u64,
    cards: BTreeMap<String, Plan>,
}

impl Ledger {
    /// The controller supplies the last issued host-wide worker generation
    /// (zero for a clean first start). This is not a recovery mechanism.
    pub fn new(host: String, inventory: u64, last_process: u64) -> Result<Self, Error> {
        if inventory == 0
            || host.is_empty()
            || host.trim() != host
            || host.chars().any(char::is_control)
        {
            return Err(Error::InvalidBinding);
        }
        Ok(Self {
            host,
            inventory,
            last_process,
            cards: BTreeMap::new(),
        })
    }

    /// Rebuild all outstanding claims before publishing a host ledger.
    /// The caller must supply a complete, trusted snapshot and the host-wide
    /// process high-water mark, including workers that have already exited.
    /// On error keep admission closed. Never substitute an empty ledger.
    ///
    /// Recovered plans cannot resume control. They stay held until settle
    /// validates independent exit evidence. Older inventories and previously
    /// quarantined claims require external reconciliation.
    pub fn restore(
        host: String,
        inventory: u64,
        last_process: u64,
        saved: &[SavedReservation<'_>],
    ) -> Result<Self, Error> {
        let mut ledger = Self::new(host, inventory, last_process)?;
        let mut processes = BTreeSet::new();
        for entry in saved {
            let b = entry.binding;
            if b.inventory_generation > inventory {
                return Err(Error::StaleInventory);
            }
            if b.process_generation > last_process {
                return Err(Error::StaleProcess);
            }
            if !processes.insert(b.process_generation) || ledger.cards.contains_key(&b.bdf) {
                return Err(Error::Duplicate);
            }
            // Validate at the original inventory generation, independently
            // of record order. Never lower the live host generation counters.
            let mut replay = Self::new(ledger.host.clone(), b.inventory_generation, 0)?;
            replay.reserve(b, entry.original)?;
            for &(ordinal, key, value) in entry.acks {
                replay.ack(b, ordinal, key, value)?;
            }
            let mut plan = replay.cards.remove(&b.bdf).ok_or(Error::InvalidPlan)?;
            if plan.acknowledgements != entry.confirmed_ordinal
                || plan.total != entry.confirmed_total
            {
                return Err(Error::Unconfirmed);
            }
            plan.restored = true;
            plan.uncertain = entry.uncertain;
            ledger.cards.insert(b.bdf.clone(), plan);
        }
        Ok(ledger)
    }

    /// Reconcile both the complete set of cards and the exact per-connection
    /// budgets before publishing any recovered ledger. Order is immaterial.
    /// On mismatch keep admission closed, never retry without checkpoints.
    pub fn restore_checked(
        host: String,
        inventory: u64,
        last_process: u64,
        saved: &[SavedReservation<'_>],
        checkpoints: &[SessionCheckpoint<'_>],
    ) -> Result<Self, Error> {
        if saved.len() != checkpoints.len() {
            return Err(Error::Unconfirmed);
        }
        let ledger = Self::restore(host, inventory, last_process, saved)?;
        let mut seen = BTreeSet::new();
        for checkpoint in checkpoints {
            let bdf = &checkpoint.binding.bdf;
            let plan = ledger.cards.get(bdf).ok_or(Error::Unconfirmed)?;
            if !seen.insert(bdf)
                || plan.binding != *checkpoint.binding
                || plan.acknowledgements != checkpoint.confirmed_ordinal
                || plan.uncertain != checkpoint.uncertain
                || plan.sessions.len() != checkpoint.sessions.len()
            {
                return Err(Error::Unconfirmed);
            }
            let mut connections = BTreeSet::new();
            for entry @ (key, _) in checkpoint.sessions {
                let id = (key.vm, key.generation);
                if !connections.insert(id) || plan.sessions.get(&id) != Some(entry) {
                    return Err(Error::Unconfirmed);
                }
            }
        }
        Ok(ledger)
    }

    /// Retain old claims until explicit external reconciliation.
    pub fn advance_inventory(&mut self, generation: u64) -> Result<(), Error> {
        if generation <= self.inventory {
            return Err(Error::StaleInventory);
        }
        self.inventory = generation;
        Ok(())
    }

    /// Includes unresolved and previous-inventory reservations.
    pub fn held(&self, bdf: &str) -> Option<(&Binding, Booking)> {
        self.cards.get(bdf).map(|p| (&p.binding, p.total))
    }

    fn check(&self, binding: &Binding) -> Result<(), Error> {
        if binding.host != self.host || Reader::new(binding.clone()).is_err() {
            return Err(Error::InvalidBinding);
        }
        if binding.inventory_generation != self.inventory {
            return Err(Error::StaleInventory);
        }
        Ok(())
    }

    /// Reserve before launch in monotonically increasing host process order.
    /// List each authorized connection once. Consecutive reconnects reuse
    /// the same VM allocation and require separate final reports.
    pub fn reserve(
        &mut self,
        binding: &Binding,
        plan: &[(Key, Booking)],
    ) -> Result<Booking, Error> {
        self.check(binding)?;
        if binding.process_generation <= self.last_process {
            return Err(Error::StaleProcess);
        }
        if self.cards.contains_key(&binding.bdf) {
            return Err(Error::Occupied);
        }
        if plan.is_empty() {
            return Err(Error::InvalidPlan);
        }
        let mut sessions = BTreeMap::new();
        let mut total = Booking {
            percent: 0,
            bytes: 0,
        };
        let mut slots = 0;
        for &(key, b) in plan {
            if key.check().is_err()
                || key.process != binding.process_generation
                || !(1..=100).contains(&b.percent)
                || b.bytes < REQUIRED_BYTES
            {
                return Err(Error::InvalidPlan);
            }
            if sessions
                .insert((key.vm, key.generation), (key, b))
                .is_some()
            {
                return Err(Error::Duplicate);
            }
            if key.generation != 1 {
                continue;
            }
            slots += 1;
            if slots > MAX_SESSIONS {
                return Err(Error::InvalidPlan);
            }
            let percent = u16::from(total.percent) + u16::from(b.percent);
            if percent > u16::from(binding.limits.percent) {
                return Err(Error::TimeExceeded);
            }
            total.percent = percent as u8;
            total.bytes = total.bytes.checked_add(b.bytes).ok_or(Error::Overflow)?;
            if total.bytes > binding.limits.bytes {
                return Err(Error::VramExceeded);
            }
        }
        for &(key, b) in sessions.values() {
            if key.generation > 1 {
                let previous = Key {
                    generation: key.generation - 1,
                    ..key
                };
                if sessions.get(&(key.vm, previous.generation)) != Some(&(previous, b)) {
                    return Err(Error::InvalidPlan);
                }
            }
        }
        self.cards.insert(
            binding.bdf.clone(),
            Plan {
                binding: binding.clone(),
                total,
                sessions,
                acknowledgements: 0,
                latest: BTreeMap::new(),
                uncertain: false,
                restored: false,
            },
        );
        self.last_process = binding.process_generation;
        Ok(total)
    }

    /// Project the host plan before sending a CVB1 update. This checks the
    /// registered connection and host ceilings, not worker liveness or usage.
    /// No reservation, acknowledgement or quarantine is created here.
    /// Serialize updates on the channel and call ack only after verified OK.
    pub fn check_update(
        &self,
        binding: &Binding,
        key: Key,
        value: Booking,
    ) -> Result<Booking, Error> {
        self.check(binding)?;
        let plan = self
            .cards
            .get(&binding.bdf)
            .filter(|p| p.binding == *binding)
            .ok_or(Error::StaleProcess)?;
        plan.projected(key, value)
    }

    /// Record a verified CVB1 OK in serialized channel order. The controller
    /// assigns ordinals 1.. per worker to positive replies only (not pipe seq).
    /// Pass the exact key and absolute budget confirmed by the client. Never
    /// call for a NACK. On lost replies use settle(binding, false, None, None).
    /// Conflicting evidence for the owner quarantines the entire plan.
    pub fn ack(
        &mut self,
        binding: &Binding,
        ordinal: u64,
        key: Key,
        value: Booking,
    ) -> Result<Booking, Error> {
        self.check(binding)?;
        let p = self
            .cards
            .get_mut(&binding.bdf)
            .ok_or(Error::StaleProcess)?;
        if p.binding != *binding {
            return Err(Error::StaleProcess);
        }
        let result = p.apply_ack(ordinal, key, value);
        if result.is_err() {
            p.uncertain = true;
        }
        result
    }

    /// Consume the supervisor's final validated evidence once. Pass None on
    /// ambiguous termination. Never retry a failed settlement with edited data.
    /// A binding mismatch cannot affect the current owner's plan.
    pub fn settle(
        &mut self,
        binding: &Binding,
        success: bool,
        last: Option<&Snapshot>,
        reports: Option<&[Release]>,
    ) -> Result<Booking, Error> {
        self.check(binding)?;
        let p = self
            .cards
            .get_mut(&binding.bdf)
            .ok_or(Error::StaleProcess)?;
        if p.binding != *binding {
            return Err(Error::StaleProcess);
        }
        if let Some(snapshot) = last {
            if snapshot.binding != *binding {
                self.check(&snapshot.binding)?;
                return Err(Error::StaleProcess);
            }
        }
        let complete = last.zip(reports).is_some_and(|(s, rs)| p.complete(s, rs));
        if !success || p.uncertain || !complete {
            p.uncertain = true;
            return Err(Error::Unconfirmed);
        }
        let total = p.total;
        self.cards.remove(&binding.bdf);
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const GIB: u64 = 1 << 30;
    fn budget(percent: u8, bytes: u64) -> Booking {
        Booking { percent, bytes }
    }
    fn card(bdf: &str, process: u64) -> Binding {
        Binding {
            host: "alpha".into(),
            bdf: bdf.into(),
            inventory_generation: 5,
            process_generation: process,
            limits: budget(80, 6 * GIB),
        }
    }
    fn key(vm: u64, process: u64) -> Key {
        Key {
            vm,
            process,
            vm_generation: vm + 40,
            generation: 1,
        }
    }
    fn report((key, b): (Key, Booking)) -> Release {
        Release {
            key,
            percent: b.percent,
            limit_bytes: b.bytes,
            frames: 3,
            delivered: 3,
            discarded: 0,
            gpu_ns: 30,
            queue_peak: 1,
            throttled: 0,
            reason: Reason::Eof,
            pool_used_bytes: 0,
            pool_reserved_bytes: 0,
        }
    }
    fn last(binding: &Binding, booked: Booking, key: Key, seq: u64) -> Snapshot {
        Snapshot {
            binding: binding.clone(),
            booked,
            seq,
            event: Event::Finish {
                vm: key.vm,
                vm_generation: key.vm_generation,
                generation: key.generation,
            },
        }
    }
    #[test]
    fn independent_cards_and_process_fencing() {
        let mut l = Ledger::new("alpha".into(), 5, 10).unwrap();
        let a = card("0000:01:00.0", 11);
        let mut b = card("0000:0a:00.0", 12);
        b.limits = budget(100, 9 * GIB);
        let one = (key(1, 11), budget(20, 4 * GIB));
        let other = (key(1, 12), budget(95, 8 * GIB));
        assert_eq!(l.reserve(&a, &[one]), Ok(one.1));
        assert_eq!(l.reserve(&a, &[one]), Err(Error::StaleProcess));
        assert_eq!(
            l.reserve(&card(&b.bdf, 11), &[one]),
            Err(Error::StaleProcess)
        );
        assert_eq!(l.reserve(&card(&a.bdf, 12), &[other]), Err(Error::Occupied));
        assert_eq!(l.reserve(&b, &[other]), Ok(other.1));
        let done = last(&a, one.1, one.0, 3);
        assert_eq!(
            l.settle(&a, true, Some(&done), Some(&[report(one)])),
            Ok(one.1)
        );
        assert_eq!(l.held(&a.bdf), None);
        assert_eq!(l.held(&b.bdf), Some((&b, other.1)));
        assert_eq!(l.reserve(&a, &[one]), Err(Error::StaleProcess));
        let next = card(&a.bdf, 13);
        l.reserve(&next, &[(key(1, 13), one.1)]).unwrap();
        assert_eq!(
            l.settle(&a, true, Some(&done), Some(&[report(one)])),
            Err(Error::StaleProcess)
        );
        assert_eq!(l.held(&a.bdf), Some((&next, one.1)));
        assert_eq!(
            l.settle(&next, true, Some(&done), Some(&[report(one)])),
            Err(Error::StaleProcess)
        );
        let current = (key(1, 13), one.1);
        assert_eq!(
            l.settle(
                &next,
                true,
                Some(&last(&next, one.1, current.0, 3)),
                Some(&[report(current)])
            ),
            Ok(one.1)
        );
        l.advance_inventory(6).unwrap();
        assert_eq!(
            l.settle(
                &b,
                true,
                Some(&last(&b, other.1, other.0, 3)),
                Some(&[report(other)])
            ),
            Err(Error::StaleInventory)
        );
        assert_eq!(l.held(&b.bdf), Some((&b, other.1)));
        assert_eq!(
            l.reserve(
                &Binding {
                    inventory_generation: 6,
                    ..card(&b.bdf, 14)
                },
                &[(key(1, 14), other.1)]
            ),
            Err(Error::Occupied)
        );
    }
    #[test]
    fn failed_plans_do_not_consume_generation() {
        let mut l = Ledger::new("alpha".into(), 5, 0).unwrap();
        let mut a = card("0000:0a:00.0", 1);
        let one = (key(1, 1), budget(20, 4 * GIB));
        for bad in [
            Binding {
                host: "beta".into(),
                ..a.clone()
            },
            card("0000:0A:00.0", 1),
        ] {
            assert_eq!(l.reserve(&bad, &[one]), Err(Error::InvalidBinding));
        }
        assert_eq!(l.reserve(&a, &[one, one]), Err(Error::Duplicate));
        for (b, e) in [
            (budget(61, GIB), Error::TimeExceeded),
            (budget(60, 2 * GIB + 1), Error::VramExceeded),
            (budget(0, GIB), Error::InvalidPlan),
            (budget(1, REQUIRED_BYTES - 1), Error::InvalidPlan),
        ] {
            assert_eq!(l.reserve(&a, &[one, (key(2, 1), b)]), Err(e));
        }
        a.limits.bytes = u64::MAX;
        assert_eq!(
            l.reserve(&a, &[one, (key(2, 1), budget(1, u64::MAX))]),
            Err(Error::Overflow)
        );
        assert!(l.held(&a.bdf).is_none());
        a.limits.bytes = 6 * GIB;
        let two = (key(2, 1), budget(60, 2 * GIB));
        let again = (
            Key {
                generation: 2,
                ..one.0
            },
            one.1,
        );
        assert_eq!(l.reserve(&a, &[again, two]), Err(Error::InvalidPlan));
        assert_eq!(l.reserve(&a, &[again, two, one]), Ok(a.limits));
        let mut first = report(one);
        first.pool_reserved_bytes = two.1.bytes;
        assert_eq!(
            l.settle(
                &a,
                true,
                Some(&last(&a, a.limits, again.0, 7)),
                Some(&[first, report(again), report(two)])
            ),
            Ok(a.limits)
        );
    }
    #[test]
    fn uncertain_exit_cannot_be_retried_or_replaced() {
        let a = card("0000:01:00.0", 1);
        let one = (key(1, 1), budget(20, 4 * GIB));
        let two = (key(2, 1), budget(60, 2 * GIB));
        let done = last(&a, a.limits, two.0, 5);
        for case in 0..8 {
            let mut l = Ledger::new("alpha".into(), 5, 0).unwrap();
            l.reserve(&a, &[one, two]).unwrap();
            let mut reports = vec![report(one), report(two)];
            let mut s = done.clone();
            match case {
                0 => {
                    reports.pop();
                }
                1 => reports[1] = reports[0],
                2 => reports[1].key.vm_generation += 1,
                3 => reports[1].limit_bytes -= 1,
                4 => s.event = Event::Start,
                5 => reports[0].reason = Reason::Truncated,
                _ => (),
            }
            assert_eq!(
                l.settle(&a, case != 6, Some(&s), (case != 7).then_some(&reports)),
                Err(Error::Unconfirmed)
            );
            assert_eq!(
                l.settle(&a, true, Some(&done), Some(&[report(one), report(two)])),
                Err(Error::Unconfirmed)
            );
            assert_eq!(
                l.reserve(&card(&a.bdf, 2), &[(key(1, 2), one.1)]),
                Err(Error::Occupied)
            );
            assert_eq!(l.held(&a.bdf), Some((&a, a.limits)));
        }
    }

    #[test]
    fn confirmed_limits_follow_vm_once_and_preserve_earlier_releases() {
        let a = card("0000:01:00.0", 17);
        let mut l = Ledger::new("alpha".into(), 5, 16).unwrap();
        let k = key(1, 17);
        let next = Key { generation: 2, ..k };
        let peer = key(2, 17);
        let old = budget(20, 4 * GIB);
        l.reserve(&a, &[(k, old), (next, old), (peer, budget(60, 2 * GIB))])
            .unwrap();
        let smaller = budget(20, 3 * GIB);
        let faster = budget(30, 3 * GIB);
        let other = budget(50, 2 * GIB);
        assert_eq!(l.ack(&a, 1, k, smaller), Ok(budget(80, 5 * GIB)));
        assert_eq!(l.ack(&a, 2, peer, other), Ok(budget(70, 5 * GIB)));
        assert_eq!(l.ack(&a, 3, next, faster), Ok(budget(80, 5 * GIB)));
        let final_budget = budget(30, 4 * GIB);
        assert_eq!(l.ack(&a, 4, next, final_budget), Ok(a.limits));
        assert_eq!(l.held(&a.bdf), Some((&a, a.limits)));
        let reports = [
            report((next, final_budget)),
            report((k, smaller)),
            report((peer, other)),
        ];
        assert_eq!(
            l.settle(
                &a,
                true,
                Some(&last(&a, a.limits, next, 11)),
                Some(&reports)
            ),
            Ok(a.limits)
        );
        assert_eq!(l.held(&a.bdf), None);
    }

    #[test]
    fn conflicting_ack_holds_last_confirmed_total_and_blocks_settlement() {
        let a = card("0000:01:00.0", 17);
        let k = key(1, 17);
        let next = Key { generation: 2, ..k };
        let peer = (key(2, 17), budget(60, 2 * GIB));
        let old = budget(20, 4 * GIB);
        let changed = budget(20, 3 * GIB);
        let confirmed = budget(80, 5 * GIB);
        for (n, id, b, err) in [
            (1, next, old, Error::Unconfirmed),
            (3, next, old, Error::Unconfirmed),
            (2, k, old, Error::Unconfirmed),
            (
                2,
                Key {
                    process: 16,
                    ..next
                },
                old,
                Error::InvalidPlan,
            ),
            (
                2,
                Key {
                    vm_generation: 99,
                    ..next
                },
                old,
                Error::InvalidPlan,
            ),
            (
                2,
                Key {
                    generation: 3,
                    ..next
                },
                old,
                Error::InvalidPlan,
            ),
            (2, next, budget(21, 3 * GIB), Error::TimeExceeded),
            (2, next, budget(20, 4 * GIB + 1), Error::VramExceeded),
            (2, next, budget(20, u64::MAX), Error::Overflow),
            (2, next, budget(0, GIB), Error::InvalidPlan),
            (2, next, budget(20, REQUIRED_BYTES - 1), Error::InvalidPlan),
        ] {
            let mut l = Ledger::new("alpha".into(), 5, 16).unwrap();
            l.reserve(&a, &[(k, old), (next, old), peer]).unwrap();
            assert_eq!(l.ack(&a, 1, next, changed), Ok(confirmed));
            assert_eq!(l.ack(&a, n, id, b), Err(err));
            assert_eq!(l.ack(&a, 2, next, old), Err(Error::Unconfirmed));
            assert_eq!(l.held(&a.bdf), Some((&a, confirmed)));
            assert_eq!(
                l.settle(
                    &a,
                    true,
                    Some(&last(&a, confirmed, next, 8)),
                    Some(&[report((k, old)), report((next, changed)), report(peer)])
                ),
                Err(Error::Unconfirmed)
            );
        }
    }

    #[test]
    fn reconnect_inherits_ack_and_missing_or_wrong_evidence_never_credits() {
        let a = card("0000:01:00.0", 17);
        let k = key(1, 17);
        let next = Key { generation: 2, ..k };
        let old = budget(20, 4 * GIB);
        let changed = budget(40, 2 * GIB);
        for case in 0..5 {
            let mut l = Ledger::new("alpha".into(), 5, 16).unwrap();
            l.reserve(&a, &[(k, old), (next, old)]).unwrap();
            assert_eq!(
                l.ack(&card(&a.bdf, 16), 1, k, changed),
                Err(Error::StaleProcess)
            );
            assert_eq!(l.ack(&a, 1, k, changed), Ok(changed));
            let mut s = last(&a, changed, next, 6);
            let mut rs = [report((k, changed)), report((next, changed))];
            match case {
                1 => s.seq += 1,
                2 => rs[0] = report((k, old)),
                3 => rs[1] = report((next, old)),
                4 => s.booked = old,
                _ => (),
            }
            let result = l.settle(&a, true, Some(&s), Some(&rs));
            if case == 0 {
                assert_eq!(result, Ok(changed));
            } else {
                assert_eq!(result, Err(Error::Unconfirmed));
                assert_eq!(l.held(&a.bdf), Some((&a, changed)));
            }
        }
    }

    #[test]
    fn preflight_enforces_lower_host_limits_without_consuming_ack_or_quarantining() {
        let mut l = Ledger::new("alpha".into(), 5, 16).unwrap();
        let mut a = card("0000:01:00.0", 17);
        a.limits = budget(70, 5 * GIB);
        let k = key(1, 17);
        let peer = key(2, 17);
        let old = budget(20, 2 * GIB);
        let other = budget(40, 2 * GIB);
        let target = budget(30, 3 * GIB);
        l.reserve(&a, &[(k, old), (peer, other)]).unwrap();
        let initial = budget(60, 4 * GIB);
        for (request, err) in [
            (budget(31, 2 * GIB), Error::TimeExceeded),
            (budget(20, 3 * GIB + 1), Error::VramExceeded),
            (budget(20, u64::MAX), Error::Overflow),
            (budget(0, GIB), Error::InvalidPlan),
            (budget(20, REQUIRED_BYTES - 1), Error::InvalidPlan),
        ] {
            assert_eq!(l.check_update(&a, k, request), Err(err));
            assert_eq!(l.held(&a.bdf), Some((&a, initial)));
        }
        let wider = Binding {
            limits: budget(100, 8 * GIB),
            ..a.clone()
        };
        assert_eq!(l.check_update(&wider, k, target), Err(Error::StaleProcess));
        assert_eq!(l.check_update(&a, k, target), Ok(a.limits));
        assert_eq!(l.check_update(&a, peer, other), Ok(initial));
        assert_eq!(l.held(&a.bdf), Some((&a, initial)));
        assert_eq!(l.ack(&a, 1, k, target), Ok(a.limits));
        assert_eq!(
            l.check_update(&a, peer, budget(41, 2 * GIB)),
            Err(Error::TimeExceeded)
        );
        assert_eq!(
            l.check_update(&a, peer, budget(40, 2 * GIB + 1)),
            Err(Error::VramExceeded)
        );
        assert_eq!(
            l.settle(
                &a,
                true,
                Some(&last(&a, a.limits, k, 6)),
                Some(&[report((k, target)), report((peer, other))])
            ),
            Ok(a.limits)
        );
        assert_eq!(l.check_update(&a, k, target), Err(Error::StaleProcess));
    }

    #[test]
    fn preflight_tracks_confirmed_reconnect_only_and_respects_quarantine() {
        let mut l = Ledger::new("alpha".into(), 5, 16).unwrap();
        let a = card("0000:01:00.0", 17);
        let k = key(1, 17);
        let next = Key { generation: 2, ..k };
        let old = budget(20, 4 * GIB);
        let smaller = budget(20, 2 * GIB);
        let peer = (key(2, 17), budget(60, 2 * GIB));
        l.reserve(&a, &[(k, old), (next, old), peer]).unwrap();
        for wrong in [
            Key { process: 16, ..k },
            Key {
                vm_generation: 99,
                ..k
            },
            Key { generation: 3, ..k },
        ] {
            assert_eq!(l.check_update(&a, wrong, smaller), Err(Error::InvalidPlan));
        }
        let stale = Binding {
            inventory_generation: 4,
            ..a.clone()
        };
        assert_eq!(l.check_update(&stale, k, old), Err(Error::StaleInventory));
        assert_eq!(
            l.check_update(&card(&a.bdf, 16), k, old),
            Err(Error::StaleProcess)
        );
        // Previewing the next connection cannot retire the first one.
        assert_eq!(l.check_update(&a, next, smaller), Ok(budget(80, 4 * GIB)));
        assert_eq!(l.check_update(&a, k, smaller), Ok(budget(80, 4 * GIB)));
        l.ack(&a, 1, k, smaller).unwrap();
        assert_eq!(l.check_update(&a, next, old), Ok(a.limits));
        l.ack(&a, 2, next, old).unwrap();
        assert_eq!(l.check_update(&a, k, smaller), Err(Error::StaleGeneration));
        assert_eq!(l.check_update(&a, next, smaller), Ok(budget(80, 4 * GIB)));
        assert_eq!(l.ack(&a, 3, next, smaller), Ok(budget(80, 4 * GIB)));
        assert_eq!(l.settle(&a, false, None, None), Err(Error::Unconfirmed));
        assert_eq!(l.check_update(&a, next, old), Err(Error::Unconfirmed));
        assert_eq!(l.held(&a.bdf), Some((&a, budget(80, 4 * GIB))));
        l.advance_inventory(6).unwrap();
        assert_eq!(l.check_update(&a, next, old), Err(Error::StaleInventory));
    }

    #[test]
    fn restore_replays_history_and_keeps_other_cards_and_high_water_mark() {
        let a = card("0000:01:00.0", 11);
        let b = card("0000:02:00.0", 15);
        let k = key(1, 11);
        let next = Key { generation: 2, ..k };
        let peer = (key(2, 11), budget(40, 2 * GIB));
        let other = (key(1, 15), budget(70, GIB));
        let initial = budget(20, 4 * GIB);
        let first = budget(20, 3 * GIB);
        let second = budget(35, GIB);
        let total = budget(75, 3 * GIB);
        let one = SavedReservation {
            binding: &a,
            original: &[(k, initial), (next, initial), peer],
            acks: &[(1, k, first), (2, next, second)],
            confirmed_ordinal: 2,
            confirmed_total: total,
            uncertain: false,
        };
        let two = SavedReservation {
            binding: &b,
            original: &[other],
            acks: &[],
            confirmed_ordinal: 0,
            confirmed_total: other.1,
            uncertain: false,
        };
        let mut l = Ledger::restore("alpha".into(), 5, 19, &[two, one]).unwrap();
        assert_eq!(l.held(&a.bdf), Some((&a, total)));
        assert_eq!(l.held(&b.bdf), Some((&b, other.1)));
        assert_eq!(l.check_update(&a, next, second), Err(Error::Unconfirmed));
        assert_eq!(
            l.reserve(&card(&a.bdf, 20), &[(key(1, 20), initial)]),
            Err(Error::Occupied)
        );
        let evidence = last(&a, total, next, 9);
        let reports = [report((next, second)), report(peer), report((k, first))];
        assert_eq!(
            l.settle(&a, true, Some(&evidence), Some(&reports)),
            Ok(total)
        );
        assert_eq!(
            l.settle(&a, true, Some(&evidence), Some(&reports)),
            Err(Error::StaleProcess)
        );
        assert_eq!(
            l.reserve(&card(&a.bdf, 19), &[(key(1, 19), initial)]),
            Err(Error::StaleProcess)
        );
        l.reserve(&card(&a.bdf, 20), &[(key(1, 20), initial)])
            .unwrap();
        assert_eq!(l.held(&b.bdf), Some((&b, other.1)));
        assert_eq!(l.ack(&b, 1, other.0, initial), Err(Error::Unconfirmed));
        assert_eq!(l.held(&b.bdf), Some((&b, other.1)));
    }

    #[test]
    fn restore_keeps_quarantine_and_never_credits_an_unproven_exit() {
        let a = card("0000:01:00.0", 11);
        let slot = (key(1, 11), budget(20, GIB));
        let saved = SavedReservation {
            binding: &a,
            original: &[slot],
            acks: &[],
            confirmed_ordinal: 0,
            confirmed_total: slot.1,
            uncertain: false,
        };
        let snapshot = last(&a, slot.1, slot.0, 3);
        let reports = [report(slot)];
        for case in 0..5 {
            let inventory = if case == 4 { 6 } else { 5 };
            let mut l = Ledger::restore(
                "alpha".into(),
                inventory,
                11,
                &[SavedReservation {
                    uncertain: case == 3,
                    ..saved
                }],
            )
            .unwrap();
            if case < 3 {
                assert_eq!(
                    l.settle(
                        &a,
                        case != 0,
                        (case != 1).then_some(&snapshot),
                        (case != 2).then_some(&reports)
                    ),
                    Err(Error::Unconfirmed)
                );
            }
            assert_eq!(
                l.settle(&a, true, Some(&snapshot), Some(&reports)),
                Err(if case == 4 {
                    Error::StaleInventory
                } else {
                    Error::Unconfirmed
                })
            );
            assert_eq!(l.held(&a.bdf), Some((&a, slot.1)));
            let replacement = Binding {
                inventory_generation: inventory,
                ..card(&a.bdf, 12)
            };
            assert_eq!(
                l.reserve(&replacement, &[(key(1, 12), slot.1)]),
                Err(Error::Occupied)
            );
        }
    }

    #[test]
    fn restore_rejects_mixed_or_incomplete_state_atomically() {
        let a = card("0000:01:00.0", 11);
        let b = card("0000:02:00.0", 12);
        let original = budget(20, 2 * GIB);
        let value = budget(30, GIB);
        let k = key(1, 12);
        let one = SavedReservation {
            binding: &a,
            original: &[(key(1, 11), original)],
            acks: &[],
            confirmed_ordinal: 0,
            confirmed_total: original,
            uncertain: false,
        };
        let two = SavedReservation {
            binding: &b,
            original: &[(k, original)],
            acks: &[(1, k, value)],
            confirmed_ordinal: 1,
            confirmed_total: value,
            uncertain: false,
        };
        let restore = |bad: SavedReservation<'_>| {
            Ledger::restore("alpha".into(), 5, 12, &[one, bad]).unwrap_err()
        };
        assert_eq!(
            restore(SavedReservation {
                binding: &card(&a.bdf, 12),
                ..two
            }),
            Error::Duplicate
        );
        assert_eq!(
            restore(SavedReservation {
                binding: &card(&b.bdf, 11),
                ..one
            }),
            Error::Duplicate
        );
        assert_eq!(
            restore(SavedReservation {
                binding: &card(&b.bdf, 13),
                ..two
            }),
            Error::StaleProcess
        );
        assert_eq!(
            restore(SavedReservation {
                binding: &Binding {
                    inventory_generation: 6,
                    ..b.clone()
                },
                ..two
            }),
            Error::StaleInventory
        );
        assert_eq!(
            restore(SavedReservation {
                binding: &Binding {
                    host: "beta".into(),
                    ..b.clone()
                },
                ..two
            }),
            Error::InvalidBinding
        );
        assert_eq!(
            restore(SavedReservation {
                acks: &[],
                confirmed_total: original,
                ..two
            }),
            Error::Unconfirmed
        );
        assert_eq!(
            restore(SavedReservation {
                confirmed_total: original,
                ..two
            }),
            Error::Unconfirmed
        );
        assert_eq!(
            restore(SavedReservation {
                acks: &[(2, k, value)],
                ..two
            }),
            Error::Unconfirmed
        );
        assert_eq!(
            restore(SavedReservation {
                acks: &[(1, key(1, 11), value)],
                ..two
            }),
            Error::InvalidPlan
        );
        assert_eq!(
            restore(SavedReservation {
                acks: &[(1, k, budget(81, GIB))],
                ..two
            }),
            Error::TimeExceeded
        );
        assert_eq!(
            restore(SavedReservation {
                original: &[(k, budget(20, 7 * GIB))],
                ..two
            }),
            Error::VramExceeded
        );
    }

    #[test]
    fn equal_totals_and_ordinals_do_not_identify_vm_budgets() {
        let a = card("0000:01:00.0", 11);
        let x = key(1, 11);
        let y = key(2, 11);
        let low = budget(20, GIB);
        let high = budget(40, 3 * GIB);
        let total = budget(60, 4 * GIB);
        let saved = SavedReservation {
            binding: &a,
            original: &[(x, budget(30, 2 * GIB)), (y, budget(30, 2 * GIB))],
            acks: &[(1, x, low), (2, y, high)],
            confirmed_ordinal: 2,
            confirmed_total: total,
            uncertain: false,
        };
        let swapped = SavedReservation {
            acks: &[(1, x, high), (2, y, low)],
            ..saved
        };
        let checkpoint = SessionCheckpoint {
            binding: &a,
            confirmed_ordinal: 2,
            sessions: &[(y, high), (x, low)],
            uncertain: false,
        };
        // Both replays pass the original aggregate-only check.
        for record in [saved, swapped] {
            let l = Ledger::restore("alpha".into(), 5, 11, &[record]).unwrap();
            assert_eq!(l.held(&a.bdf), Some((&a, total)));
        }
        let checked = |record: SavedReservation<'_>, cp: SessionCheckpoint<'_>| {
            Ledger::restore_checked("alpha".into(), 5, 11, &[record], &[cp])
        };
        assert_eq!(
            checked(swapped, checkpoint).unwrap_err(),
            Error::Unconfirmed
        );
        for bad in [
            [(x, budget(40, GIB)), (y, budget(20, 3 * GIB))],
            [(x, budget(20, 3 * GIB)), (y, budget(40, GIB))],
            [(x, low), (x, low)],
            [
                (x, low),
                (
                    Key {
                        vm_generation: 99,
                        ..y
                    },
                    high,
                ),
            ],
            [(x, low), (Key { process: 12, ..y }, high)],
        ] {
            assert_eq!(
                checked(
                    saved,
                    SessionCheckpoint {
                        sessions: &bad,
                        ..checkpoint
                    }
                )
                .unwrap_err(),
                Error::Unconfirmed
            );
        }
        let mut l = checked(saved, checkpoint).unwrap();
        assert_eq!(l.held(&a.bdf), Some((&a, total)));
        assert_eq!(
            l.reserve(&card(&a.bdf, 12), &[(key(3, 12), low)]),
            Err(Error::Occupied)
        );
    }

    #[test]
    fn checked_restore_requires_all_cards_and_historical_connections() {
        let a = card("0000:01:00.0", 11);
        let b = card("0000:02:00.0", 12);
        let first = key(1, 11);
        let next = Key {
            generation: 2,
            ..first
        };
        let other = key(1, 12);
        let old = budget(10, GIB);
        let new = budget(35, 2 * GIB);
        let saved = SavedReservation {
            binding: &a,
            original: &[(first, old), (next, old)],
            acks: &[(1, next, new)],
            confirmed_ordinal: 1,
            confirmed_total: new,
            uncertain: false,
        };
        let peer = SavedReservation {
            binding: &b,
            original: &[(other, new)],
            acks: &[],
            confirmed_ordinal: 0,
            confirmed_total: new,
            uncertain: true,
        };
        let cp = SessionCheckpoint {
            binding: &a,
            confirmed_ordinal: 1,
            sessions: &[(next, new), (first, old)],
            uncertain: false,
        };
        let cp2 = SessionCheckpoint {
            binding: &b,
            confirmed_ordinal: 0,
            sessions: &[(other, new)],
            uncertain: true,
        };
        let checked = |cps: &[SessionCheckpoint<'_>]| {
            Ledger::restore_checked("alpha".into(), 5, 12, &[saved, peer], cps)
        };
        assert_eq!(checked(&[cp]).unwrap_err(), Error::Unconfirmed);
        for bad in [
            cp2,
            SessionCheckpoint {
                confirmed_ordinal: 0,
                ..cp
            },
            SessionCheckpoint {
                uncertain: true,
                ..cp
            },
            SessionCheckpoint {
                binding: &Binding {
                    inventory_generation: 4,
                    ..a.clone()
                },
                ..cp
            },
            SessionCheckpoint {
                sessions: &[(next, new)],
                ..cp
            },
            SessionCheckpoint {
                sessions: &[(first, new), (next, new)],
                ..cp
            },
            SessionCheckpoint {
                sessions: &[(first, new), (next, old)],
                ..cp
            },
            SessionCheckpoint {
                sessions: &[
                    (first, old),
                    (
                        Key {
                            generation: 3,
                            ..next
                        },
                        new,
                    ),
                ],
                ..cp
            },
        ] {
            assert_eq!(checked(&[cp2, bad]).unwrap_err(), Error::Unconfirmed);
        }
        let mut l = checked(&[cp2, cp]).unwrap();
        let reports = [report((first, old)), report((next, new))];
        assert_eq!(
            l.settle(&a, true, Some(&last(&a, new, next, 6)), Some(&reports)),
            Ok(new)
        );
        assert_eq!(
            l.settle(
                &b,
                true,
                Some(&last(&b, new, other, 3)),
                Some(&[report((other, new))])
            ),
            Err(Error::Unconfirmed)
        );
        assert_eq!(l.held(&b.bdf), Some((&b, new)));
    }
}
