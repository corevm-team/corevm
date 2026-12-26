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
    let banks = prepare(io, count, g, frame)?;
    latch(blocked)?;
    install(io, banks)
}

pub(crate) struct Prepared(Vec<Bank>);

fn prepare(io: &impl RegisterIo, count: u32, g: Generation, frame: &[u8]) -> Result<Prepared> {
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
    Ok(Prepared(banks))
}

pub(crate) fn latch(blocked: &AtomicBool) -> Result<()> {
    // KVM does not provide an atomic group SET. Latch before the first
    // mutation, including failures, and never retry on a partially set VM.
    if blocked.swap(true, Ordering::AcqRel) {
        return Err(RegisterError::DestinationUsed);
    }
    Ok(())
}

fn install(io: &impl RegisterIo, Prepared(banks): Prepared) -> Result<()> {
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
        if boundary == RunBoundary::Incomplete {
            return Err(RegisterError::IncompleteExit(id as u32));
        }
        if destination && boundary != RunBoundary::Fresh {
            return Err(RegisterError::DestinationUsed);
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

    // These helpers are only for a compound operation inside with_parked.
    pub(crate) fn capture_parked(&self, g: Generation) -> Result<Vec<u8>> {
        self.check_banks(false)?;
        capture(self, self.cpu_count, g)
    }

    pub(crate) fn prepare_parked(&self, g: Generation, frame: &[u8]) -> Result<Prepared> {
        self.check_banks(true)?;
        prepare(self, self.cpu_count, g, frame)
    }

    pub(crate) fn install_parked(&self, banks: Prepared) -> Result<()> {
        install(self, banks)
    }

    /// Capture REGS, SREGS and DEBUGREGS for every parked vCPU. No implicit re-entry
    /// is attempted to complete pending IO/MMIO exits.
    pub fn capture_registers(&self, pause: &VcpuPause, generation: Generation) -> Result<Vec<u8>> {
        pause
            .with_parked(&self.register_import, self.cpu_count, || {
                self.capture_parked(generation)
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
    fn cancelled_reentry_cannot_complete_pending_device_exits() {
        use crate::backend::kvm::{slots, KVM_EXIT_HLT, KVM_EXIT_IO, KVM_EXIT_MMIO};
        use std::sync::atomic::AtomicU8;
        use RunBoundary::*;
        let frame = capture(&Mock::new(), 2, GEN).unwrap();
        for exit in [KVM_EXIT_IO, KVM_EXIT_MMIO] {
            let io = Mock::new();
            let blocked = AtomicBool::new(false);
            let mut last = Fresh.after_run(Ok(exit));
            let kick = AtomicU8::new(0);
            let runner = slots::Runner::default();
            for _ in 0..2 {
                let rc = std::thread::scope(|scope| {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let flag = &kick;
                    scope.spawn(move || {
                        rx.recv().unwrap();
                        // Model the immediate_exit store without a host signal.
                        flag.store(1, Ordering::Release);
                    });
                    runner.run(0, &kick, || {
                        tx.send(()).unwrap();
                        while kick.load(Ordering::Acquire) == 0 {
                            std::thread::yield_now();
                        }
                        -4
                    })
                });
                last = last.after_run(Err(rc));
                for destination in [false, true] {
                    let result = check_banks(2, [Some(Fresh), Some(last)].into_iter(), destination)
                        .and_then(|_| restore(&io, 2, GEN, &frame, &blocked));
                    assert_eq!(result, Err(RegisterError::IncompleteExit(1)));
                }
                assert_eq!(io.writes.get(), 0);
                assert!(!blocked.load(Ordering::Acquire));
            }
            // A second device exit supersedes the first, but still needs
            // completion. Only a positive known-complete exit clears it.
            last = last.after_run(Ok(KVM_EXIT_MMIO));
            assert!(last == Incomplete);
            last = last.after_run(Ok(KVM_EXIT_HLT));
            assert_eq!(
                check_banks(2, [Some(Fresh), Some(last)].into_iter(), false),
                Ok(())
            );
            assert_eq!(
                check_banks(2, [Some(Fresh), Some(last)].into_iter(), true),
                Err(RegisterError::DestinationUsed)
            );
        }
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

    static EXCLUSIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// One vCPU in reset real mode. OUT stops each round in userspace.
    /// No BIOS, disk, host port forwarding or runtime thread.
    #[test]
    #[ignore = "requires exclusive local test access to /dev/kvm"]
    fn kvm_guest_dirty_pages() {
        use crate::backend::{VmBackend, VmExitReason};
        let _guard = EXCLUSIVE.lock().unwrap();
        let mut vm = crate::vm::Vm::new(16).unwrap();
        vm.create_vcpu(0).unwrap();
        let mut s = vm.backend.get_vcpu_sregs(0).unwrap();
        s.cs.base = 0;
        s.cs.selector = 0;
        assert_eq!(s.cs.db, 0);
        assert_eq!(s.ds.base, 0);
        assert_eq!(s.cr0 & 1, 0);
        vm.backend.set_vcpu_sregs(0, &s).unwrap();
        let mut regs = vm.backend.get_vcpu_regs(0).unwrap();
        regs.rip = 0x1000;
        regs.rflags = 2;
        vm.backend.set_vcpu_regs(0, &regs).unwrap();
        let code = [
            0xb0, 0x19, 0xe6, 0xe9, // MOV AL,19h / OUT E9h,AL (no store)
            0xb0, 0x51, 0xa2, 0x01, 0x30, 0xe6,
            0xe9, // MOV AL,51h / MOV [3001h],AL / OUT E9h,AL
            0xb0, 0x72, 0xa2, 0x01, 0x50, 0xe6, 0xe9, // repeat on a different page
        ];
        vm.memory.ram_mut().as_mut_slice()[0x1000..0x1000 + code.len()].copy_from_slice(&code);
        vm.backend.set_dirty_logging(0, true).unwrap();
        let clean = vec![0u64; 64];
        assert_eq!(vm.backend.take_dirty_log(0).unwrap(), clean);
        // Isolate the first instruction fetch on the very same code page.
        // No store, stack, interrupt or emulated device touches guest RAM.
        let mut reference = vm.memory.ram().as_slice().to_vec();
        let exit = vm.backend.run_vcpu(0).unwrap();
        assert!(
            matches!(
                exit,
                VmExitReason::IoOut {
                    port: 0xe9,
                    size: 1,
                    count: 1,
                    data: 0x19
                }
            ),
            "{exit:?}"
        );
        assert_eq!(
            vm.backend.check_banks(false),
            Err(RegisterError::IncompleteExit(0))
        );
        assert!(
            vm.memory.ram().as_slice() == reference,
            "warm-up changed guest RAM"
        );
        let warmup = vm.backend.take_dirty_log(0).unwrap();
        eprintln!("KVM fetch-only dirty mask {:#x}", warmup[0]);
        let mut fetch_only = clean.clone();
        fetch_only[0] = 1 << 1;
        assert!(
            warmup == clean || warmup == fetch_only,
            "unexpected warm-up bitmap {warmup:?}"
        );
        assert_eq!(vm.backend.take_dirty_log(0).unwrap(), clean);
        // A userspace write must not be mistaken for a guest write.
        vm.memory.ram_mut().as_mut_slice()[0x7001] = 0x99;
        assert_eq!(vm.backend.take_dirty_log(0).unwrap(), clean);
        reference[0x7001] = 0x99;
        for (page, byte) in [(3usize, 0x51u8), (5, 0x72)] {
            let addr = page * 4096 + 1;
            assert_eq!(vm.memory.ram().as_slice()[addr], 0);
            let exit = vm.backend.run_vcpu(0).unwrap();
            assert!(
                matches!(exit,VmExitReason::IoOut{port:0xe9,size:1,count:1,data} if data==u32::from(byte)),
                "{exit:?}"
            );
            assert_eq!(vm.memory.ram().as_slice()[addr], byte);
            reference[addr] = byte;
            assert!(
                vm.memory.ram().as_slice() == reference,
                "unexpected guest changes in round {page}"
            );
            let mut expected = clean.clone();
            expected[0] = 1 << page;
            let observed = vm.backend.take_dirty_log(0).unwrap();
            eprintln!("KVM store page {page} dirty mask {:#x}", observed[0]);
            assert_eq!(observed[0] & (1 << 7), 0, "host-only page");
            assert_eq!(observed, expected);
            assert_eq!(vm.backend.take_dirty_log(0).unwrap(), clean);
            // An OUT still needs re-entry. Never turn this exit into a
            // checkpoint boundary merely because dirty logging succeeded.
            assert_eq!(
                vm.backend.check_banks(false),
                Err(RegisterError::IncompleteExit(0))
            );
        }
        vm.backend.set_dirty_logging(0, false).unwrap();
    }

    fn with_test_vm(devices: bool, test: impl FnOnce(u64, &VcpuPause)) {
        let _guard = EXCLUSIVE.lock().unwrap();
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
        if devices {
            ffi::get_vm(handle).unwrap().setup_standard_devices();
        }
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
        let token = ffi::prestart_generation(handle).unwrap();
        assert_eq!(
            rt.start_for_generation(token.wrapping_add(1)),
            Err(ffi::PrestartError::StaleGeneration)
        );
        rt.start_for_generation(token).unwrap();
        let pause = control.pause_vcpus(Duration::from_secs(5)).unwrap();
        assert_eq!(
            ffi::prestart_generation(handle),
            Err(ffi::PrestartError::Busy)
        );
        assert_eq!(ffi::corevm_destroy_vcpu(handle, 1), -1);
        assert_eq!(ffi::corevm_setup_virtio_gpu(handle, 16), -1);
        test(handle, &pause);
    }

    /// One disposable VM. Never call KVM_RUN to execute instructions.
    #[test]
    #[ignore = "requires exclusive local test access to /dev/kvm"]
    fn kvm_paused_components_roundtrip() {
        use crate::checkpoint::{ComponentError, RamMirror, SerialError};
        with_test_vm(true, |handle, pause| {
            use crate::ffi::{get_vm, PrestartError};
            let mut mirror = RamMirror::new_registered(pause, GEN.stream).unwrap();
            let mut vm = get_vm(handle).unwrap();
            assert!(matches!(
                mirror.capture_registered(pause),
                Err(ComponentError::Registry(PrestartError::Busy))
            ));
            vm.backend.set_dirty_logging(0, true).unwrap();
            let base = mirror.capture_ram(&vm).unwrap();
            mirror.apply_ram(&base).unwrap();
            vm.memory.ram_mut().as_mut_slice()[4097] = 0xa5;
            vm.serial().unwrap().send_input(b"COM1");
            let rtc = vm.cmos_mut().unwrap();
            rtc.data[11] |= 0x40;
            assert!(rtc.advance(63));
            vm.ps2().unwrap().key_press(0x1e);
            vm.pending_mouse.get_mut().unwrap().push((-3, 2, 1, -1));
            let input = crate::runtime::InputEvent::Ps2KeyRelease(0x1e);
            pause.inputs().unwrap().push(input.clone());
            // Userspace writes must survive even without a KVM dirty bit.
            assert_eq!(vm.backend.take_dirty_log(0).unwrap().len(), 64);
            vm.backend.set_dirty_logging(0, false).unwrap();
            drop(vm);
            let mut frame = mirror.capture_registered(pause).unwrap();
            let mut vm = get_vm(handle).unwrap();
            assert!(frame.ram.len() < 8192);
            vm.memory.ram_mut().as_mut_slice()[4097] = 0;
            *vm.serial().unwrap() = crate::devices::serial::Serial::new();
            *vm.cmos_mut().unwrap() = crate::devices::cmos::Cmos::new(16 << 20);
            *vm.ps2().unwrap() = crate::devices::ps2::Ps2Controller::new();
            drop(vm);
            for _ in 0..2 {
                assert_eq!(
                    mirror.restore_registered_only(pause, &frame),
                    Err(ComponentError::DestinationInputPending)
                );
                assert_eq!(mirror.sequence(), 1);
                get_vm(handle)
                    .unwrap()
                    .pending_mouse
                    .get_mut()
                    .unwrap()
                    .clear();
            }
            pause.inputs().unwrap().clear();
            frame.ps2[8] ^= 1;
            assert_eq!(
                mirror.restore_registered_only(pause, &frame),
                Err(ComponentError::Ps2(
                    crate::checkpoint::ComponentDataError::Version
                ))
            );
            frame.ps2[8] ^= 1;
            frame.com1[8] ^= 1;
            assert_eq!(
                mirror.restore_registered_only(pause, &frame),
                Err(ComponentError::Serial(SerialError::Version))
            );
            assert_eq!(mirror.sequence(), 1);
            let mut vm = get_vm(handle).unwrap();
            assert_eq!(vm.memory.ram().as_slice()[4097], 0);
            assert!(vm.serial().unwrap().input.is_empty());
            frame.com1[8] ^= 1;
            let mut bank = vm.backend.read(1).unwrap();
            bank.regs[offset_of!(KvmRegs, rax)] ^= 0x40;
            vm.backend.write(1, &bank).unwrap();
            drop(vm);
            frame.ahci_binding[8] ^= 1;
            assert_eq!(
                mirror.restore_registered_only(pause, &frame),
                Err(ComponentError::Binding(
                    crate::checkpoint::BindingError::Version
                ))
            );
            assert_eq!(mirror.sequence(), 1);
            frame.ahci_binding[8] ^= 1;
            mirror.restore_registered_only(pause, &frame).unwrap();
            let mut vm = get_vm(handle).unwrap();
            assert_eq!(mirror.sequence(), 2);
            assert_eq!(vm.memory.ram().as_slice()[4097], 0xa5);
            assert_eq!(vm.serial().unwrap().input, b"COM1".as_slice());
            assert_eq!(
                crate::io::IoHandler::read(vm.ps2().unwrap(), 0x60, 1).unwrap(),
                0x1e
            );
            assert_eq!(
                vm.pending_mouse.get_mut().unwrap().as_slice(),
                [(-3, 2, 1, -1)]
            );
            assert_eq!(pause.inputs().unwrap().as_slice(), [input]);
            let rtc = vm.cmos_mut().unwrap();
            rtc.index = 12;
            assert_eq!(crate::io::IoHandler::read(rtc, 0x71, 1).unwrap(), 0xc0);
            assert!(rtc.advance(1));
            assert_eq!(
                capture(
                    &vm.backend,
                    2,
                    Generation {
                        stream: GEN.stream,
                        sequence: 2
                    }
                )
                .unwrap(),
                frame.registers
            );
            assert!(vm.backend.register_import.load(Ordering::Acquire));
            assert!(crate::checkpoint::require_native_checkpoint().is_err());
        });
    }

    /// Explicit local test only. One disposable VM, no disks, networking,
    /// firmware or guest execution. Absence of KVM is a failure when selected.
    #[test]
    #[ignore = "requires exclusive local test access to /dev/kvm"]
    fn kvm_paused_register_roundtrip() {
        use crate::backend::VmBackend;
        with_test_vm(false, |handle, pause| {
            let mut vm = crate::ffi::get_vm(handle).unwrap();
            let backend = &mut vm.backend;
            let original = backend.capture_registers(pause, GEN).unwrap();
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
            let changed = backend.capture_registers(pause, GEN).unwrap();
            assert_ne!(original, changed);
            let mut incompatible = original.clone();
            incompatible[8] ^= 1;
            assert_eq!(
                backend.restore_registers_only(pause, GEN, &incompatible),
                Err(RegisterError::Version)
            );
            assert_eq!(backend.capture_registers(pause, GEN).unwrap(), changed);
            backend
                .restore_registers_only(pause, GEN, &original)
                .unwrap();
            assert_eq!(capture(backend, 2, GEN).unwrap(), original);
            assert_eq!(
                backend.capture_registers(pause, GEN),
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
        });
    }
}
