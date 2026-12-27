//! Single-use test executable under the exclusive lab monitor. No CVG1
//! worker, network, disks or guest changes to PCI configuration registers.
mod proof;
use crate::{
    ffi::*,
    runtime::{EventHandler, VmEvent, VmRuntime, VmRuntimeConfig},
    setup,
};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::{mpsc, OnceLock},
    time::{Duration, Instant},
};

static RUN: OnceLock<(u64, proof::Trace)> = OnceLock::new();

pub(super) fn observe(handle: u64, cpu: u32, e: &CExitReason) -> Option<proof::Sample<'static>> {
    let (owner, trace) = RUN.get()?;
    if *owner != handle {
        return None;
    }
    let address = match e.reason {
        0 | 1 if e.io_count == 1 => u64::from(e.port),
        2 => e.addr,
        _ => return None,
    };
    trace.enter(cpu, e.reason, address, e.size, e.data_u32)
}

struct Guest(u64);
impl Drop for Guest {
    fn drop(&mut self) {
        corevm_destroy(self.0);
    }
}
struct Sink(mpsc::Sender<VmEvent>);
impl EventHandler for Sink {
    fn on_event(&mut self, event: VmEvent) {
        if !matches!(event, VmEvent::DebugOutput(_) | VmEvent::Diagnostic(_)) {
            let _ = self.0.send(event);
        }
    }
}

fn path(key: &str) -> PathBuf {
    let p = PathBuf::from(std::env::var_os(format!("COREVM_PCI_SMP_{key}")).expect(key));
    assert!(p.is_absolute() && p.exists(), "{key}");
    p
}

const CMD: &[u8] = b"console=ttyS0,115200 rdinit=/init panic=-1 reboot=t loglevel=4\0";

#[test]
#[ignore = "one coordinated diskless Linux/KVM guest under the exclusive lab lock"]
fn kvm_linux_pci_smp() {
    let mut serial = fs::File::create_new(path("LAB").join("pci-smp-com1.raw")).unwrap();
    let rom = fs::read(path("LINUXBOOT")).unwrap();
    let bios = path("BIOS_DIR");
    let kernel = fs::read(path("KERNEL")).unwrap();
    let initrd = fs::read(path("INITRD")).unwrap();
    assert!(
        rom.starts_with(&[0x55, 0xaa]) && rom.len() >= 512 && rom.len() == rom[2] as usize * 512
    );
    assert!(initrd.starts_with(b"070701") && initrd.windows(14).any(|s| s == b"PCI-SMP online"));
    assert!(kernel.len() <= 256 << 20 && initrd.len() <= 16 << 20);
    let h = corevm_create(768);
    assert_ne!(h, 0);
    let _guest = Guest(h);
    assert_eq!(corevm_set_cpu_count(h, 2), 0);
    for cpu in 0..2 {
        assert_eq!(corevm_create_vcpu(h, cpu), 0);
    }
    assert_eq!(corevm_setup_standard_devices(h), 0);
    assert_eq!(corevm_setup_ahci(h, 1), 0); // empty router
    setup::load_seabios(h, &[bios]).unwrap();
    assert_eq!(corevm_setup_acpi_tables(h), 0);
    let add = |name: &[u8], bytes: &[u8]| {
        assert_eq!(
            corevm_fw_cfg_add_file(
                h,
                name.as_ptr(),
                name.len() as u32,
                bytes.as_ptr(),
                bytes.len() as u32
            ),
            0
        )
    };
    add(b"genroms/linuxboot_dma.bin", &rom);
    assert_eq!(
        corevm_fw_cfg_set_kernel(
            h,
            kernel.as_ptr(),
            kernel.len() as u32,
            initrd.as_ptr(),
            initrd.len() as u32,
            CMD.as_ptr(),
            CMD.len() as u32
        ),
        0
    );
    add(b"bootorder", b"/rom@genroms/linuxboot_dma.bin\n\0");
    add(b"etc/cmdline", CMD);
    setup::set_initial_cpu_state(h).unwrap();
    setup::setup_bda_com1(h);
    let (tx, rx) = mpsc::channel();
    let timeout = Duration::from_secs(90);
    let mut runtime = VmRuntime::new(
        VmRuntimeConfig {
            handle: h,
            num_cpus: 2,
            timeout,
            ..Default::default()
        },
        Sink(tx),
    );
    assert!(RUN.set((h, proof::Trace::default())).is_ok());
    runtime.try_start().unwrap();
    let end = Instant::now() + timeout;
    let mut proof = proof::Console::default();
    loop {
        match rx
            .recv_timeout(
                end.checked_duration_since(Instant::now())
                    .expect("guest deadline"),
            )
            .expect("missing PCI-SMP proof")
        {
            VmEvent::SerialOutput(bytes) => {
                serial.write_all(&bytes).unwrap();
                if proof.feed(&bytes).unwrap() {
                    break;
                }
            }
            other => panic!("guest ended before SMP proof: {other:?}"),
        }
    }
    runtime.request_stop();
    runtime.wait();
    let overlap = RUN.get().unwrap().1.verified().unwrap();
    drop(_guest);
    eprintln!("KVM PCI-SMP verified online=0-1 cpu0_cfc=4096 cpu1_ecam=4096 overlap={overlap}");
}
