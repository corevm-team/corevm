//! Linux handle lifetime and exclusive initialization. No registry lock is
//! held during device setup, socket I/O, KVM_RUN, stop callbacks or teardown.
use super::Vm;
use crate::runtime::RuntimeControl;
use std::{
    cell::UnsafeCell,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex, Weak},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrestartError {
    InvalidHandle,
    StaleGeneration,
    Busy,
}
use PrestartError::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initializing,
    Running,
    Checkpoint,
    Stopping,
    Retiring,
}

struct Slot<T> {
    generation: u64,
    phase: Phase,
    users: usize,
    // Keep the address independent of registry growth. None during teardown.
    value: Option<Box<UnsafeCell<T>>>,
    runtime: Option<Weak<RuntimeControl>>,
}
struct Registry<T>(Mutex<Vec<Option<Slot<T>>>>);

#[derive(Clone, Copy)]
enum Mode {
    Access,
    Finalize,
    Setup,
    Prestart(u64),
    Checkpoint(u64, *const RuntimeControl),
    Run,
}

struct Lease<'a, T> {
    registry: &'a Registry<T>,
    index: usize,
}

fn index(handle: u64) -> Result<usize, PrestartError> {
    handle
        .checked_sub(1)
        .and_then(|i| usize::try_from(i).ok())
        .ok_or(InvalidHandle)
}

impl<T> Registry<T> {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn insert(&self, value: T, generation: u64, bind: impl FnOnce(u64)) -> u64 {
        let slot = Slot {
            generation,
            phase: Phase::Initializing,
            users: 0,
            value: Some(Box::new(UnsafeCell::new(value))),
            runtime: None,
        };
        let mut table = self.0.lock().unwrap();
        let i = table
            .iter()
            .position(Option::is_none)
            .unwrap_or(table.len());
        if i == table.len() {
            table.push(None);
        }
        bind(i as u64 + 1);
        table[i] = Some(slot);
        i as u64 + 1
    }

    fn generation(&self, handle: u64) -> Result<u64, PrestartError> {
        let table = self.0.lock().unwrap();
        let slot = table
            .get(index(handle)?)
            .and_then(Option::as_ref)
            .ok_or(InvalidHandle)?;
        if slot.phase != Phase::Initializing || slot.users != 0 {
            return Err(Busy);
        }
        Ok(slot.generation)
    }

    fn acquire(&self, handle: u64, mode: Mode) -> Result<(Lease<'_, T>, *mut T), PrestartError> {
        let index = index(handle)?;
        let mut table = self.0.lock().unwrap();
        let slot = table
            .get_mut(index)
            .and_then(Option::as_mut)
            .ok_or(InvalidHandle)?;
        if let Mode::Prestart(g) | Mode::Checkpoint(g, _) = mode {
            if g == 0 || g != slot.generation {
                return Err(StaleGeneration);
            }
        }
        if let Mode::Checkpoint(_, owner) = mode {
            // The one remaining user must be this runtime's lifetime pin.
            if slot.phase != Phase::Running
                || slot.users != 1
                || !slot
                    .runtime
                    .as_ref()
                    .is_some_and(|r| std::ptr::eq(r.as_ptr(), owner) && r.strong_count() > 0)
            {
                return Err(Busy);
            }
            slot.phase = Phase::Checkpoint;
        } else {
            match slot.phase {
                // The server flushes caches after wait() and before destroy().
                Phase::Stopping if matches!(mode, Mode::Finalize) && slot.users == 0 => {}
                Phase::Checkpoint | Phase::Stopping | Phase::Retiring => return Err(Busy),
                Phase::Initializing if slot.users != 0 => return Err(Busy),
                Phase::Initializing if matches!(mode, Mode::Run) => slot.phase = Phase::Running,
                Phase::Running if matches!(mode, Mode::Setup | Mode::Prestart(_)) => {
                    return Err(Busy)
                }
                _ => {}
            }
        }
        let ptr = slot.value.as_ref().ok_or(Busy)?.get();
        slot.users += 1;
        Ok((
            Lease {
                registry: self,
                index,
            },
            ptr,
        ))
    }

