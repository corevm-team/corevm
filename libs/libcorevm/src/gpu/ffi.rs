//! Linux CVG1 transport setup. Only for the host's exclusive pre-start phase.
//! Pre-start guards must never span a worker request or a response wait.
//! No VM reference is retained by a target, a probe, or an attached socket.
use crate::{
    devices::virtio_gpu::{cvg1, VirtioGpu},
    runtime::{EventHandler, VmRuntime, VmRuntimeConfig},
    MmioHandler,
};
use std::os::{fd::RawFd, unix::net::UnixStream};

pub mod broker;
mod socket;
pub use socket::peer as check_worker_peer;

/// Stable C return codes. Zero confirms only the local transport attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum Error {
    InvalidHandle = -1,
    StaleGeneration = -2,
    MissingDevice = -3,
    IncompleteSetup = -4,
    Busy = -5,
    CompletionUnknown = -6,
    InvalidFd = -7,
    WrongSocket = -8,
    WrongPeer = -9,
    Disconnected = -10,
    Timeout = -11,
    Protocol = -12,
    Io = -13,
    Unconfirmed = -14,
    BlockingFd = -15,
}

impl From<crate::ffi::PrestartError> for Error {
    fn from(value: crate::ffi::PrestartError) -> Self {
        match value {
            crate::ffi::PrestartError::InvalidHandle => Self::InvalidHandle,
            crate::ffi::PrestartError::StaleGeneration => Self::StaleGeneration,
            crate::ffi::PrestartError::Busy => Self::Busy,
        }
    }
}

/// Snapshot of the VM's backend lifetime, not a guard or a VM pointer.
#[derive(Debug, Copy, Clone)]
pub struct Target {
    handle: u64,
    generation: u64,
}

impl Target {
    /// Capture immediately after creating the VM, before publishing its handle.
    ///
    /// # Safety
    /// Own this unpublished VM exclusively. Exclude execution and destruction
    /// of this VM. The Linux registry serializes table access internally,
    /// so other slots can run while the owner prepares this slot.
    pub unsafe fn capture(handle: u64) -> Result<Self, Error> {
        let generation = crate::ffi::prestart_generation(handle)?;
        if generation == 0 {
            return Err(Error::StaleGeneration);
        }
        Ok(Self { handle, generation })
    }

    /// Pass this same creation-time token to VmRuntime::start_for_generation.
    /// No registry lookup is performed.
    pub fn generation(self) -> u64 {
        self.generation
    }

    /// Probe an exclusively owned, host-authorized socket outside the VM lock.
    /// The broker must bind VM identity and policy to this particular listener.
    pub fn verify(self, stream: UnixStream, worker_pid: i32) -> Result<VerifiedWorker, Error> {
        socket::probe(&stream, worker_pid, std::time::Duration::from_secs(5))?;
        Ok(VerifiedWorker {
            target: self,
            stream,
        })
    }

    /// Release a confirmed transport after abandoning initialization.
    /// No pending request may have been submitted by the guest.
    ///
    /// # Safety
    /// Serialize setup and ensure this is still the caller's own binding.
    pub unsafe fn abort_prestart(self) -> Result<(), Error> {
        unsafe {
            self.with_device(|gpu| match gpu.cvg1_checkpoint_blocker() {
                None => Ok(()),
                Some(cvg1::CheckpointBlocker::Session) => {
                    if gpu.abort_cvg1() {
                        Ok(())
                    } else {
                        Err(Error::Unconfirmed)
                    }
                }
                Some(cvg1::CheckpointBlocker::CompletionUnknown) => Err(Error::CompletionUnknown),
                Some(_) => Err(Error::Busy),
            })
        }
    }

    // Only call under the exclusive setup contract. The closure cannot return
    // a borrow into the mutable global VM list.
    unsafe fn with_device<T>(
        self,
        f: impl FnOnce(&mut VirtioGpu) -> Result<T, Error>,
    ) -> Result<T, Error> {
        unsafe {
            crate::ffi::with_prestart_vm(self.handle, self.generation, |vm| {
                let gpu = setup_device(vm)?;
                f(gpu)
            })?
        }
    }
}

// The caller holds the VM exclusively and has excluded device teardown.
unsafe fn setup_device(vm: &mut crate::vm::Vm) -> Result<&mut VirtioGpu, Error> {
    if vm.virtio_gpu_ptr.is_null() {
        return Err(Error::MissingDevice);
    }
    // Both pointers belong to this VM; setup and teardown are excluded.
    let router = unsafe { vm.pci_mmio_router_ptr.as_ref() }.ok_or(Error::IncompleteSetup)?;
    let bus = unsafe { vm.pci_bus_ptr.as_mut() }.ok_or(Error::IncompleteSetup)?;
    if router.virtio_gpu != vm.virtio_gpu_ptr
        || bus.mmcfg_read(0, vm.chipset.slots.virtio_gpu, 0, 0, 4) != 0x1050_1af4
    {
        return Err(Error::IncompleteSetup);
    }
    let gpu = vm.virtio_gpu().ok_or(Error::MissingDevice)?;
    if gpu.guest_mem_ptr.is_null() || gpu.guest_mem_len == 0 {
        return Err(Error::IncompleteSetup);
    }
    Ok(gpu)
}

/// A single-use, verified stream bound to the target captured before probing.
pub struct VerifiedWorker {
    target: Target,
    stream: UnixStream,
}

