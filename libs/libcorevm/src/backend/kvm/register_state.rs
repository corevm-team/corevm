//! x86-64 Linux KVM register component, independent of the legacy C ABI.
//! Callers must fence external VM access and authenticate the entire frame.
//! Only a never-run, parked destination may import. Discard it after use:
//! neither success nor a partial SET permits a subsequent KVM_RUN.
use super::{
    sys_ioctl, KvmBackend, KvmDtable, KvmRegs, KvmSegment, KvmSregs, RunBoundary, KVM_GET_CPUID2,
    KVM_GET_REGS, KVM_GET_SREGS, KVM_GET_TSC_KHZ, KVM_SET_REGS, KVM_SET_SREGS, MAX_VCPUS,
};
use crate::{checkpoint::Stream, runtime::VcpuPause};
use std::mem::{offset_of, size_of};
use std::sync::atomic::{AtomicBool, Ordering};

// Version 1 lacks the debug bank. Never silently supply reset values.
pub const REGISTER_VERSION: u32 = 2;
const KVM_CAP_DEBUGREGS: u64 = 50;
const KVM_GET_DEBUGREGS: u64 = 0x8080_aea1;
const KVM_SET_DEBUGREGS: u64 = 0x4080_aea2;

/// Linux x86 kvm_debugregs. Only the six architectural values are on
/// the wire. Unknown flag semantics must not be discarded on export.
#[repr(C)]
#[derive(Clone, Default, PartialEq, Eq)]
struct DebugRegs {
    db: [u64; 4],
    dr6: u64,
    dr7: u64,
    flags: u64,
    reserved: [u64; 9],
}

impl DebugRegs {
    fn validate(&self) -> Result<()> {
        if self.flags != 0 || self.reserved != [0; 9] {
            return Err(RegisterError::Incompatible);
        }
        if self.dr6 >> 32 != 0 || self.dr7 >> 32 != 0 {
            return Err(RegisterError::Malformed);
        }
        Ok(())
    }

