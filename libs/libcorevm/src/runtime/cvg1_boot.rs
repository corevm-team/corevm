//! Single-process, single-guest lab test. Run only as the sole exact filter
//! under the coordinated lab lock. No disk, network or host driver setup.
use super::{EventHandler, VmEvent, VmRuntimeConfig};
use crate::{
    ffi::*,
    gpu::ffi::{
        broker::{prefixes, Budget, REQUIRED_BYTES},
        Target, VerifiedWorker,
    },
    setup,
};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    os::unix::{fs::DirBuilderExt, net::UnixListener},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const CMDLINE: &[u8] =
    b"console=ttyS0,115200 rdinit=/init panic=-1 reboot=t module_blacklist=virtio_gpu loglevel=4\0";
const PROOF: [&str; 4] = [
    "CVG1 BEGIN 6.1.0-50-amd64",
    "CVG1 verified frame=0 bytes=16384",
    "CVG1 verified frame=1 bytes=16384",
    "CVG1 PASS",
];

fn input(name: &str) -> String {
    let v = env::var(format!("COREVM_CVG1_{name}")).expect(name);
    assert!(!v.is_empty(), "{name}");
    v
}

fn path(name: &str) -> PathBuf {
    let p = PathBuf::from(input(name));
    assert!(p.is_absolute() && p.exists(), "{name}: {p:?}");
    p
}

fn file(name: &str) -> Vec<u8> {
    let p = path(name);
    let len = p.metadata().unwrap().len();
    assert!(p.is_file() && (1..=256 << 20).contains(&len), "{p:?}");
    fs::read(p).unwrap()
}

struct Native(u64);
impl Drop for Native {
    fn drop(&mut self) {
        corevm_destroy(self.0);
    }
}

fn firmware_file(h: u64, name: &[u8], data: &[u8]) {
    assert_eq!(
        corevm_fw_cfg_add_file(
            h,
            name.as_ptr(),
            name.len() as u32,
            data.as_ptr(),
            data.len() as u32
        ),
        0
    );
}

fn boot_files() -> (PathBuf, Vec<u8>, Vec<u8>, Vec<u8>) {
    let bios = path("BIOS_DIR");
    assert_eq!(bios.join("bios.bin").metadata().unwrap().len(), 256 << 10);
    assert!(bios.join("vgabios.bin").metadata().unwrap().len() > 0);
    let rom = file("LINUXBOOT");
    assert!(rom.starts_with(&[0x55, 0xaa]) && rom.len() >= 512);
    assert_eq!(rom[2] as usize * 512, rom.len());
    let kernel = file("KERNEL");
    let initrd = file("INITRD");

    assert!(initrd.starts_with(b"070701"), "expected QEMU newc archive");
    (bios, rom, kernel, initrd)
}

#[test]
#[ignore = "offline, requires QEMU lab bzImage, cpio, BIOS directory and Linux option ROM"]
fn linuxboot_lab_images_offline() {
    let (_, _, kernel, initrd) = boot_files();
    let mut fw = crate::devices::fw_cfg::FwCfg::new(768 << 20);
    assert!(fw.set_kernel(&kernel, &initrd, CMDLINE));
}

fn prepare() -> (Native, Target, pci::Log) {
    let (bios, rom, kernel, initrd) = boot_files();
    let h = corevm_create(768);
    assert_ne!(h, 0, "KVM VM creation");
    let vm = Native(h);
    // This filtered test is the sole registry owner until runtime handoff.
    let target = unsafe { Target::capture(h) }.unwrap();
    assert_eq!(corevm_set_cpu_count(h, 1), 0);
    assert_eq!(corevm_create_vcpu(h, 0), 0);
    assert_eq!(corevm_setup_standard_devices(h), 0);
    assert_eq!(corevm_setup_ahci(h, 1), 0); // empty PCI MMIO router
    assert_eq!(corevm_setup_virtio_gpu(h, 16), 0);
    setup::load_seabios(h, &[bios]).unwrap();
    assert_eq!(corevm_setup_acpi_tables(h), 0);
    firmware_file(h, b"genroms/linuxboot_dma.bin", &rom);
    assert_eq!(
        corevm_fw_cfg_set_kernel(
            h,
            kernel.as_ptr(),
            kernel.len() as u32,
            initrd.as_ptr(),
            initrd.len() as u32,
            CMDLINE.as_ptr(),
            CMDLINE.len() as u32
        ),
        0
    );
    firmware_file(h, b"bootorder", b"/rom@genroms/linuxboot_dma.bin\n\0");
    firmware_file(h, b"etc/cmdline", CMDLINE);
    setup::set_initial_cpu_state(h).unwrap();
    setup::setup_bda_com1(h);
    (vm, target, pci::Log::new(h))
}