    // One transition even when a direct run races the runtime launch.
    fn start(
        &self,
        handle: u64,
        generation: u64,
        control: &Arc<RuntimeControl>,
    ) -> Result<Lease<'_, T>, PrestartError> {
        let index = index(handle)?;
        let mut table = self.0.lock().unwrap();
        let slot = table
            .get_mut(index)
            .and_then(Option::as_mut)
            .ok_or(InvalidHandle)?;
        if generation == 0 || generation != slot.generation {
            return Err(StaleGeneration);
        }
        if slot.phase != Phase::Initializing
            || slot.users != 0
            || control.stop.load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Busy);
        }
        slot.phase = Phase::Running;
        slot.users = 1;
        slot.runtime = Some(Arc::downgrade(control));
        Ok(Lease {
            registry: self,
            index,
        })
    }

    fn stop(&self, handle: u64, generation: u64, owner: &RuntimeControl) {
        let Ok(i) = index(handle) else { return };
        let mut table = self.0.lock().unwrap();
        let Some(slot) = table.get_mut(i).and_then(Option::as_mut) else {
            return;
        };
        if slot.generation == generation
            && (slot.phase == Phase::Initializing
                || (matches!(slot.phase, Phase::Running | Phase::Checkpoint)
                    && slot
                        .runtime
                        .as_ref()
                        .is_some_and(|r| std::ptr::eq(r.as_ptr(), owner))))
        {
            slot.phase = Phase::Stopping;
        }
    }

    fn retire(&self, handle: u64) {
        let Ok(index) = index(handle) else { return };
        let (stop, lease) = {
            let mut table = self.0.lock().unwrap();
            let Some(slot) = table.get_mut(index).and_then(Option::as_mut) else {
                return;
            };
            if slot.phase == Phase::Retiring {
                return;
            }
            slot.phase = Phase::Retiring;
            slot.users += 1;
            (
                slot.runtime.take().and_then(|r| r.upgrade()),
                Lease {
                    registry: self,
                    index,
                },
            )
        };
        if let Some(control) = stop {
            control.stop_all();
        }
        drop(lease);
    }
}

impl<T> Lease<'_, T> {
    // Check the final phase and release this access in the same critical
    // section. A concurrent retire invalidates even a successful callback.
    fn release(&mut self) -> bool {
        if self.index == usize::MAX {
            return false;
        }
        let index = std::mem::replace(&mut self.index, usize::MAX);
        let mut table = self.registry.0.lock().unwrap();
        let slot = table[index].as_mut().unwrap();
        let initialized = matches!(slot.phase, Phase::Initializing | Phase::Checkpoint);
        if slot.phase == Phase::Checkpoint {
            slot.phase = Phase::Running;
        }
        slot.users -= 1;
        if slot.phase == Phase::Retiring && slot.users == 0 {
            let value = slot.value.take();
            drop(table);
            // Keep the handle reserved until the last fd and worker socket close.
            drop(value);
            self.registry.0.lock().unwrap()[index] = None;
        }
        initialized
    }
}

impl<T> Drop for Lease<'_, T> {
    fn drop(&mut self) {
        self.release();
    }
}

// Vm owns its device allocations and the backend. A transfer to a different
// thread for setup or final destruction is protected by the lifecycle above.
// Running vCPU/device dispatch still requires its own existing synchronization.
struct Native(Vm);
unsafe impl Send for Native {}
static VMS: Registry<Native> = Registry::new();

pub(super) fn insert(vm: Vm) -> u64 {
    let token = vm.backend.vm_slot;
    VMS.insert(Native(vm), token as u64, |handle| {
        crate::backend::kvm::slots::bind_handle(token, handle)
    })
}
pub(super) fn retire(handle: u64) {
    VMS.retire(handle);
}

pub(crate) fn stop_runtime(handle: u64, generation: u64, owner: &RuntimeControl) {
    VMS.stop(handle, generation, owner)
}

pub(crate) struct RuntimeLease {
    _lease: Lease<'static, Native>,
}
pub(crate) fn begin_runtime(
    handle: u64,
    generation: u64,
    control: &Arc<RuntimeControl>,
) -> Result<RuntimeLease, PrestartError> {
    Ok(RuntimeLease {
        _lease: VMS.start(handle, generation, control)?,
    })
}

pub(crate) struct VmGuard {
    _lease: Lease<'static, Native>,
    ptr: *mut Native,
}
impl Deref for VmGuard {
    type Target = Vm;
    fn deref(&self) -> &Vm {
        // The lifetime lease pins this allocation through the entire borrow.
        unsafe { &(*self.ptr).0 }
    }
}
impl DerefMut for VmGuard {
    fn deref_mut(&mut self) -> &mut Vm {
        // Initialization is exclusive. Legacy running callers must continue
        // to serialize access to the relevant device or vCPU.
        unsafe { &mut (*self.ptr).0 }
    }
}

