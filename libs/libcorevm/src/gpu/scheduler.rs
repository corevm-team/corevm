//! CoreVM software vGPU. One owner per renderer pool, including all clients.
//! The caller owns the queues, fences and GPU timestamps. No hardware partition.
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicUsize, Ordering};

// Reject stale renderer callbacks even after a pool is recreated.
static NEXT_POOL: AtomicUsize = AtomicUsize::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidBudget,
    DuplicateVm,
    UnknownVm,
    WeightExceeded,
    PoolExceeded,
    LimitExceeded,
    Overflow,
    UnknownAllocation,
    Busy,
    OutstandingAllocations,
    InvalidTicket,
    WrongPool,
    MissingMeasurement,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Allocation(u64, usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    pool: usize,
    vm: u64,
    sequence: u64,
}

impl Ticket {
    pub fn vm(self) -> u64 {
        self.vm
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub limit_bytes: u64,
    pub used_bytes: u64,
    pub weight: u8,
    pub gpu_ns: u128,
}

/// Consumed when reconnecting the same VM to the same pool. Carries the
/// scheduling position only. No allocations or capacity remain reserved.
pub struct Detached {
    pool: usize,
    vm: u64,
    weight: u8,
    limit_bytes: u64,
    virtual_time: u128,
}

struct Client {
    usage: Usage,
    allocations: BTreeMap<Allocation, u64>,
    ready: bool,
    virtual_time: u128,
}

/// Reservations guarantee space in the accounting pool only. Charge every
/// backing allocation before submission. Never share handles across pools.
pub struct Scheduler {
    pool: usize,
    clients: BTreeMap<u64, Client>,
    dynamic: bool,
    capacity: u64,
    available_bytes: u64,
    available_weight: u8,
    reserved: u64,
    used: u64,
    weight: u8,
    sequence: u64,
    running: Option<Ticket>,
    floor: u128,
}

impl Scheduler {
    pub fn new(capacity_bytes: u64) -> Result<Self, Error> {
        if capacity_bytes == 0 {
            return Err(Error::InvalidBudget);
        }
        let pool = NEXT_POOL
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Error::Overflow)?;
        Ok(Self {
            pool,
            clients: BTreeMap::new(),
            dynamic: false,
            capacity: capacity_bytes,
            available_bytes: capacity_bytes,
            available_weight: 100,
            reserved: 0,
            used: 0,
            weight: 0,
            sequence: 0,
            running: None,
            floor: 0,
        })
    }

    /// Work-conserving time sharing and on-demand allocation. Zero usage
    /// weight/limit denote absence of individual reservations in this mode.
    pub fn new_vdrs(bytes: u64) -> Result<Self, Error> {
        Ok(Self {
            dynamic: true,
            ..Self::new(bytes)?
        })
    }

    pub fn vdrs_capacity(&self) -> Option<u64> {
        self.dynamic.then_some(self.capacity)
    }

    pub fn register_vdrs(&mut self, vm: u64) -> Result<(), Error> {
        if !self.dynamic {
            return Err(Error::InvalidBudget);
        }
        self.admit(vm, 0, 0)
    }

    /// Terminal teardown of a dedicated worker ledger. Never reuse capacity
    /// after a backend failure with uncertain completion. This is not a fence.
    pub fn close(&mut self) {
        self.clients.clear();
        self.running = None;
        self.used = 0;
        self.reserved = 0;
        self.weight = 0;
        self.capacity = 0;
    }

    /// Update the total admission ceilings, including existing reservations.
    /// A reduction never revokes live tickets or allocations. Zero temporarily
    /// blocks growth. The original pool size remains the hard upper bound.
    pub fn set_available(&mut self, weight: u8, bytes: u64) -> Result<(), Error> {
        if self.capacity == 0 {
            return Err(Error::Closed);
        }
        if self.dynamic || weight > 100 || bytes > self.capacity {
            return Err(Error::InvalidBudget);
        }
        self.available_weight = weight;
        self.available_bytes = bytes;
        Ok(())
    }

    pub fn register(&mut self, vm: u64, weight: u8, limit_bytes: u64) -> Result<(), Error> {
        if self.dynamic {
            return Err(Error::InvalidBudget);
        }
        self.admit(vm, weight, limit_bytes)
    }

