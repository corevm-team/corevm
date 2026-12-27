//! Native RAM staging for an exclusively owned, quiescent Linux VM.
//!
//! RAM and optional coordinated register/COM1 staging. The caller must fence external FFI access and DMA,
//! authenticate frames and bind each unique stream ID to a VM/configuration.
//! A runtime pause alone cannot establish those guarantees. Never run a
//! destination based on a successful RAM import.
use crate::{backend::kvm::dirty::RamSlot, vm::Vm, GuestMemory};

#[cfg(test)]
mod coresan_guest;

const MAGIC: &[u8; 8] = b"CVRAM\0\0\0";
pub const RAM_VERSION: u64 = 1;
const PAGE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocker {
    IncompleteVcpuState,
    IncompleteIrqchipAndClock,
    MissingDeviceState,
    PendingIoAndDma,
    MissingRuntimeState,
}

/// Shared admission gate for checkpoint AND restore. No remote declaration
/// can enable a codec that this build does not provide.
pub fn require_native_checkpoint() -> Result<(), &'static [Blocker]> {
    Err(&[
        Blocker::IncompleteVcpuState,
        Blocker::IncompleteIrqchipAndClock,
        Blocker::MissingDeviceState,
        Blocker::PendingIoAndDma,
        Blocker::MissingRuntimeState,
    ])
}

