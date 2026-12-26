//! Timed BSP kicks for device polling and targeted wakeups for pause/stop.
use super::RuntimeControl;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub(crate) fn spawn_cancel_thread(
    handle: u64,
    num_cpus: u32,
    interval: Duration,
    control: Arc<RuntimeControl>,
) -> thread::JoinHandle<()> {
    // Capture the lifetime token before spawning vCPUs. Never resolve a
    // potentially recycled FFI handle on behalf of an old control handle.
    #[cfg(feature = "linux")]
    let slot = crate::ffi::get_vm(handle).map(|vm| vm.backend.vm_slot);
    let worker = control.clone();
    let task = thread::Builder::new()
        .name("vm-cancel".into())
        .spawn(move || {
            cancel_loop(num_cpus, interval, &worker, |id| {
                #[cfg(feature = "linux")]
                if let Some(slot) = slot {
                    crate::backend::kvm::cancel_vcpu_kvm(slot, id);
                }
                #[cfg(not(feature = "linux"))]
                crate::ffi::corevm_cancel_vcpu(handle, id);
            });
        })
        .expect("failed to spawn cancel thread");
    control
        .cancel_worker
        .set(task.thread().clone())
        .expect("duplicate cancel thread");
    task
}

fn cancel_loop(
    num_cpus: u32,
    interval: Duration,
    control: &RuntimeControl,
    mut kick: impl FnMut(u32),
) {
    loop {
        // A kick immediately before KVM_RUN can be lost when immediate_exit
        // is reset. Retry until all workers park or the runtime joins them.
        let urgent = control.stop.load(Ordering::Acquire) || control.pause.requested();
        thread::park_timeout(if urgent {
            Duration::from_millis(1)
        } else {
            interval
        });
        let done = control.cancel_done.load(Ordering::Acquire);
        let count = if done || control.stop.load(Ordering::Acquire) {
            num_cpus
        } else if control.pause.requested() {
            if control.pause.all_parked(num_cpus) {
                continue;
            }
            num_cpus
        } else {
            1
        };
        for id in 0..count {
            kick(id);
        }
        if done {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_interrupts_long_timer_and_retries_missed_ap_kick() {
        let control = Arc::new(RuntimeControl::new(3));
        let (tx, rx) = std::sync::mpsc::channel();
        let c = control.clone();
        let task = thread::spawn(move || {
            cancel_loop(3, Duration::from_secs(60), &c, |id| {
                let _ = tx.send(id);
            })
        });
        control.cancel_worker.set(task.thread().clone()).unwrap();
        control.stop_all();
        for id in [0, 1, 2, 0, 1, 2] {
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), id);
        }
        for _ in 0..3 {
            drop(super::super::pause::WorkerExit(&control));
        }
        assert!(control.cancel_done.load(Ordering::Acquire));
        task.join().unwrap();
    }
}