    fn encode(&self, out: &mut Vec<u8>) {
        for value in self.db.into_iter().chain([self.dr6, self.dr7]) {
            out.extend(value.to_le_bytes());
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != DEBUG_BYTES {
            return Err(RegisterError::Malformed);
        }
        let mut debug = Self::default();
        for (field, word) in debug
            .db
            .iter_mut()
            .chain([&mut debug.dr6, &mut debug.dr7])
            .zip(bytes.chunks_exact(8))
        {
            *field = u64::from_le_bytes(word.try_into().unwrap());
        }
        Ok(debug)
    }
}

const MAGIC: &[u8; 8] = b"CVX86REG";
const REGS: usize = size_of::<KvmRegs>();
const SREGS: usize = size_of::<KvmSregs>();
const DEBUG_BYTES: usize = 6 * size_of::<u64>();
const RECORD: usize = 4 + REGS + SREGS + DEBUG_BYTES;
const _: () = assert!(
    size_of::<DebugRegs>() == 128
        && offset_of!(DebugRegs, dr6) == 32
        && offset_of!(DebugRegs, dr7) == 40
        && offset_of!(DebugRegs, flags) == DEBUG_BYTES
        && offset_of!(DebugRegs, reserved) == 56
        && REGS == 144
        && SREGS == 312
        && size_of::<KvmSegment>() == 24
        && size_of::<KvmDtable>() == 16
        && offset_of!(KvmSregs, cr8) == 256
        && offset_of!(KvmSregs, apic_base) == 272
        && offset_of!(KvmSregs, interrupt_bitmap) == 280
        && size_of::<super::KvmCpuidEntry2>() == 40
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Generation {
    pub stream: Stream,
    pub sequence: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegisterError {
    NotPaused,
    Topology,
    IncompleteExit(u32),
    DestinationUsed,
    Version,
    Generation,
    Incompatible,
    DebugCapability(i64),
    Malformed,
    Ioctl {
        cpu: u32,
        operation: &'static str,
        rc: i64,
    },
    Readback(u32),
}

type Result<T> = std::result::Result<T, RegisterError>;

// Exact little-endian Linux UAPI payloads. Byte arrays avoid unaligned
// references, host pointers and Rust struct padding in the wire format.
#[derive(Clone, PartialEq, Eq)]
struct Bank {
    regs: [u8; REGS],
    sregs: [u8; SREGS],
    debug: DebugRegs,
}

impl Bank {
    fn clear_reserved(&mut self) {
        for segment in
            self.sregs[..offset_of!(KvmSregs, gdt)].chunks_exact_mut(size_of::<KvmSegment>())
        {
            segment[offset_of!(KvmSegment, _padding)] = 0;
        }
        for table in self.sregs[offset_of!(KvmSregs, gdt)..offset_of!(KvmSregs, cr0)]
            .chunks_exact_mut(size_of::<KvmDtable>())
        {
            table[offset_of!(KvmDtable, _padding)..].fill(0);
        }
    }

    fn validate(&self) -> Result<()> {
        self.debug.validate()?;
        let mut canonical = self.clone();
        canonical.clear_reserved();
        let cr8 = offset_of!(KvmSregs, cr8);
        if &canonical != self
            || self.regs[offset_of!(KvmRegs, rflags)] & 2 == 0
            || u64::from_le_bytes(self.sregs[cr8..cr8 + 8].try_into().unwrap()) > 15
        {
            return Err(RegisterError::Malformed);
        }
        Ok(())
    }
}

trait RegisterIo {
    fn debug_capability(&self) -> i64;
    fn profile(&self, cpu: u32, header: &mut Vec<u8>) -> Result<()>;
    fn read(&self, cpu: u32) -> Result<Bank>;
    fn write(&self, cpu: u32, bank: &Bank) -> Result<()>;
}

fn checked(cpu: u32, operation: &'static str, rc: i64) -> Result<()> {
    if rc != 0 {
        return Err(RegisterError::Ioctl { cpu, operation, rc });
    }
    Ok(())
}

impl RegisterIo for KvmBackend {
    fn debug_capability(&self) -> i64 {
        unsafe { sys_ioctl(self.kvm_fd, super::KVM_CHECK_EXTENSION, KVM_CAP_DEBUGREGS) }
    }

    fn profile(&self, cpu: u32, header: &mut Vec<u8>) -> Result<()> {
        let fd = self.get_vcpu(cpu).map_err(|_| RegisterError::Topology)?.fd;
        let khz = unsafe { sys_ioctl(fd, KVM_GET_TSC_KHZ, 0) };
        if khz <= 0 {
            return Err(RegisterError::Ioctl {
                cpu,
                operation: "GET_TSC_KHZ",
                rc: khz,
            });
        }
        // Compare effective per-vCPU values, including APIC ID and topology,
        // never the unadjusted host CPUID template. Fail closed on E2BIG.
        const MAX: usize = 256;
        const ENTRY: usize = size_of::<super::KvmCpuidEntry2>();
        let mut buf = vec![0u8; 8 + MAX * ENTRY];
        buf[..4].copy_from_slice(&(MAX as u32).to_le_bytes());
        checked(cpu, "GET_CPUID2", unsafe {
            sys_ioctl(fd, KVM_GET_CPUID2, buf.as_mut_ptr() as u64)
        })?;
        let n = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        if !(1..=MAX).contains(&n) {
            return Err(RegisterError::Incompatible);
        }
        header.extend(khz.to_le_bytes());
        header.extend(&buf[..4]);
        for e in buf[8..8 + n * ENTRY].chunks_exact(ENTRY) {
            header.extend(&e[..offset_of!(super::KvmCpuidEntry2, _padding)]);
        }
        Ok(())
    }

    fn read(&self, cpu: u32) -> Result<Bank> {
        let fd = self.get_vcpu(cpu).map_err(|_| RegisterError::Topology)?.fd;
        let mut bank = Bank {
            regs: [0; REGS],
            sregs: [0; SREGS],
            debug: DebugRegs::default(),
        };
        checked(cpu, "GET_REGS", unsafe {
            sys_ioctl(fd, KVM_GET_REGS, bank.regs.as_mut_ptr() as u64)
        })?;
        checked(cpu, "GET_SREGS", unsafe {
            sys_ioctl(fd, KVM_GET_SREGS, bank.sregs.as_mut_ptr() as u64)
        })?;
        checked(cpu, "GET_DEBUGREGS", unsafe {
            sys_ioctl(
                fd,
                KVM_GET_DEBUGREGS,
                &mut bank.debug as *mut DebugRegs as u64,
            )
        })?;
        bank.clear_reserved();
        Ok(bank)
    }

    fn write(&self, cpu: u32, bank: &Bank) -> Result<()> {
        let fd = self.get_vcpu(cpu).map_err(|_| RegisterError::Topology)?.fd;
        checked(cpu, "SET_SREGS", unsafe {
            sys_ioctl(fd, KVM_SET_SREGS, bank.sregs.as_ptr() as u64)
        })?;
        checked(cpu, "SET_REGS", unsafe {
            sys_ioctl(fd, KVM_SET_REGS, bank.regs.as_ptr() as u64)
        })?;
        checked(cpu, "SET_DEBUGREGS", unsafe {
            sys_ioctl(
                fd,
                KVM_SET_DEBUGREGS,
                &bank.debug as *const DebugRegs as u64,
            )
        })
    }
}

// Build the expected header from local data. No untrusted count or length
// controls an allocation or a loop bound on the receiver.
fn header(io: &impl RegisterIo, count: u32, g: Generation) -> Result<Vec<u8>> {
    if g.stream.id == [0; 16] || g.stream.epoch == 0 || g.sequence == 0 {
        return Err(RegisterError::Generation);
    }
    if count == 0 || count as usize > MAX_VCPUS {
        return Err(RegisterError::Topology);
    }
    // Probe both source and destination independently before any vCPU SET.
    let capability = io.debug_capability();
    if capability <= 0 {
        return Err(RegisterError::DebugCapability(capability));
    }
    let mut h = MAGIC.to_vec();
    h.extend(REGISTER_VERSION.to_le_bytes());
    h.extend(g.stream.id);
    h.extend(g.stream.epoch.to_le_bytes());
    h.extend(g.sequence.to_le_bytes());
    h.extend(12u32.to_le_bytes()); // KVM API checked at backend creation
    h.extend(count.to_le_bytes());
    for id in 0..count {
        h.extend(id.to_le_bytes());
        io.profile(id, &mut h)?;
    }
    Ok(h)
}

fn capture(io: &impl RegisterIo, count: u32, g: Generation) -> Result<Vec<u8>> {
    let mut frame = header(io, count, g)?;
    for id in 0..count {
        let bank = io.read(id)?;
        bank.validate()?;
        frame.extend(id.to_le_bytes());
        frame.extend(bank.regs);
        frame.extend(bank.sregs);
        bank.debug.encode(&mut frame);
    }
    Ok(frame)
}

fn restore(
    io: &impl RegisterIo,
    count: u32,
    g: Generation,
    frame: &[u8],
    blocked: &AtomicBool,
) -> Result<()> {
    let h = header(io, count, g)?;
    if frame.get(..12) != Some(&h[..12]) {
        return Err(RegisterError::Version);
    }
    if frame.get(12..44) != Some(&h[12..44]) {
        return Err(RegisterError::Generation);
    }
    let body = frame
        .strip_prefix(h.as_slice())
        .ok_or(RegisterError::Incompatible)?;
    if body.len() != count as usize * RECORD {
        return Err(RegisterError::Malformed);
    }
    let mut banks = Vec::new();
    for (id, record) in body.chunks_exact(RECORD).enumerate() {
        if record[..4] != (id as u32).to_le_bytes() {
            return Err(RegisterError::Topology);
        }
        let bank = Bank {
            regs: record[4..4 + REGS].try_into().unwrap(),
            sregs: record[4 + REGS..4 + REGS + SREGS].try_into().unwrap(),
            debug: DebugRegs::decode(&record[4 + REGS + SREGS..])?,
        };
        bank.validate()?;
        banks.push(bank);
    }
    // KVM does not provide an atomic group SET. Latch before the first
    // mutation, including failures, and never retry on a partially set VM.
    if blocked.swap(true, Ordering::AcqRel) {
        return Err(RegisterError::DestinationUsed);
    }
    for (id, bank) in banks.iter().enumerate() {
        io.write(id as u32, bank)?;
    }
    for (id, bank) in banks.iter().enumerate() {
        if io.read(id as u32)? != *bank {
            return Err(RegisterError::Readback(id as u32));
        }
    }
    Ok(())
}

fn check_banks(
    count: u32,
    slots: impl ExactSizeIterator<Item = Option<RunBoundary>>,
    destination: bool,
) -> Result<()> {
    if count == 0 || count as usize != slots.len() || slots.len() > MAX_VCPUS {
        return Err(RegisterError::Topology);
    }
    for (id, slot) in slots.enumerate() {
        let boundary = slot.ok_or(RegisterError::Topology)?;
        if destination && boundary != RunBoundary::Fresh {
            return Err(RegisterError::DestinationUsed);
        }
        if boundary == RunBoundary::Incomplete {
            return Err(RegisterError::IncompleteExit(id as u32));
        }
    }
    Ok(())
}

impl KvmBackend {
    fn check_banks(&self, destination: bool) -> Result<()> {
        // A failed group SET must never become the source of a new frame.
        if self.register_import.load(Ordering::Acquire) {
            return Err(RegisterError::DestinationUsed);
        }
        check_banks(
            self.cpu_count,
            self.vcpus
                .iter()
                .map(|slot| slot.as_ref().map(|v| v.boundary)),
            destination,
        )
    }

    /// Capture REGS, SREGS and DEBUGREGS for every parked vCPU. No implicit re-entry
    /// is attempted to complete pending IO/MMIO exits.
    pub fn capture_registers(&self, pause: &VcpuPause, generation: Generation) -> Result<Vec<u8>> {
        pause
            .with_parked(&self.register_import, self.cpu_count, || {
                self.check_banks(false)?;
                capture(self, self.cpu_count, generation)
            })
            .ok_or(RegisterError::NotPaused)?
    }

    /// Stage REGS, SREGS and DEBUGREGS, then verify every vCPU by reading it back.
    /// After SET begins this destination stays parked until stop, even on error.
    pub fn restore_registers_only(
        &mut self,
        pause: &VcpuPause,
        generation: Generation,
        frame: &[u8],
    ) -> Result<()> {
        pause
            .with_parked(&self.register_import, self.cpu_count, || {
                self.check_banks(true)?;
                restore(
                    self,
                    self.cpu_count,
                    generation,
                    frame,
                    &self.register_import,
                )
            })
            .ok_or(RegisterError::NotPaused)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const GEN: Generation = Generation {
        stream: Stream {
            id: [9; 16],
            epoch: 17,
        },
        sequence: 23,
    };

    struct Mock {
        banks: RefCell<Vec<Bank>>,
        writes: Cell<usize>,
        fail: Option<u32>,
        mismatch: bool,
        debug_cap: i64,
        debug_error: Option<&'static str>,
        debug_mismatch: bool,
    }
    impl Mock {
        fn new() -> Self {
            let mut banks = Vec::new();
            for id in 0..2 {
                let mut bank = Bank {
                    regs: [0; REGS],
                    sregs: [0; SREGS],
                    debug: DebugRegs {
                        db: [
                            0xffff_8000_0000_0010 + id,
                            0x2000 + id,
                            0x3000 + id,
                            0x4000 + id,
                        ],
                        dr6: 0xffff_0ff0 | id,
                        dr7: 0x400 | id,
                        ..Default::default()
                    },
                };
                for (i, word) in bank.regs.chunks_exact_mut(8).enumerate() {
                    word.copy_from_slice(&(100 * id + i as u64).to_le_bytes());
                }
                bank.regs[offset_of!(KvmRegs, rflags)..].copy_from_slice(&2u64.to_le_bytes());
                bank.sregs[offset_of!(KvmSegment, unusable)] = 1;
                bank.sregs[offset_of!(KvmSregs, cr8)] = 7 + id as u8;
                bank.sregs[offset_of!(KvmSregs, apic_base)..offset_of!(KvmSregs, interrupt_bitmap)]
                    .copy_from_slice(&(0xfee00900u64 - id * 256).to_le_bytes());
                for i in 0..4 {
                    bank.sregs[offset_of!(KvmSregs, interrupt_bitmap) + 8 * i + 7] = 0x80 >> i;
                }
                banks.push(bank);
            }
            Self {
                banks: RefCell::new(banks),
                writes: Cell::new(0),
                fail: None,
                mismatch: false,
                debug_cap: 1,
                debug_error: None,
                debug_mismatch: false,
            }
        }
    }
    impl RegisterIo for Mock {
        fn debug_capability(&self) -> i64 {
            self.debug_cap
        }

        fn profile(&self, id: u32, h: &mut Vec<u8>) -> Result<()> {
            h.extend((3000 + id).to_le_bytes());
            Ok(())
        }
        fn read(&self, id: u32) -> Result<Bank> {
            if self.debug_error == Some("GET_DEBUGREGS") && id == 1 {
                return Err(RegisterError::Ioctl {
                    cpu: id,
                    operation: "GET_DEBUGREGS",
                    rc: -5,
                });
            }
            let mut bank = self.banks.borrow()[id as usize].clone();
            if self.debug_mismatch && id == 1 {
                bank.debug.dr7 ^= 1;
            }
            if self.mismatch && id == 1 {
                bank.sregs[offset_of!(KvmSregs, cr8)] ^= 1;
            }
            Ok(bank)
        }
        fn write(&self, id: u32, bank: &Bank) -> Result<()> {
            self.writes.set(self.writes.get() + 1);
            if self.fail == Some(id) {
                return checked(id, "SET_REGS", -22);
            }
            if self.debug_error == Some("SET_DEBUGREGS") && id == 1 {
                return checked(id, "SET_DEBUGREGS", -22);
            }
            self.banks.borrow_mut()[id as usize] = bank.clone();
            Ok(())
        }
    }

    #[test]
    fn missing_pending_and_previously_run_cpus_fail_closed() {
        use RunBoundary::*;
        let check = |second, dest| check_banks(2, [Some(Fresh), second].into_iter(), dest);
        assert_eq!(check(None, false), Err(RegisterError::Topology));
        assert_eq!(
            check(Some(Incomplete), false),
            Err(RegisterError::IncompleteExit(1))
        );
        assert_eq!(
            check(Some(Complete), true),
            Err(RegisterError::DestinationUsed)
        );
        assert_eq!(check(Some(Complete), false), Ok(()));
        assert_eq!(check(Some(Fresh), true), Ok(()));
    }

    #[test]
    fn all_register_bytes_roundtrip_including_irq_bitmap() {
        let src = Mock::new();
        let dst = Mock::new();
        for bank in dst.banks.borrow_mut().iter_mut() {
            bank.regs.fill(0);
            bank.sregs.fill(0);
            bank.debug = DebugRegs::default();
        }
        let frame = capture(&src, 2, GEN).unwrap();
        let blocked = AtomicBool::new(false);
        restore(&dst, 2, GEN, &frame, &blocked).unwrap();
        assert!(blocked.load(Ordering::Acquire));
        assert_eq!(capture(&dst, 2, GEN).unwrap(), frame);
        assert!(src.banks == dst.banks);
        assert_eq!(
            restore(&dst, 2, GEN, &frame, &blocked),
            Err(RegisterError::DestinationUsed)
        );
        assert_eq!(dst.writes.get(), 2);
    }

    #[test]
    fn v2_debug_words_have_fixed_order_and_width_on_each_cpu() {
        let frame = capture(&Mock::new(), 2, GEN).unwrap();
        assert_eq!(&frame[8..12], &2u32.to_le_bytes());
        let records = &frame[frame.len() - 2 * RECORD..];
        for (i, rec) in records.chunks_exact(RECORD).enumerate() {
            let id = i as u64;
            let fields = [
                0xffff_8000_0000_0010 + id,
                0x2000 + id,
                0x3000 + id,
                0x4000 + id,
                0xffff_0ff0 + id,
                0x400 + id,
            ];
            let expected: Vec<_> = fields.into_iter().flat_map(u64::to_le_bytes).collect();
            assert_eq!(&rec[4 + 144 + 312..], expected);
        }
    }

    #[test]
    fn v1_missing_bank_and_invalid_last_cpu_fail_before_any_set() {
        let io = Mock::new();
        let blocked = AtomicBool::new(false);
        let frame = capture(&io, 2, GEN).unwrap();
        let start = frame.len() - 2 * RECORD;
        let mut old = frame[..start].to_vec();
        for rec in frame[start..].chunks_exact(RECORD) {
            old.extend_from_slice(&rec[..RECORD - DEBUG_BYTES]);
        }
        assert_eq!(
            restore(&io, 2, GEN, &old, &blocked),
            Err(RegisterError::Malformed)
        );
        old[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            restore(&io, 2, GEN, &old, &blocked),
            Err(RegisterError::Version)
        );
        for offset in [32, 40] {
            let mut corrupted = frame.clone();
            corrupted[frame.len() - DEBUG_BYTES + offset + 4] = 1;
            assert_eq!(
                restore(&io, 2, GEN, &corrupted, &blocked),
                Err(RegisterError::Malformed)
            );
        }
        assert_eq!(io.writes.get(), 0);
        assert!(!blocked.load(Ordering::Acquire));
    }

    #[test]
    fn debug_support_and_reserved_state_are_mandatory_checks() {
        let frame = capture(&Mock::new(), 2, GEN).unwrap();
        let blocked = AtomicBool::new(false);
        for rc in [0, -5] {
            let mut io = Mock::new();
            io.debug_cap = rc;
            assert_eq!(
                capture(&io, 2, GEN),
                Err(RegisterError::DebugCapability(rc))
            );
            assert_eq!(
                restore(&io, 2, GEN, &frame, &blocked),
                Err(RegisterError::DebugCapability(rc))
            );
            assert_eq!(io.writes.get(), 0);
            assert!(!blocked.load(Ordering::Acquire));
        }
        let io = Mock::new();
        io.banks.borrow_mut()[1].debug.flags = 1;
        assert_eq!(capture(&io, 2, GEN), Err(RegisterError::Incompatible));
        io.banks.borrow_mut()[1].debug.flags = 0;
        io.banks.borrow_mut()[1].debug.reserved[8] = 42;
        assert_eq!(capture(&io, 2, GEN), Err(RegisterError::Incompatible));
    }

    #[test]
    fn debug_ioctl_errors_and_readback_mismatch_never_allow_resume() {
        let frame = capture(&Mock::new(), 2, GEN).unwrap();
        for operation in [Some("GET_DEBUGREGS"), Some("SET_DEBUGREGS"), None] {
            let mut io = Mock::new();
            io.debug_error = operation;
            io.debug_mismatch = operation.is_none();
            let blocked = AtomicBool::new(false);
            if operation == Some("GET_DEBUGREGS") {
                assert!(matches!(
                    capture(&io, 2, GEN),
                    Err(RegisterError::Ioctl {
                        cpu: 1,
                        operation: "GET_DEBUGREGS",
                        ..
                    })
                ));
            }
            let err = restore(&io, 2, GEN, &frame, &blocked).unwrap_err();
            match operation {
                Some(op) => {
                    assert!(matches!(err,RegisterError::Ioctl{cpu:1,operation,..} if operation==op))
                }
                None => assert_eq!(err, RegisterError::Readback(1)),
            }
            assert!(blocked.load(Ordering::Acquire));
            assert_eq!(
                restore(&io, 2, GEN, &frame, &blocked),
                Err(RegisterError::DestinationUsed)
            );
        }
    }

    #[test]
    fn preflight_checks_even_the_last_cpu_before_any_set() {
        let io = Mock::new();
        let frame = capture(&io, 2, GEN).unwrap();
        let second = frame.len() - RECORD;
        let blocked = AtomicBool::new(false);
        for (i, error) in [
            (0, RegisterError::Version),
            (8, RegisterError::Version),
            (12, RegisterError::Generation),
            (28, RegisterError::Generation),
            (36, RegisterError::Generation),
            (44, RegisterError::Incompatible),
            (48, RegisterError::Incompatible),
            (second - RECORD - 1, RegisterError::Incompatible),
            (second, RegisterError::Topology),
            (
                second + 4 + REGS + offset_of!(KvmSregs, cr8) + 1,
                RegisterError::Malformed,
            ),
            (
                second + 4 + REGS + offset_of!(KvmSegment, _padding),
                RegisterError::Malformed,
            ),
        ] {
            let mut bad = frame.clone();
            bad[i] ^= 1;
            assert_eq!(restore(&io, 2, GEN, &bad, &blocked), Err(error));
        }
        for end in 0..frame.len() {
            assert!(restore(&io, 2, GEN, &frame[..end], &blocked).is_err());
        }
        let mut extra = frame;
        extra.push(0);
        assert_eq!(
            restore(&io, 2, GEN, &extra, &blocked),
            Err(RegisterError::Malformed)
        );
        assert_eq!(io.writes.get(), 0);
        assert!(!blocked.load(Ordering::Acquire));
    }

    #[test]
    fn partial_set_and_readback_disagreement_are_terminal() {
        let frame = capture(&Mock::new(), 2, GEN).unwrap();
        for mismatch in [false, true] {
            let mut io = Mock::new();
            io.mismatch = mismatch;
            if !mismatch {
                io.fail = Some(1);
            }
            let blocked = AtomicBool::new(false);
            let error = restore(&io, 2, GEN, &frame, &blocked).unwrap_err();
            if mismatch {
                assert_eq!(error, RegisterError::Readback(1));
            } else {
                assert!(matches!(
                    error,
                    RegisterError::Ioctl {
                        cpu: 1,
                        rc: -22,
                        ..
                    }
                ));
            }
            assert!(blocked.load(Ordering::Acquire));
            assert_eq!(
                restore(&io, 2, GEN, &frame, &blocked),
                Err(RegisterError::DestinationUsed)
            );
        }
    }

    /// Explicit local test only. One disposable VM, no disks, networking,
    /// firmware or guest execution. Absence of KVM is a failure when selected.
    #[test]
    #[ignore = "requires exclusive local test access to /dev/kvm"]
    fn kvm_paused_register_roundtrip() {
        use crate::backend::VmBackend;
        use crate::ffi;
        use crate::runtime::{NullEventHandler, VmRuntime, VmRuntimeConfig};
        use std::time::Duration;

        struct Fixture(u64, Option<VmRuntime>);
        impl Drop for Fixture {
            fn drop(&mut self) {
                if let Some(rt) = self.1.take() {
                    rt.request_stop();
                    rt.wait();
                }
                ffi::corevm_destroy(self.0);
            }
        }

        let handle = ffi::corevm_create(16);
        assert_ne!(
            handle, 0,
            "cannot create disposable VM, check /dev/kvm access and KVM support"
        );
        let mut fixture = Fixture(handle, None);
        assert_eq!(ffi::corevm_set_cpu_count(handle, 2), 0);
        for id in 0..2 {
            assert_eq!(ffi::corevm_create_vcpu(handle, id), 0);
        }
        let rt = fixture.1.insert(VmRuntime::new(
            VmRuntimeConfig {
                handle,
                num_cpus: 2,
                ..Default::default()
            },
            NullEventHandler,
        ));
        let control = rt.control_handle();
        control.request_pause();
        rt.start();
        let pause = control.pause_vcpus(Duration::from_secs(5)).unwrap();
        let backend = &mut ffi::get_vm(handle).unwrap().backend;
        let original = backend.capture_registers(&pause, GEN).unwrap();
        for id in 0..2 {
            let mut bank = backend.read(id).unwrap();
            bank.regs[offset_of!(KvmRegs, rax)] = 0x41 + id as u8;
            bank.regs[offset_of!(KvmRegs, rbp)] = 0x52;
            bank.regs[offset_of!(KvmRegs, rsp)] = 0x63;
            bank.sregs[offset_of!(KvmSregs, cr2)] = 0x74;
            bank.sregs[offset_of!(KvmSregs, cr8)] = 5 + id as u8;
            // Keep hardware breakpoints disabled while changing their addresses.
            bank.debug.db = [0x1000 + u64::from(id), 0x2000, 0x3000, 0x4000];
            backend.write(id, &bank).unwrap();
            assert!(backend.read(id).unwrap() == bank);
        }
        let changed = backend.capture_registers(&pause, GEN).unwrap();
        assert_ne!(original, changed);
        let mut incompatible = original.clone();
        incompatible[8] ^= 1;
        assert_eq!(
            backend.restore_registers_only(&pause, GEN, &incompatible),
            Err(RegisterError::Version)
        );
        assert_eq!(backend.capture_registers(&pause, GEN).unwrap(), changed);
        backend
            .restore_registers_only(&pause, GEN, &original)
            .unwrap();
        assert_eq!(capture(backend, 2, GEN).unwrap(), original);
        assert_eq!(
            backend.capture_registers(&pause, GEN),
            Err(RegisterError::DestinationUsed)
        );
        assert!(backend.register_import.load(Ordering::Acquire));
        assert!(matches!(
            backend.run_vcpu(0),
            Err(crate::backend::VmError::BackendErrorCtx(
                -1,
                "incomplete register-only restore"
            ))
        ));
        assert!(crate::checkpoint::require_native_checkpoint().is_err());
    }
}
