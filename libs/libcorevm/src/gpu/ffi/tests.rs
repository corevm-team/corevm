use super::*;
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixDatagram},
    thread,
    time::{Duration, Instant},
};

fn pid() -> i32 {
    std::process::id() as i32
}

fn answer(peer: &mut UnixStream) -> Vec<u8> {
    let mut op = [0; 4];
    peer.read_exact(&mut op).unwrap();
    assert_eq!(&op, b"CVG1");
    let mut frame = vec![0; cvg1::FRAME_BYTES];
    peer.read_exact(&mut frame).unwrap();
    for pixel in frame.chunks_exact_mut(4) {
        for component in &mut pixel[..3] {
            *component ^= 255;
        }
    }
    frame
}

fn worker() -> (UnixStream, thread::JoinHandle<()>) {
    let (client, mut peer) = UnixStream::pair().unwrap();
    let task = thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let reply = answer(&mut peer);
        for part in reply.chunks(500) {
            peer.write_all(part).unwrap();
        }
        assert_eq!(
            peer.read(&mut [0]).unwrap(),
            0,
            "unexpected extra data or leaked endpoint"
        );
    });
    (client, task)
}

#[test]
fn rejects_bad_handle_and_wrong_descriptor_without_consuming_it() {
    assert_eq!(unsafe { corevm_gpu_vm_generation(0) }, 0);
    assert_eq!(
        unsafe { corevm_gpu_cvg1_attach(0, 1, -1, pid()) },
        Error::InvalidHandle as i32
    );
    assert_eq!(socket::duplicate(-1).unwrap_err(), Error::InvalidFd);
    let (a, b) = UnixDatagram::pair().unwrap();
    assert_eq!(
        socket::duplicate(a.as_raw_fd()).unwrap_err(),
        Error::WrongSocket
    );
    a.send(b"A").unwrap();
    assert_eq!(b.recv(&mut [0]).unwrap(), 1);
    let (client, mut peer) = UnixStream::pair().unwrap();
    assert_eq!(
        socket::duplicate(client.as_raw_fd()).unwrap_err(),
        Error::BlockingFd
    );
    client.set_nonblocking(true).unwrap();
    let copy = socket::duplicate(client.as_raw_fd()).unwrap();
    assert_ne!(copy.as_raw_fd(), client.as_raw_fd());
    assert_eq!(
        unsafe { libc::fcntl(copy.as_raw_fd(), libc::F_GETFD) },
        libc::FD_CLOEXEC
    );
    drop(client);
    drop(copy);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn checks_peer_and_rejects_unsolicited_bytes_before_writing() {
    let (client, mut peer) = UnixStream::pair().unwrap();
    let timeout = Duration::from_secs(1);
    assert_eq!(
        socket::probe(&client, pid() + 1, timeout),
        Err(Error::WrongPeer)
    );
    peer.write_all(&[1]).unwrap();
    assert_eq!(socket::probe(&client, pid(), timeout), Err(Error::Protocol));
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.read(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn unknown_or_missing_completion_is_not_success() {
    for mode in ["wrong", "extra", "short", "timeout"] {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let task = thread::spawn(move || {
            let mut reply = answer(&mut peer);
            match mode {
                "wrong" => reply[3] ^= 1,
                "extra" => reply.push(42),
                "short" => {
                    peer.write_all(&reply[..5]).unwrap();
                    return;
                }
                _ => reply.clear(),
            }
            peer.write_all(&reply).unwrap();
            let _ = peer.read(&mut [0]);
        });
        let start = Instant::now();
        let timeout = Duration::from_millis(if mode == "timeout" { 100 } else { 1000 });
        let err = socket::probe(&client, pid(), timeout).unwrap_err();
        match mode {
            "wrong" | "extra" => assert_eq!(err, Error::Protocol),
            "short" => assert_eq!(err, Error::Disconnected),
            _ => {
                assert_eq!(err, Error::Timeout);
                assert!(start.elapsed() >= timeout);
            }
        }
        drop(client);
        task.join().unwrap();
    }
}

#[test]
fn verified_device_binding_and_abort_close_the_owned_endpoint() {
    let (client, task) = worker();
    socket::probe(&client, pid(), Duration::from_secs(2)).unwrap();
    let mut gpu = VirtioGpu::new(16);
    gpu.write(0, 4, 1).unwrap();
    install(&mut gpu, client).unwrap();
    assert_eq!(gpu.read(0, 4).unwrap(), 1);
    assert_eq!(ready(&mut gpu), Err(Error::Busy));
    assert!(gpu.abort_cvg1());
    task.join().unwrap();
    gpu.write(0x14, 1, 3).unwrap();
    assert_eq!(ready(&mut gpu), Err(Error::Busy));
}

#[test]
fn stale_verified_stream_and_config_mismatch_fail_closed() {
    let (client, peer) = UnixStream::pair().unwrap();
    drop(peer);
    let mut gpu = VirtioGpu::new(16);
    assert_eq!(install(&mut gpu, client), Err(Error::Disconnected));
    assert_eq!(gpu.cvg1_checkpoint_blocker(), None);
    let (client, task) = worker();
    let verified = Target {
        handle: 1,
        generation: 1,
    }
    .verify(client, pid())
    .unwrap();
    let mut cfg = VmRuntimeConfig::default();
    // The configuration mismatch must fail before registry access.
    assert_eq!(
        unsafe { verified.attach(&mut cfg) },
        Err(Error::StaleGeneration)
    );
    assert!(!cfg.virtio_gpu);
    task.join().unwrap();
}

struct Native(u64);
impl Native {
    fn new() -> Self {
        let h = crate::ffi::corevm_create(64);
        assert_ne!(h, 0, "KVM VM creation failed");
        Self(h)
    }
    fn setup(&self) {
        assert_eq!(crate::ffi::corevm_setup_standard_devices(self.0), 0);
        assert_eq!(crate::ffi::corevm_setup_ahci(self.0, 1), 0);
        assert_eq!(crate::ffi::corevm_setup_virtio_gpu(self.0, 16), 0);
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        crate::ffi::corevm_destroy(self.0);
    }
}

/// Run only as the sole filtered test in a separate process under the lab lock.
/// Creates one KVM backend at a time, never a vCPU or a host GPU context.
#[test]
#[ignore = "requires exclusive FFI registry, KVM and coordinated lab lock"]
fn kvm_prestart_ffi_generation_and_teardown() {
    let first = Native::new();
    let handle = first.0;
    let token = unsafe { corevm_gpu_vm_generation(handle) };
    assert_ne!(token, 0);
    let old_target = unsafe { Target::capture(handle) }.unwrap();
    let bind = |generation, fd| unsafe { corevm_gpu_cvg1_attach(handle, generation, fd, pid()) };
    assert_eq!(bind(token, -1), Error::MissingDevice as i32);
    first.setup();
    let (client, mut peer) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    peer.write_all(&[1]).unwrap();
    assert_eq!(bind(token, client.as_raw_fd()), Error::Protocol as i32);
    drop((client, peer));
    let (client, mut peer) = UnixStream::pair().unwrap();
    let task = thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for _ in 0..2 {
            let frame = answer(&mut peer);
            peer.write_all(&frame).unwrap();
        }
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    });
    client.set_nonblocking(true).unwrap();
    assert_eq!(bind(token, client.as_raw_fd()), 0);
    drop(client);
    assert_eq!(bind(token, -1), Error::Busy as i32);
    // The fd borrowed by the C caller is gone. Exercise an independent
    // post-probe controlq request through the exported BSP polling entry.
    queue_round_trip(handle);
    let (old_fd, old_peer) = worker();
    let delayed = old_target.verify(old_fd, pid()).unwrap();
    drop(first);
    task.join().unwrap();
    assert_eq!(unsafe { corevm_gpu_vm_generation(handle) }, 0);
    let replacement = Native::new();
    assert_eq!(replacement.0, handle);
    assert_ne!(unsafe { corevm_gpu_vm_generation(handle) }, token);
    assert_eq!(bind(token, -1), Error::StaleGeneration as i32);
    replacement.setup();
    let target = unsafe { Target::capture(handle) }.unwrap();
    let mut config = VmRuntimeConfig {
        handle,
        ..Default::default()
    };
    assert_eq!(
        unsafe { delayed.attach(&mut config) },
        Err(Error::StaleGeneration)
    );
    assert!(!config.virtio_gpu);
    old_peer.join().unwrap();
    let fd_count = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let before = fd_count();
    // Reject the runtime handoff while this VM is still in exclusive setup.
    let (client, task) = worker();
    let verified = target.verify(client, pid()).unwrap();
    assert_eq!(
        unsafe {
            verified.start_with(config.clone(), |cfg, generation| {
                assert!(cfg.virtio_gpu);
                assert_eq!(generation, target.generation());
                assert_ne!(generation, token);
                let mut runtime = VmRuntime::new(cfg, crate::runtime::NullEventHandler);
                runtime.start_for_generation(token).map_err(Error::from)
            })
        },
        Err(Error::StaleGeneration)
    );
    task.join().unwrap();
    unsafe { target.with_device(ready) }.unwrap();
    assert_eq!(fd_count(), before);
    let (client, task) = worker();
    client.set_nonblocking(true).unwrap();
    assert_eq!(bind(target.generation(), client.as_raw_fd()), 0);
    drop(client);
    assert_eq!(
        unsafe { corevm_gpu_cvg1_abort_prestart(handle, token) },
        Error::StaleGeneration as i32
    );
    assert_eq!(
        unsafe { corevm_gpu_cvg1_abort_prestart(handle, target.generation()) },
        0
    );
    task.join().unwrap();
    unsafe { target.with_device(ready) }.unwrap();
    assert_eq!(fd_count(), before);
    let (client, task) = worker();
    let verified = target.verify(client, pid()).unwrap();
    unsafe { verified.attach(&mut config) }.unwrap();
    assert!(config.virtio_gpu);
    // Acquire the real runtime lease without launching vCPUs. Once running,
    // a pre-start callback must be rejected before it reaches any device.
    let control = std::sync::Arc::new(crate::runtime::RuntimeControl::new(1));
    let lease = crate::ffi::begin_runtime(handle, target.generation(), &control).unwrap();
    assert_eq!(
        crate::ffi::with_prestart_vm(handle, target.generation(), |_| panic!(
            "entered after runtime start"
        ))
        .map_err(Error::from),
        Err(Error::Busy)
    );
    assert_eq!(unsafe { target.abort_prestart() }, Err(Error::Busy));
    drop(replacement);
    assert_eq!(
        crate::ffi::prestart_generation(handle),
        Err(crate::ffi::PrestartError::Busy)
    );
    drop(lease);
    task.join().unwrap();
    assert_eq!(
        crate::ffi::prestart_generation(handle),
        Err(crate::ffi::PrestartError::InvalidHandle)
    );
}

fn queue_round_trip(handle: u64) {
    use crate::MemoryBus;
    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const REQUEST: u64 = 0x4000;
    const RESPONSE: u64 = 0x9000;
    const HEADER: u64 = 24;
    {
        let mut vm = crate::ffi::get_vm(handle).unwrap();
        let gpu = vm.virtio_gpu().unwrap();
        for (reg, size, value) in [
            (0x14, 1, 3),
            (8, 4, 0),
            (12, 4, cvg1::FEATURE),
            (8, 4, 1),
            (12, 4, 1),
            (0x14, 1, 11),
            (0x18, 2, 8),
            (0x20, 4, DESC),
            (0x28, 4, AVAIL),
            (0x30, 4, USED),
            (0x1c, 2, 1),
            (0x14, 1, 15),
        ] {
            gpu.write(reg, size, value).unwrap();
        }
        let mem = &mut vm.memory;
        mem.write_u64(DESC, REQUEST).unwrap();
        mem.write_u32(DESC + 8, HEADER as u32 + cvg1::REQUEST_BYTES as u32)
            .unwrap();
        mem.write_u16(DESC + 12, 1).unwrap();
        mem.write_u16(DESC + 14, 1).unwrap();
        mem.write_u64(DESC + 16, RESPONSE).unwrap();
        mem.write_u32(DESC + 24, HEADER as u32 + cvg1::FRAME_BYTES as u32)
            .unwrap();
        mem.write_u16(DESC + 28, 2).unwrap();
        mem.write_u32(REQUEST, cvg1::SUBMIT).unwrap();
        mem.write_bytes(REQUEST + HEADER, b"CVG1").unwrap();
        mem.write_bytes(REQUEST + HEADER + 4, &[37; cvg1::FRAME_BYTES])
            .unwrap();
        mem.write_u16(AVAIL + 2, 1).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        crate::ffi::corevm_virtio_gpu_process(handle);
        {
            let vm = crate::ffi::get_vm(handle).unwrap();
            let mem = &vm.memory;
            if mem.read_u16(USED + 2).unwrap() == 1 {
                assert_eq!(mem.read_u32(RESPONSE).unwrap(), cvg1::OK);
                let mut pixels = [0; cvg1::FRAME_BYTES];
                mem.read_bytes(RESPONSE + HEADER, &mut pixels).unwrap();
                assert!(pixels.chunks_exact(4).all(|p| p == [218, 218, 218, 37]));
                break;
            }
        }
        assert!(Instant::now() < deadline, "no completion after attach");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn post_probe_disconnect_cannot_confirm_attachment() {
    let (client, mut peer) = UnixStream::pair().unwrap();
    let (disconnect, wait) = std::sync::mpsc::channel();
    let task = thread::spawn(move || {
        let frame = answer(&mut peer);
        peer.write_all(&frame).unwrap();
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
    });
    let checked = Target {
        handle: 1,
        generation: 1,
    }
    .verify(client, pid())
    .unwrap();
    disconnect.send(()).unwrap();
    task.join().unwrap();
    let mut gpu = VirtioGpu::new(16);
    assert_eq!(install(&mut gpu, checked.stream), Err(Error::Disconnected));
    assert_eq!(gpu.cvg1_checkpoint_blocker(), None);
    assert_eq!(gpu.read(4, 4).unwrap() & cvg1::FEATURE, 0);
}

#[test]
fn peer_stalling_mid_reply_cannot_extend_deadline() {
    let (client, mut peer) = UnixStream::pair().unwrap();
    let task = thread::spawn(move || {
        let reply = answer(&mut peer);
        for b in reply.iter().take(24) {
            if peer.write_all(&[*b]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    });
    assert_eq!(
        socket::probe(&client, pid(), Duration::from_millis(90)),
        Err(Error::Timeout)
    );
    drop(client);
    task.join().unwrap();
}

/// Lab-only end-to-end check. No implicit GPU selection or subprocess in
/// ordinary tests. Run under the GPU lab reservation, one filtered test only.
#[test]
#[ignore = "requires lab reservation, KVM, explicit real worker and adapter"]
fn kvm_cvg1_real_worker() {
    use std::{
        fs,
        os::unix::{fs::DirBuilderExt, net::UnixListener},
        path::PathBuf,
        process::{Child, Command, Stdio},
    };
    let renderer =
        PathBuf::from(std::env::var_os("COREVM_CVG1_RENDERER").expect("absolute renderer path"));
    let adapter = std::env::var("COREVM_CVG1_ADAPTER").expect("exact host-authorized adapter");
    assert!(renderer.is_absolute() && renderer.is_file() && !adapter.is_empty());
    let dir = std::env::temp_dir().join(format!("cvg1-{}", pid()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    struct Broker(PathBuf);
    impl Drop for Broker {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join("worker"));
            let _ = fs::remove_dir(&self.0);
        }
    }
    let broker = Broker(dir);
    let path = broker.0.join("worker");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    struct Worker(Child);
    impl Drop for Worker {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut child = Worker(
        Command::new(renderer)
            .arg("--worker")
            .arg(adapter)
            .arg("2147483648")
            .arg(format!("1:35:2147483648:cap:{}", path.display()))
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let stream = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "worker exited before connect"
                );
                assert!(Instant::now() < deadline, "worker did not connect");
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("accept: {e}"),
        }
    };
    stream.set_nonblocking(true).unwrap();
    let vm = Native::new();
    let generation = unsafe { corevm_gpu_vm_generation(vm.0) };
    assert_ne!(generation, 0);
    vm.setup();
    let rc = unsafe {
        corevm_gpu_cvg1_attach(vm.0, generation, stream.as_raw_fd(), child.0.id() as i32)
    };
    drop(stream);
    assert_eq!(rc, 0);
    queue_round_trip(vm.0);
    drop(vm);
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < end,
            "worker still holds a session after destroy"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn abandoned_probe_and_unconfirmed_handoff_release_endpoint() {
    let target = Target {
        handle: 1,
        generation: 1,
    };
    for _ in 0..8 {
        let (client, task) = worker();
        let verified = target.verify(client, pid()).unwrap();
        drop(verified);
        task.join().unwrap();
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let retained = client.try_clone().unwrap();
        drop(Pending(Some(client)));
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        drop(retained);
    }
}