#[derive(Debug, PartialEq, Eq)]
pub enum RamError {
    Cvg1(crate::devices::virtio_gpu::cvg1::CheckpointBlocker),
    Version,
    Stream,
    Sequence,
    Layout,
    Malformed,
    MissingBaseline,
    Allocation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stream {
    pub id: [u8; 16],
    pub epoch: u64,
}

/// Last accepted backing image. Both ends start empty. Generate a frame
/// against the acknowledged mirror, retain it for retries, and apply it to
/// the source mirror only after the receiver acknowledges the same frame.
pub struct RamMirror {
    stream: Stream,
    slots: Vec<RamSlot>,
    size: usize,
    sequence: u64,
    accepted_pages: u64,
    image: Vec<u8>,
}

fn read_u64(input: &mut &[u8]) -> Result<u64, RamError> {
    let bytes = input.get(..8).ok_or(RamError::Malformed)?;
    *input = &input[8..];
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

pub(crate) fn check_cvg1(
    gpu: Option<&crate::devices::virtio_gpu::VirtioGpu>,
) -> Result<(), RamError> {
    match gpu.and_then(|gpu| gpu.cvg1_checkpoint_blocker()) {
        Some(reason) => Err(RamError::Cvg1(reason)),
        None => Ok(()),
    }
}

fn layout(vm: &Vm) -> Result<Vec<RamSlot>, RamError> {
    check_cvg1(vm.virtio_gpu_ref())?;
    vm.backend
        .ram_slots(&vm.memory)
        .map_err(|_| RamError::Layout)
}

impl RamMirror {
    pub fn new(vm: &Vm, stream: Stream) -> Result<Self, RamError> {
        Self::empty(stream, layout(vm)?, vm.memory.ram_size())
    }

    fn empty(stream: Stream, slots: Vec<RamSlot>, size: usize) -> Result<Self, RamError> {
        if stream.id == [0; 16] || stream.epoch == 0 {
            return Err(RamError::Stream);
        }
        if size == 0 || size % PAGE != 0 || slots.is_empty() {
            return Err(RamError::Layout);
        }
        Ok(Self {
            stream,
            slots,
            size,
            sequence: 0,
            accepted_pages: 0,
            image: Vec::new(),
        })
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    fn next(&self) -> Result<u64, RamError> {
        self.sequence.checked_add(1).ok_or(RamError::Sequence)
    }

    // Little-endian, fixed-width fields. Page indices refer to backing
    // offsets, never GPAs. Include even the MMCONFIG gap in the comparison:
    // userspace devices can address the contiguous buffer directly.
    fn header(&self) -> Result<Vec<u8>, RamError> {
        let mut h = MAGIC.to_vec();
        h.extend(RAM_VERSION.to_le_bytes());
        h.extend(self.stream.id);
        for field in [
            self.stream.epoch,
            self.next()?,
            self.size as u64,
            self.slots.len() as u64,
        ] {
            h.extend(field.to_le_bytes());
        }
        for slot in &self.slots {
            for field in [slot.id as u64, slot.guest_phys, slot.offset, slot.size] {
                h.extend(field.to_le_bytes());
            }
        }
        Ok(h)
    }

    /// The caller must keep the entire backing stable during the scan.
    pub fn capture_ram(&self, vm: &Vm) -> Result<Vec<u8>, RamError> {
        if layout(vm)? != self.slots {
            return Err(RamError::Layout);
        }
        self.encode(&vm.memory)
    }

    fn encode(&self, memory: &GuestMemory) -> Result<Vec<u8>, RamError> {
        let ram = memory.ram().as_slice();
        if ram.len() != self.size {
            return Err(RamError::Layout);
        }
        let mut frame = self.header()?;
        let count_pos = frame.len();
        frame.extend(0u64.to_le_bytes());
        // Avoid geometric growth to almost twice guest RAM for the
        // mandatory full baseline.
        if self.sequence == 0 {
            frame
                .try_reserve_exact((self.size / PAGE) * (PAGE + 8))
                .map_err(|_| RamError::Allocation)?;
        }
        let mut count = 0u64;
        for (index, page) in ram.chunks_exact(PAGE).enumerate() {
            let start = index * PAGE;
            if self.image.get(start..start + PAGE) == Some(page) {
                continue;
            }
            frame
                .try_reserve(PAGE + 8)
                .map_err(|_| RamError::Allocation)?;
            frame.extend((index as u64).to_le_bytes());
            frame.extend_from_slice(page);
            count += 1;
        }
        frame[count_pos..count_pos + 8].copy_from_slice(&count.to_le_bytes());
        Ok(frame)
    }

    /// Validate the complete frame against local bounds before changing
    /// any bytes. Sequence 1 must cover every page exactly once.
    pub fn apply_ram(&mut self, frame: &[u8]) -> Result<(), RamError> {
        self.apply_ram_with_previous(frame).map(|_| ())
    }

    /// Last locally applied generation, pages carried by that frame and
    /// the complete reconstructed backing for hashing (including gaps).
    /// Retain the authenticated baseline metadata at sequence 1, before
    /// applying deltas. This view cannot attest durability or guest restore.
    pub fn accepted_ram(&self) -> Option<(Generation, u64, &[u8])> {
        (self.sequence != 0).then_some((
            Generation {
                stream: self.stream,
                sequence: self.sequence,
            },
            self.accepted_pages,
            self.image.as_slice(),
        ))
    }

    /// Return the actual prior head only when the entire next frame
    /// committed. Only the baseline has no predecessor. The caller must
    /// compare its independently confirmed manifest before advancing again.
    pub fn apply_ram_with_previous(
        &mut self,
        frame: &[u8],
    ) -> Result<Option<Generation>, RamError> {
        let predecessor = self.accepted_ram().map(|(generation, _, _)| generation);
        let header = self.header()?;
        if frame.get(..16) != Some(&header[..16]) {
            return Err(RamError::Version);
        }
        if frame.get(16..40) != Some(&header[16..40]) {
            return Err(RamError::Stream);
        }
        if frame.get(40..48) != Some(&header[40..48]) {
            return Err(RamError::Sequence);
        }
        let mut body = frame
            .strip_prefix(header.as_slice())
            .ok_or(RamError::Layout)?;
        let count = read_u64(&mut body)?;
        let pages = (self.size / PAGE) as u64;
        if count > pages
            || (self.sequence == 0 && count != pages)
            || count.checked_mul((PAGE + 8) as u64) != Some(body.len() as u64)
        {
            return Err(RamError::Malformed);
        }
        let mut previous = None;
        for mut record in body.chunks_exact(PAGE + 8) {
            let page = read_u64(&mut record)?;
            if page >= pages || previous.is_some_and(|p| page <= p) {
                return Err(RamError::Malformed);
            }
            previous = Some(page);
        }
        if self.sequence == 0 {
            self.image
                .try_reserve_exact(self.size)
                .map_err(|_| RamError::Allocation)?;
            self.image.resize(self.size, 0);
        }
        for record in body.chunks_exact(PAGE + 8) {
            let start = u64::from_le_bytes(record[..8].try_into().unwrap()) as usize * PAGE;
            self.image[start..start + PAGE].copy_from_slice(&record[8..]);
        }
        self.accepted_pages = count;
        self.sequence += 1;
        Ok(predecessor)
    }

    /// Copy only into an isolated, unstarted destination. This does not
    /// restore CPU, device, ROM, VRAM or runtime state, or start execution.
    pub fn restore_ram_only(
        &self,
        vm: &mut Vm,
        stream: Stream,
        sequence: u64,
    ) -> Result<(), RamError> {
        if layout(vm)? != self.slots {
            return Err(RamError::Layout);
        }
        self.restore(&mut vm.memory, stream, sequence)
    }

    fn restore(
        &self,
        memory: &mut GuestMemory,
        stream: Stream,
        sequence: u64,
    ) -> Result<(), RamError> {
        if self.sequence == 0 {
            return Err(RamError::MissingBaseline);
        }
        if stream != self.stream {
            return Err(RamError::Stream);
        }
        if sequence != self.sequence {
            return Err(RamError::Sequence);
        }
        if memory.ram_size() != self.size {
            return Err(RamError::Layout);
        }
        memory.ram_mut().as_mut_slice().copy_from_slice(&self.image);
        Ok(())
    }
}

pub use crate::devices::serial::state::{SerialError, VERSION as SERIAL_VERSION};
use crate::{
    backend::kvm::register_state::{self, Generation, RegisterError},
    devices::serial::{state, Serial},
    runtime::VcpuPause,
};

#[derive(Debug, PartialEq, Eq)]
pub enum ComponentDataError {
    Version,
    Generation,
    Malformed,
    TooLarge,
    Allocation,
}

pub(crate) fn component_header(magic: &[u8; 8], version: u32, g: Generation) -> [u8; 44] {
    let mut h = [0; 44];
    h[..8].copy_from_slice(magic);
    h[8..12].copy_from_slice(&version.to_le_bytes());
    h[12..28].copy_from_slice(&g.stream.id);
    h[28..36].copy_from_slice(&g.stream.epoch.to_le_bytes());
    h[36..44].copy_from_slice(&g.sequence.to_le_bytes());
    h
}
pub(crate) fn component_body<'a>(
    frame: &'a [u8],
    magic: &[u8; 8],
    version: u32,
    g: Generation,
) -> Result<&'a [u8], ComponentDataError> {
    let h = component_header(magic, version, g);
    if frame.get(..12) != Some(&h[..12]) {
        return Err(ComponentDataError::Version);
    }
    frame
        .strip_prefix(h.as_slice())
        .ok_or(ComponentDataError::Generation)
}
use crate::devices::ahci::binding;
pub use crate::devices::ahci::binding::{BindingError, CoreSanPort, VERSION as BINDING_VERSION};
pub use crate::devices::cmos::state::VERSION as RTC_VERSION;
use crate::devices::cmos::{state as rtc, Cmos};
use crate::devices::ps2::state as ps2;
pub use crate::devices::ps2::state::VERSION as PS2_VERSION;
pub use crate::runtime::input_state::VERSION as INPUT_VERSION;
use crate::runtime::{input_state, InputEvent};
/// Partial generation. Authenticate all fields together. None is optional.
/// This type never grants permission to resume.
pub struct Components {
    pub ram: Vec<u8>,
    pub registers: Vec<u8>,
    pub com1: Vec<u8>,
    pub ps2: Vec<u8>,
    pub inputs: Vec<u8>,
    pub rtc: Vec<u8>,
    pub ahci_binding: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ComponentError {
    Registry(crate::ffi::PrestartError),
    NotPaused,
    Ram(RamError),
    Registers(RegisterError),
    MissingCom1,
    MissingPs2,
    MissingRtc,
    Binding(BindingError),
    Rtc(ComponentDataError),
    QueueUnavailable,
    DestinationInputPending,
    Ps2(ComponentDataError),
    Inputs(ComponentDataError),
    Serial(SerialError),
}

#[derive(Debug)]
struct Staged<T> {
    serial: Serial,
    controller: ps2::Decoded,
    inputs: Vec<InputEvent>,
    rtc: Cmos,
    banks: T,
}

impl RamMirror {
    /// Local evidence only. A diskless test VM can transfer components
    /// but is never admitted by this cluster inventory call.
    pub fn coresan_ports(pause: &VcpuPause) -> Result<Vec<CoreSanPort>, ComponentError> {
        pause
            .registered(|vm| {
                let identity = vm.backend.register_import.clone();
                pause
                    .with_parked(&identity, vm.backend.cpu_count, || {
                        binding::required_disks(vm.ahci().as_deref())
                            .map_err(ComponentError::Binding)
                    })
                    .ok_or(ComponentError::NotPaused)?
            })
            .map_err(ComponentError::Registry)?
    }