    fn admit(&mut self, vm: u64, weight: u8, limit_bytes: u64) -> Result<(), Error> {
        if self.capacity == 0 {
            return Err(Error::Closed);
        }
        if self.clients.contains_key(&vm) {
            return Err(Error::DuplicateVm);
        }
        if !self.dynamic && (!(1..=100).contains(&weight) || limit_bytes == 0) {
            return Err(Error::InvalidBudget);
        }
        if self.weight + weight > self.available_weight {
            return Err(Error::WeightExceeded);
        }
        let reserved = self
            .reserved
            .checked_add(limit_bytes)
            .ok_or(Error::Overflow)?;
        if reserved > self.available_bytes {
            return Err(Error::PoolExceeded);
        }
        self.clients.insert(
            vm,
            Client {
                usage: Usage {
                    limit_bytes,
                    used_bytes: 0,
                    weight,
                    gpu_ns: 0,
                },
                allocations: BTreeMap::new(),
                ready: false,
                virtual_time: self.floor,
            },
        );
        self.weight += weight;
        self.reserved = reserved;
        Ok(())
    }

    /// Atomically change the budget for future dispatches. Keep all existing
    /// allocations, measured service and accumulated virtual time intact.
    pub fn reconfigure(&mut self, vm: u64, weight: u8, limit_bytes: u64) -> Result<(), Error> {
        if self.dynamic {
            return Err(Error::InvalidBudget);
        }
        let c = self.clients.get_mut(&vm).ok_or(Error::UnknownVm)?;
        if self.running.is_some_and(|t| t.vm == vm) {
            return Err(Error::Busy);
        }
        if !(1..=100).contains(&weight) || limit_bytes == 0 {
            return Err(Error::InvalidBudget);
        }
        if limit_bytes < c.usage.used_bytes {
            return Err(Error::LimitExceeded);
        }
        let total_weight = self.weight - c.usage.weight + weight;
        if total_weight > self.available_weight && total_weight > self.weight {
            return Err(Error::WeightExceeded);
        }
        let reserved = (self.reserved - c.usage.limit_bytes)
            .checked_add(limit_bytes)
            .ok_or(Error::Overflow)?;
        if reserved > self.available_bytes && reserved > self.reserved {
            return Err(Error::PoolExceeded);
        }
        self.weight = total_weight;
        self.reserved = reserved;
        c.usage.weight = weight;
        c.usage.limit_bytes = limit_bytes;
        Ok(())
    }

    pub fn unregister(&mut self, vm: u64) -> Result<(), Error> {
        self.detach(vm).map(drop)
    }

    pub fn detach(&mut self, vm: u64) -> Result<Detached, Error> {
        let c = self.clients.get(&vm).ok_or(Error::UnknownVm)?;
        if c.ready || self.running.is_some_and(|t| t.vm == vm) {
            return Err(Error::Busy);
        }
        if !c.allocations.is_empty() {
            return Err(Error::OutstandingAllocations);
        }
        self.reserved -= c.usage.limit_bytes;
        self.weight -= c.usage.weight;
        let detached = Detached {
            pool: self.pool,
            vm,
            weight: c.usage.weight,
            limit_bytes: c.usage.limit_bytes,
            virtual_time: c.virtual_time,
        };
        self.clients.remove(&vm);
        Ok(detached)
    }

    /// Recheck capacity and preserve service debt without awarding idle credit.
    pub fn reattach(&mut self, prior: Detached) -> Result<(), Error> {
        if prior.pool != self.pool {
            return Err(Error::WrongPool);
        }
        self.admit(prior.vm, prior.weight, prior.limit_bytes)?;
        let c = self.clients.get_mut(&prior.vm).ok_or(Error::UnknownVm)?;
        c.virtual_time = self.floor.max(prior.virtual_time);
        Ok(())
    }

    pub fn used_bytes(&self) -> u64 {
        self.used
    }
    pub fn reserved_bytes(&self) -> u64 {
        self.reserved
    }
    pub fn usage(&self, vm: u64) -> Result<Usage, Error> {
        self.clients
            .get(&vm)
            .map(|c| c.usage)
            .ok_or(Error::UnknownVm)
    }

    pub fn allocate(&mut self, vm: u64, bytes: u64) -> Result<Allocation, Error> {
        let c = self.clients.get_mut(&vm).ok_or(Error::UnknownVm)?;
        if bytes == 0 {
            return Err(Error::InvalidBudget);
        }
        let local = c
            .usage
            .used_bytes
            .checked_add(bytes)
            .ok_or(Error::Overflow)?;
        if !self.dynamic && local > c.usage.limit_bytes {
            return Err(Error::LimitExceeded);
        }
        let total = self.used.checked_add(bytes).ok_or(Error::Overflow)?;
        if total > self.available_bytes {
            return Err(Error::PoolExceeded);
        }
        let id = Allocation(
            self.sequence.checked_add(1).ok_or(Error::Overflow)?,
            self.pool,
        );
        c.allocations.insert(id, bytes);
        self.sequence = id.0;
        c.usage.used_bytes = local;
        self.used = total;
        Ok(id)
    }

