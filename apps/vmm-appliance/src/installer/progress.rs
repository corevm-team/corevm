use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::{Gauge, Paragraph, Wrap};
use ratatui::Frame;

use crate::common::{
    certs::{generate_management_cert, import_certificates},
    config::{ApplianceConfig, ApplianceRole, write_vmm_cluster_config, write_vmm_server_config_full},
    firewall::{write_nftables_config, FirewallConfig},
    network::{detect_interfaces, management_mac, write_management},
    system::{
        configure_chrony, configure_fstab, create_user, enable_service, extract_rootfs,
        format_partitions, install_grub, is_efi_booted, mount_target, partition_disk, reboot,
        set_hostname, set_locale, set_root_password, set_timezone,
    },
    widgets::{render_installer_frame, ACCENT_COLOR},
};

use super::{InstallConfig, ScreenResult};

pub(super) fn write_service_configs(
    target: &Path, server: u16, controller: Option<u16>, cli_access: bool,
) -> anyhow::Result<()> {
    write_vmm_server_config_full(target, server, "/var/lib/vmm", "/var/log/vmm/vmm-server.log", cli_access)?;
    if let Some(port) = controller {
        write_vmm_cluster_config(target, port, "/var/lib/vmm-cluster", "/var/log/vmm/vmm-cluster.log")?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Info slides shown during installation
// ---------------------------------------------------------------------------

const INFO_SLIDES: &[(&str, &str)] = &[
    (
        "Welcome to CoreVM",
        "CoreVM is a lightweight virtualization platform\n\
         built for performance, simplicity, and security.\n\
         \n\
         Your appliance is being configured now.",
    ),
    (
        "Hardware Virtualization",
        "CoreVM leverages KVM for near-native performance.\n\
         Virtual machines run directly on the CPU with\n\
         minimal overhead, giving you the best possible\n\
         speed for your workloads.",
    ),
    (
        "Web Management",
        "Once installation completes, you can manage your\n\
         appliance through the built-in web interface.\n\
         Create and manage virtual machines, configure\n\
         networking, and monitor system health.",
    ),
    (
        "CoreSAN cluster storage",
        "Use CoreSAN on every participating host.\n\
         Configure matching peer credentials, then check\n\
         peer reachability and quorum. VM disks require\n\
         an online volume with a local CoreSAN socket.",
    ),
    (
        "Clustering",
        "Deploy multiple CoreVM nodes as a cluster for\n\
         restart HA and cold migration. The cluster\n\
         controller coordinates workloads automatically\n\
         across all nodes.",
    ),
    (
        "Security First",
        "CoreVM comes hardened out of the box with nftables\n\
         firewall, SSH root login disabled,\n\
         and minimal attack surface. Your infrastructure\n\
         stays protected by default.",
    ),
    (
        "Direct Console UI",
        "After installation, the DCUI on tty1 provides\n\
         direct access to appliance management without\n\
         needing a browser. Configure network, passwords,\n\
         certificates, and more from the console.",
    ),
    (
        "Offline Updates",
        "Keep your appliance up to date with offline update\n\
         packages. No internet connection required for\n\
         updates — just upload the package through the\n\
         DCUI or web interface.",
    ),
];

const SLIDE_INTERVAL_SECS: u64 = 8;

// ---------------------------------------------------------------------------
// ProgressMsg
// ---------------------------------------------------------------------------

enum ProgressMsg {
    FirstDiskWrite,
    Update(f64, String),
    Done(String),
    Error(String),
}

// ---------------------------------------------------------------------------
// ProgressState
// ---------------------------------------------------------------------------

pub struct ProgressState {
    progress: f64,
    status_text: String,
    rx: Option<mpsc::Receiver<ProgressMsg>>,
    started: bool,
    writes_started: bool,
    start_time: Instant,
    done: bool,
    done_url: String,
    error: Option<String>,
}

fn recovery_error(reason: &str, writes_started: bool) -> String {
    let next = if writes_started {
        "Disk may be partially overwritten. Do not boot it. Preserve logs, remove fw_cfg and inspect the target before a fresh install."
    } else {
        "No target disk writes. Check the disk and ISO, then restart the installer."
    };
    format!("{next}\n\n{reason}")
}

impl ProgressState {
    pub fn new() -> Self {
        Self {
            progress: 0.0,
            status_text: String::new(),
            rx: None,
            started: false,
            writes_started: false,
            start_time: Instant::now(),
            done: false,
            done_url: String::new(),
            error: None,
        }
    }

    fn current_slide(&self) -> usize {
        let elapsed = self.start_time.elapsed().as_secs();
        ((elapsed / SLIDE_INTERVAL_SECS) as usize) % INFO_SLIDES.len()
    }

    fn start(&mut self, config: &InstallConfig) {
        self.started = true;
        self.start_time = Instant::now();

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);

        let Some(selected) = config.disk.clone() else {
            self.error = Some(recovery_error("Missing installation disk", false));
            return;
        };
        let disk = selected.path.clone();
        let network = config.network.clone();
        let timezone = config.timezone.clone();
        let ntp_enabled = config.ntp_enabled;
        let ntp_server = config.ntp_server.clone();
        let root_password = config.root_password.clone();
        let username = config.username.clone();
        let user_password = config.user_password.clone();
        let server_port = config.server_port;
        let controller = config.controller_port();
        let cli_access_enabled = config.cli_access_enabled;
        let self_signed_cert = config.self_signed_cert;
        let cert_path = config.cert_path.clone();
        let key_path = config.key_path.clone();
        let language = config.language.clone();
        let role = config.role.clone().unwrap_or(ApplianceRole::Server);

        thread::spawn(move || {
            let writes_started = std::cell::Cell::new(false);
            let send = |msg: ProgressMsg| {
                let _ = tx.send(match msg {
                    ProgressMsg::Error(err) => ProgressMsg::Error(recovery_error(&err, writes_started.get())),
                    other => other,
                });
            };

            let target = Path::new("/mnt/target");
            let efi = is_efi_booted();

            let Some(net) = network.as_ref() else {
                send(ProgressMsg::Error("Missing management network".into()));
                return;
            };
            // Resolve the selected NIC and both service ports before touching the disk.
            let mac = match detect_interfaces().and_then(|nics| management_mac(net, &nics).map(str::to_owned)) {
                Ok(mac) => mac,
                Err(err) => {
                    send(ProgressMsg::Error(format!("Invalid management network: {err}")));
                    return;
                }
            };
            let fw_config = match FirewallConfig::appliance(server_port, controller) {
                Ok(config) => config,
                Err(err) => {
                    send(ProgressMsg::Error(format!("Invalid service ports: {err}")));
                    return;
                }
            };
            let static_ip = net.address.as_deref()
                .and_then(|cidr| crate::common::network::validate_cidr(cidr).ok());
            let tz = if timezone.is_empty() { "UTC".to_string() } else { timezone };
            if let Err(err) = crate::common::time::check_zone(Path::new("/"), &tz) {
                send(ProgressMsg::Error(format!("Invalid or missing timezone {tz}: {err}")));
                return;
            }
            let archive = Path::new("/opt/vmm/rootfs.tar.gz");
            send(ProgressMsg::Update(0.01, "Verifying installation media...".into()));
            let space = match crate::common::media::verify_media(archive, target) {
                Ok(space) => space,
                Err(err) => {
                    send(ProgressMsg::Error(format!("Preflight failed: {err:#}")));
                    return;
                }
            };

            // 1. Partition disk
            if let Err(e) = partition_disk(&selected, efi, || {
                writes_started.set(true);
                send(ProgressMsg::FirstDiskWrite);
                send(ProgressMsg::Update(0.05, "Partitioning disk...".into()));
            }) {
                send(ProgressMsg::Error(format!("Partition failed: {:#}", e)));
                return;
            }

            // 2. Format partitions
            send(ProgressMsg::Update(0.10, "Formatting partitions...".into()));
            if let Err(e) = format_partitions(&disk, efi) {
                send(ProgressMsg::Error(format!("Format failed: {:#}", e)));
                return;
            }

            // 3. Mount target
            send(ProgressMsg::Update(0.15, "Mounting target filesystem...".into()));
            let mut mounts = match mount_target(&disk, target, efi) {
                Ok(mounts) => mounts,
                Err(e) => {
                    send(ProgressMsg::Error(format!("Mount failed: {e:#}")));
                    return;
                }
            };

            if let Err(err) = space.check_mounted(target) {
                send(ProgressMsg::Error(format!("Target space check failed: {err:#}")));
                return;
            }

            // 4. Extract rootfs
            send(ProgressMsg::Update(0.20, "Extracting system files...".into()));
            if let Err(e) = extract_rootfs(archive, target) {
                send(ProgressMsg::Error(format!("Rootfs extraction failed: {:#}", e)));
                return;
            }

            // 5. Configure system
            send(ProgressMsg::Update(0.50, "Configuring system...".into()));
            let hostname = net.hostname.clone();
            if let Err(e) = set_hostname(target, &hostname) {
                send(ProgressMsg::Error(format!("set_hostname failed: {:#}", e)));
                return;
            }
            let locale = if language.is_empty() { "en_US.UTF-8".to_string() } else { language };
            if let Err(e) = set_locale(target, &locale) {
                send(ProgressMsg::Error(format!("set_locale failed: {:#}", e)));
                return;
            }
            if let Err(e) = set_timezone(target, &tz) {
                send(ProgressMsg::Error(format!("set_timezone failed: {:#}", e)));
                return;
            }
            if let Err(e) = configure_fstab(target, &disk, efi) {
                send(ProgressMsg::Error(format!("configure_fstab failed: {:#}", e)));
                return;
            }

            // 6. Configure network
            send(ProgressMsg::Update(0.55, "Configuring network...".into()));
            if let Err(e) = write_management(target, net, &mac) {
                send(ProgressMsg::Error(format!("Writing management network failed: {e:#}")));
                return;
            }

            // 7. Configure NTP
            send(ProgressMsg::Update(0.60, "Configuring time synchronization...".into()));
            let ntp_srv = if ntp_server.is_empty() { "pool.ntp.org".to_string() } else { ntp_server };
            if let Err(e) = configure_chrony(target, ntp_enabled, &ntp_srv) {
                send(ProgressMsg::Error(format!("configure_chrony failed: {:#}", e)));
                return;
            }

            // 8. Create users
            send(ProgressMsg::Update(0.65, "Creating user accounts...".into()));
            if let Err(e) = set_root_password(target, &root_password) {
                send(ProgressMsg::Error(format!("set_root_password failed: {:#}", e)));
                return;
            }
            if !username.is_empty() {
                if let Err(e) = create_user(target, &username, &user_password, true) {
                    send(ProgressMsg::Error(format!("create_user failed: {:#}", e)));
                    return;
                }
            }

            // 9. Certificates
            send(ProgressMsg::Update(0.70, "Generating TLS certificates...".into()));
            if self_signed_cert {
                if let Err(e) = generate_management_cert(target, &hostname, static_ip) {
                    send(ProgressMsg::Error(format!("Certificate generation failed: {:#}", e)));
                    return;
                }
            } else if let (Some(cp), Some(kp)) = (&cert_path, &key_path) {
                if let Err(e) = import_certificates(target, cp, kp) {
                    send(ProgressMsg::Error(format!("import_certificates failed: {:#}", e)));
                    return;
                }
            }

            // 10. Service config
            send(ProgressMsg::Update(0.75, "Writing service configuration...".into()));
            if let Err(e) = write_service_configs(target, server_port, controller, cli_access_enabled) {
                send(ProgressMsg::Error(format!("Writing service configuration failed: {e:#}")));
                return;
            }
            let host = static_ip.map(|ip| ip.to_string()).unwrap_or_else(|| hostname.clone());
            let web_url = format!("http://{host}:{}", controller.unwrap_or(server_port));
            let appliance_config = ApplianceConfig {
                role: role.clone(),
                language: locale.clone(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            };
            let config_path = target.join("etc/vmm/appliance.toml");
            if let Err(e) = appliance_config.save(&config_path) {
                send(ProgressMsg::Error(format!("ApplianceConfig save failed: {:#}", e)));
                return;
            }

            if let Err(e) = crate::common::san::mark_fresh_target(target) {
                send(ProgressMsg::Error(format!("Fresh CoreSAN target check failed: {e:#}")));
                return;
            }

            // 10b. Enable services
            // vmm-server and vmm-san always run (every node is a hypervisor + storage node)
            for svc in &["vmm-server.service", "vmm-san.service", "vmm-s3gw.service"] {
                if let Err(e) = enable_service(target, svc) {
                    send(ProgressMsg::Error(format!("enable_service({}) failed: {}", svc, e)));
                    return;
                }
            }
            // Cluster-Management role additionally needs vmm-cluster
            if matches!(role, ApplianceRole::Cluster) {
                if let Err(e) = enable_service(target, "vmm-cluster.service") {
                    send(ProgressMsg::Error(format!("enable_service(vmm-cluster) failed: {:#}", e)));
                    return;
                }
            }

            // 11. Firewall
            send(ProgressMsg::Update(0.80, "Configuring firewall...".into()));
            if let Err(e) = write_nftables_config(target, &fw_config) {
                send(ProgressMsg::Error(format!("write_nftables_config failed: {:#}", e)));
                return;
            }

            // 12. SSH hardening
            send(ProgressMsg::Update(0.85, "Hardening SSH configuration...".into()));
            let sshd_drop_dir = target.join("etc/ssh/sshd_config.d");
            if let Err(e) = fs::create_dir_all(&sshd_drop_dir) {
                send(ProgressMsg::Error(format!("Failed to create sshd_config.d: {}", e)));
                return;
            }
            let sshd_conf = "PermitRootLogin no\n";
            if let Err(e) = fs::write(sshd_drop_dir.join("10-corevm.conf"), sshd_conf) {
                send(ProgressMsg::Error(format!("Failed to write sshd config: {}", e)));
                return;
            }

            // 13. Install GRUB
            send(ProgressMsg::Update(0.90, "Installing bootloader...".into()));
            if let Err(e) = install_grub(target, &disk, efi) {
                send(ProgressMsg::Error(format!("install_grub failed: {:#}", e)));
                return;
            }

            // 14. Unmount
            send(ProgressMsg::Update(0.95, "Finalizing installation...".into()));
            if let Err(e) = mounts.unmount() {
                send(ProgressMsg::Error(format!("unmount_target failed: {:#}", e)));
                return;
            }

            // Done
            send(ProgressMsg::Done(web_url));
        });
    }

    pub(super) fn unattended(config: &InstallConfig) -> anyhow::Result<()> {
        let mut state = Self::new();
        state.start(config);
        if let Some(err) = state.error {
            anyhow::bail!("{err}");
        }
        let rx = state.rx.unwrap();
        let mut writes_started = false;
        for msg in &rx {
            match msg {
                ProgressMsg::FirstDiskWrite => writes_started = true,
                ProgressMsg::Update(_, status) => println!("{status}"),
                ProgressMsg::Error(err) => {
                    // Wait for the worker's mount guards before exiting the live service.
                    for _ in &rx {}
                    anyhow::bail!("{err}");
                }
                ProgressMsg::Done(url) => {
                    println!("CoreVM installation complete: {url}");
                    return Ok(());
                }
            }
        }
        anyhow::bail!("{}", recovery_error("Installation worker stopped unexpectedly", writes_started))
    }

    pub fn tick(&mut self) {
        let Some(rx) = &self.rx else { return };
        loop {
            let msg = match rx.try_recv() {
                Ok(msg) => msg,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if !self.done && self.error.is_none() {
                        self.error = Some(recovery_error("Installer stopped unexpectedly.", self.writes_started));
                    }
                    break;
                }
            };
            match msg {
                ProgressMsg::FirstDiskWrite => self.writes_started = true,
                ProgressMsg::Update(progress, status) => {
                    self.progress = progress.clamp(0.0, 1.0);
                    self.status_text = status;
                }
                ProgressMsg::Done(url) => {
                    self.progress = 1.0;
                    self.status_text = "Installation complete.".into();
                    self.done_url = url;
                    self.done = true;
                }
                ProgressMsg::Error(err) => {
                    self.error = Some(err);
                }
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, _config: &mut InstallConfig) -> ScreenResult {
        if self.done {
            if key.code == KeyCode::Enter {
                if let Err(err) = reboot() {
                    self.status_text = format!("Reboot failed: {err}. Restart manually.");
                }
            }
        }
        ScreenResult::Continue
    }

    pub fn render(&mut self, frame: &mut Frame, config: &InstallConfig) {
        if !self.started {
            self.start(config);
        }

        self.tick();

        let area = frame.area();
        let buf = frame.buffer_mut();

        // Error state
        if let Some(ref err) = self.error {
            let content = render_installer_frame(
                area, buf,
                "Installation Failed",
                "Record error. Check target and media before rebooting.",
                None,
            );

            Paragraph::new(err.as_str())
                .style(Style::default().fg(Color::Red))
                .wrap(Wrap { trim: true })
                .render(content, buf);
            return;
        }

        // Completion state
        if self.done {
            let content = render_installer_frame(
                area, buf,
                "Installation Complete",
                if self.status_text.starts_with("Reboot failed") {
                    &self.status_text
                } else {
                    "[Enter] Reboot"
                },
                None,
            );

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(0),    // 0: message area
                    Constraint::Length(1),  // 1: gap
                    Constraint::Length(1),  // 2: progress bar
                ])
                .split(content);

            let msg = format!(
                "CoreVM has been successfully installed.\n\n\
                 Web UI:  {}\n\n\
                 Boot from disk. Remove ISO and any fw_cfg request.\n\
                 DCUI on tty1: F1 Network, F5 Services, F7 Logs.\n\
                 New web database: admin / admin (not Linux root).\n\
                 Change each password before registering hosts.\n\
                 HTTP only. Keep management traffic isolated.",
                self.done_url
            );
            let content_area = centered_horizontal(chunks[0], 60);
            Paragraph::new(msg)
                .style(Style::default().fg(Color::White))
                .wrap(Wrap { trim: true })
                .render(content_area, buf);

            let bar_area = centered_horizontal(chunks[2], 60);
            Gauge::default()
                .gauge_style(Style::default().fg(Color::Green).bg(Color::DarkGray))
                .percent(100)
                .label("100%")
                .render(bar_area, buf);
            return;
        }

        // Installing state — info slides + progress bar
        let content = render_installer_frame(
            area, buf,
            "Installing CoreVM Appliance",
            "",
            None,
        );

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),  // 0: gap
                Constraint::Min(0),    // 1: slide content area
                Constraint::Length(1),  // 2: gap
                Constraint::Length(1),  // 3: status text
                Constraint::Length(1),  // 4: progress bar
            ])
            .split(content);

        // Info slide
        let slide_idx = self.current_slide();
        let (slide_title, slide_body) = INFO_SLIDES[slide_idx];

        let slide_area = centered_horizontal(chunks[1], 56);
        let slide_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // slide title
                Constraint::Length(1), // gap
                Constraint::Min(0),   // slide body
            ])
            .split(slide_area);

        Paragraph::new(slide_title)
            .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD))
            .alignment(Alignment::Center)
            .render(slide_chunks[0], buf);

        Paragraph::new(slide_body)
            .style(Style::default().fg(Color::Gray))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true })
            .render(slide_chunks[2], buf);

        // Slide indicator dots
        let dots: String = (0..INFO_SLIDES.len())
            .map(|i| if i == slide_idx { "o" } else { "." })
            .collect::<Vec<_>>()
            .join(" ");
        if slide_chunks[2].height > 6 {
            let dot_area = Rect {
                y: slide_chunks[2].y + slide_chunks[2].height - 1,
                height: 1,
                ..slide_chunks[2]
            };
            Paragraph::new(dots)
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Center)
                .render(dot_area, buf);
        }

        // Status text
        Paragraph::new(self.status_text.as_str())
            .style(Style::default().fg(Color::Gray))
            .alignment(Alignment::Center)
            .render(chunks[3], buf);

        // Progress bar with percentage label
        let bar_area = centered_horizontal(chunks[4], 60);
        let pct = (self.progress * 100.0) as u16;
        Gauge::default()
            .gauge_style(Style::default().fg(ACCENT_COLOR).bg(Color::DarkGray))
            .percent(pct)
            .label(format!("{}%", pct))
            .render(bar_area, buf);
    }
}