    /// Registry-bound entry points reject concurrent FFI calls, a retiring
    /// handle or a foreign pause. Raw DMA and external input still need fencing.
    pub fn new_registered(pause: &VcpuPause, stream: Stream) -> Result<Self, ComponentError> {
        pause
            .registered(|vm| {
                pause
                    .with_parked(&vm.backend.register_import, vm.backend.cpu_count, || {
                        Self::new(vm, stream).map_err(ComponentError::Ram)
                    })
                    .ok_or(ComponentError::NotPaused)?
            })
            .map_err(ComponentError::Registry)?
    }

    pub fn capture_registered(&self, pause: &VcpuPause) -> Result<Components, ComponentError> {
        pause
            .registered(|vm| self.capture_components(vm, pause))
            .map_err(ComponentError::Registry)?
    }

    pub fn restore_registered_only(
        &mut self,
        pause: &VcpuPause,
        frame: &Components,
    ) -> Result<(), ComponentError> {
        pause
            .registered(|vm| self.restore_components_only(vm, pause, frame))
            .map_err(ComponentError::Registry)?
    }

    fn generation(&self) -> Result<Generation, ComponentError> {
        Ok(Generation {
            stream: self.stream,
            sequence: self.next().map_err(ComponentError::Ram)?,
        })
    }