    /// The renderer must wait for the final fence before releasing backing.
    pub fn free(&mut self, vm: u64, allocation: Allocation) -> Result<(), Error> {
        let c = self.clients.get_mut(&vm).ok_or(Error::UnknownVm)?;
        let bytes = c
            .allocations
            .remove(&allocation)
            .ok_or(Error::UnknownAllocation)?;
        c.usage.used_bytes -= bytes;
        self.used -= bytes;
        Ok(())
    }

    pub fn set_ready(&mut self, vm: u64, ready: bool) -> Result<(), Error> {
        let c = self.clients.get_mut(&vm).ok_or(Error::UnknownVm)?;
        if ready && !c.ready {
            // No accumulated idle credit. Preserve debt for expensive batches.
            c.virtual_time = c.virtual_time.max(self.floor);
        }
        c.ready = ready;
        if !ready {
            self.advance_floor();
        }
        Ok(())
    }

    fn advance_floor(&mut self) {
        if let Some(min) = self
            .clients
            .iter()
            .filter(|(id, c)| c.ready || self.running.is_some_and(|t| t.vm == **id))
            .map(|(_, c)| c.virtual_time)
            .min()
        {
            self.floor = self.floor.max(min);
        }
    }

    /// Choose the least measured service per unit of weight. Ties use VM ID.
    pub fn dispatch(&mut self) -> Result<Option<Ticket>, Error> {
        if self.running.is_some() {
            return Err(Error::Busy);
        }
        let Some((&vm, _)) = self
            .clients
            .iter()
            .filter(|(_, c)| c.ready)
            .min_by_key(|(_, c)| c.virtual_time)
        else {
            return Ok(None);
        };
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Overflow)?;
        let ticket = Ticket {
            pool: self.pool,
            vm,
            sequence: self.sequence,
        };
        self.running = Some(ticket);
        Ok(Some(ticket))
    }

    /// Only for a batch known to have never executed.
    pub fn cancel(&mut self, ticket: Ticket) -> Result<(), Error> {
        if self.running != Some(ticket) {
            return Err(Error::InvalidTicket);
        }
        self.running = None;
        self.advance_floor();
        Ok(())
    }

    /// Use timestamp deltas from the GPU, never CPU submission latency.
    /// On invalid measurement the ticket remains outstanding.
    pub fn complete(&mut self, ticket: Ticket, gpu_ns: u64) -> Result<(), Error> {
        if self.running != Some(ticket) {
            return Err(Error::InvalidTicket);
        }
        if gpu_ns == 0 {
            return Err(Error::MissingMeasurement);
        }
        let c = self.clients.get_mut(&ticket.vm).ok_or(Error::UnknownVm)?;
        let total = c
            .usage
            .gpu_ns
            .checked_add(gpu_ns as u128)
            .ok_or(Error::Overflow)?;
        // Fixed-point normalized time. Even 1 ns at weight 100 has positive cost.
        // vDRS charges raw service equally among currently ready clients.
        let divisor = if self.dynamic { 1 } else { c.usage.weight };
        let cost = ((gpu_ns as u128) << 32) / divisor as u128;
        c.virtual_time = c.virtual_time.checked_add(cost).ok_or(Error::Overflow)?;
        c.usage.gpu_ns = total;
        self.advance_floor();
        self.running = None;
        self.advance_floor();
        Ok(())
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::{Error::*, Scheduler};

    #[test]
    fn shrinking_capacity_preserves_allocations_and_rejects_growth_atomically() {
        let mut pool = Scheduler::new(800).unwrap();
        pool.register(1, 20, 400).unwrap();
        pool.register(2, 60, 300).unwrap();
        let a = pool.allocate(1, 250).unwrap();
        let b = pool.allocate(2, 200).unwrap();
        pool.set_ready(1, true).unwrap();
        let ticket = pool.dispatch().unwrap().unwrap();
        pool.set_available(65, 400).unwrap();
        assert_eq!((pool.reserved_bytes(), pool.used_bytes()), (700, 450));
        assert_eq!(pool.allocate(2, 1), Err(PoolExceeded));
        pool.complete(ticket, 77).unwrap();
        pool.set_ready(1, false).unwrap();
        let before = pool.usage(1).unwrap();
        assert_eq!(pool.reconfigure(1, 10, 401), Err(PoolExceeded));
        assert_eq!(pool.reconfigure(1, 21, 250), Err(WeightExceeded));
        assert_eq!(pool.reconfigure(1, 10, 249), Err(LimitExceeded));
        assert_eq!(pool.usage(1).unwrap(), before);
        // Gradual reductions must work even while totals exceed both limits.
        pool.reconfigure(1, 10, 250).unwrap();
        pool.reconfigure(2, 55, 200).unwrap();
        assert_eq!(pool.usage(1).unwrap().gpu_ns, 77);
        assert_eq!(pool.register(3, 1, 1), Err(WeightExceeded));
        pool.set_available(66, 400).unwrap();
        assert_eq!(pool.register(3, 1, 1), Err(PoolExceeded));
        pool.free(2, b).unwrap();
        pool.reconfigure(2, 55, 149).unwrap();
        assert_eq!(pool.set_available(100, 801), Err(InvalidBudget));
        assert_eq!(pool.register(3, 2, 1), Err(WeightExceeded));
        assert_eq!(pool.register(3, 1, 2), Err(PoolExceeded));
        pool.register(3, 1, 1).unwrap();
        pool.set_available(0, 0).unwrap();
        assert_eq!(pool.allocate(3, 1), Err(PoolExceeded));
        pool.free(1, a).unwrap();
        for vm in 1..=3 {
            pool.unregister(vm).unwrap();
        }
        assert_eq!(pool.register(4, 1, 1), Err(WeightExceeded));
        pool.set_available(100, 800).unwrap();
        pool.register(4, 100, 800).unwrap();
        pool.close();
        assert_eq!(pool.set_available(100, 800), Err(Closed));
    }
}

