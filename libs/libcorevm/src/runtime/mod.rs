//! VM runtime — unified execution engine for all frontends.
//!
//! This module provides [`VmRuntime`], a self-contained VM execution engine
//! that manages vCPU threads, timer advancement, device polling, and I/O
//! dispatch. Applications configure it via [`VmRuntimeConfig`], receive
//! events via [`EventHandler`], and inject input via [`InputEvent`].
//!
//! # Architecture
//!
//! ```text
//! ┌────────────────────────────────────────────────────┐
//! │                    Application                      │
//! │  (vmctl CLI / vmmanager GUI / custom frontend)      │
//! │                                                     │
//! │  ┌──────────────┐   ┌─────────────────────────────┐│
//! │  │ VmRuntimeConfig  │   │ impl EventHandler         ││
//! │  │ (what to poll,│   │ (serial→stdout, fb→window)  ││
//! │  │  num_cpus,    │   │                             ││
//! │  │  usb, audio)  │   └─────────────────────────────┘│
//! │  └──────┬────────┘                                  │
//! │         │                                           │
//! │  ┌──────▼───────────────────────────────────────┐   │
//! │  │            VmRuntime                          │   │
//! │  │  .start()  .inject_input()  .request_stop()  │   │
//! │  └──────────────────────────────────────────────┘   │
//! └─────────────────────┬───────────────────────────────┘
//!                       │
//! ┌─────────────────────▼───────────────────────────────┐
//! │                   libcorevm                          │
//! │                                                     │
//! │  ┌─────────┐  ┌─────────┐  ┌──────────────────────┐│
//! │  │  BSP    │  │  AP     │  │  Cancel thread       ││
//! │  │  thread │  │  threads│  │  (periodic kick)     ││
//! │  │  (vCPU0)│  │  (1..N) │  │                      ││
//! │  └────┬────┘  └────┬────┘  └──────────────────────┘│
//! │       │            │                                │
//! │  ┌────▼────────────▼────────────────────────────┐   │
//! │  │  loop_core::dispatch_exit()                   │   │
//! │  │  (IO / MMIO / StringIO / HLT / Shutdown)      │   │
//! │  └───────────────────────────────────────────────┘   │
//! └─────────────────────────────────────────────────────┘
//! ```
//!
//! # Usage
//!
//! ```ignore
//! use libcorevm::runtime::*;
//!
//! // 1. Create VM via FFI (corevm_create, setup devices, etc.)
//! let handle = corevm_create(512);
//! // ... setup devices, load BIOS ...
//!
//! // 2. Configure runtime
//! let config = VmRuntimeConfig {
//!     handle,
//!     num_cpus: 4,
//!     usb_tablet: true,
//!     audio_enabled: true,
//!     ..Default::default()
//! };
//!
//! // 3. Create runtime with event handler
//! let mut runtime = VmRuntime::new(config, MyHandler::new());
//!
//! // 4. Start execution (spawns vCPU + cancel threads)
//! runtime.start();
//!
//! // 5. Inject input from UI thread
//! runtime.inject_ps2_key_press(0x1C); // Enter
//!
//! // 6. Wait for completion
//! runtime.wait();
//! ```

pub mod config;
pub mod event;
mod control_handle;
#[cfg(all(test, feature = "linux"))]
mod cvg1_boot;
mod pause;
#[cfg(feature = "linux")]
pub(crate) mod input_state;
pub use pause::{PauseError, VcpuPause};
pub(crate) mod loop_core;
pub(crate) mod smp;
pub(crate) mod cancel;

pub use config::{VmRuntimeConfig, InputEvent};
pub use event::{EventHandler, VmEvent, NullEventHandler};
pub use self::control_handle::VmControlHandle;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;

use alloc::string::String;
use alloc::vec::Vec;

// ── Internal shared state ───────────────────────────────────────────────────