    /// Fence host input, console drains, FFI and DMA for the entire call.
    /// Apply the RAM field to the sender mirror only after acknowledgement.
    pub fn capture_components(
        &self,
        vm: &mut Vm,
        pause: &VcpuPause,
    ) -> Result<Components, ComponentError> {
        let identity = vm.backend.register_import.clone();
        pause
            .with_parked(&identity, vm.backend.cpu_count, || {
                let g = self.generation()?;
                let queue = pause.inputs().ok_or(ComponentError::QueueUnavailable)?;
                let ahci_binding =
                    binding::encode(vm.ahci().as_deref(), g).map_err(ComponentError::Binding)?;
                let inputs = input_state::encode(&queue, g).map_err(ComponentError::Inputs)?;
                let registers = vm
                    .backend
                    .capture_parked(g)
                    .map_err(ComponentError::Registers)?;
                let com1 = state::encode(vm.serial().ok_or(ComponentError::MissingCom1)?, g)
                    .map_err(ComponentError::Serial)?;
                let rtc = rtc::encode(vm.cmos_mut().ok_or(ComponentError::MissingRtc)?, g)
                    .map_err(ComponentError::Rtc)?;
                let controller = vm.ps2_ref().ok_or(ComponentError::MissingPs2)?;
                let ps2 = {
                    let pending = vm
                        .pending_mouse
                        .lock()
                        .map_err(|_| ComponentError::QueueUnavailable)?;
                    ps2::encode(controller, &pending, g).map_err(ComponentError::Ps2)?
                };
                let ram = self.capture_ram(vm).map_err(ComponentError::Ram)?;
                Ok(Components {
                    ram,
                    registers,
                    com1,
                    ahci_binding,
                    ps2,
                    inputs,
                    rtc,
                })
            })
            .ok_or(ComponentError::NotPaused)?
    }

    // Only the staging mirror changes here, after the last fallible decode.
    fn stage<T>(
        &mut self,
        frame: &Components,
        prepare: impl FnOnce(Generation, &[u8]) -> Result<T, RegisterError>,
    ) -> Result<Staged<T>, ComponentError> {
        let g = self.generation()?;
        let serial = state::decode(&frame.com1, g).map_err(ComponentError::Serial)?;
        let controller = ps2::decode(&frame.ps2, g).map_err(ComponentError::Ps2)?;
        let inputs = input_state::decode(&frame.inputs, g).map_err(ComponentError::Inputs)?;
        let rtc = rtc::decode(&frame.rtc, g).map_err(ComponentError::Rtc)?;
        let banks = prepare(g, &frame.registers).map_err(ComponentError::Registers)?;
        self.apply_ram(&frame.ram).map_err(ComponentError::Ram)?;
        Ok(Staged {
            serial,
            controller,
            inputs,
            rtc,
            banks,
        })
    }

