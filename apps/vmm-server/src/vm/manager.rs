//! VM lifecycle manager — start, stop, pause, resume.
//!
//! Mirrors the setup sequence from vmmanager/engine/vm.rs but without GUI deps.

use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use tokio::sync::broadcast;

use libcorevm::ffi::*;
use libcorevm::setup;
use libcorevm::runtime::{VmRuntime, VmRuntimeConfig, VmControlHandle};

use vmm_core::config::*;
use crate::vm::event_handler::{FrameBufferData, ServerEventHandler};

/// Everything needed to control a running VM.
pub struct RunningVm {
    pub handle: u64,
    pub control: VmControlHandle,
    pub framebuffer: Arc<Mutex<FrameBufferData>>,
    pub serial_tx: broadcast::Sender<Vec<u8>>,
    pub thread: JoinHandle<()>,
}

use vmm_core::cluster::ColdImageSlot;

/// The agent must never turn a stale or mixed cluster request into local file I/O.
pub(crate) fn check_managed_images(config: &VmConfig) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (i, path) in config.disk_images.iter().enumerate() {
        if path.is_empty() { continue; }
        ColdImageSlot::Disk(i).split(path)?;
        if !seen.insert(path) {
            return Err(format!("Duplicate CoreSAN disk at slot {i}"));
        }
    }
    if seen.is_empty() {
        return Err("Cluster VM needs a CoreSAN disk".into());
    }
    if !config.iso_image.is_empty() {
        ColdImageSlot::Iso.split(&config.iso_image)?;
        if seen.contains(&config.iso_image) {
            return Err("CoreSAN image already attached as a writable disk".into());
        }
    }
    Ok(())
}

fn open_san_image(slot: ColdImageSlot, path: &str) -> Result<libcorevm::san_disk::SanDiskConnection, String> {
    let (volume, rel) = slot.split(path)?;
    let id = resolve_san_volume_id(volume)
        .ok_or_else(|| format!("CoreSAN {slot:?} requires an unambiguous online volume"))?;
    libcorevm::san_disk::SanDiskConnection::open(&id, rel)
        .map_err(|e| format!("CoreSAN {slot:?} failed to open the native disk service: {e}"))
}

// Own the handle from allocation through startup. A failed disk attachment
// must also release previously opened CoreSAN sessions.
struct VmOwner {
    handle: u64,
    // Struct fields drop after VmOwner::drop, including on setup or spawn errors.
    #[cfg(all(feature = "linux", target_os = "linux"))]
    gpu: Option<super::allocation::Attachment>,
    #[cfg(all(feature = "linux", target_os = "linux"))]
    target: Option<libcorevm::gpu::ffi::Target>,
}
impl Drop for VmOwner {
    fn drop(&mut self) { corevm_destroy(self.handle); }
}

/// Start a VM from config. Returns RunningVm on success.
pub fn start_vm(config: &VmConfig, bios_paths: &[std::path::PathBuf]) -> Result<RunningVm, String> {
    #[cfg(all(feature = "linux", target_os = "linux"))]
    return start_vm_with_gpu(config, bios_paths, None);
    #[cfg(not(all(feature = "linux", target_os = "linux")))]
    start_vm_inner(config, bios_paths)
}

/// Start with an optional, host-authorized session on the shared worker.
#[cfg(all(feature = "linux", target_os = "linux"))]
pub(crate) fn start_vm_with_gpu(
    config: &VmConfig,
    bios_paths: &[std::path::PathBuf],
    gpu: Option<super::allocation::Attachment>,
) -> Result<RunningVm, String> {
    start_vm_inner(config, bios_paths, gpu)
}

