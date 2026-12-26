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
    leased: bool,
    parked: u32,
}

impl State {
    fn held(&self) -> bool {
        self.manual
            || self.leased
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
        state.leased = false;
        barrier.publish(&state);
    }
}

impl VcpuPause {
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
            || !state.leased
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

impl RuntimeControl {
    pub(super) fn stop_all(&self) {
        let _state = self.pause.state.lock().unwrap();
        self.stop.store(true, Ordering::Release);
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
        true
    }
}

impl VmControlHandle {
    /// Wait for BSP and all APs to leave KVM_RUN and finish dispatch.
    /// On timeout only the temporary pause request is withdrawn.
    pub fn pause_vcpus(&self, timeout: Duration) -> Result<VcpuPause, PauseError> {
        if self.num_cpus == 0 {
            return Err(PauseError::InvalidCpuCount);
        }
        let control = &self.control;
        let barrier = &control.pause;
        let mut state = barrier.state.lock().unwrap();
        if state.leased {
            return Err(PauseError::Busy);
        }
        state.leased = true;
        barrier.publish(&state);
        let stopped =
            || control.stop.load(Ordering::Acquire) || control.exited.load(Ordering::Acquire);
        let (mut state, _) = barrier
            .changed
            .wait_timeout_while(state, timeout, |s| !stopped() && s.parked != self.num_cpus)
            .unwrap();
        let error = if stopped() {
            PauseError::Stopped
        } else if state.parked != self.num_cpus {
            PauseError::Timeout
        } else {
            return Ok(VcpuPause(control.clone()));
        };
        state.leased = false;
        barrier.publish(&state);
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn handle(n: u32) -> VmControlHandle {
        VmControlHandle::new(Arc::new(RuntimeControl::new()), 0, n)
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
}
