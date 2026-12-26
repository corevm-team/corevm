//! Native RAM staging for an exclusively owned, quiescent Linux VM.
//!
//! Frames are RAM only. The caller must fence external FFI access and DMA,
//! authenticate frames and bind each unique stream ID to a VM/configuration.
//! A runtime pause alone cannot establish those guarantees. Never run a
//! destination based on a successful RAM import.
use crate::{backend::kvm::dirty::RamSlot, vm::Vm, GuestMemory};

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
    image: Vec<u8>,
}

fn read_u64(input: &mut &[u8]) -> Result<u64, RamError> {
    let bytes = input.get(..8).ok_or(RamError::Malformed)?;
    *input = &input[8..];
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

pub(crate) fn check_cvg1(gpu: Option<&crate::devices::virtio_gpu::VirtioGpu>) -> Result<(), RamError> {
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
        self.sequence += 1;
        Ok(())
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
    fn ram_support_never_grants_native_restore() {
        let blockers = require_native_checkpoint().unwrap_err();
        assert!(blockers.contains(&Blocker::IncompleteVcpuState));
        assert!(blockers.contains(&Blocker::MissingDeviceState));
    }
}
