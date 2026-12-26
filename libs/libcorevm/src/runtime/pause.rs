//! Rendezvous between completed userspace dispatch iterations. A KVM I/O
//! exit can still require re-entry for architectural completion. This is
//! not a device drain or a migratable CPU boundary.
use super::{RuntimeControl, VmControlHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Barrier {
    requested: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    // Bound once before spawning vCPUs. Handle numbers and KVM slots
    // can both be reused, so compare allocation identity instead.
    backend: Option<(Arc<AtomicBool>, u32)>,
    manual: bool,
    lease: Lease,
    parked: u32,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Lease {
    #[default]
    Idle,
    Waiting,
    Aborted,
    Granted,
}

impl State {
    fn held(&self) -> bool {
        self.manual
            || matches!(self.lease, Lease::Waiting | Lease::Granted)
            || self
                .backend
                .as_ref()
                .is_some_and(|(blocked, _)| blocked.load(Ordering::Acquire))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PauseError {
    Busy,
    Stopped,
    Timeout,
    Aborted,
    InvalidCpuCount,
}

/// Keeps all runtime vCPU loops parked independently of manual pause/resume.
/// Stop takes precedence. Does not pin the FFI VM or exclude external writers.
#[must_use]
pub struct VcpuPause(Arc<RuntimeControl>);

impl Drop for VcpuPause {
    fn drop(&mut self) {
        let barrier = &self.0.pause;
        let mut state = barrier.state.lock().unwrap();
        state.lease = Lease::Idle;
        barrier.publish(&state);
    }
}

impl VcpuPause {
    /// Only checkpoint operations that also verify with_parked may enter.
    #[cfg(feature = "linux")]
    pub(crate) fn registered<R>(
        &self,
        f: impl for<'a> FnOnce(&'a mut crate::vm::Vm) -> R,
    ) -> Result<R, crate::ffi::PrestartError> {
        let (handle, generation) = self
            .0
            .registry_key
            .ok_or(crate::ffi::PrestartError::InvalidHandle)?;
        crate::ffi::checkpoint_vm(handle, generation, &self.0, f)
    }

    /// Hold across compound capture/import so injection cannot interleave.
    #[cfg(feature = "linux")]
    pub(crate) fn inputs(&self) -> Option<std::sync::MutexGuard<'_, Vec<super::InputEvent>>> {
        self.0.input_queue.lock().ok()
    }

    /// Serialize with stop and verify that this lease covers this exact
    /// backend and all its workers. External FFI access still needs fencing.
    #[cfg(feature = "linux")]
    pub(crate) fn with_parked<R>(
        &self,
        identity: &Arc<AtomicBool>,
        count: u32,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let state = self.0.pause.state.lock().unwrap();
        let (bound, workers) = state.backend.as_ref()?;
        if !Arc::ptr_eq(bound, identity)
            || state.lease != Lease::Granted
            || count == 0
            || count != *workers
            || state.parked != count
            || self.0.stop.load(Ordering::Acquire)
            || self.0.exited.load(Ordering::Acquire)
        {
            return None;
        }
        Some(f())
    }
}

impl Barrier {
    #[cfg(feature = "linux")]
    pub(super) fn bind(&self, identity: Arc<AtomicBool>, count: u32) {
        let mut state = self.state.lock().unwrap();
        state.backend = Some((identity, count));
        self.publish(&state);
    }

    fn publish(&self, state: &State) {
        self.requested.store(state.held(), Ordering::Release);
        self.changed.notify_all();
    }

    pub(super) fn set_manual(&self, paused: bool) {
        let mut state = self.state.lock().unwrap();
        state.manual = paused;
        self.publish(&state);
    }

    pub(super) fn all_parked(&self, count: u32) -> bool {
        self.state.lock().unwrap().parked == count
    }

    pub(super) fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
}

/// Also runs on worker unwind, including an event handler panic.
pub(super) struct WorkerExit<'a>(pub(super) &'a RuntimeControl);

impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        // Stop retrying kicks even if the owner delays calling wait().
        if self.0.workers_left.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.cancel_done.store(true, Ordering::Release);
        }
        self.0.stop_all();
    }
}

impl RuntimeControl {
    pub(super) fn wake_cancel(&self) {
        if let Some(thread) = self.cancel_worker.get() {
            thread.unpark();
        }
    }

    pub(super) fn request_manual_pause(&self) {
        self.pause.set_manual(true);
        self.wake_cancel();
    }

    pub(super) fn mark_exited(&self) {
        self.stop_all();
        self.exited.store(true, Ordering::Release);
    }