fn start_vm_inner(
    config: &VmConfig,
    bios_paths: &[std::path::PathBuf],
    #[cfg(all(feature = "linux", target_os = "linux"))] gpu: Option<super::allocation::Attachment>,
) -> Result<RunningVm, String> {
    #[cfg(all(feature = "linux", target_os = "linux"))]
    if gpu.is_some() && config.gpu_model != GpuModel::VirtioGpu {
        return Err("A vGPU allocation requires VirtIO GPU".into());
    }
    // Validate disk and ISO paths before allocating VM resources.
    // CoreSAN paths (/vmm/san/) are served via UDS, not the filesystem — skip exists() check.
    for (i, path) in config.disk_images.iter().enumerate() {
        if !path.is_empty() && !path.starts_with("/vmm/san/") && !std::path::Path::new(path).exists() {
            return Err(format!("Disk {}: '{}' not found", i, path));
        }
    }
    if !config.iso_image.is_empty() && !config.iso_image.starts_with("/vmm/san/") && !std::path::Path::new(&config.iso_image).exists() {
        return Err(format!("ISO image '{}' not found", config.iso_image));
    }

    // Install SIGUSR1 handler (Linux/KVM — allows cancel_vcpu to interrupt KVM_RUN)
    #[cfg(target_os = "linux")]
    libcorevm::backend::kvm::install_sigusr1_handler();

    // Create VM
    let handle = corevm_create(config.ram_mb);
    if handle == 0 {
        return Err(format!("Failed to create VM: {}",
            setup::get_last_error().unwrap_or_else(|| "Unknown error".into())));
    }

    let mut owner = VmOwner {
        handle,
        #[cfg(all(feature = "linux", target_os = "linux"))]
        gpu,
        #[cfg(all(feature = "linux", target_os = "linux"))]
        target: None,
    };
    #[cfg(all(feature = "linux", target_os = "linux"))]
    if owner.gpu.is_some() {
        // SAFETY: the freshly created handle is private to this owner.
        // No other setup, runtime or teardown can access this VM.
        owner.target = Some(unsafe { libcorevm::gpu::ffi::Target::capture(handle) }
            .map_err(|e| format!("vGPU target capture failed: {e:?}"))?);
    }
    let num_cpus = config.cpu_cores.max(1).min(32);
    corevm_set_cpu_count(handle, num_cpus);

    for cpu_id in 0..num_cpus {
        if corevm_create_vcpu(handle, cpu_id) != 0 {
            return Err(format!("Failed to create vCPU {}", cpu_id));
        }
    }
    setup::set_vram_mb(handle, config.vram_mb);

    // Set UEFI boot flag BEFORE device setup so setup_vga_lfb_mapping() skips
    // the VGA LFB KVM slot at 0xE0000000 — OVMF relocates PCIEXBAR there.
    if config.bios_type == BiosType::Uefi {
        libcorevm::ffi::corevm_set_uefi_boot(handle);
    }

    // Standard devices (PCI bus, PIC, IOAPIC, LAPIC, serial, PS/2, PIT, CMOS)
    corevm_setup_standard_devices(handle);

    // HPET for Windows guests
    let is_windows = matches!(config.guest_os,
        GuestOs::Windows7 | GuestOs::Windows8 | GuestOs::Windows10 | GuestOs::Windows11 |
        GuestOs::WindowsServer2016 | GuestOs::WindowsServer2019 | GuestOs::WindowsServer2022);
    if is_windows {
        corevm_setup_hpet(handle);
    }

    // AHCI controller
    corevm_setup_ahci(handle, 6);

    // Networking
    if config.net_enabled {
        let mac = setup::resolve_mac(
            &config.uuid,
            config.mac_mode == MacMode::Static,
            &config.mac_address,
        );
        match config.nic_model {
            NicModel::VirtioNet => {
                corevm_setup_virtio_net(handle, mac.as_ptr());
            }
            NicModel::E1000 => {
                corevm_setup_e1000(handle, mac.as_ptr());
                let _ = setup::load_e1000_rom(handle, bios_paths);
            }
        }
        // Use SDN config if provided (from cluster), otherwise default SLIRP
        if config.net_mode == NetMode::UserMode {
            if let Some(ref sdn) = config.sdn_config {
                // Cluster-managed SDN network — use custom SLIRP parameters
                let slirp_cfg = libcorevm::devices::slirp::SlirpConfig {
                    net_prefix: sdn.net_prefix,
                    gateway_ip: sdn.gateway_ip,
                    dns_ip: sdn.dns_ip,
                    guest_ip: sdn.guest_ip,
                    netmask: sdn.netmask,
                    gw_mac: [0x52, 0x55, sdn.net_prefix[0], sdn.net_prefix[1], sdn.net_prefix[2], sdn.gateway_ip[3]],
                    custom_dns: if sdn.upstream_dns.is_empty() { None } else {
                        sdn.upstream_dns.first()
                            .and_then(|s| s.parse::<std::net::SocketAddr>().ok()
                                .or_else(|| format!("{}:53", s).parse().ok()))
                    },
                    pxe_boot_file: sdn.pxe_boot_file.as_bytes().to_vec(),
                    pxe_next_server: sdn.pxe_next_server,
                };
                libcorevm::ffi::corevm_setup_net_sdn(handle, &slirp_cfg);
            } else {
                // Standard SLIRP with defaults
                corevm_setup_net(handle, 1);
            }
        } else {
            match config.net_mode {
                NetMode::Disconnected => {
                    corevm_setup_net(handle, 0);
                }
                NetMode::UserMode => unreachable!(),
                NetMode::Bridge => {
                    // Generate a TAP name from the VM UUID (first 8 chars)
                    let tap_name = format!("vm{}", &config.uuid[..8.min(config.uuid.len())]);
                    let bridge_name = &config.net_host_nic;
                    let ret = corevm_setup_net_tap(
                        handle,
                        tap_name.as_ptr(),
                        tap_name.len() as u32,
                        bridge_name.as_ptr(),
                        bridge_name.len() as u32,
                    );
                    if ret != 0 {
                        eprintln!("[vm] WARNING: TAP setup failed (tap={}, bridge={}), falling back to disconnected",
                            tap_name, bridge_name);
                        corevm_setup_net(handle, 0);
                    }
                }
            }
        }
    }

    // USB tablet
    if config.usb_tablet {
        corevm_setup_uhci(handle);
    }

    // Audio
    if config.audio_enabled {
        corevm_setup_ac97(handle);
    }

    // GPU setup
    let has_virtio_gpu = config.gpu_model == GpuModel::VirtioGpu;
    let has_intel_gpu = config.gpu_model == GpuModel::IntelHD;
    if has_virtio_gpu {
        let _setup = corevm_setup_virtio_gpu(handle, config.vram_mb.max(64));
        #[cfg(all(feature = "linux", target_os = "linux"))]
        if owner.gpu.is_some() && _setup != 0 {
            return Err("VirtIO GPU setup failed".into());
        }
        // VirtIO Input disabled — PS/2 keyboard/mouse works fine with VirtIO GPU.
        // Re-enable once VirtIO Input driver issues are resolved.
        // corevm_setup_virtio_input(handle);
    } else if has_intel_gpu {
        corevm_setup_intel_gpu(handle, config.vram_mb);
    }

    // Load firmware BEFORE ACPI tables — load_ovmf() sets vm.uefi_boot which
    // controls PM base address (0x600 vs 0xB000) and MCFG table generation.
    let bios_paths_str: Vec<&std::path::Path> = bios_paths.iter().map(|p| p.as_path()).collect();
    match config.bios_type {
        BiosType::SeaBios => setup::load_seabios(handle, bios_paths)?,
        BiosType::CoreVm => setup::load_corevm_bios(handle, bios_paths)?,
        BiosType::Uefi => {
            let vars_path = std::env::temp_dir().join(format!("{}_ovmf.fd", config.uuid));
            setup::load_ovmf(handle, bios_paths, &vars_path)?;
        }
    }

    // ACPI tables (AFTER all PCI devices AND firmware load)
    if is_windows {
        corevm_setup_acpi_tables_with_hpet(handle);
    } else {
        corevm_setup_acpi_tables(handle);
    }

    // Attach ISO (port 1 = CDROM)
    if !config.iso_image.is_empty() {
        if ColdImageSlot::uses_coresan(&config.iso_image) {
            let conn = open_san_image(ColdImageSlot::Iso, &config.iso_image)?;
            setup::attach_san_cdrom_to_ahci(handle, 1, conn.disk_size, Box::new(conn))?;
        } else {
            setup::attach_image_to_ahci(handle, &config.iso_image, 1, true)?;
            if is_windows {
                let _ = setup::attach_cdrom_to_ide(handle, &config.iso_image);
            }
        }
    }

    // Attach disk images (ports 0, 2, 3, 4, 5)
    // SAN disks (path starts with /vmm/san/) use direct UDS connection to vmm-san.
    // Local disks use traditional fd-based I/O.
    let disk_ports = [0u32, 2, 3, 4, 5];
    for (i, disk_path) in config.disk_images.iter().enumerate() {
        if !disk_path.is_empty() {
            if let Some(&port) = disk_ports.get(i) {
                if ColdImageSlot::uses_coresan(disk_path) {
                    let conn = open_san_image(ColdImageSlot::Disk(i), disk_path)?;
                    setup::attach_san_disk_to_ahci(handle, port, conn.disk_size, Box::new(conn))?;
                } else {
                    // Local disk — standard fd-based I/O (unchanged)
                    setup::attach_image_to_ahci(handle, disk_path, port, false)?;
                }
                let cache_mode = match config.disk_cache_mode {
                    DiskCacheMode::WriteBack => 0u32,
                    DiskCacheMode::WriteThrough => 1,
                    DiskCacheMode::None => 2,
                };
                setup::configure_disk_cache(handle, port, config.disk_cache_mb, cache_mode);
            }
        }
    }

    // Initial CPU state
    if config.bios_type == BiosType::Uefi {
        setup::set_initial_cpu_state_uefi(handle)?;
    } else {
        setup::set_initial_cpu_state(handle)?;
    }
    setup::setup_bda_com1(handle);

    // Create shared state
    let fb = Arc::new(Mutex::new(FrameBufferData::default()));
    let (serial_tx, _) = broadcast::channel(256);

    // Build runtime
    let rt_config = VmRuntimeConfig {
        handle,
        num_cpus,
        usb_tablet: config.usb_tablet,
        audio_enabled: config.audio_enabled,
        net_enabled: config.net_enabled,
        virtio_gpu: has_virtio_gpu,
        virtio_input: has_virtio_gpu,
        intel_gpu: has_intel_gpu,
        diagnostics: false,
        ..Default::default()
    };

    #[cfg(all(feature = "linux", target_os = "linux"))]
    let mut rt_config = rt_config;
    #[cfg(all(feature = "linux", target_os = "linux"))]
    if let Some(attachment) = owner.gpu.as_mut() {
        let target = owner.target.ok_or("Missing vGPU creation token")?;
        let (stream, pid) = attachment.take_stream()?;
        // No registry guard or VM borrow during worker I/O.
        let verified = target.verify(stream, pid)
            .map_err(|e| format!("vGPU worker verification failed: {e:?}"))?;
        // SAFETY: same exclusion as capture. The VM is private, with no
        // runtime threads, and all device setup calls have returned.
        unsafe { verified.attach(&mut rt_config) }
            .map_err(|e| format!("vGPU attachment failed: {e:?}"))?;
    }

    let mut runtime = VmRuntime::new(rt_config, libcorevm::runtime::NullEventHandler);
    let control = runtime.control_handle();

    let handler = ServerEventHandler::new(
        fb.clone(), serial_tx.clone(), control.clone(), handle,
    );
    runtime.set_handler(handler);

    let vm_thread = launch_runtime(runtime, owner)?;

    Ok(RunningVm {
        handle,
        control,
        framebuffer: fb,
        serial_tx,
        thread: vm_thread,
    })
}