struct Broker(PathBuf);
impl Drop for Broker {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("worker"));
        let _ = fs::remove_file(self.0.join("stderr"));
        let _ = fs::remove_dir(&self.0);
    }
}
struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

// One mandatory prestart challenge and exactly two Linux controlq requests.
fn released(log: &str, budget: Budget) -> bool {
    let mut records = log
        .lines()
        .filter_map(|line| line.strip_prefix("vgpu_release "));
    let Some(record) = records.next() else {
        return false;
    };
    if records.next().is_some() {
        return false;
    }
    let mut fields = std::collections::BTreeMap::new();
    for field in record.split_ascii_whitespace() {
        let Some((key, value)) = field.split_once('=') else {
            return false;
        };
        if fields.insert(key, value).is_some() {
            return false;
        }
    }
    fields.get("reason") == Some(&"eof")
        && [
            ("vm", budget.handle),
            ("vm_generation", budget.generation),
            ("percent", u64::from(budget.percent)),
            ("limit_bytes", budget.limit_bytes),
            ("generation", 1),
            ("frames", 3),
            ("delivered", 3),
            ("discarded", 0),
            ("pool_used_bytes", 0),
            ("pool_reserved_bytes", 0),
        ]
        .iter()
        .all(|&(key, n)| fields.get(key).and_then(|v| v.parse::<u64>().ok()) == Some(n))
}

#[derive(Default)]
struct Console {
    partial: Vec<u8>,
    progress: usize,
}
impl Console {
    fn feed(&mut self, data: &[u8]) -> Result<bool, String> {
        for &byte in data {
            if byte != b'\n' {
                if self.partial.len() >= 8192 {
                    return Err("overlong serial line".into());
                }
                self.partial.push(byte);
                continue;
            }
            let line = String::from_utf8_lossy(&self.partial);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.contains("Kernel panic") {
                return Err(line.into());
            }
            // Same contiguous records as tests/qemu/cvg1_initramfs.py.
            if line.contains("CVG1") || (1..PROOF.len()).contains(&self.progress) {
                if PROOF.get(self.progress) != Some(&line) {
                    return Err(line.into());
                }
                self.progress += 1;
            }
            self.partial.clear();
        }
        Ok(self.progress == PROOF.len())
    }
}

struct Sink {
    tx: mpsc::Sender<VmEvent>,
    pci: pci::Log,
    first: bool,
}
impl EventHandler for Sink {
    fn on_tick(&mut self, _: u64) {
        if self.first {
            self.first = false;
            self.pci.sample("attached");
        }
    }

    fn on_event(&mut self, event: VmEvent) {
        if matches!(&event, VmEvent::SerialOutput(bytes) if bytes.contains(&b'\n')) {
            self.pci.sample("serial");
        }
        if !matches!(event, VmEvent::DebugOutput(_) | VmEvent::Diagnostic(_)) {
            let _ = self.tx.send(event);
        }
    }
}

#[test]
#[ignore = "exclusive lab lock, KVM, matching Linux initramfs and authorized CVG1 worker required"]
fn kvm_cvg1_linux_guest() {
    let renderer = path("RENDERER");
    let adapter = input("ADAPTER");
    let capacity: u64 = input("POOL_BYTES").parse().unwrap();
    let vdrs = vdrs_mode(
        env::var_os("COREVM_CVG1_VDRS").as_deref(),
        env::var_os("COREVM_CVG1_PERCENT").is_some()
            || env::var_os("COREVM_CVG1_LIMIT_BYTES").is_some(),
        capacity,
    );
    guest_with_worker(capacity, vdrs.then_some(adapter.as_str()), |session| {
        renderer_command(renderer, &adapter, capacity, vdrs, session)
    });
}