    pub(crate) fn stop_all(&self) {
        let _state = self.pause.state.lock().unwrap();
        self.stop.store(true, Ordering::Release);
        #[cfg(feature = "linux")]
        if let Some((handle, generation)) = self.registry_key {
            crate::ffi::stop_runtime(handle, generation, self);
        }
        self.wake_cancel();
        self.pause.changed.notify_all();
    }

    // Exactly one call site per worker. Count only workers inside this
    // critical section's wait loop, never acknowledgements from a past pause.
    pub(super) fn park_if_requested(&self) -> bool {
        if !self.pause.requested() {
            return false;
        }
        let mut state = self.pause.state.lock().unwrap();
        state.parked += 1;
        self.pause.changed.notify_all();
        while state.held() && !self.stop.load(Ordering::Acquire) {
            state = self.pause.changed.wait(state).unwrap();
        }
        state.parked -= 1;
        self.pause.changed.notify_all();
        true
    }
}

impl VmControlHandle {
    /// Abort a pending rendezvous. A granted lease belongs to its guard
    /// and cannot be revoked by another control handle.
    pub fn abort_pending_pause(&self) -> bool {
        let barrier = &self.control.pause;
        let mut state = barrier.state.lock().unwrap();
        if state.lease != Lease::Waiting {
            return false;
        }
        state.lease = Lease::Aborted;
        barrier.publish(&state);
        true
    }

    /// Wait for BSP and all APs to leave KVM_RUN and finish dispatch.
    /// On timeout only the temporary pause request is withdrawn.
    pub fn pause_vcpus(&self, timeout: Duration) -> Result<VcpuPause, PauseError> {
        if self.num_cpus == 0 {
            return Err(PauseError::InvalidCpuCount);
        }
        let control = &self.control;
        let barrier = &control.pause;
        let mut state = barrier.state.lock().unwrap();
        if control.stop.load(Ordering::Acquire) || control.exited.load(Ordering::Acquire) {
            return Err(PauseError::Stopped);
        }
        if state.lease != Lease::Idle {
            return Err(PauseError::Busy);
        }
        state.lease = Lease::Waiting;
        barrier.publish(&state);
        control.wake_cancel();
        let stopped =
            || control.stop.load(Ordering::Acquire) || control.exited.load(Ordering::Acquire);
        let (mut state, _) = barrier
            .changed
            .wait_timeout_while(state, timeout, |s| {
                !stopped() && s.lease == Lease::Waiting && s.parked != self.num_cpus
            })
            .unwrap();
        let error = if stopped() {
            PauseError::Stopped
        } else if state.lease == Lease::Aborted {
            PauseError::Aborted
        } else if state.parked != self.num_cpus {
            PauseError::Timeout
        } else {
            state.lease = Lease::Granted;
            return Ok(VcpuPause(control.clone()));
        };
        state.lease = Lease::Idle;
        barrier.publish(&state);
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn handle(n: u32) -> VmControlHandle {
        VmControlHandle::new(Arc::new(RuntimeControl::new(n)), 0, n)
    }

    fn worker(h: &VmControlHandle) -> thread::JoinHandle<()> {
        let c = h.control.clone();
        thread::spawn(move || {
            while !c.stop.load(Ordering::Acquire) {
                c.park_if_requested();
                thread::yield_now();
            }
        })
    }

    #[test]
    fn all_workers_required_and_resume_cannot_break_lease() {
        let h = handle(2);
        let bsp = worker(&h);
        assert!(matches!(
            h.pause_vcpus(Duration::from_millis(10)),
            Err(PauseError::Timeout)
        ));
        assert!(!h.control.pause.requested());
        let ap = worker(&h);
        for _ in 0..20 {
            let pause = h.pause_vcpus(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                h.pause_vcpus(Duration::ZERO),
                Err(PauseError::Busy)
            ));
            h.request_resume();
            assert_eq!(h.control.pause.state.lock().unwrap().parked, 2);
            drop(pause);
        }
        h.request_pause();
        drop(h.pause_vcpus(Duration::from_secs(2)).unwrap());
        assert!(h.control.pause.requested());
        h.control.stop_all();
        bsp.join().unwrap();
        ap.join().unwrap();
        assert!(matches!(
            h.pause_vcpus(Duration::ZERO),
            Err(PauseError::Stopped)
        ));
    }

    #[test]
    fn timeout_preserves_manual_pause() {
        let h = handle(1);
        h.request_pause();
        assert!(matches!(
            h.pause_vcpus(Duration::ZERO),
            Err(PauseError::Timeout)
        ));
        assert!(h.control.pause.requested());
        h.request_resume();
        assert!(!h.control.pause.requested());
        assert!(matches!(
            handle(0).pause_vcpus(Duration::ZERO),
            Err(PauseError::InvalidCpuCount)
        ));
    }

