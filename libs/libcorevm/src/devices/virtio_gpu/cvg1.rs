//! Private CoreVM 64x64 RGBA operation on the VirtIO GPU control queue.
//! No contexts, fences, guest code, handles, host paths or physical addresses
//! cross the renderer boundary. Host setup and quotas belong to the backend.
use super::{
    VirtioGpu, VIRTIO_F_VERSION_1, VIRTIO_GPU_CMD_GET_CAPSET, VIRTIO_GPU_CMD_GET_CAPSET_INFO,
    VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER as INVALID, VIRTIO_GPU_RESP_ERR_UNSPEC as FAILED,
    VIRTIO_GPU_RESP_OK_CAPSET, VIRTIO_GPU_RESP_OK_CAPSET_INFO, VIRTIO_STATUS_DRIVER_OK,
    VIRTIO_STATUS_FEATURES_OK,
};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

pub const FEATURE: u64 = 1 << 23;
pub const CAPSET: u32 = u32::from_le_bytes(*b"CVG1");
pub const VERSION: u32 = 1;
pub const SUBMIT: u32 = 0xc001;
pub const OK: u32 = 0xc101;
const SIDE: u32 = 64;
pub const FRAME_BYTES: usize = (SIDE * SIDE * 4) as usize;
pub const REQUEST_BYTES: usize = 4 + FRAME_BYTES;
const HEADER: usize = 24;
/// Read-only device config following the four standard virtio_gpu_config words.
/// The first 16 bytes are also the exact payload of GET_CAPSET.
pub const PROBE_OFFSET: u64 = 0x10;
pub const PROBE_BYTES: usize = 32;
const CAPSET_BYTES: usize = 16;