// Keep the caller's VM reservation until the native runtime has accepted
// the launch. A rejected generation must never appear as a running VM.
fn launch_runtime(mut runtime: VmRuntime, owner: VmOwner) -> Result<JoinHandle<()>, String> {
    let (ready, result) = std::sync::mpsc::sync_channel(0);
    let worker = thread::Builder::new()
        .spawn(move || {
            #[cfg(all(feature = "linux", target_os = "linux"))]
            let started = match owner.target {
                Some(target) => runtime.start_for_generation(target.generation()),
                None => runtime.try_start(),
            };
            #[cfg(all(feature = "linux", not(target_os = "linux")))]
            let started = runtime.try_start();
            #[cfg(feature = "linux")]
            if let Err(error) = started {
                let _ = ready.send(Err(format!("VM start rejected: {error:?}")));
                return;
            }
            #[cfg(not(feature = "linux"))]
            runtime.start();
            #[cfg(all(feature = "linux", target_os = "linux"))]
            if runtime.is_running() {
                if let Some(attachment) = &owner.gpu { attachment.running(); }
            }
            if !runtime.is_running() {
                let reason = runtime.exit_reason();
                let _ = ready.send(Err(format!("VM failed to start: {reason}")));
            } else if ready.send(Ok(())).is_err() {
                runtime.request_stop();
            }
            runtime.wait();
            corevm_ahci_flush_caches(owner.handle);
            drop(owner);
        })
        .map_err(|e| format!("Failed to spawn VM thread: {e}"))?;

    let started = result.recv()
        .unwrap_or_else(|_| Err("VM thread exited before confirming startup".into()));
    if let Err(reason) = started {
        // Finish releasing any open CoreSAN sessions before a retry.
        let _ = worker.join();
        return Err(reason);
    }
    Ok(worker)
}