// Interrupt exactly this socket even when retirement prevents re-entering
// the VM. Never look up a registry handle from a destructor.
struct Pending(Option<UnixStream>);
impl Pending {
    fn confirm(mut self) {
        self.0.take();
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(stream) = &self.0 {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl VerifiedWorker {
    /// Commit the verified stream and start under the same creation token.
    /// The caller still owns destruction of a rejected VM.
    ///
    /// # Safety
    /// Same as attach. Retain exclusive setup ownership through runtime handoff.
    pub unsafe fn attach_and_start(
        self,
        config: VmRuntimeConfig,
        handler: impl EventHandler,
    ) -> Result<VmRuntime, Error> {
        unsafe {
            self.start_with(config, |cfg, generation| {
                let mut runtime = VmRuntime::new(cfg, handler);
                runtime.start_for_generation(generation)?;
                Ok(runtime)
            })
        }
    }

    unsafe fn start_with<T>(
        self,
        mut config: VmRuntimeConfig,
        start: impl FnOnce(VmRuntimeConfig, u64) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let target = self.target;
        if config.handle != target.handle {
            return Err(Error::StaleGeneration);
        }
        let pending = unsafe { self.commit() }?;
        config.virtio_gpu = true;
        match start(config, target.generation) {
            Ok(runtime) => {
                pending.confirm();
                Ok(runtime)
            }
            Err(error) => {
                drop(pending);
                // Only an initializing VM of this generation can be restored.
                // Retirement owns teardown if the registry rejects access.
                unsafe { target.abort_prestart() }?;
                Err(error)
            }
        }
    }

    /// Attach and enable the actual runtime's BSP poll only after confirmation.
    ///
    /// # Safety
    /// Hold exclusive ownership of this unpublished VM until return. The
    /// Linux prestart lease pins its generation while device pointers are
    /// in use and excludes setup, execution and destruction for this slot.
    /// The target must still be in setup, with no vCPU or runtime threads active.
    pub unsafe fn attach(self, config: &mut VmRuntimeConfig) -> Result<(), Error> {
        if config.handle != self.target.handle {
            return Err(Error::StaleGeneration);
        }
        unsafe { self.commit() }?.confirm();
        config.virtio_gpu = true;
        Ok(())
    }

    // The device access must be over before observing the phase again.
    // If retirement raced us, never publish polling or a successful result.
    unsafe fn commit(self) -> Result<Pending, Error> {
        let target = self.target;
        let check = self.stream.try_clone().map_err(|_| Error::Io)?;
        let pending = Pending(Some(check));
        unsafe {
            target.with_device(|gpu| {
                install(gpu, self.stream)?;
                // Zero-time poll only. Roll back this exact session while
                // the device is still held exclusively.
                socket::idle(pending.0.as_ref().unwrap()).inspect_err(|_| {
                    gpu.abort_cvg1();
                })
            })
        }?;
        let current = unsafe { Target::capture(target.handle) }?;
        if current.generation != target.generation {
            return Err(Error::StaleGeneration);
        }
        Ok(pending)
    }
}

fn ready(gpu: &mut VirtioGpu) -> Result<(), Error> {
    match gpu.cvg1_checkpoint_blocker() {
        Some(cvg1::CheckpointBlocker::CompletionUnknown) => return Err(Error::CompletionUnknown),
        Some(_) => return Err(Error::Busy),
        None => {}
    }
    if gpu.read(0x14, 1).map_err(|_| Error::IncompleteSetup)? != 0 {
        return Err(Error::Busy);
    }
    Ok(())
}

fn install(gpu: &mut VirtioGpu, stream: UnixStream) -> Result<(), Error> {
    ready(gpu)?;
    socket::idle(&stream)?;
    gpu.attach_cvg1_stream(stream).map_err(|e| match e {
        cvg1::Error::Busy => Error::Busy,
        cvg1::Error::Unavailable => Error::Unconfirmed,
    })?;
    // Check the device's actual feature advertisement, restoring the selected page.
    let advertised = (|| {
        let page = gpu.read(0, 4)?;
        gpu.write(0, 4, 0)?;
        let features = gpu.read(4, 4);
        gpu.write(0, 4, page)?;
        features
    })();
    if !matches!(advertised, Ok(bits) if bits & cvg1::FEATURE != 0)
        || gpu.cvg1_checkpoint_blocker() != Some(cvg1::CheckpointBlocker::Session)
    {
        gpu.abort_cvg1();
        return Err(Error::Unconfirmed);
    }
    Ok(())
}

/// # Safety
/// Serialize all registry accesses and exclude VM execution and destruction.
/// Zero means invalid.
#[no_mangle]
pub unsafe extern "C" fn corevm_gpu_vm_generation(handle: u64) -> u64 {
    unsafe { Target::capture(handle) }.map_or(0, |t| t.generation)
}

/// # Safety
/// The caller must exclusively own the pre-start VM and serialize ALL registry
/// access throughout this call, including the bounded probe. Use a dedicated,
/// host-authenticated nonblocking Unix stream and close the caller's fd after
/// return on every path. C callers must arrange BSP polling separately.
#[no_mangle]
pub unsafe extern "C" fn corevm_gpu_cvg1_attach(
    handle: u64,
    generation: u64,
    fd: RawFd,
    worker_pid: i32,
) -> i32 {
    let target = Target { handle, generation };
    let result = (|| {
        unsafe { target.with_device(ready) }?;
        let verified = target.verify(socket::duplicate(fd)?, worker_pid)?;
        unsafe { verified.commit() }.map(Pending::confirm)
    })();
    result.map_or_else(|e: Error| e as i32, |()| 0)
}

/// # Safety
/// Same exclusive initialization contract as [Target::abort_prestart].
#[no_mangle]
pub unsafe extern "C" fn corevm_gpu_cvg1_abort_prestart(handle: u64, generation: u64) -> i32 {
    unsafe { Target { handle, generation }.abort_prestart() }.map_or_else(|e| e as i32, |()| 0)
}

#[cfg(test)]
mod tests;