#[cfg(test)]
mod vdrs_tests {
    use super::*;
    #[test]
    fn demand_reclaims_full_pool_without_fixed_reservations() {
        let mut p = Scheduler::new_vdrs(1000).unwrap();
        p.register_vdrs(1).unwrap();
        p.register_vdrs(2).unwrap();
        assert_eq!(p.register(3, 10, 1), Err(Error::InvalidBudget));
        assert_eq!(p.reconfigure(1, 10, 1), Err(Error::InvalidBudget));
        assert_eq!(p.reserved_bytes(), 0);
        let a = p.allocate(1, 740).unwrap();
        let b = p.allocate(2, 260).unwrap();
        assert_eq!(p.allocate(1, 1), Err(Error::PoolExceeded));
        assert_eq!(p.allocate(2, u64::MAX), Err(Error::Overflow));
        assert_eq!(p.free(2, a), Err(Error::UnknownAllocation));
        assert_eq!(p.used_bytes(), 1000);
        p.free(1, a).unwrap();
        let c = p.allocate(2, 740).unwrap();
        assert_eq!(p.usage(2).unwrap().used_bytes, 1000);
        p.free(2, b).unwrap();
        p.free(2, c).unwrap();
        assert_eq!(p.used_bytes(), 0);
    }

    #[test]
    fn changing_demand_shares_measured_service_without_idle_credit() {
        let mut p = Scheduler::new_vdrs(1000).unwrap();
        for vm in [1, 2] {
            p.register_vdrs(vm).unwrap();
            p.set_ready(vm, true).unwrap();
        }
        let run = |p: &mut Scheduler, n| {
            let mut counts = [0; 2];
            for _ in 0..n {
                let t = p.dispatch().unwrap().unwrap();
                counts[t.vm() as usize - 1] += 1;
                p.complete(t, if t.vm() == 1 { 30 } else { 10 }).unwrap();
            }
            counts
        };
        assert_eq!(run(&mut p, 40), [10, 30]);
        p.set_ready(2, false).unwrap();
        assert_eq!(run(&mut p, 20), [20, 0]);
        p.set_ready(2, true).unwrap();
        assert_eq!(run(&mut p, 40), [10, 30]);
        p.set_ready(1, false).unwrap();
        let old = p.detach(1).unwrap();
        assert_eq!(run(&mut p, 20), [0, 20]);
        p.reattach(old).unwrap();
        p.set_ready(1, true).unwrap();
        assert_eq!(run(&mut p, 40), [10, 30]);
    }
}