fn vdrs_mode(flag: Option<&std::ffi::OsStr>, fixed: bool, capacity: u64) -> bool {
    match flag {
        None => false,
        Some(value) => {
            assert_eq!(value, "1", "expected COREVM_CVG1_VDRS=1");
            assert!(!fixed, "vDRS excludes PERCENT and LIMIT_BYTES");
            assert!(capacity >= REQUIRED_BYTES, "vDRS pool too small");
            true
        }
    }
}

fn renderer_command(
    renderer: PathBuf,
    adapter: &str,
    capacity: u64,
    vdrs: bool,
    session: String,
) -> Command {
    let mut cmd = Command::new(renderer);
    cmd.arg("--worker").arg(adapter).arg(capacity.to_string());
    if vdrs {
        cmd.arg("--vdrs");
    }
    cmd.arg(session);
    cmd
}

// One challenge and two guest frames. The independent lab verifier also
// checks the complete timing and runnable history in the original byte log.
fn vdrs_released(log: &str, adapter: &str, vm: u64, generation: u64, pool: u64) -> bool {
    if !log.ends_with('\n') || log.len() > 8448 || log.contains('\r') {
        return false;
    }
    let mut lines = log.lines();
    let header = format!("Vulkan adapter={adapter} sessions=1 pool_bytes={pool}");
    if lines.next() != Some(header.as_str()) {
        return false;
    }
    let mut elapsed = 0u128;
    for (index, event) in [
        "open", "dispatch", "complete", "dispatch", "complete", "dispatch", "complete", "finish",
    ]
    .iter()
    .copied()
    .enumerate()
    {
        let seq = index + 1;
        let active = u8::from(event != "finish");
        let used = if event == "dispatch" {
            REQUIRED_BYTES
        } else {
            0
        };
        let prefix = format!("vgpu_vdrs seq={seq} event={event} vm={vm} vm_generation={generation} generation=1 active={active} runnable=");
        let suffix = format!(" used_bytes={used} pool_used_bytes={used} pool_bytes={pool}");
        let Some((ready, ns)) = lines
            .next()
            .and_then(|line| line.strip_prefix(&prefix))
            .and_then(|rest| rest.strip_suffix(&suffix))
            .and_then(|rest| rest.split_once(" gpu_ns="))
        else {
            return false;
        };
        let ready_ok = match event {
            "dispatch" => ready == "1",
            "complete" if seq < 7 => matches!(ready, "0" | "1"),
            _ => ready == "0",
        };
        let Ok(current) = ns.parse::<u128>() else {
            return false;
        };
        if !ready_ok
            || ns != current.to_string()
            || current < elapsed
            || (event != "complete" && current != elapsed)
        {
            return false;
        }
        elapsed = current;
    }
    let prefix = format!("vgpu_delivery vm={vm} generation=1 delivered=3 credit_waits=");
    let suffix = format!(" reason=eof vm_generation={generation}");
    let Some(waits) = lines
        .next()
        .and_then(|line| line.strip_prefix(&prefix))
        .and_then(|rest| rest.strip_suffix(&suffix))
    else {
        return false;
    };
    elapsed > 0
        && waits.parse::<u64>().is_ok_and(|n| waits == n.to_string())
        && lines.next().is_none()
}

#[test]
fn vdrs_requires_explicit_unmixed_pool() {
    let flag = Some(std::ffi::OsStr::new("1"));
    assert!(!vdrs_mode(None, true, 65536));
    assert!(vdrs_mode(flag, false, REQUIRED_BYTES));
    for (value, fixed, pool) in [
        ("1", true, 65536),
        ("1", false, REQUIRED_BYTES - 1),
        ("0", false, 65536),
        ("", false, 65536),
    ] {
        assert!(std::panic::catch_unwind(|| vdrs_mode(Some(value.as_ref()), fixed, pool)).is_err());
    }
}

#[test]
fn renderer_uses_one_generation_bound_session() {
    for (dynamic, session) in [
        (true, "4@7:/lab/worker"),
        (false, "4@7:10:65536:cap:/lab/worker"),
    ] {
        let cmd = renderer_command(
            "/lab/renderer".into(),
            "pci:test",
            65536,
            dynamic,
            session.into(),
        );
        let mut args = vec!["--worker", "pci:test", "65536"];
        if dynamic {
            args.push("--vdrs");
        }
        args.push(session);
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), args);
    }
}