fn probe() -> [u8; PROBE_BYTES] {
    let mut bytes = [0; PROBE_BYTES];
    for (word, value) in bytes.chunks_exact_mut(4).zip([
        CAPSET,
        SIDE | (SIDE << 16),
        REQUEST_BYTES as u32,
        FRAME_BYTES as u32,
        VERSION,
        HEADER as u32,
        SUBMIT,
        OK,
    ]) {
        word.copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Busy,
    Unavailable,
}

/// Dedicated FIFO for one host-authorized VM session. Implementations must
/// be nonblocking and unbuffered. Return WouldBlock when no progress is
/// possible. The host chooses the adapter, accounting and independent limits.
trait Backend: Read + Write + Send {
    fn available(&self) -> bool;
}

#[cfg(feature = "linux")]
impl Backend for std::os::unix::net::UnixStream {
    fn available(&self) -> bool {
        use std::os::fd::AsRawFd;
        let mut p = libc::pollfd {
            fd: self.as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // Check for hangup/errors without consuming reply data.
        unsafe { libc::poll(&mut p, 1, 0) == 0 }
    }
}

struct Pending {
    head: u16,
    output: Vec<(u64, u32)>,
    request: Box<[u8; REQUEST_BYTES]>,
    sent: usize,
    // One extra byte detects overlong replies without reading an unbounded stream.
    pixels: Vec<u8>,
    received: usize,
    deadline: Instant,
}

fn idle(backend: &mut dyn Backend) -> bool {
    matches!(backend.read(&mut [0]), Err(e) if e.kind()==io::ErrorKind::WouldBlock)
}

impl Pending {
    // At most one partial write and one partial reply per poll. A partial
    // transaction must never be replayed on this or another session.
    fn advance(&mut self, backend: &mut dyn Backend) -> Result<bool, Error> {
        fn progress(result: io::Result<usize>, capacity: usize) -> Result<usize, Error> {
            match result {
                Ok(n) if n > 0 && n <= capacity => Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    Ok(0)
                }
                _ => Err(Error::Unavailable),
            }
        }
        if self.sent < REQUEST_BYTES {
            let buf = &self.request[self.sent..];
            self.sent += progress(backend.write_vectored(&[io::IoSlice::new(buf)]), buf.len())?;
            if self.sent < REQUEST_BYTES {
                return Ok(false);
            }
        }
        let buf = &mut self.pixels[self.received..];
        self.received += progress(backend.read(buf), buf.len())?;
        match self.received {
            FRAME_BYTES => Ok(true),
            n if n < FRAME_BYTES => Ok(false),
            _ => Err(Error::Unavailable),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointBlocker {
    Pending,
    Session,
    CompletionUnknown,
}

#[derive(Default)]
pub(super) struct Transport {
    uncertain: bool,
    backend: Option<Box<dyn Backend>>,
    pending: Option<Pending>,
}

impl Transport {
    pub(super) fn available(&self) -> bool {
        self.backend.as_ref().is_some_and(|b| b.available())
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn reset(&mut self) {
        // A reset cannot prove that an outstanding job stopped on the host.
        if self.pending() || !self.available() {
            self.disconnect();
            self.pending = None;
        }
    }

    fn disconnect(&mut self) {
        self.uncertain |= self.pending.as_ref().is_some_and(|p| p.sent != 0);
        self.backend = None;
    }
}

impl VirtioGpu {
    /// Serialize with queue processing. The next poll returns an error to
    /// the guest for a pending chain. Device reset discards the chain instead.
    pub fn abort_cvg1(&mut self) -> bool {
        if self.cvg1.backend.is_none() {
            return false;
        }
        self.fail_cvg1();
        true
    }

    /// The worker has no drain acknowledgement or migratable session state.
    /// Once dispatched work loses its reply, even reset cannot prove quiescence.
    pub fn cvg1_checkpoint_blocker(&self) -> Option<CheckpointBlocker> {
        if self.cvg1.pending() {
            Some(CheckpointBlocker::Pending)
        } else if self.cvg1.uncertain {
            Some(CheckpointBlocker::CompletionUnknown)
        } else {
            self.cvg1
                .backend
                .as_ref()
                .map(|_| CheckpointBlocker::Session)
        }
    }

    /// Bind an already accepted, authenticated worker socket. No listener,
    /// guest-selected endpoint, process spawning or adapter probing here.
    #[cfg(feature = "linux")]
    pub fn attach_cvg1_stream(
        &mut self,
        stream: std::os::unix::net::UnixStream,
    ) -> Result<(), Error> {
        stream
            .set_nonblocking(true)
            .map_err(|_| Error::Unavailable)?;
        self.attach_cvg1(Box::new(stream))
    }

    /// Attach a host-provided nonblocking transport before negotiation.
    fn attach_cvg1(&mut self, mut backend: Box<dyn Backend>) -> Result<(), Error> {
        if self.status != 0 || self.cvg1.backend.is_some() {
            return Err(Error::Busy);
        }
        if !backend.available() || !idle(backend.as_mut()) {
            return Err(Error::Unavailable);
        }
        self.cvg1.backend = Some(backend);
        Ok(())
    }

    fn cvg1_negotiated(&self) -> bool {
        let status = super::VIRTIO_STATUS_ACKNOWLEDGE
            | super::VIRTIO_STATUS_DRIVER
            | VIRTIO_STATUS_FEATURES_OK;
        let features = FEATURE | VIRTIO_F_VERSION_1;
        self.status & (status | super::VIRTIO_STATUS_FAILED) == status
            && self.driver_features & features == features
    }

    pub(super) fn cvg1_enabled(&self) -> bool {
        self.status & VIRTIO_STATUS_DRIVER_OK != 0
            && self.cvg1_negotiated()
            && self.cvg1.available()
    }

    // Linux probes device configuration before setting DRIVER_OK. No
    // virtqueue, DMA, renderer command or guest-selected policy is involved.
    pub(super) fn read_cvg1_probe(&mut self, offset: u64, size: u8) -> u64 {
        if !matches!(size, 1 | 2 | 4 | 8)
            || offset % u64::from(size) != 0
            || offset >= PROBE_BYTES as u64
            || !self.cvg1_negotiated()
        {
            return 0;
        }
        if !self.cvg1.available() {
            // Invalidate a multi-byte read if the worker vanishes mid-probe.
            self.fail_cvg1();
            return 0;
        }
        let mut value = [0; 8];
        let start = offset as usize;
        value[..size as usize].copy_from_slice(&probe()[start..start + size as usize]);
        u64::from_le_bytes(value)
    }

    fn fail_cvg1(&mut self) {
        if self.cvg1.backend.is_none() {
            return;
        }
        self.cvg1.disconnect();
        self.config_generation = self.config_generation.wrapping_add(1);
        self.isr_status |= 2;
        self.irq_pending = true;
    }

    // Reject overlapping writable buffers and queue metadata. The readable
    // request has already been copied. No backend submission before preflight.
    fn cvg1_capacity(&self, output: &[(u64, u32)]) -> Option<usize> {
        let q = &self.queues[0];
        let n = u64::from(q.size);
        let rings = [
            (q.desc_addr, 16 * n),
            (q.avail_addr, 6 + 2 * n),
            (q.used_addr, 6 + 8 * n),
        ];
        let mut total = 0usize;
        for (i, &(addr, len)) in output.iter().enumerate() {
            let end = addr.checked_add(u64::from(len))?;
            if !self.valid_dma(addr, len as usize) || len == 0 {
                return None;
            }
            let overlap =
                |(other, size): (u64, u64)| other < end && addr < other.saturating_add(size);
            if rings.into_iter().any(overlap)
                || output[..i].iter().any(|&(a, l)| overlap((a, l.into())))
            {
                return None;
            }
            total = total.checked_add(len as usize)?;
        }
        Some(total)
    }

    pub(super) fn cvg1_command(
        &mut self,
        head: u16,
        op: u32,
        cmd: &[u8],
        output: Vec<(u64, u32)>,
    ) -> u32 {
        let Some(capacity) = self.cvg1_capacity(&output) else {
            return 0;
        };
        if capacity < HEADER {
            return 0;
        }
        let invalid = || self.write_response(&output, INVALID, &[]);
        if cmd.len() < HEADER || !self.cvg1_enabled() || cmd[4..HEADER].iter().any(|&v| v != 0) {
            return invalid();
        }
        let payload = &cmd[HEADER..];
        match op {
            VIRTIO_GPU_CMD_GET_CAPSET_INFO
                if payload == [0; 8] && capacity >= HEADER + CAPSET_BYTES =>
            {
                let mut info = [0u8; 16];
                info[..4].copy_from_slice(&CAPSET.to_le_bytes());
                info[4..8].copy_from_slice(&VERSION.to_le_bytes());
                info[8..12].copy_from_slice(&(CAPSET_BYTES as u32).to_le_bytes());
                self.write_response(&output, VIRTIO_GPU_RESP_OK_CAPSET_INFO, &info)
            }
            VIRTIO_GPU_CMD_GET_CAPSET
                if payload.len() == 8
                    && payload[..4] == CAPSET.to_le_bytes()
                    && payload[4..] == VERSION.to_le_bytes()
                    && capacity >= HEADER + CAPSET_BYTES =>
            {
                self.write_response(&output, VIRTIO_GPU_RESP_OK_CAPSET, &probe()[..CAPSET_BYTES])
            }
            SUBMIT
                if payload.len() == REQUEST_BYTES
                    && payload.starts_with(b"CVG1")
                    && capacity >= HEADER + FRAME_BYTES
                    && !self.cvg1.pending() =>
            {
                let Some(backend) = self.cvg1.backend.as_mut() else {
                    return 0;
                };
                if !idle(backend.as_mut()) {
                    self.fail_cvg1();
                    return self.write_response(&output, FAILED, &[]);
                }
                let request = Box::<[u8]>::from(payload).try_into().unwrap();
                self.cvg1.pending = Some(Pending {
                    head,
                    output,
                    request,
                    sent: 0,
                    pixels: vec![0; FRAME_BYTES + 1],
                    received: 0,
                    deadline: Instant::now() + DEADLINE,
                });
                0 // The used entry is deferred until poll_cvg1.
            }
            _ => invalid(),
        }
    }

    pub(super) fn poll_cvg1(&mut self, now: Instant) -> Option<(u16, u32)> {
        let enabled = self.cvg1_enabled();
        let p = self.cvg1.pending.as_mut()?;
        let result = match self.cvg1.backend.as_mut() {
            Some(backend) if enabled && now < p.deadline => p.advance(backend.as_mut()),
            _ => Err(Error::Unavailable),
        };
        if result == Ok(false) {
            return None;
        }
        if result.is_err() {
            self.fail_cvg1();
        }
        let p = self.cvg1.pending.take()?;
        let len = match result {
            Ok(true) => self.write_response(&p.output, OK, &p.pixels[..FRAME_BYTES]),
            _ => self.write_response(&p.output, FAILED, &[]),
        };
        Some((p.head, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::mmio::MmioHandler;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    const DESC: usize = 0x100;
    const AVAIL: usize = 0x300;
    const USED: usize = 0x400;
    const INPUT: usize = 0x1000;
    const OUTPUT: usize = 0x7000;
    const RESPONSE: usize = HEADER + FRAME_BYTES;

    #[derive(Default)]
    struct Io {
        sent: Vec<u8>,
        reply: VecDeque<u8>,
        fragment: usize,
        disconnected: bool,
        eof: bool,
        busy: bool,
    }
    #[derive(Clone, Default)]
    struct Peer(Arc<Mutex<Io>>);
    impl Backend for Peer {
        fn available(&self) -> bool {
            !self.0.lock().unwrap().disconnected
        }
    }
    impl Write for Peer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut s = self.0.lock().unwrap();
            if s.busy {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = if s.fragment == 0 {
                buf.len()
            } else {
                buf.len().min(s.fragment)
            };
            s.sent.extend(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Read for Peer {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut s = self.0.lock().unwrap();
            if s.reply.is_empty() && !s.eof {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = if s.fragment == 0 {
                buf.len()
            } else {
                buf.len().min(s.fragment)
            };
            s.reply.read(&mut buf[..n])
        }
    }

    struct Device {
        gpu: VirtioGpu,
        ram: Box<[u8]>,
        peer: Peer,
    }

    impl Device {
        fn new() -> Self {
            let mut ram = vec![0; 0xc000].into_boxed_slice();
            let mut gpu = VirtioGpu::with_framebuffer(Vec::new());
            gpu.guest_mem_ptr = ram.as_mut_ptr();
            gpu.guest_mem_len = ram.len();
            Self {
                gpu,
                ram,
                peer: Peer::default(),
            }
        }
        fn enabled() -> Self {
            let mut d = Self::new();
            d.gpu.attach_cvg1(Box::new(d.peer.clone())).unwrap();
            d.negotiate(FEATURE);
            d
        }
        fn negotiate(&mut self, features: u64) {
            for (reg, size, val) in [
                (0x14, 1, 3),
                (8, 4, 0),
                (12, 4, features),
                (8, 4, 1),
                (12, 4, 1),
                (0x14, 1, 11),
                (0x18, 2, 8),
                (0x20, 4, DESC as u64),
                (0x28, 4, AVAIL as u64),
                (0x30, 4, USED as u64),
                (0x1c, 2, 1),
                (0x14, 1, 15),
            ] {
                self.gpu.write(reg, size, val).unwrap();
            }
        }
        fn desc(&mut self, i: usize, addr: usize, len: usize, flags: u16) {
            let slot = &mut self.ram[DESC + i * 16..][..16];
            slot[..8].copy_from_slice(&(addr as u64).to_le_bytes());
            slot[8..12].copy_from_slice(&(len as u32).to_le_bytes());
            slot[12..14].copy_from_slice(&flags.to_le_bytes());
            slot[14..].copy_from_slice(&(i as u16 + 1).to_le_bytes());
        }
        fn submit(&mut self, op: u32, body: &[u8], capacity: usize) {
            self.ram[INPUT..INPUT + HEADER].fill(0);
            self.ram[INPUT..INPUT + 4].copy_from_slice(&op.to_le_bytes());
            self.ram[INPUT + HEADER..][..body.len()].copy_from_slice(body);
            self.ram[OUTPUT..].fill(0xaa);
            // Split both the opcode and response header across descriptors.
            self.desc(0, INPUT, 2, 1);
            self.desc(1, INPUT + 2, HEADER + body.len() - 2, 1);
            self.desc(2, OUTPUT, 9, 3);
            self.desc(3, OUTPUT + 9, capacity - 9, 2);
            let idx = self.ram[AVAIL + 2];
            self.ram[AVAIL + 4 + 2 * (idx as usize % 8)] = 0;
            self.ram[AVAIL + 2] += 1;
        }
        fn result(&self, op: u32, len: usize) {
            assert_eq!(self.ram[USED + 2], self.ram[AVAIL + 2]);
            let entry = USED + 4 + 8 * ((self.ram[USED + 2] - 1) as usize % 8);
            assert_eq!(&self.ram[entry..entry + 4], &[0; 4]);
            assert_eq!(&self.ram[entry + 4..entry + 8], &(len as u32).to_le_bytes());
            assert_eq!(&self.ram[OUTPUT..OUTPUT + 4], &op.to_le_bytes());
            assert_eq!(self.ram[OUTPUT + len], 0xaa);
            assert!(self.gpu.irq_pending);
        }
    }

    fn frame() -> Vec<u8> {
        let mut data = b"CVG1".to_vec();
        data.extend((0..FRAME_BYTES).map(|i| i as u8));
        data
    }

    #[test]
    fn linux_probe_follows_pci_caps_before_driver_ok() {
        let mut config = [0u8; 256];
        super::super::pci_capabilities(&mut config);
        assert_ne!(config[6] & 0x10, 0);
        let mut pos = config[0x34] as usize;
        let mut windows = Vec::new();
        for (kind, len) in [(1, 16), (2, 20), (3, 16), (4, 16)] {
            let cap = &config[pos..pos + len];
            assert_eq!(cap[0], 9);
            assert_eq!(cap[2..5], [len as u8, kind, 0]);
            let word = |i| u32::from_le_bytes(cap[i..i + 4].try_into().unwrap());
            windows.push((word(8), word(12)));
            if kind == 2 {
                assert_eq!(word(16), 0);
            }
            pos = cap[1] as usize;
        }
        assert_eq!(pos, 0);
        assert_eq!(windows, [(0, 64), (0x1000, 4), (0x2000, 4), (0x3000, 64)]);
        let base = windows[3].0 as u64 + 0x10;
        let mut d = Device::new();
        d.gpu.attach_cvg1(Box::new(d.peer.clone())).unwrap();
        d.gpu.write(0x14, 1, 0).unwrap();
        d.gpu.write(0x14, 1, 3).unwrap();
        assert_eq!(d.gpu.read(4, 4).unwrap() & (FEATURE | 1), FEATURE);
        for (sel, bits) in [(0, FEATURE), (1, 1)] {
            d.gpu.write(8, 4, sel).unwrap();
            d.gpu.write(12, 4, bits).unwrap();
        }
        assert_eq!(d.gpu.read(base, 4).unwrap(), 0);
        d.gpu.write(0x14, 1, 11).unwrap();
        assert_eq!(d.gpu.read(0x14, 1).unwrap(), 11);
        let expected = [
            0x31475643u32,
            0x00400040,
            16388,
            16384,
            1,
            24,
            0xc001,
            0xc101,
        ]
        .map(u32::to_le_bytes)
        .concat();
        for width in [1usize, 2, 4, 8] {
            let mut raw = Vec::new();
            for offset in (0..32).step_by(width) {
                let addr = base + offset as u64;
                d.gpu.write(addr, width as u8, u64::MAX).unwrap();
                let value = d.gpu.read(addr, width as u8).unwrap();
                raw.extend_from_slice(&value.to_le_bytes()[..width]);
            }
            assert_eq!(raw, expected);
        }
        assert_eq!(d.gpu.read(base + 31, 2).unwrap(), 0);
        assert_eq!(d.gpu.read(base + 32, 4).unwrap(), 0);
        assert_eq!(d.gpu.read(base, 3).unwrap(), 0);
        assert_eq!(d.gpu.read(0x300c, 4).unwrap(), 0);
        assert!(!d.gpu.cvg1_enabled());
        assert!(d.peer.0.lock().unwrap().sent.is_empty());
        assert!(!d.gpu.irq_pending);
        d.gpu.write(0x14, 1, 15).unwrap();
        assert!(d.gpu.cvg1_enabled());
        assert_eq!(d.gpu.read(0x300c, 4).unwrap(), 1);
        d.gpu.write(0x14, 1, 0).unwrap();
        assert_eq!(d.gpu.read(base, 4).unwrap(), 0);
    }

    #[test]
    fn private_probe_disappears_on_loss_or_incomplete_negotiation() {
        for (low, high, status) in [
            (0, 1, 11),
            (FEATURE, 0, 11),
            (FEATURE, 1, 8),
            (FEATURE, 1, 0x8b),
            (FEATURE | 1, 1, 11),
        ] {
            let mut d = Device::new();
            d.gpu.attach_cvg1(Box::new(d.peer.clone())).unwrap();
            for (reg, size, value) in [
                (0x14, 1, 3),
                (12, 4, low),
                (8, 4, 1),
                (12, 4, high),
                (0x14, 1, status),
            ] {
                d.gpu.write(reg, size, value).unwrap();
            }
            for off in 0..32 {
                assert_eq!(d.gpu.read(0x3010 + off, 1).unwrap(), 0);
            }
        }
        let mut d = Device::enabled();
        let gen = d.gpu.read(0x15, 1).unwrap();
        assert_eq!(d.gpu.read(0x3010, 1).unwrap(), b'C' as u64);
        d.peer.0.lock().unwrap().disconnected = true;
        for off in 0..32 {
            assert_eq!(d.gpu.read(0x3010 + off, 1).unwrap(), 0);
        }
        assert_eq!(d.gpu.read(0x15, 1).unwrap(), (gen + 1) & 255);
        assert_eq!(d.gpu.read(0x2000, 1).unwrap() & 2, 2);
        assert_eq!(d.gpu.read(4, 4).unwrap() & FEATURE, 0);
        assert_eq!(d.gpu.read(0x300c, 4).unwrap(), 0);
        assert!(d.peer.0.lock().unwrap().sent.is_empty());
    }

    #[test]
    fn only_a_ready_negotiated_backend_has_a_private_capset() {
        let mut d = Device::new();
        assert_eq!(d.gpu.read(4, 4).unwrap() & (FEATURE | 1), 0);
        d.peer.0.lock().unwrap().disconnected = true;
        assert_eq!(
            d.gpu.attach_cvg1(Box::new(d.peer.clone())),
            Err(Error::Unavailable)
        );
        d.negotiate(FEATURE);
        assert_eq!(d.gpu.status & VIRTIO_STATUS_FEATURES_OK, 0);
        d.gpu.write(0x14, 1, 0).unwrap();
        d.peer.0.lock().unwrap().disconnected = false;
        d.gpu.attach_cvg1(Box::new(d.peer.clone())).unwrap();
        assert_eq!(d.gpu.read(4, 4).unwrap() & (FEATURE | 1), FEATURE);
        d.negotiate(0);
        assert_eq!(d.gpu.read(0x300c, 4).unwrap(), 0);
        d.submit(SUBMIT, &frame(), RESPONSE);
        d.gpu.process();
        d.result(INVALID, HEADER);
        assert!(d.peer.0.lock().unwrap().sent.is_empty());
        d.submit(0x100, &[], 408);
        d.gpu.process();
        d.result(0x1101, 408);
    }

    #[test]
    fn private_capset_reports_exact_wire_sizes_and_refuses_virgl() {
        let mut d = Device::enabled();
        assert_eq!(d.gpu.read(0x300c, 4).unwrap(), 1);
        d.submit(VIRTIO_GPU_CMD_GET_CAPSET_INFO, &[0; 8], 40);
        d.gpu.process();
        d.result(VIRTIO_GPU_RESP_OK_CAPSET_INFO, 40);
        assert_eq!(
            &d.ram[OUTPUT + 24..OUTPUT + 40],
            b"CVG1\x01\0\0\0\x10\0\0\0\0\0\0\0"
        );
        for (id, version) in [(1, 1u32), (CAPSET, 2), (CAPSET, VERSION)] {
            d.submit(
                VIRTIO_GPU_CMD_GET_CAPSET,
                &[id.to_le_bytes(), version.to_le_bytes()].concat(),
                40,
            );
            d.gpu.process();
            if id == CAPSET && version == VERSION {
                d.result(VIRTIO_GPU_RESP_OK_CAPSET, 40);
                assert_eq!(
                    &d.ram[OUTPUT + 24..OUTPUT + 40],
                    b"CVG1\x40\0\x40\0\x04\x40\0\0\0\x40\0\0"
                );
            } else {
                d.result(INVALID, HEADER);
            }
        }
    }

    #[test]
    fn two_fifo_frames_partial_io_and_no_descriptor_reread() {
        let mut d = Device::enabled();
        for seq in 0..2 {
            let mut input = frame();
            input[4] = seq;
            d.submit(SUBMIT, &input, RESPONSE);
            d.gpu.process();
            d.peer.0.lock().unwrap().busy = true;
            d.gpu.process();
            d.ram[INPUT..INPUT + HEADER + REQUEST_BYTES].fill(0xff);
            d.ram[DESC..DESC + 64].fill(0xff);
            {
                let mut s = d.peer.0.lock().unwrap();
                assert!(s.sent.is_empty());
                s.busy = false;
                s.fragment = 509;
            }
            for _ in 0..40 {
                d.gpu.process();
            }
            assert_eq!(d.ram[USED + 2], seq);
            assert_eq!(d.ram[OUTPUT], 0xaa);
            let mut pixels = input[4..].to_vec();
            for px in pixels.chunks_exact_mut(4) {
                for b in &mut px[..3] {
                    *b ^= 0xff;
                }
            }
            {
                let mut s = d.peer.0.lock().unwrap();
                assert_eq!(s.sent, input);
                s.sent.clear();
                s.reply.extend(pixels.iter().copied());
            }
            for _ in 0..40 {
                d.gpu.process();
            }
            d.result(OK, RESPONSE);
            assert_eq!(&d.ram[OUTPUT + HEADER..OUTPUT + RESPONSE], pixels);
        }
    }

    #[test]
    fn malformed_payload_metadata_and_short_output_never_reach_backend() {
        let mut d = Device::enabled();
        for case in 0..5 {
            let mut data = frame();
            match case {
                0 => data[3] = b'2',
                1 => {
                    data.pop();
                }
                2 => data.push(0),
                _ => {}
            }
            d.submit(
                SUBMIT,
                &data,
                if case == 3 { RESPONSE - 1 } else { RESPONSE },
            );
            if case == 4 {
                d.ram[INPUT + 4] = 1;
            }
            d.gpu.process();
            d.result(INVALID, HEADER);
            assert!(!d.gpu.cvg1.pending());
        }
        assert!(d.peer.0.lock().unwrap().sent.is_empty());
    }

    #[test]
    fn malformed_chains_complete_without_dma_or_backend_io() {
        let mut d = Device::enabled();
        for case in 0..7 {
            d.submit(SUBMIT, &frame(), RESPONSE);
            match case {
                0 => d.desc(3, usize::MAX - 4, RESPONSE, 2),
                1 => d.desc(3, OUTPUT, RESPONSE, 2),
                2 => d.desc(3, DESC, RESPONSE, 2),
                3 => d.ram[DESC + 14] = 0,
                4 => d.ram[DESC + 14] = 8,
                5 => d.desc(0, INPUT, u32::MAX as usize, 1),
                _ => d.desc(3, OUTPUT + 9, RESPONSE, 0),
            }
            d.gpu.process();
            assert_eq!(d.ram[USED + 2], case + 1);
            assert_eq!(d.ram[OUTPUT], 0xaa);
            assert!(!d.gpu.cvg1.pending());
        }
        assert!(d.peer.0.lock().unwrap().sent.is_empty());
    }

    #[test]
    fn short_long_lost_and_timed_out_replies_fail_closed() {
        for case in 0..4 {
            let mut d = Device::enabled();
            d.submit(SUBMIT, &frame(), RESPONSE);
            d.gpu.process();
            d.gpu.process();
            {
                let mut s = d.peer.0.lock().unwrap();
                match case {
                    0 => {
                        s.reply.extend([1; 12]);
                        s.eof = true;
                    }
                    1 => s.reply.extend(vec![1; FRAME_BYTES + 1]),
                    2 => s.disconnected = true,
                    _ => d.gpu.cvg1.pending.as_mut().unwrap().deadline = Instant::now(),
                }
            }
            d.gpu.process();
            d.gpu.process();
            d.result(FAILED, HEADER);
            assert_eq!(d.gpu.read(4, 4).unwrap() & FEATURE, 0);
            assert_eq!(d.gpu.read(0x300c, 4).unwrap(), 0);
        }
    }

    #[cfg(feature = "linux")]
    #[test]
    fn native_socket_pair_transports_two_frames_without_a_guest() {
        use std::os::unix::net::UnixStream;
        let mut d = Device::new();
        let (client, mut renderer) = UnixStream::pair().unwrap();
        renderer.set_nonblocking(true).unwrap();
        d.gpu.attach_cvg1_stream(client).unwrap();
        d.negotiate(FEATURE);
        for id in [42, 73] {
            let mut input = frame();
            input[4] = id;
            d.submit(SUBMIT, &input, RESPONSE);
            d.gpu.process();
            d.gpu.process();
            let mut bytes = vec![0; REQUEST_BYTES];
            renderer.read_exact(&mut bytes).unwrap();
            assert_eq!(bytes, input);
            assert_eq!(
                renderer
                    .write_vectored(&[io::IoSlice::new(&bytes[4..])])
                    .unwrap(),
                FRAME_BYTES
            );
            d.gpu.process();
            d.result(OK, RESPONSE);
            assert_eq!(&d.ram[OUTPUT + HEADER..OUTPUT + RESPONSE], &bytes[4..]);
        }
        drop(renderer);
        assert_eq!(d.gpu.read(4, 4).unwrap() & FEATURE, 0);
    }

    #[test]
    fn reset_discards_pending_output_and_invalidates_session() {
        let mut d = Device::enabled();
        d.submit(SUBMIT, &frame(), RESPONSE);
        d.gpu.process();
        d.gpu.process();
        d.gpu.write(0x14, 1, 0).unwrap();
        d.peer.0.lock().unwrap().reply.extend(vec![1; FRAME_BYTES]);
        d.gpu.process();
        assert_eq!(d.ram[OUTPUT], 0xaa);
        assert_eq!(d.ram[USED + 2], 0);
        assert_eq!(d.gpu.read(4, 4).unwrap() & FEATURE, 0);
    }

    #[test]
    #[cfg(feature = "linux")]
    fn abort_and_rebind_never_delivers_old_pixels() {
        use crate::checkpoint::{check_cvg1, RamError};
        use CheckpointBlocker::*;
        let mut d = Device::enabled();
        assert_eq!(check_cvg1(Some(&d.gpu)), Err(RamError::Cvg1(Session)));
        d.submit(SUBMIT, &frame(), RESPONSE);
        d.gpu.process();
        d.peer.0.lock().unwrap().reply.extend([7; 128]);
        d.gpu.process();
        assert_eq!(check_cvg1(Some(&d.gpu)), Err(RamError::Cvg1(Pending)));
        assert!(d.gpu.abort_cvg1());
        assert!(!d.gpu.abort_cvg1());
        let next = Peer::default();
        assert_eq!(d.gpu.attach_cvg1(Box::new(next.clone())), Err(Error::Busy));
        d.peer
            .0
            .lock()
            .unwrap()
            .reply
            .extend(vec![7; FRAME_BYTES - 128]);
        d.gpu.process();
        d.result(FAILED, HEADER);
        d.gpu.write(0x14, 1, 0).unwrap();
        assert!(!d.gpu.irq_pending);
        d.ram.fill(0);
        d.gpu.attach_cvg1(Box::new(next.clone())).unwrap();
        d.negotiate(FEATURE);
        d.submit(SUBMIT, &frame(), RESPONSE);
        d.gpu.process();
        d.gpu.process();
        assert_eq!(d.ram[USED + 2], 0);
        next.0.lock().unwrap().reply.extend(vec![9; FRAME_BYTES]);
        d.gpu.process();
        d.result(OK, RESPONSE);
        assert!(d.ram[OUTPUT + HEADER..OUTPUT + RESPONSE]
            .iter()
            .all(|&b| b == 9));
        assert_eq!(
            check_cvg1(Some(&d.gpu)),
            Err(RamError::Cvg1(CompletionUnknown))
        );
    }

    #[test]
    fn lost_worker_reset_requires_new_negotiation_and_queue_addresses() {
        let mut d = Device::enabled();
        d.submit(SUBMIT, &frame(), RESPONSE);
        d.gpu.process();
        d.gpu.process();
        assert_eq!(d.peer.0.lock().unwrap().sent.len(), REQUEST_BYTES);
        d.peer.0.lock().unwrap().disconnected = true;
        assert_eq!(d.gpu.read(0x3010, 4).unwrap(), 0);
        let generation = d.gpu.read(0x15, 1).unwrap();
        d.gpu.write(0, 4, 1).unwrap();
        d.gpu.write(0x16, 2, 1).unwrap();
        d.gpu.write(0x20, 4, 0x500).unwrap();
        d.gpu.write(0x14, 1, 0).unwrap();
        assert_ne!(d.gpu.read(0x15, 1).unwrap(), generation);
        for reg in [0, 4, 8, 12, 0x16] {
            assert_eq!(
                d.gpu.read(reg, 4).unwrap() & if reg == 4 { FEATURE } else { u64::MAX },
                0
            );
        }
        for queue in [1, 0] {
            d.gpu.write(0x16, 2, queue).unwrap();
            for reg in [0x1c, 0x20, 0x24, 0x28, 0x2c, 0x30, 0x34] {
                assert_eq!(d.gpu.read(reg, 4).unwrap(), 0);
            }
        }
        let next = Peer::default();
        d.gpu.attach_cvg1(Box::new(next.clone())).unwrap();
        assert_eq!(d.gpu.read(4, 4).unwrap() & FEATURE, FEATURE);
        assert_eq!(d.gpu.read(0x3010, 4).unwrap(), 0);
        // Unknown feature pages cannot select VERSION_1.
        d.gpu.write(0, 4, 2).unwrap();
        assert_eq!(d.gpu.read(4, 4).unwrap(), 0);
        for (reg, size, value) in [
            (0x14, 1, 3),
            (12, 4, FEATURE),
            (8, 4, 2),
            (12, 4, 1),
            (0x14, 1, 11),
        ] {
            d.gpu.write(reg, size, value).unwrap();
        }
        assert_eq!(d.gpu.read(0x3010, 4).unwrap(), 0);
        d.gpu.write(0x14, 1, 0).unwrap();
        d.gpu.write(0x14, 1, 3).unwrap();
        d.gpu.write(12, 4, FEATURE).unwrap();
        d.gpu.write(8, 4, 1).unwrap();
        d.gpu.write(12, 4, 1).unwrap();
        d.gpu.write(0x14, 1, 11).unwrap();
        assert_eq!(d.gpu.read(0x3010, 4).unwrap(), CAPSET as u64);
        d.gpu.write(0x1c, 2, 1).unwrap();
        d.gpu.write(0x14, 1, 15).unwrap();
        d.gpu.process();
        d.gpu.process();
        assert!(next.0.lock().unwrap().sent.is_empty());
        assert_eq!(d.ram[USED + 2], 0);
        assert_eq!(
            d.gpu.cvg1_checkpoint_blocker(),
            Some(CheckpointBlocker::CompletionUnknown)
        );
        let mut other = Device::new();
        assert_eq!(other.gpu.read(4, 4).unwrap() & FEATURE, 0);
        assert_eq!(other.gpu.read(0x3010, 4).unwrap(), 0);
        assert_eq!(other.gpu.cvg1_checkpoint_blocker(), None);
    }

    #[test]
    fn reset_distinguishes_backpressure_from_partial_dispatch() {
        for busy in [true, false] {
            let mut d = Device::enabled();
            d.peer.0.lock().unwrap().busy = busy;
            d.peer.0.lock().unwrap().fragment = 8;
            d.submit(SUBMIT, &frame(), RESPONSE);
            d.gpu.process();
            d.gpu.process();
            d.gpu.write(0x14, 1, 0).unwrap();
            assert_eq!(
                d.gpu.cvg1_checkpoint_blocker(),
                (!busy).then_some(CheckpointBlocker::CompletionUnknown)
            );
            assert_eq!(d.ram[USED + 2], 0);
        }
    }

    #[test]
    fn withdrawn_head_invalidates_session_until_reset() {
        for idx in [0, 9] {
            let mut d = Device::enabled();
            d.submit(SUBMIT, &frame(), RESPONSE);
            d.gpu.process();
            d.gpu.process();
            d.ram[AVAIL + 2] = idx;
            d.gpu.process();
            d.ram[AVAIL + 2] = 1;
            d.peer.0.lock().unwrap().reply.extend(vec![7; FRAME_BYTES]);
            d.gpu.process();
            assert_eq!(d.ram[USED + 2], 0);
            assert_eq!(
                d.gpu.cvg1_checkpoint_blocker(),
                Some(CheckpointBlocker::CompletionUnknown)
            );
        }
    }

    #[test]
    fn status_loss_requires_reset_and_cannot_replay_pending_dma() {
        for status in [3, 11, 0x8f] {
            let mut d = Device::enabled();
            d.submit(SUBMIT, &frame(), RESPONSE);
            d.gpu.process();
            d.gpu.process();
            d.gpu.write(0x14, 1, status).unwrap();
            d.gpu.write(0x14, 1, 15).unwrap();
            d.peer.0.lock().unwrap().reply.extend(vec![1; FRAME_BYTES]);
            d.gpu.process();
            assert_ne!(d.gpu.status & super::super::VIRTIO_STATUS_FAILED, 0);
            assert_eq!(d.ram[USED + 2], 0);
            assert_eq!(d.ram[OUTPUT], 0xaa);
            assert_eq!(
                d.gpu.cvg1_checkpoint_blocker(),
                Some(CheckpointBlocker::CompletionUnknown)
            );
        }
    }
}
