//! Cancel and PIT routing. Tokens are backend lifetimes, never indices
//! modulo a fixed pool. Readers hold the registry lock through the last
//! pointer/fd access. Retirement precedes munmap/close.
use super::{sys_getpid, sys_gettid, sys_tgkill, VmError, MAX_VCPUS};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};

thread_local! {
    static CURRENT: Cell<Option<usize>> = const { Cell::new(None) };
    static TID: i32 = unsafe { sys_gettid() };
}

#[derive(Default, Clone)]
pub(super) struct Runner(Arc<Mutex<i32>>);

impl Runner {
    // Serialize TID changes with signal delivery, but never hold a lock
    // across KVM_RUN. An idle vCPU must not retain an exited thread's TID.
    pub(super) fn run(&self, token: usize, exit: &AtomicU8, ioctl: impl FnOnce() -> i64) -> i64 {
        CURRENT.set(Some(token));
        {
            let mut tid = self.0.lock().unwrap();
            exit.store(0, Ordering::Release);
            *tid = TID.with(|tid| *tid);
        }
        let result = ioctl();
        *self.0.lock().unwrap() = 0;
        result
    }
}

struct Target {
    exit: usize,
    runner: Runner,
}
struct Slot {
    fd: i32,
    handle: Option<u64>,
    cpus: [Option<Target>; MAX_VCPUS],
}
struct Registry {
    next: usize,
    slots: BTreeMap<usize, Slot>,
}

static REGISTRY: RwLock<Registry> = RwLock::new(Registry {
    next: 0,
    slots: BTreeMap::new(),
});

pub(super) fn allocate(fd: i32) -> Result<usize, VmError> {
    let mut r = REGISTRY.write().unwrap();
    let token = r.next.checked_add(1).ok_or(VmError::VmCreateFailed)?;
    r.next = token;
    r.slots.insert(
        token,
        Slot {
            fd,
            handle: None,
            cpus: std::array::from_fn(|_| None),
        },
    );
    Ok(token)
}

pub(super) fn retire(token: usize) {
    REGISTRY.write().unwrap().slots.remove(&token);
}

pub(crate) fn bind_handle(token: usize, handle: u64) {
    if let Some(slot) = REGISTRY.write().unwrap().slots.get_mut(&token) {
        slot.handle = Some(handle);
    }
}

pub(super) fn with_fd<T>(token: usize, f: impl FnOnce(i32) -> T) -> Option<T> {
    let r = REGISTRY.read().unwrap();
    Some(f(r.slots.get(&token)?.fd))
}

pub(super) fn with_current<T>(f: impl FnOnce(i32) -> T) -> Option<T> {
    with_fd(CURRENT.get()?, f)
}

/// Safety: exit must stay mapped through detach or retire, whichever
/// comes first. The write lock drains readers before either returns.
pub(super) unsafe fn attach(
    token: usize,
    id: u32,
    exit: &AtomicU8,
    runner: Runner,
) -> Result<(), VmError> {
    let mut r = REGISTRY.write().unwrap();
    let cpu = r
        .slots
        .get_mut(&token)
        .and_then(|s| s.cpus.get_mut(id as usize))
        .ok_or(VmError::InvalidVcpuId)?;
    if cpu.is_some() {
        return Err(VmError::InvalidVcpuId);
    }
    *cpu = Some(Target {
        exit: exit as *const _ as usize,
        runner,
    });
    Ok(())
}

pub(super) fn detach(token: usize, id: u32) {
    let mut r = REGISTRY.write().unwrap();
    if let Some(target) = r
        .slots
        .get_mut(&token)
        .and_then(|s| s.cpus.get_mut(id as usize))
    {
        *target = None;
    }
}

fn kick(slot: Option<&Slot>, id: u32) -> i32 {
    let Some(target) = slot
        .and_then(|s| s.cpus.get(id as usize))
        .and_then(Option::as_ref)
    else {
        return -1;
    };
    let tid = target.runner.0.lock().unwrap();
    // The registry read guard still protects the mapping.
    unsafe {
        (&*(target.exit as *const AtomicU8)).store(1, Ordering::Release);
    }
    if *tid > 0 && unsafe { sys_tgkill(sys_getpid(), *tid, 10) } < 0 {
        return -1;
    }
    0
}

pub fn cancel_vcpu_kvm(token: usize, id: u32) -> i32 {
    let r = REGISTRY.read().unwrap();
    kick(r.slots.get(&token), id)
}