/// Resolve a SAN volume name to its UUID by querying the local vmm-san daemon.
fn resolve_san_volume_id(volume_name: &str) -> Option<String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let mut stream = TcpStream::connect("127.0.0.1:7443").ok()?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(3))).ok();
    let req = "GET /api/volumes HTTP/1.0\r\nHost: 127.0.0.1:7443\r\n\r\n";
    stream.write_all(req.as_bytes()).ok()?;

    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    let response = String::from_utf8_lossy(&buf);
    let (headers, body) = response.split_once("\r\n\r\n")?;
    if headers.lines().next()?.split_whitespace().nth(1)? != "200" {
        return None;
    }
    let volumes: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    unique_volume(&volumes, volume_name)
}

fn unique_volume(volumes: &serde_json::Value, name: &str) -> Option<String> {
    let mut found = volumes.as_array()?.iter().filter(|v| v["name"].as_str() == Some(name));
    let volume = found.next()?;
    if found.next().is_some() || volume["status"] != "online" {
        return None;
    }
    let id = volume["id"].as_str()?;
    let parsed = uuid::Uuid::parse_str(id).ok()?;
    (!parsed.is_nil() && parsed.to_string() == id).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(feature = "linux")]
    #[test]
    fn rejected_runtime_is_never_published() {
        // Zero cannot be a registry handle. No KVM guest or disk is opened.
        let runtime = VmRuntime::new(
            VmRuntimeConfig { handle: 0, ..Default::default() },
            libcorevm::runtime::NullEventHandler,
        );
        let owner = VmOwner {
            handle: 0,
            #[cfg(target_os = "linux")]
            gpu: None,
            #[cfg(target_os = "linux")]
            target: None,
        };
        let error = launch_runtime(runtime, owner).unwrap_err();
        assert!(error.contains("VM start rejected"), "{error}");
    }

    #[test]
    fn managed_storage_rejects_mixed_paths_before_allocating_a_vm() {
        let disk = "/vmm/san/main/images/disk.raw";
        let mut cfg = VmConfig::default();
        cfg.disk_images = vec![disk.into(), "".into(), "/vmm/san/second/data.raw".into()];
        cfg.iso_image = "/vmm/san/main/boot.iso".into();
        check_managed_images(&cfg).unwrap();
        for bad in ["/local.raw", "/vmm/san/main/../disk", "/vmm/san/main", disk] {
            cfg.iso_image = bad.into();
            assert!(check_managed_images(&cfg).is_err());
            cfg.iso_image.clear();
            cfg.disk_images[1] = bad.into();
            assert!(check_managed_images(&cfg).is_err());
            cfg.disk_images[1].clear();
        }
        cfg.disk_images = vec!["".into(); 5];
        assert!(check_managed_images(&cfg).is_err());
        cfg.disk_images.push(disk.into());
        assert!(check_managed_images(&cfg).is_err());
    }

    #[test]
    fn ambiguous_or_unavailable_volume_cannot_select_a_socket() {
        let id = uuid::Uuid::new_v4().to_string();
        let mut v = json!({"id":id, "name":"main","status":"online"});
        assert_eq!(unique_volume(&json!([v]),"main").as_deref(),Some(id.as_str()));
        assert!(unique_volume(&json!([v,v]),"main").is_none());
        assert!(unique_volume(&json!([v]),"other").is_none());
        v["id"] = json!("invalid");
        assert!(unique_volume(&json!([v]),"main").is_none());
        v["id"] = json!(id);
        v["status"] = json!("offline");
        assert!(unique_volume(&json!([v]),"main").is_none());
    }
}