fn guard(handle: u64, mode: Mode) -> Result<VmGuard, PrestartError> {
    let (_lease, ptr) = VMS.acquire(handle, mode)?;
    Ok(VmGuard { _lease, ptr })
}

pub(crate) fn checkpoint_vm<R>(
    handle: u64,
    generation: u64,
    owner: &RuntimeControl,
    f: impl for<'a> FnOnce(&'a mut Vm) -> R,
) -> Result<R, PrestartError> {
    let mut vm = guard(handle, Mode::Checkpoint(generation, owner))?;
    let result = f(&mut vm);
    if !vm._lease.release() {
        return Err(Busy);
    }
    Ok(result)
}

pub(crate) fn get_vm(handle: u64) -> Option<VmGuard> {
    guard(handle, Mode::Access).ok()
}
pub(super) fn finalize(handle: u64) -> Option<VmGuard> {
    guard(handle, Mode::Finalize).ok()
}
pub(super) fn setup(handle: u64) -> Option<VmGuard> {
    guard(handle, Mode::Setup).ok()
}
pub(super) fn run(handle: u64) -> Option<VmGuard> {
    guard(handle, Mode::Run).ok()
}

pub(crate) fn prestart_generation(handle: u64) -> Result<u64, PrestartError> {
    VMS.generation(handle)
}