#[test]
fn vdrs_requires_one_complete_session_and_clean_eof() {
    let mut log = String::from("Vulkan adapter=pci:test sessions=1 pool_bytes=65536\n");
    for (seq, event, active, ready, ns, used) in [
        (1, "open", 1, 0, 0, 0),
        (2, "dispatch", 1, 1, 0, 32800),
        (3, "complete", 1, 0, 10, 0),
        (4, "dispatch", 1, 1, 10, 32800),
        (5, "complete", 1, 1, 25, 0),
        (6, "dispatch", 1, 1, 25, 32800),
        (7, "complete", 1, 0, 40, 0),
        (8, "finish", 0, 0, 40, 0),
    ] {
        log.push_str(&format!("vgpu_vdrs seq={seq} event={event} vm=4 vm_generation=7 generation=1 active={active} runnable={ready} gpu_ns={ns} used_bytes={used} pool_used_bytes={used} pool_bytes=65536\n"));
    }
    log.push_str(
        "vgpu_delivery vm=4 generation=1 delivered=3 credit_waits=1 reason=eof vm_generation=7\n",
    );
    let ok = |s: &str| vdrs_released(s, "pci:test", 4, 7, 65536);
    assert!(ok(&log));
    for (field, bad) in [
        ("sessions=1", "sessions=2"),
        ("vm=4", "vm=5"),
        ("vm_generation=7", "vm_generation=8"),
        ("seq=3", "seq=2"),
        ("pool_bytes=65536", "pool_bytes=65537"),
        ("gpu_ns=25", "gpu_ns=9"),
        ("pool_used_bytes=0", "pool_used_bytes=1"),
        ("delivered=3", "delivered=2"),
        ("reason=eof", "reason=error"),
    ] {
        assert!(!ok(&log.replace(field, bad)), "{field}");
    }
    assert!(!ok(log.trim_end()));
    assert!(!ok(&format!("{log}vgpu_release vm=4\n")));
}

fn cpu_worker(binary: PathBuf, session: String) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_clear()
        .env("COREVM_CVG1_SESSION", session)
        .args([
            "--ignored",
            "--exact",
            "worker::tests::native::external_cpu_worker",
            "--test-threads=1",
            "--nocapture",
        ])
        .stdout(Stdio::null());
    cmd
}

#[test]
fn cpu_child_runs_only_the_session_fixture() {
    let session = "7@51:35:2147483648:cap:/lab/worker";
    let cmd = cpu_worker("/lab/test-child".into(), session.into());
    let args: Vec<_> = cmd.get_args().collect();
    assert_eq!(
        args,
        [
            "--ignored",
            "--exact",
            "worker::tests::native::external_cpu_worker",
            "--test-threads=1",
            "--nocapture",
        ]
    );
    assert_eq!(cmd.get_envs().count(), 1);
    let (key, value) = cmd.get_envs().next().unwrap();
    assert_eq!(key, "COREVM_CVG1_SESSION");
    assert_eq!(value.unwrap(), session);
}

#[test]
#[ignore = "exclusive lab lock, KVM, matching Linux initramfs and CPU test child required"]
fn kvm_cvg1_linux_cpu_worker() {
    let worker = path("CPU_WORKER");
    let capacity = input("LIMIT_BYTES").parse().unwrap();
    assert!(env::var_os("COREVM_CVG1_VDRS").is_none());
    guest_with_worker(capacity, None, |session| cpu_worker(worker, session));
    eprintln!("CPU worker only: challenge, two exact guest frames, release verified");
}

