use crate::common::system::{detect_disks, verify_selection, DiskInfo};
use super::{disk::partition_preview, InstallConfig, ScreenResult};
use crate::common::{config::ApplianceRole, widgets::render_installer_frame};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;

#[derive(Default)]
pub struct SummaryState {
    confirmation: Option<(DiskInfo, String)>,
    offset: usize,
    max_offset: usize,
    error: Option<String>,
}

impl SummaryState {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn reviewing(&self) -> bool {
        self.confirmation.is_none()
    }

    pub fn handle_key(&mut self, key: KeyEvent, config: &mut InstallConfig) -> ScreenResult {
        self.handle_with_scan(key, config, detect_disks)
    }

    pub(super) fn handle_with_scan(
        &mut self, key: KeyEvent, config: &mut InstallConfig,
        scan: impl FnOnce() -> anyhow::Result<Vec<DiskInfo>>,
    ) -> ScreenResult {
        self.error = None;
        match key.code {
            KeyCode::Esc if self.confirmation.is_some() => self.confirmation = None,
            KeyCode::Esc => return ScreenResult::Prev,
            KeyCode::Down => self.offset = (self.offset + 1).min(self.max_offset),
            KeyCode::Up => self.offset = self.offset.saturating_sub(1),
            KeyCode::Enter => match &self.confirmation {
                _ if self.offset < self.max_offset => self.error = Some("Scroll down to review all settings first.".into()),
                _ if config.role == Some(ApplianceRole::Cluster) && config.server_port == config.cluster_port => {
                    self.error = Some("Port conflict. Use F2 to set distinct server and controller ports.".into());
                }
                None => match config.disk.clone() {
                    Some(disk) => self.confirmation = Some((disk, String::new())),
                    None => self.error = Some("No target. Press F5 to rescan and select a disk.".into()),
                },
                Some((reviewed, word)) if word == "ERASE" => {
                    if config.disk.as_ref() == Some(reviewed)
                        && scan().and_then(|disks| verify_selection(reviewed, &disks)).is_ok()
                    {
                        return ScreenResult::Next;
                    }
                    self.confirmation = None;
                    config.disk = None;
                    self.error = Some("Disk identity changed or unavailable. No writes.\nPress F5 to rescan and select the target again.".into());
                }
                Some((disk, _)) => {
                    self.confirmation = Some((disk.clone(), String::new()));
                    self.error = Some("Confirmation did not match. Type ERASE again.".into());
                }
            },
            KeyCode::Backspace => {
                if let Some((_, word)) = &mut self.confirmation {
                    word.pop();
                }
            }
            KeyCode::Char(c) if c.is_ascii_graphic() => {
                if let Some((_, word)) = &mut self.confirmation {
                    if word.len() < 12 {
                        word.push(c);
                    }
                }
            }
            _ => {}
        }
        ScreenResult::Continue
    }

    pub fn render(&mut self, frame: &mut Frame, config: &InstallConfig) {
        let area = frame.area();
        let buf = frame.buffer_mut();
        let help = if config.disk.is_none() {
            "[F5] Rescan and select a disk  [Esc] Back"
        } else if self.reviewing() {
            "[↑↓] Scroll  [F2] Expert settings  [Esc] Back  [Enter] Review erasure"
        } else {
            "[Esc] Return to review  [Enter] Erase entire disk and install"
        };
        let content = render_installer_frame(area, buf, "Review installation", help, Some((8, 8)));
        let [header, body, prompt] = Layout::vertical([
            Constraint::Length(4), Constraint::Min(1), Constraint::Length(2)
        ]).areas(content);
        if let Some(disk) = &config.disk {
            let warning = format!(
                "ALL DATA ON {} WILL BE ERASED ({:.1} GiB)\nSerial: {}\nModel: {}\n{}",
                disk.path.display(), disk.size_bytes as f64 / (1u64 << 30) as f64,
                disk.serial.as_deref().unwrap_or("unavailable"),
                if disk.model.is_empty() { "unknown" } else { &disk.model },
                partition_preview(disk.size_bytes)
            );
            Paragraph::new(warning).style(Style::default().fg(Color::Yellow)).render(header, buf);
        }
        let lines = review_lines(config, body.width as usize);
        self.max_offset = lines.len().saturating_sub(body.height as usize);
        self.offset = self.offset.min(self.max_offset);
        Paragraph::new(lines.join("\n")).scroll((self.offset as u16, 0)).render(body, buf);
        let text = if let Some(error) = &self.error {
            error.clone()
        } else if let Some((_, word)) = &self.confirmation {
            format!("Irreversible. Type ERASE and press Enter to install.\n> {word}_")
        } else if self.offset < self.max_offset {
            "More settings below. Scroll down to review. No disk writes yet.".into()
        } else {
            "No disk writes yet. F2 changes ports, CLI access and certificates.".into()
        };
        Paragraph::new(text).style(Style::default().fg(Color::Cyan)).render(prompt, buf);
    }
}