/// Use only with a generation captured by the owner at creation. Do not
/// export raw pointers, perform blocking probes or reenter the same VM.
pub(crate) fn with_prestart_vm<R>(
    handle: u64,
    generation: u64,
    f: impl for<'a> FnOnce(&'a mut Vm) -> R,
) -> Result<R, PrestartError> {
    let mut vm = guard(handle, Mode::Prestart(generation))?;
    let result = f(&mut vm);
    if !vm._lease.release() {
        return Err(Busy);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };

    #[test]
    fn prestart_excludes_ffi_start_and_exchange_even_during_growth() {
        let r = Registry::new();
        let h = r.insert(5u64, 101, |_| {});
        assert_eq!(r.generation(h), Ok(101));
        let (mut lease, ptr) = r.acquire(h, Mode::Prestart(101)).unwrap();
        thread::scope(|s| {
            s.spawn(|| {
                for generation in 102..4096 {
                    r.insert(77, generation, |_| {});
                }
                for mode in [Mode::Access, Mode::Setup, Mode::Run, Mode::Prestart(101)] {
                    assert!(matches!(r.acquire(h, mode), Err(Busy)));
                }
                assert!(matches!(
                    r.start(h, 101, &Arc::new(RuntimeControl::new(1))),
                    Err(Busy)
                ));
                assert_eq!(r.generation(h), Err(Busy));
            });
        });
        // The exclusive initialization borrow outlived all Vec reallocations.
        assert_eq!(unsafe { *ptr }, 5);
        assert!(lease.release());
        assert_eq!(r.generation(h), Ok(101));
        let setup = r.acquire(h, Mode::Setup).unwrap();
        assert!(matches!(r.acquire(h, Mode::Prestart(101)), Err(Busy)));
        drop(setup);
        drop(r.acquire(h, Mode::Run).unwrap());
        assert!(matches!(r.acquire(h, Mode::Prestart(101)), Err(Busy)));
        assert!(matches!(r.acquire(h, Mode::Setup), Err(Busy)));
        assert!(matches!(
            r.start(h, 101, &Arc::new(RuntimeControl::new(1))),
            Err(Busy)
        ));
    }

    struct Device(Arc<AtomicUsize>);
    impl Drop for Device {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn destroy_invalidates_commit_and_defers_reuse_until_last_access() {
        let r = Registry::new();
        let drops = Arc::new(AtomicUsize::new(0));
        let h = r.insert(Device(drops.clone()), 11, |_| {});
        let (mut operation, _) = r.acquire(h, Mode::Prestart(11)).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| r.retire(h));
            scope.spawn(|| r.retire(h));
        });
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(matches!(r.acquire(h, Mode::Access), Err(Busy)));
        assert_ne!(r.insert(Device(drops.clone()), 12, |_| {}), h);
        assert!(!operation.release());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(r.insert(Device(drops.clone()), 13, |_| {}), h);
        assert!(matches!(
            r.acquire(h, Mode::Prestart(11)),
            Err(StaleGeneration)
        ));
        assert!(matches!(
            r.start(h, 11, &Arc::new(RuntimeControl::new(1))),
            Err(StaleGeneration)
        ));
        assert!(r.acquire(h, Mode::Prestart(13)).is_ok());
    }

    #[test]
    fn runtime_pin_survives_destroy_and_last_poll() {
        let r = Registry::new();
        let h = r.insert(1, 8, |_| {});
        let control = Arc::new(RuntimeControl::new(1));
        let pin = r.start(h, 8, &control).unwrap();
        assert!(matches!(r.start(h, 8, &control), Err(Busy)));
        assert!(matches!(r.acquire(h, Mode::Prestart(8)), Err(Busy)));
        assert!(matches!(r.acquire(h, Mode::Setup), Err(Busy)));
        let poll = r.acquire(h, Mode::Access).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| r.retire(h));
        });
        assert!(control.stop.load(Ordering::Acquire));
        assert!(matches!(r.acquire(h, Mode::Run), Err(Busy)));
        drop(pin);
        assert_ne!(r.insert(2, 9, |_| {}), h);
        drop(poll);
        assert_eq!(r.insert(3, 10, |_| {}), h);
    }

    #[test]
    fn stop_during_probe_and_stale_stop_after_reuse() {
        let r = Registry::new();
        let h = r.insert(3, 7, |_| {});
        let control = Arc::new(RuntimeControl::new(1));
        let token = r.generation(h).unwrap();
        r.stop(h, token, &control);
        assert!(matches!(r.acquire(h, Mode::Prestart(token)), Err(Busy)));
        assert!(matches!(r.start(h, token, &control), Err(Busy)));
        r.retire(h);
        assert_eq!(r.insert(4, 8, |_| {}), h);
        r.stop(h, token, &control);
        assert_eq!(r.generation(h), Ok(8));
        assert_eq!(r.generation(0), Err(InvalidHandle));
        assert_eq!(r.generation(u64::MAX), Err(InvalidHandle));
    }

    #[test]
    fn checkpoint_excludes_poll_and_requires_owner_and_idle_registry() {
        let r = Registry::new();
        let h = r.insert(5, 1, |_| {});
        let control = Arc::new(RuntimeControl::new(1));
        let other = Arc::new(RuntimeControl::new(1));
        let checkpoint = Mode::Checkpoint(1, Arc::as_ptr(&control));
        assert!(matches!(r.acquire(h, checkpoint), Err(Busy)));
        let pin = r.start(h, 1, &control).unwrap();
        assert!(matches!(
            r.acquire(h, Mode::Checkpoint(1, Arc::as_ptr(&other))),
            Err(Busy)
        ));
        let poll = r.acquire(h, Mode::Access).unwrap();
        assert!(matches!(r.acquire(h, checkpoint), Err(Busy)));
        drop(poll);
        let (mut lease, _) = r.acquire(h, checkpoint).unwrap();
        for mode in [
            Mode::Access,
            Mode::Run,
            Mode::Setup,
            Mode::Finalize,
            checkpoint,
        ] {
            assert!(matches!(r.acquire(h, mode), Err(Busy)));
        }
        assert!(lease.release());
        assert!(r.acquire(h, Mode::Access).is_ok());
        let (mut operation, _) = r.acquire(h, checkpoint).unwrap();
        r.retire(h);
        assert!(!operation.release());
        drop(pin);
        assert_eq!(r.generation(h), Err(InvalidHandle));
    }

    #[test]
    fn only_finalization_after_join_and_before_retire() {
        let r = Registry::new();
        let h = r.insert(5, 1, |_| {});
        let control = Arc::new(RuntimeControl::new(1));
        let pin = r.start(h, 1, &control).unwrap();
        r.stop(h, 1, &control);
        assert!(matches!(r.acquire(h, Mode::Finalize), Err(Busy)));
        drop(pin);
        for mode in [Mode::Access, Mode::Run, Mode::Setup, Mode::Prestart(1)] {
            assert!(matches!(r.acquire(h, mode), Err(Busy)));
        }
        let flush = r.acquire(h, Mode::Finalize).unwrap();
        r.retire(h);
        assert!(matches!(r.acquire(h, Mode::Finalize), Err(Busy)));
        drop(flush);
        assert_eq!(r.generation(h), Err(InvalidHandle));
    }

    #[test]
    fn rejected_runtime_cannot_spawn_threads() {
        use crate::runtime::{NullEventHandler, VmRuntime, VmRuntimeConfig};
        let mut rt = VmRuntime::new(
            VmRuntimeConfig {
                handle: 0,
                ..Default::default()
            },
            NullEventHandler,
        );
        assert_eq!(rt.start_for_generation(7), Err(InvalidHandle));
        rt.start();
        assert!(rt.is_exited());
        assert!(!rt.is_running());
        assert!(rt.exit_reason().contains("InvalidHandle"));
        rt.wait();
    }
}