/// Thread-safe control flags shared between all runtime threads.
pub(crate) struct RuntimeControl {
    #[cfg(feature = "linux")]
    registry_lease: Mutex<Option<crate::ffi::RuntimeLease>>,
    #[cfg(feature = "linux")]
    registry_key: Option<(u64,u64)>,
    input_queue: Arc<Mutex<Vec<InputEvent>>>,
    cancel_worker: std::sync::OnceLock<thread::Thread>,
    cancel_done: AtomicBool,
    workers_left: std::sync::atomic::AtomicU32,
    /// Signal all threads to stop.
    pub stop: AtomicBool,
    /// Rendezvous for BSP and APs.
    pause: pause::Barrier,
    /// Set when the VM has exited (shutdown, error, or reboot).
    pub exited: AtomicBool,
    /// Human-readable exit reason.
    pub exit_reason: Mutex<String>,
    /// Set when the guest requested a reboot.
    pub reboot_requested: AtomicBool,
}

impl RuntimeControl {
    pub(crate) fn new(num_cpus: u32) -> Self {
        Self {
            input_queue: Arc::new(Mutex::new(Vec::new())),
            #[cfg(feature = "linux")]
            registry_lease: Mutex::new(None),
            #[cfg(feature = "linux")]
            registry_key: None,
            cancel_worker: std::sync::OnceLock::new(),
            cancel_done: AtomicBool::new(false),
            workers_left: std::sync::atomic::AtomicU32::new(num_cpus.max(1)),
            stop: AtomicBool::new(false),
            pause: pause::Barrier::default(),
            exited: AtomicBool::new(false),
            exit_reason: Mutex::new(String::new()),
            reboot_requested: AtomicBool::new(false),
        }
    }
}

// ── VmRuntime ───────────────────────────────────────────────────────────────

/// Unified VM execution engine.
///
/// Owns the execution threads and provides a thread-safe API for input
/// injection and lifecycle control. See [module-level documentation](self)
/// for architecture overview and usage examples.
pub struct VmRuntime {
    #[cfg(feature = "linux")]
    generation: Result<u64, crate::ffi::PrestartError>,
    config: VmRuntimeConfig,
    control: Arc<RuntimeControl>,
    handler: Option<Box<dyn EventHandler>>,
    bsp_thread: Option<thread::JoinHandle<()>>,
    ap_threads: Vec<thread::JoinHandle<()>>,
    cancel_thread: Option<thread::JoinHandle<()>>,
}

impl VmRuntime {
    /// Create a new VM runtime with the given configuration and event handler.
    ///
    /// Does NOT start execution — call [`start`](Self::start) to spawn threads.
    pub fn new(config: VmRuntimeConfig, handler: impl EventHandler) -> Self {
        let control = RuntimeControl::new(config.num_cpus);
        #[cfg(feature = "linux")]
        let generation = crate::ffi::prestart_generation(config.handle);
        #[cfg(feature = "linux")]
        let control = RuntimeControl {
            registry_key: generation.ok().map(|g| (config.handle, g)),
            ..control
        };
        Self {
            #[cfg(feature = "linux")]
            generation,
            control: Arc::new(control),
            config,
            handler: Some(Box::new(handler)),
            bsp_thread: None,
            ap_threads: Vec::new(),
            cancel_thread: None,
        }
    }

    /// Replace the event handler (must be called before [`start`](Self::start)).
    pub fn set_handler(&mut self, handler: impl EventHandler) {
        self.handler = Some(Box::new(handler));
    }

    /// Start VM execution.
    ///
    /// Spawns the BSP thread (vCPU 0), AP threads (vCPU 1..N-1), and the
    /// cancel timer thread. The BSP thread runs the canonical VM loop from
    /// [`loop_core::bsp_loop`].
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub fn start(&mut self) {
        assert!(self.bsp_thread.is_none(), "VmRuntime::start() called twice");

        #[cfg(feature = "linux")]
        if let Err(error) = self.try_start() {
            *self.control.exit_reason.lock().unwrap() = format!("VM start rejected: {error:?}");
            self.control.exited.store(true, Ordering::Release);
        }
        #[cfg(not(feature = "linux"))]
        self.spawn_workers();
    }

    /// Start using the generation captured when this runtime was created.
    /// Callers that publish a running VM must first observe successful startup.
    #[cfg(feature = "linux")]
    pub fn try_start(&mut self) -> Result<(), crate::ffi::PrestartError> {
        self.start_for_generation(self.generation?)
    }