    #[cfg(feature = "linux")]
    #[test]
    fn lease_checks_backend_and_stays_parked_after_register_import() {
        let h = handle(1);
        let identity = Arc::new(AtomicBool::new(false));
        h.control.pause.bind(identity.clone(), 1);
        let bsp = worker(&h);
        let pause = h.pause_vcpus(Duration::from_secs(2)).unwrap();
        assert_eq!(
            pause.with_parked(&Arc::new(AtomicBool::new(false)), 1, || ()),
            None
        );
        assert_eq!(pause.with_parked(&identity, 2, || ()), None);
        assert_eq!(
            pause.with_parked(&identity, 1, || identity.store(true, Ordering::Release)),
            Some(())
        );
        drop(pause);
        h.request_resume();
        assert!(h.control.pause.requested());
        let next = h.pause_vcpus(Duration::from_secs(2)).unwrap();
        h.control.stop_all();
        assert_eq!(next.with_parked(&identity, 1, || ()), None);
        bsp.join().unwrap();
    }

    #[test]
    #[cfg(feature = "linux")]
    fn pause_owns_the_injection_queue_without_draining_it() {
        use crate::runtime::{InputEvent, NullEventHandler, VmRuntime, VmRuntimeConfig};
        let runtime = VmRuntime::new(
            VmRuntimeConfig {
                num_cpus: 1,
                ..Default::default()
            },
            NullEventHandler,
        );
        let h = runtime.control_handle();
        let identity = Arc::new(AtomicBool::new(false));
        h.control.pause.bind(identity.clone(), 1);
        let bsp = worker(&h);
        runtime.inject_ps2_key_press(12);
        runtime.inject_serial_input(b"after");
        let pause = h.pause_vcpus(Duration::from_secs(2)).unwrap();
        let expected = [
            InputEvent::Ps2KeyPress(12),
            InputEvent::SerialInput(b"after".to_vec()),
        ];
        pause
            .with_parked(&identity, 1, || {
                let queue = pause.inputs().unwrap();
                assert_eq!(queue.as_slice(), expected);
                assert!(matches!(
                    h.control.input_queue.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
            })
            .unwrap();
        assert_eq!(h.control.input_queue.lock().unwrap().as_slice(), expected);
        runtime.request_stop();
        bsp.join().unwrap();
    }

    fn wait_state(h: &VmControlHandle, ready: impl Fn(&State) -> bool) {
        let b = &h.control.pause;
        let (state, _) = b
            .changed
            .wait_timeout_while(b.state.lock().unwrap(), Duration::from_secs(2), |s| {
                !ready(s)
            })
            .unwrap();
        assert!(ready(&state));
    }

    fn pending(h: &VmControlHandle) -> thread::JoinHandle<Result<VcpuPause, PauseError>> {
        let control = h.clone();
        let waiter = thread::spawn(move || control.pause_vcpus(Duration::from_secs(10)));
        wait_state(h, |s| s.lease == Lease::Waiting && s.parked == 2);
        waiter
    }

    #[test]
    fn abort_partial_smp_pause_preserves_manual_pause_and_allows_retry() {
        let h = handle(3);
        let bsp = worker(&h);
        let ap = worker(&h);
        let first = pending(&h);
        assert!(h.abort_pending_pause());
        assert!(matches!(first.join().unwrap(), Err(PauseError::Aborted)));
        wait_state(&h, |s| s.parked == 0 && s.lease == Lease::Idle);
        assert!(!h.control.pause.requested());

        h.request_pause();
        let second = pending(&h);
        assert!(h.abort_pending_pause());
        assert!(matches!(second.join().unwrap(), Err(PauseError::Aborted)));
        assert!(h.control.pause.all_parked(2));
        h.request_resume();
        let ap2 = worker(&h);
        let guard = h.pause_vcpus(Duration::from_secs(2)).unwrap();
        assert!(!h.abort_pending_pause());
        assert!(h.control.pause.all_parked(3));
        h.request_stop();
        for t in [bsp, ap, ap2] {
            t.join().unwrap();
        }
        drop(guard);
    }

    #[test]
    fn stop_exit_or_worker_loss_wakes_partial_smp_pause() {
        for reason in 0..3 {
            let h = handle(3);
            let bsp = worker(&h);
            let ap = worker(&h);
            let request = pending(&h);
            match reason {
                0 => h.request_stop(),
                1 => h.set_exited(),
                _ => drop(WorkerExit(&h.control)),
            }
            wait_state(&h, |s| s.parked == 0 && s.lease == Lease::Idle);
            assert!(matches!(request.join().unwrap(), Err(PauseError::Stopped)));
            assert!(!h.abort_pending_pause());
            bsp.join().unwrap();
            ap.join().unwrap();
        }
    }
}