pub(crate) fn cancel_handle(handle: u64, id: u32) -> i32 {
    let r = REGISTRY.read().unwrap();
    kick(r.slots.values().find(|s| s.handle == Some(handle)), id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    // In-memory stand-in for immediate_exit. No KVM fd, mmap or signal.
    struct Fake {
        token: usize,
        exit: Box<AtomicU8>,
    }
    impl Fake {
        fn new(fd: i32) -> Self {
            let fake = Self {
                token: allocate(fd).unwrap(),
                exit: Box::default(),
            };
            // Box is stable through retirement in Drop.
            unsafe {
                attach(fake.token, 31, &fake.exit, Runner::default()).unwrap();
            }
            fake
        }
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            retire(self.token);
        }
    }

    #[test]
    fn concurrent_tokens_do_not_wrap_onto_live_owners() {
        let workers: Vec<_> = (0..16)
            .map(|id| thread::spawn(move || Fake::new(-100 - id)))
            .collect();
        let owners: Vec<_> = workers.into_iter().map(|t| t.join().unwrap()).collect();
        for (i, owner) in owners.iter().enumerate() {
            assert_eq!(with_fd(owner.token, |fd| fd), Some(-100 - i as i32));
            assert_eq!(cancel_vcpu_kvm(owner.token, 32), -1);
            assert_eq!(cancel_vcpu_kvm(owner.token, 0), -1);
            assert_eq!(cancel_vcpu_kvm(owner.token, 31), 0);
            for (j, other) in owners.iter().enumerate() {
                assert_eq!(other.exit.swap(0, Ordering::Acquire), u8::from(i == j));
            }
        }
    }

    #[test]
    fn delayed_kick_cannot_reach_reused_fd_or_handle() {
        let old = Fake::new(-91);
        let token = old.token;
        bind_handle(token, u64::MAX);
        assert_eq!(cancel_handle(u64::MAX, 31), 0);
        assert_eq!(old.exit.load(Ordering::Acquire), 1);
        drop(old);
        let new = Fake::new(-91);
        bind_handle(new.token, u64::MAX);
        retire(token);
        assert_eq!(cancel_vcpu_kvm(token, 31), -1);
        assert_eq!(new.exit.load(Ordering::Acquire), 0);
        assert_eq!(cancel_handle(u64::MAX, 31), 0);
        detach(new.token, 31);
        new.exit.store(0, Ordering::Release);
        assert_eq!(cancel_vcpu_kvm(new.token, 31), -1);
        assert_eq!(new.exit.load(Ordering::Acquire), 0);
    }

    #[test]
    fn retirement_drains_callback_before_releasing_resources() {
        let owner = Fake::new(-99);
        let token = owner.token;
        let (entered, rx) = std::sync::mpsc::channel();
        let (release, go) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            with_fd(token, |fd| {
                entered.send(()).unwrap();
                go.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
                fd
            })
        });
        rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert!(REGISTRY.try_write().is_err());
        let writer = thread::spawn(move || drop(owner));
        release.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), Some(-99));
        writer.join().unwrap();
        assert_eq!(with_fd(token, |fd| fd), None);
    }

    #[test]
    fn concurrent_kicks_stop_at_detach() {
        let owner = Fake::new(-101);
        let token = owner.token;
        let (ready, rx) = std::sync::mpsc::channel();
        let kick = thread::spawn(move || {
            assert_eq!(cancel_vcpu_kvm(token, 31), 0);
            ready.send(()).unwrap();
            let start = std::time::Instant::now();
            while cancel_vcpu_kvm(token, 31) == 0 {
                assert!(start.elapsed() < std::time::Duration::from_secs(3));
                thread::yield_now();
            }
        });
        rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        detach(token, 31);
        owner.exit.store(0, Ordering::Release);
        kick.join().unwrap();
        assert_eq!(owner.exit.load(Ordering::Acquire), 0);
    }

    #[test]
    fn pit_selection_is_local_to_each_worker() {
        let rendezvous = Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = [-7, -8]
            .into_iter()
            .map(|fd| {
                let rendezvous = rendezvous.clone();
                thread::spawn(move || {
                    let owner = Fake::new(fd);
                    CURRENT.set(Some(owner.token));
                    rendezvous.wait();
                    assert_eq!(with_current(|current| current), Some(fd));
                    drop(owner);
                    assert_eq!(with_current(|current| current), None);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }
}