    /// Use the original token from creation, not one looked up after a
    /// blocking worker probe. A stale, busy or stopped VM spawns no threads.
    #[cfg(feature = "linux")]
    pub fn start_for_generation(&mut self, generation: u64) -> Result<(), crate::ffi::PrestartError> {
        if self.generation? != generation {
            return Err(crate::ffi::PrestartError::StaleGeneration);
        }
        let pin = crate::ffi::begin_runtime(self.config.handle, generation, &self.control)?;
        *self.control.registry_lease.lock().unwrap() = Some(pin);
        self.spawn_workers();
        Ok(())
    }

    fn spawn_workers(&mut self) {
        let handle = self.config.handle;
        let num_cpus = self.config.num_cpus;

        // Install SIGUSR1 handler for cancel support (Linux/KVM only).
        #[cfg(target_os = "linux")]
        crate::backend::kvm::install_sigusr1_handler();

        // Synchronize TSC across all vCPUs before any thread starts running.
        // This sets IA32_TSC=0 and IA32_TSC_ADJUST=0 on all vCPUs in a tight
        // loop to minimize inter-core skew. Must happen after all vCPUs are
        // created but before any KVM_RUN.
        if num_cpus > 1 {
            crate::ffi::corevm_sync_tsc(handle);
        }

        #[cfg(feature = "linux")]
        if let Some(vm) = crate::ffi::get_vm(handle) {
            self.control.pause.bind(vm.backend.register_import.clone(), num_cpus);
        }

        // Spawn cancel timer thread.
        self.cancel_thread = Some(cancel::spawn_cancel_thread(
            handle,
            num_cpus,
            self.config.cancel_interval,
            self.control.clone(),
        ));

        // Spawn AP threads (vCPU 1..N-1).
        if num_cpus > 1 {
            self.ap_threads = smp::spawn_ap_threads(
                handle,
                num_cpus,
                self.control.clone(),
            );
        }

        // Spawn BSP thread (vCPU 0).
        let config = self.config.clone();
        let control = self.control.clone();
        let input_queue = self.control.input_queue.clone();
        let mut handler = self.handler.take().expect("handler already consumed");

        self.bsp_thread = Some(
            thread::Builder::new()
                .name("vcpu-0".into())
                .spawn(move || {
                    let _exit = pause::WorkerExit(&control);
                    loop_core::bsp_loop(&config, &control, handler.as_mut(), &input_queue);
                })
                .expect("failed to spawn BSP thread"),
        );
    }

    /// Get a control handle for this runtime.
    ///
    /// The handle can be cloned and sent to other threads to stop/pause/resume
    /// the VM and query its exit state.  Must be called **before** moving the
    /// runtime into a worker thread.
    pub fn control_handle(&self) -> VmControlHandle {
        VmControlHandle::new(
            self.control.clone(),
            self.config.handle,
            self.config.num_cpus,
        )
    }

    // ── Lifecycle control ───────────────────────────────────────────────

    /// Signal all threads to stop and exit the VM loop.
    pub fn request_stop(&self) {
        self.control.stop_all();
    }

    /// Request an asynchronous pause of all vCPUs.
    pub fn request_pause(&self) {
        self.control.request_manual_pause();
    }

    /// Resume VM execution after a pause.
    pub fn request_resume(&self) {
        self.control.pause.set_manual(false);
    }

    /// Block until all threads have exited, consuming the runtime.
    ///
    /// Call [`request_stop`](Self::request_stop) first, or wait for the VM
    /// to exit naturally (shutdown, error, reboot).
    pub fn wait(mut self) {
        self.join_workers();
    }

    fn join_workers(&mut self) {
        // An unsuccessful generation check never owned this VM. Do not
        // stop a replacement on wait/drop of the rejected runtime.
        if self.bsp_thread.is_none() && self.ap_threads.is_empty() && self.cancel_thread.is_none() {
            return;
        }
        if let Some(t) = self.bsp_thread.take() {
            let _ = t.join();
        }
        // A natural BSP exit must also release parked or halted APs.
        self.request_stop();
        for t in self.ap_threads.drain(..) {
            let _ = t.join();
        }
        self.finish_cancel();
        #[cfg(feature = "linux")]
        self.control.registry_lease.lock().unwrap().take();
    }

    fn finish_cancel(&mut self) {
        if let Some(t) = self.cancel_thread.take() {
            self.control.cancel_done.store(true, Ordering::Release);
            t.thread().unpark();
            let _ = t.join();
        }
    }