fn centered_horizontal(area: Rect, width: u16) -> Rect {
    let w = width.min(area.width);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    Rect { x, width: w, ..area }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_guidance_distinguishes_before_and_after_first_write() {
        for (started, expected) in [(false, "No target disk writes"), (true, "Do not boot it")] {
            let mut state = ProgressState::new();
            state.started = true;
            let (tx, rx) = mpsc::channel();
            state.rx = Some(rx);
            tx.send(ProgressMsg::Update(0.01, "testing".into())).unwrap();
            if started { tx.send(ProgressMsg::FirstDiskWrite).unwrap(); }
            drop(tx);
            let text = crate::common::terminal_text(|frame| state.render(frame, &InstallConfig::default()));
            assert!(text.contains(expected), "{text}");
            assert!(!state.done);
        }
    }

    #[test]
    fn stopped_worker_never_reports_success_or_hangs() {
        let mut state = ProgressState::new();
        let (tx, rx) = mpsc::channel();
        state.rx = Some(rx);
        drop(tx);
        state.tick();
        assert!(!state.done);
        assert!(state.error.unwrap().contains("unexpectedly"));
    }

    #[test]
    fn terminal_message_survives_channel_close() {
        let mut state = ProgressState::new();
        let (tx, rx) = mpsc::channel();
        state.rx = Some(rx);
        tx.send(ProgressMsg::Done("http://10.77.0.13:9443".into())).unwrap();
        drop(tx);
        state.tick();
        assert!(state.done);
        assert!(state.error.is_none());
    }
}