fn guest_with_worker(
    capacity: u64,
    vdrs_adapter: Option<&str>,
    command: impl FnOnce(String) -> Command,
) {
    let fixed = vdrs_adapter.is_none().then(|| {
        let percent = input("PERCENT").parse().unwrap();
        let limit = input("LIMIT_BYTES").parse().unwrap();
        (percent, limit)
    });
    let serial = fs::File::create_new(path("LAB").join("com1.raw")).unwrap();
    let dir = path("LAB").join(format!("cvg1-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let broker = Broker(dir);
    let socket = broker.0.join("worker");
    let log = if vdrs_adapter.is_some() {
        path("LAB").join("worker.stderr")
    } else {
        broker.0.join("stderr")
    };
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (vm, target, pci) = prepare();
    let handle = vm.0;
    let generation = target.generation();
    let budget = fixed.map(|(percent, limit)| target.budget(percent, limit, 1));
    let prefix = match budget {
        Some(plan) => prefixes(capacity, &[plan]).unwrap().remove(0),
        None => format!("{handle}@{generation}:"),
    };
    let mut worker = Worker(
        command(format!("{prefix}{}", socket.display()))
            .stdin(Stdio::null())
            .stderr(Stdio::from(fs::File::create_new(&log).unwrap()))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let stream = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if worker.0.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                    panic!("worker unavailable: {}", fs::read_to_string(&log).unwrap());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("worker accept: {e}"),
        }
    };
    drop(listener);
    stream.set_nonblocking(true).unwrap();
    let verified = target.verify(stream, worker.0.id() as i32).unwrap();
    run_guest(vm, verified, serial, pci);
    let end = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = worker.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < end, "worker EOF timeout");
        thread::sleep(Duration::from_millis(10));
    };
    let report = fs::read_to_string(log).unwrap();
    if let Some(adapter) = vdrs_adapter {
        let exit = status.code().expect("vDRS worker terminated by signal");
        assert_eq!(exit, 0, "vDRS worker failed");
        assert!(
            vdrs_released(&report, adapter, handle, generation, capacity),
            "incomplete vDRS accounting"
        );
        eprintln!("CVG1 VDRS vm={handle} vm_generation={generation} pool_bytes={capacity} exit_code={exit}");
    } else {
        eprint!("{report}");
        assert!(
            status.success() && released(&report, budget.unwrap()),
            "incomplete worker release"
        );
    }
}

#[test]
fn serial_proof_requires_complete_ordered_guest_lines() {
    let mut serial = Console::default();
    for line in PROOF {
        for byte in line.bytes() {
            assert_eq!(serial.feed(&[byte]), Ok(false));
        }
        assert_eq!(serial.feed(b"\r\n"), Ok(line == PROOF[3]));
    }
    for bad in [
        PROOF[1],
        PROOF[2],
        PROOF[3],
        "noise CVG1 BEGIN 6.1.0-50-amd64",
        "CVG1 unavailable reason=MissingDevice",
        "Kernel panic",
        "CVG1 verified frame=0 bytes=1",
    ] {
        assert!(Console::default()
            .feed(format!("{bad}\n").as_bytes())
            .is_err());
    }
    let mut duplicate = Console::default();
    assert!(duplicate
        .feed(format!("{0}\n{0}\n", PROOF[0]).as_bytes())
        .is_err());
}

#[test]
fn release_requires_guest_work_generation_and_clean_teardown() {
    let budget = Budget {
        handle: 4,
        generation: 7,
        limit_bytes: 65536,
        percent: 10,
        mode: 1,
    };
    let good="vgpu_release vm=4 generation=1 frames=3 delivered=3 discarded=0 reason=eof pool_used_bytes=0 pool_reserved_bytes=0 vm_generation=7 percent=10 limit_bytes=65536";
    assert!(released(good, budget));
    for field in good.split_whitespace().skip(1) {
        assert!(!released(&good.replace(field, ""), budget));
    }
    for bad in [
        good.replace("frames=3", "frames=1"),
        good.replace("generation=7", "generation=8"),
        good.replace("reserved_bytes=0", "reserved_bytes=1"),
        format!("{good} delivered=3"),
        format!("{good}\n{good}"),
    ] {
        assert!(!released(&bad, budget));
    }
}

fn run_guest(vm: Native, verified: VerifiedWorker, mut serial: fs::File, pci: pci::Log) {
    let timeout = Duration::from_secs(90);
    let config = VmRuntimeConfig {
        handle: vm.0,
        num_cpus: 1,
        timeout,
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel();
    let runtime = unsafe {
        verified.attach_and_start(
            config,
            Sink {
                tx,
                pci,
                first: true,
            },
        )
    }
    .unwrap();
    let mut console = Console::default();
    let end = Instant::now() + timeout;
    loop {
        let remaining = end
            .checked_duration_since(Instant::now())
            .expect("guest deadline");
        match rx.recv_timeout(remaining).expect("missing guest success") {
            VmEvent::SerialOutput(bytes) => {
                serial.write_all(&bytes).unwrap();
                if console.feed(&bytes).unwrap() {
                    break;
                }
            }
            VmEvent::Error { message } => panic!("{message}"),
            _ => panic!("guest stopped before CVG1 success"),
        }
    }
    runtime.request_stop();
    runtime.wait();
    drop(vm);
}

mod cpu;
mod pci;