fn review_lines(config: &InstallConfig, width: usize) -> Vec<String> {
    let role = match config.role {
        Some(ApplianceRole::Server) => "Server",
        Some(ApplianceRole::Cluster) => "Cluster controller + local server",
        None => "Missing role",
    };
    let mut rows = vec![format!("Role: {role}    Locale: {}", config.language)];
    if let Some(net) = &config.network {
        let address = if net.dhcp { "DHCP" } else { net.address.as_deref().unwrap_or("missing") };
        rows.push(format!("Host: {}    Interface: {}    IPv4: {address}", net.hostname, net.interface));
        if !net.dhcp {
            rows.push(format!("Gateway: {}    DNS: {}", net.gateway.as_deref().unwrap_or("none"),
                if net.dns.is_empty() { "none".into() } else { net.dns.join(", ") }));
        }
    }
    rows.push(format!("Timezone: {}    NTP: {}", config.timezone,
        if config.ntp_enabled { config.ntp_server.as_str() } else { "disabled" }));
    if config.ntp_enabled && config.ntp_server.parse::<std::net::IpAddr>().is_err()
        && config.network.as_ref().is_some_and(|net| !net.dhcp && net.dns.is_empty()) {
        rows.push("NTP needs DNS. Set DNS, use an NTP IP, or disable NTP.".into());
    }
    rows.push(format!("Linux root password: {}    Additional user: {}",
        if config.root_password.is_empty() { "missing" } else { "set" },
        if config.username.is_empty() { "none" } else { &config.username }));
    let mut services = format!("HTTP server: {}", config.server_port);
    if config.role == Some(ApplianceRole::Cluster) {
        services.push_str(&format!("    HTTP controller: {}", config.cluster_port));
    }
    rows.push(services);
    rows.push(format!("CLI: {}    Certificate: {} (stored only)",
        if config.cli_access_enabled { "enabled" } else { "restricted" },
        if config.self_signed_cert { "self-signed" } else { "import" }));
    if let Some(path) = &config.cert_path {
        rows.push(format!("Certificate file: {}", path.display()));
    }
    rows.push("HTTP is unencrypted. Use an isolated management network.".into());
    let mut lines = Vec::new();
    for row in rows {
        let mut line = String::new();
        for c in row.chars() {
            if Line::raw(line.as_str()).width() + Span::raw(c.to_string()).width() > width {
                lines.push(std::mem::take(&mut line));
            }
            line.push(c);
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::terminal_text;

    #[test]
    fn erase_is_bound_to_the_reviewed_disk_until_the_final_scan() {
        let disk = DiskInfo {
            path: "/dev/fixture".into(), serial: Some("reviewed".into()),
            size_bytes: 16 << 30, sequence: 17, model: "fixture".into(), blank: true,
        };
        let mut replacement = disk.clone();
        replacement.serial = Some("changed".into());
        let mut reused = disk.clone();
        reused.sequence += 1;
        let mut moved = disk.clone();
        moved.path = "/dev/other".into();
        for scan in [
            Ok(vec![]), Ok(vec![replacement.clone()]), Ok(vec![reused]), Ok(vec![moved]),
            Ok(vec![disk.clone(), replacement.clone()]), Err(anyhow::anyhow!("scan failed")),
        ] {
            let mut cfg = InstallConfig { disk: Some(disk.clone()), ..Default::default() };
            let mut screen = SummaryState::new();
            screen.handle_key(KeyCode::Enter.into(), &mut cfg);
            for c in "ERASE".chars() {
                screen.handle_key(KeyCode::Char(c).into(), &mut cfg);
            }
            let result = screen.handle_with_scan(KeyCode::Enter.into(), &mut cfg, || scan);
            assert!(matches!(result, ScreenResult::Continue));
            assert!(screen.reviewing() && cfg.disk.is_none());
            let text = terminal_text(|frame| screen.render(frame, &cfg));
            assert!(text.contains("No writes") && text.contains("F5"), "{text}");
        }
        let mut cfg = InstallConfig { disk: Some(disk), ..Default::default() };
        let mut screen = SummaryState::new();
        screen.handle_key(KeyCode::Enter.into(), &mut cfg);
        cfg.disk = Some(replacement.clone());
        for c in "ERASE".chars() {
            screen.handle_key(KeyCode::Char(c).into(), &mut cfg);
        }
        let result = screen.handle_with_scan(KeyCode::Enter.into(), &mut cfg, || Ok(vec![replacement]));
        assert!(matches!(result, ScreenResult::Continue) && cfg.disk.is_none());
    }

    #[test]
    fn long_review_requires_scrolling_and_keeps_target_visible() {
        let mut config = InstallConfig {
            disk: Some(DiskInfo {
                path: "/dev/vda".into(),
                serial: Some("review-disk".into()),
                size_bytes: 16 << 30,
                sequence: 1,
                model: "fixture".into(),
                blank: true,
            }),
            cert_path: Some(format!("/{}end.pem", "long/".repeat(220)).into()),
            ..Default::default()
        };
        let mut review = SummaryState::new();
        let top = terminal_text(|f| review.render(f, &config));
        assert!(top.contains("More settings below"));
        review.handle_key(KeyCode::Enter.into(), &mut config);
        assert!(review.reviewing());
        for _ in 0..review.max_offset {
            review.handle_key(KeyCode::Down.into(), &mut config);
        }
        let bottom = terminal_text(|f| review.render(f, &config));
        assert!(bottom.contains("review-disk") && bottom.contains("HTTP is unencrypted"), "{bottom}");
        review.handle_key(KeyCode::Enter.into(), &mut config);
        assert!(!review.reviewing());
    }
}