    /// Import into an isolated, never-run target. Once staging advances the
    /// mirror, discard both target and mirror on failure. No KVM_RUN after import.
    pub fn restore_components_only(
        &mut self,
        vm: &mut Vm,
        pause: &VcpuPause,
        frame: &Components,
    ) -> Result<(), ComponentError> {
        let identity = vm.backend.register_import.clone();
        pause
            .with_parked(&identity, vm.backend.cpu_count, || {
                if layout(vm).map_err(ComponentError::Ram)? != self.slots
                    || vm.memory.ram_size() != self.size
                {
                    return Err(ComponentError::Ram(RamError::Layout));
                }
                if vm.serial().is_none() {
                    return Err(ComponentError::MissingCom1);
                }
                if vm.cmos_mut().is_none() {
                    return Err(ComponentError::MissingRtc);
                }
                if vm.ps2().is_none() {
                    return Err(ComponentError::MissingPs2);
                }
                if !vm
                    .pending_mouse
                    .get_mut()
                    .map_err(|_| ComponentError::QueueUnavailable)?
                    .is_empty()
                {
                    return Err(ComponentError::DestinationInputPending);
                }
                binding::verify(
                    &frame.ahci_binding,
                    vm.ahci().as_deref(),
                    self.generation()?,
                )
                .map_err(ComponentError::Binding)?;
                let mut queue = pause.inputs().ok_or(ComponentError::QueueUnavailable)?;
                if !queue.is_empty() {
                    return Err(ComponentError::DestinationInputPending);
                }
                let Staged {
                    serial,
                    controller,
                    inputs,
                    rtc,
                    banks,
                } = self.stage(frame, |g, bytes| vm.backend.prepare_parked(g, bytes))?;
                register_state::latch(&identity).map_err(ComponentError::Registers)?;
                self.restore(&mut vm.memory, self.stream, self.sequence)
                    .map_err(ComponentError::Ram)?;
                *vm.serial().ok_or(ComponentError::MissingCom1)? = serial;
                *vm.ps2().ok_or(ComponentError::MissingPs2)? = controller.controller;
                *vm.pending_mouse
                    .get_mut()
                    .map_err(|_| ComponentError::QueueUnavailable)? = controller.pending;
                *vm.cmos_mut().ok_or(ComponentError::MissingRtc)? = rtc;
                *queue = inputs;
                vm.backend
                    .install_parked(banks)
                    .map_err(ComponentError::Registers)
            })
            .ok_or(ComponentError::NotPaused)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const STREAM: Stream = Stream {
        id: [7; 16],
        epoch: 42,
    };
    fn mirror() -> RamMirror {
        RamMirror::empty(
            STREAM,
            vec![RamSlot {
                id: 0,
                guest_phys: 0,
                offset: 0,
                size: 3 * PAGE as u64,
            }],
            3 * PAGE,
        )
        .unwrap()
    }

    #[test]
    fn ram_roundtrip_includes_direct_device_writes_and_zeroing() {
        let mut src = GuestMemory::new(3 * PAGE);
        let mut dst = GuestMemory::new(3 * PAGE);
        src.ram_mut().as_mut_slice().fill(42);
        let mut sender = mirror();
        let mut receiver = mirror();
        assert_eq!(
            receiver.restore(&mut dst, STREAM, 0),
            Err(RamError::MissingBaseline)
        );
        let baseline = sender.encode(&src).unwrap();
        assert_eq!(sender.sequence(), 0);
        receiver.apply_ram(&baseline).unwrap();
        sender.apply_ram(&baseline).unwrap();
        let (ptr, len) = src.ram_mut_ptr();
        unsafe {
            ptr.add(len - 1).write(5);
        }
        src.ram_mut().as_mut_slice()[..PAGE].fill(0);
        let delta = sender.encode(&src).unwrap();
        assert_eq!(delta.len() + PAGE + 8, baseline.len());
        receiver.apply_ram(&delta).unwrap();
        sender.apply_ram(&delta).unwrap();
        assert_eq!(receiver.apply_ram(&delta), Err(RamError::Sequence));
        assert_eq!(
            receiver.restore(&mut dst, STREAM, 1),
            Err(RamError::Sequence)
        );
        assert_eq!(
            receiver.restore(
                &mut dst,
                Stream {
                    epoch: 43,
                    ..STREAM
                },
                2
            ),
            Err(RamError::Stream)
        );
        assert!(dst.ram().as_slice().iter().all(|b| *b == 0));
        receiver.restore(&mut dst, STREAM, 2).unwrap();
        assert_eq!(src.ram().as_slice(), dst.ram().as_slice());
        let unchanged = sender.encode(&src).unwrap();
        assert_eq!(unchanged.len(), sender.header().unwrap().len() + 8);
        receiver.apply_ram(&unchanged).unwrap();
        assert_eq!(receiver.sequence(), 3);
    }

    #[test]
    fn reject_invalid_header_and_incomplete_baseline() {
        let mut m = mirror();
        let baseline = m.encode(&GuestMemory::new(3 * PAGE)).unwrap();
        for (i, err) in [
            (0, RamError::Version),
            (8, RamError::Version),
            (16, RamError::Stream),
            (32, RamError::Stream),
            (40, RamError::Sequence),
            (48, RamError::Layout),
            (64, RamError::Layout),
        ] {
            let mut bad = baseline.clone();
            bad[i] ^= 1;
            assert_eq!(m.apply_ram(&bad), Err(err));
        }
        for end in 0..baseline.len() {
            assert!(m.apply_ram(&baseline[..end]).is_err());
        }
        let mut missing = baseline;
        missing.truncate(missing.len() - PAGE - 8);
        missing[m.header().unwrap().len()] = 2;
        assert_eq!(m.apply_ram(&missing), Err(RamError::Malformed));
        assert!(m.image.is_empty());
        assert_eq!(m.sequence(), 0);
    }

    #[test]
    fn malformed_last_record_cannot_partially_apply() {
        let mut m = mirror();
        let mut src = GuestMemory::new(3 * PAGE);
        m.apply_ram(&m.encode(&src).unwrap()).unwrap();
        src.ram_mut().as_mut_slice().fill(1);
        let mut frame = m.encode(&src).unwrap();
        let last = frame.len() - PAGE - 8;
        for index in [0u64, 1, 3, u64::MAX] {
            frame[last..last + 8].copy_from_slice(&index.to_le_bytes());
            assert_eq!(m.apply_ram(&frame), Err(RamError::Malformed));
        }
        frame.push(0);
        assert!(m.apply_ram(&frame).is_err());
        assert_eq!(m.sequence(), 1);
        assert!(m.image.iter().all(|b| *b == 0));
        m.sequence = u64::MAX;
        assert_eq!(m.encode(&src), Err(RamError::Sequence));
    }

    #[test]
    fn accepted_ram_links_only_committed_frames_and_exposes_the_whole_image() {
        let mut m = mirror();
        let mut memory = GuestMemory::new(3 * PAGE);
        memory.ram_mut().as_mut_slice().fill(42);
        let base = m.encode(&memory).unwrap();
        assert_eq!(m.accepted_ram(), None);
        assert!(m.apply_ram_with_previous(&base[..base.len() - 1]).is_err());
        assert_eq!(m.accepted_ram(), None);
        assert_eq!(m.apply_ram_with_previous(&base), Ok(None));
        let generation = |sequence| Generation {
            stream: STREAM,
            sequence,
        };
        assert_eq!(
            m.accepted_ram(),
            Some((generation(1), 3, memory.ram().as_slice()))
        );

        memory.ram_mut().as_mut_slice()[PAGE] = 9;
        let delta = m.encode(&memory).unwrap();
        assert_eq!(m.apply_ram_with_previous(&delta), Ok(Some(generation(1))));
        assert_eq!(
            m.accepted_ram(),
            Some((generation(2), 1, memory.ram().as_slice()))
        );
        let unchanged = m.encode(&memory).unwrap();
        let mut wrong_stream = unchanged.clone();
        wrong_stream[32] ^= 1;
        let mut skipped = unchanged.clone();
        skipped[40..48].copy_from_slice(&4u64.to_le_bytes());
        for rejected in [
            &wrong_stream[..],
            &skipped,
            &delta,
            &unchanged[..unchanged.len() - 1],
        ] {
            assert!(m.apply_ram_with_previous(rejected).is_err());
            assert_eq!(
                m.accepted_ram(),
                Some((generation(2), 1, memory.ram().as_slice()))
            );
        }
        assert_eq!(
            m.apply_ram_with_previous(&unchanged),
            Ok(Some(generation(2)))
        );
        assert_eq!(
            m.accepted_ram(),
            Some((generation(3), 0, memory.ram().as_slice()))
        );
        memory.ram_mut().as_mut_slice().fill(0);
        m.apply_ram(&m.encode(&memory).unwrap()).unwrap();
        assert_eq!(
            m.accepted_ram(),
            Some((generation(4), 3, memory.ram().as_slice()))
        );
    }

    #[test]
    fn ram_support_never_grants_native_restore() {
        let blockers = require_native_checkpoint().unwrap_err();
        assert!(blockers.contains(&Blocker::IncompleteVcpuState));
        assert!(blockers.contains(&Blocker::MissingDeviceState));
    }

    #[test]
    fn mixed_components_rejected_before_commit() {
        let mut m = mirror();
        let mem = GuestMemory::new(3 * PAGE);
        let mut com = Serial::new();
        com.send_input(b"pending");
        let g = m.generation().unwrap();
        let mut frame = Components {
            ram: m.encode(&mem).unwrap(),
            com1: state::encode(&com, g).unwrap(),
            registers: vec![1],
            ahci_binding: binding::encode(None, g).unwrap(),
            rtc: rtc::encode(&Cmos::new(3 * PAGE), g).unwrap(),
            inputs: input_state::encode(&[], g).unwrap(),
            ps2: ps2::encode(&crate::devices::ps2::Ps2Controller::new(), &[], g).unwrap(),
        };
        let prepare = |generation: Generation, bytes: &[u8]| {
            assert_eq!(generation, g);
            if bytes == [1] {
                Ok(42)
            } else {
                Err(RegisterError::Generation)
            }
        };
        frame.com1[36] ^= 1;
        assert_eq!(
            m.stage(&frame, prepare).unwrap_err(),
            ComponentError::Serial(SerialError::Generation)
        );
        frame.com1[36] ^= 1;
        frame.ps2[36] ^= 1;
        assert_eq!(
            m.stage(&frame, prepare).unwrap_err(),
            ComponentError::Ps2(ComponentDataError::Generation)
        );
        frame.ps2[36] ^= 1;
        frame.inputs[8] ^= 1;
        assert_eq!(
            m.stage(&frame, prepare).unwrap_err(),
            ComponentError::Inputs(ComponentDataError::Version)
        );
        frame.inputs[8] ^= 1;
        frame.rtc[36] ^= 1;
        assert_eq!(
            m.stage(&frame, prepare).unwrap_err(),
            ComponentError::Rtc(ComponentDataError::Generation)
        );
        frame.rtc[36] ^= 1;
        frame.registers.clear();
        assert_eq!(
            m.stage(&frame, prepare).unwrap_err(),
            ComponentError::Registers(RegisterError::Generation)
        );
        frame.registers.push(1);
        let last = frame.ram.pop().unwrap();
        assert_eq!(
            m.stage(&frame, prepare).unwrap_err(),
            ComponentError::Ram(RamError::Malformed)
        );
        assert_eq!(m.sequence(), 0);
        assert!(m.image.is_empty());
        frame.ram.push(last);
        let Staged {
            serial: com,
            banks: bank,
            ..
        } = m.stage(&frame, prepare).unwrap();
        assert_eq!(bank, 42);
        assert_eq!(com.input, b"pending".as_slice());
        assert_eq!(m.sequence(), 1);
        assert_eq!(
            m.stage(&frame, prepare).unwrap_err(),
            ComponentError::Serial(SerialError::Generation)
        );
        assert!(require_native_checkpoint().is_err());
    }
}