    /// Returns `true` if the VM is still running (threads spawned, not exited).
    pub fn is_running(&self) -> bool {
        self.bsp_thread.is_some() && !self.control.exited.load(Ordering::Relaxed)
    }

    /// Returns `true` if the VM has exited (shutdown, error, or reboot).
    pub fn is_exited(&self) -> bool {
        self.control.exited.load(Ordering::Relaxed)
    }

    /// Returns the human-readable exit reason, or an empty string if still running.
    pub fn exit_reason(&self) -> String {
        self.control.exit_reason.lock().unwrap().clone()
    }

    /// Returns `true` if the guest requested a system reboot.
    pub fn reboot_requested(&self) -> bool {
        self.control.reboot_requested.load(Ordering::Relaxed)
    }

    // ── Input injection (thread-safe) ───────────────────────────────────

    /// Queue an input event for processing by the BSP thread.
    ///
    /// Can be called from any thread. Events are drained each BSP iteration.
    pub fn inject_input(&self, event: InputEvent) {
        self.control.input_queue.lock().unwrap().push(event);
    }

    /// Convenience: inject a PS/2 key press scancode.
    pub fn inject_ps2_key_press(&self, scancode: u8) {
        self.inject_input(InputEvent::Ps2KeyPress(scancode));
    }

    /// Convenience: inject a PS/2 key release scancode.
    pub fn inject_ps2_key_release(&self, scancode: u8) {
        self.inject_input(InputEvent::Ps2KeyRelease(scancode));
    }

    /// Convenience: inject a PS/2 mouse relative movement.
    pub fn inject_mouse_move(&self, dx: i16, dy: i16, buttons: u8) {
        self.inject_input(InputEvent::Ps2MouseMove { dx, dy, buttons });
    }

    /// Convenience: inject serial port (COM1) input bytes.
    pub fn inject_serial_input(&self, data: &[u8]) {
        self.inject_input(InputEvent::SerialInput(data.to_vec()));
    }

    /// Convenience: inject a USB tablet absolute position.
    pub fn inject_usb_tablet_move(&self, x: u16, y: u16, buttons: u8) {
        self.inject_input(InputEvent::UsbTabletMove { x, y, buttons });
    }

    /// Convenience: inject a VirtIO tablet absolute position.
    pub fn inject_virtio_tablet_move(&self, x: u32, y: u32, buttons: u8) {
        self.inject_input(InputEvent::VirtioTabletMove { x, y, buttons });
    }

    /// Get the VM handle (for direct FFI calls not covered by the runtime API).
    pub fn handle(&self) -> u64 {
        self.config.handle
    }
}

impl Drop for VmRuntime {
    fn drop(&mut self) {
        // Keep the cancel worker and registry pin until the vCPUs have left.
        if self.bsp_thread.is_some() || !self.ap_threads.is_empty() || self.cancel_thread.is_some() {
            self.request_stop();
            self.join_workers();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_runtime_joins_parked_worker_before_cancel_shutdown() {
        let mut rt = VmRuntime::new(VmRuntimeConfig::default(), NullEventHandler);
        rt.request_pause();
        let control = rt.control.clone();
        let worker = control.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        rt.bsp_thread = Some(thread::spawn(move || {
            let _exit = pause::WorkerExit(&worker);
            tx.send(()).unwrap();
            worker.park_if_requested();
        }));
        rx.recv().unwrap();
        drop(rt);
        assert!(control.stop.load(Ordering::Acquire));
        assert_eq!(control.workers_left.load(Ordering::Acquire), 0);
        assert!(control.cancel_done.load(Ordering::Acquire));
    }

    #[cfg(feature = "linux")]
    #[test]
    fn rejected_generation_is_not_an_owner_on_drop() {
        let mut rt = VmRuntime::new(VmRuntimeConfig::default(), NullEventHandler);
        rt.generation = Ok(9);
        let control = rt.control.clone();
        assert_eq!(rt.start_for_generation(8), Err(crate::ffi::PrestartError::StaleGeneration));
        rt.wait();
        assert!(!control.stop.load(Ordering::Acquire));
        assert!(control.registry_lease.lock().unwrap().is_none());
    }
}
