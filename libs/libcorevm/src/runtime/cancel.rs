//! Cancel thread for periodic vCPU preemption.
//!
//! KVM_RUN blocks until a VM exit occurs. To ensure timely timer advancement
//! and device polling, a background thread periodically calls
//! `corevm_cancel_vcpu` which sets `immediate_exit = 1` on the kvm_run
//! shared page and sends SIGUSR1 to the vCPU thread. This causes KVM_RUN
//! to return with exit reason `Cancelled` (13).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

#[cfg(not(feature = "linux"))]
use crate::ffi::corevm_cancel_vcpu;
use super::RuntimeControl;

/// Spawn the cancel thread that periodically kicks the BSP out of KVM_RUN.
///
/// Only the BSP (vCPU 0) needs periodic cancel kicks — it uses them to
/// advance timers (PIT, RTC), poll device IRQs, and drain I/O buffers.
///
/// Outside pauses APs are not cancelled: they run in KVM_RUN and block on HLT until
/// an IPI arrives. Cancelling APs forces unnecessary userspace round-trips
/// that contend on the I/O dispatch lock, causing severe disk I/O
/// performance degradation with SMP.
///
/// The thread runs until `control.stop` is set to `true`.
pub(crate) fn spawn_cancel_thread(
    handle: u64,
    num_cpus: u32,
    interval: Duration,
    control: Arc<RuntimeControl>,
) -> thread::JoinHandle<()> {
    // Resolve once before workers start. Repeated kicks must not borrow
    // the VM registry while a controller inspects parked guest memory.
    #[cfg(feature = "linux")]
    let slot = crate::ffi::get_vm(handle).map(|vm| vm.backend.vm_slot);
    thread::Builder::new()
        .name("vm-cancel".into())
        .spawn(move || {
            loop {
                thread::park_timeout(interval);
                // Repeat during pause to cover a kick racing KVM_RUN entry.
                // An AP may initiate stop while the BSP is in KVM_RUN.
                let stopping = control.stop.load(Ordering::Acquire);
                let count = if stopping {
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
                    #[cfg(feature = "linux")]
                    if let Some(slot) = slot {
                        crate::backend::kvm::cancel_vcpu_kvm(slot, id);
                    }
                    #[cfg(not(feature = "linux"))]
                    corevm_cancel_vcpu(handle, id);
                }
                if stopping {
                    break;
                }
            }
        })
        .expect("failed to spawn cancel thread")
}
