use std::fs;
use std::path::Path;
use std::process::Command;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::common::widgets::TextInput;
use crate::common::config::service_port;
use crate::common::firewall::{write_nftables_config, FirewallConfig, apply_nftables};

pub enum DialogResult {
    Continue,
    Close,
}

pub struct Dialog {
    port_input: TextInput,
    message: Option<(String, bool)>,
    config_path: String,
    service_name: String,
    is_cluster: bool,
}

impl Dialog {
    pub fn new() -> Self {
        let (config_path, service_name, is_cluster, current_port) = detect_config();

        let mut port_input = TextInput::new("Service port (1-65535):");
        port_input.value = current_port.to_string();
        port_input.cursor = port_input.value.chars().count();
        port_input.focused = true;

        Self {
            port_input,
            message: None,
            config_path,
            service_name,
            is_cluster,
        }
    }

    fn save(&mut self) {
        let port_str = self.port_input.value.trim().to_string();
        let port: u16 = match port_str.parse() {
            Ok(p) if p >= 1 => p,
            _ => {
                self.message = Some(("Invalid port: must be 1-65535.".to_string(), true));
                return;
            }
        };

        let role = crate::common::config::ApplianceConfig::load(Path::new("/etc/vmm/appliance.toml"));
        if !role.is_ok_and(|cfg| (cfg.role == crate::common::config::ApplianceRole::Cluster) == self.is_cluster) {
            self.message = Some(("Check appliance.toml and reopen F3. Cannot confirm appliance role.".into(), true));
            return;
        }
        let server = if self.is_cluster {
            let Some(server) = service_port("/etc/vmm/vmm-server.toml") else {
                self.message = Some(("Cannot read server port. Check vmm-server.toml first.".into(), true));
                return;
            };
            server
        } else {
            port
        };
        let fw_config = match FirewallConfig::appliance(server, self.is_cluster.then_some(port)) {
            Ok(config) => config,
            Err(err) => {
                self.message = Some((err.to_string(), true));
                return;
            }
        };

        // Read, modify, and write back the TOML file
        match update_port_in_toml(&self.config_path, port) {
            Err(e) => {
                self.message = Some((format!("Failed to update config: {}", e), true));
                return;
            }
            Ok(_) => {}
        }

        // Update nftables — regenerate full config with all service ports
        if let Err(err) = write_nftables_config(Path::new("/"), &fw_config).and_then(|_| apply_nftables()) {
            self.message = Some((format!("Port saved but firewall failed: {err}. Check F7 before restarting."), true));
            return;
        }

        // Restart service
        match Command::new("systemctl")
            .args(["restart", &self.service_name])
            .status()
        {
            Ok(s) if s.success() => {
                self.message = Some((format!("Port updated to {}. Service restarted.", port), false));
            }
            Ok(_) => {
                self.message = Some((format!("Port updated to {}. Service restart failed.", port), true));
            }
            Err(e) => {
                self.message = Some((format!("Port updated. Could not restart service: {}", e), true));
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult {
        if let Some((_, failed)) = self.message.take() {
            return if failed && key.code != KeyCode::Esc {
                DialogResult::Continue
            } else {
                DialogResult::Close
            };
        }

        match key.code {
            KeyCode::Esc => return DialogResult::Close,
            KeyCode::Enter => self.save(),
            _ => self.port_input.handle_key(key),
        }
        DialogResult::Continue
    }

    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let popup_width = area.width.min(60).max(40);
        let popup_height = 14u16.min(area.height);
        let popup = centered_rect(popup_width, popup_height, area);

        let buf = frame.buffer_mut();
        Clear.render(popup, buf);

        let title = format!(" Service Port (F3) - {} ", self.service_name);
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title_style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));

        let inner = block.inner(popup);
        block.render(popup, buf);

        if let Some((msg, is_err)) = &self.message {
            let color = if *is_err { Color::Red } else { Color::Green };
            Paragraph::new(format!("{}\n\n{}", msg, if *is_err {
                "[Enter] Edit  [Esc] Cancel"
            } else {
                "[Enter] Close"
            }))
                .style(Style::default().fg(color))
                .wrap(ratatui::widgets::Wrap { trim: true })
                .render(inner, buf);
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(inner);

        self.port_input.render(chunks[0], buf);
        Paragraph::new("[Enter] Save  [Esc] Cancel")
            .style(Style::default().fg(Color::DarkGray))
            .render(chunks[2], buf);
    }
}

fn detect_config() -> (String, String, bool, u16) {
    let server_path = "/etc/vmm/vmm-server.toml";
    let cluster_path = "/etc/vmm/vmm-cluster.toml";

    let cluster = crate::common::config::ApplianceConfig::load(Path::new("/etc/vmm/appliance.toml"))
        .is_ok_and(|cfg| cfg.role == crate::common::config::ApplianceRole::Cluster);
    if cluster {
        let port = service_port(cluster_path).unwrap_or(9443);
        (cluster_path.to_string(), "vmm-cluster".to_string(), true, port)
    } else {
        let port = service_port(server_path).unwrap_or(8443);
        (server_path.to_string(), "vmm-server".to_string(), false, port)
    }
}

fn update_port_in_toml(path: &str, port: u16) -> anyhow::Result<()> {
    let content = fs::read_to_string(path)?;
    let section = "[server]";
    let mut in_section = false;
    let mut replaced = false;
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();

    for line in lines.iter_mut() {
        let trimmed = line.trim().to_string();
        if trimmed == section {
            in_section = true;
            continue;
        }
        if in_section && trimmed.starts_with('[') {
            in_section = false;
        }
        if in_section && trimmed.split_once('=').is_some_and(|(key, _)| key.trim() == "port") {
            *line = format!("port = {}", port);
            replaced = true;
        }
    }

    if !replaced {
        // Insert port under section header
        let mut new_lines = Vec::new();
        let mut inserted = false;
        for line in &lines {
            new_lines.push(line.clone());
            if line.trim() == section && !inserted {
                new_lines.push(format!("port = {}", port));
                inserted = true;
            }
        }
        if !inserted {
            new_lines.push(section.to_string());
            new_lines.push(format!("port = {}", port));
        }
        lines = new_lines;
    }

    let updated = lines.join("\n") + "\n";
    let parsed = updated.parse::<toml::Value>().map_err(|_| anyhow::anyhow!("Invalid service TOML"))?;
    anyhow::ensure!(parsed.get("server").and_then(|s| s.get("port")).and_then(toml::Value::as_integer)
        == Some(i64::from(port)), "Could not set service port");
    fs::write(path, updated)
        .map_err(|e| anyhow::anyhow!("Failed to write {}: {}", path, e))
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect { x, y, width: width.min(area.width), height: height.min(area.height) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fixtures::TestDir;

    #[test]
    fn port_edit_preserves_other_keys_and_rejects_malformed_toml() {
        let dir = TestDir::new();
        let file = dir.join("service.toml");
        let path = file.to_str().unwrap();
        fs::write(path, "[server]\nport = 18443 # custom\nport_range = 3\n[other]\nport = 2\n").unwrap();
        assert_eq!(service_port(path), Some(18443));
        update_port_in_toml(path, 19443).unwrap();
        assert_eq!(service_port(path), Some(19443));
        let parsed = fs::read_to_string(path).unwrap().parse::<toml::Value>().unwrap();
        assert_eq!(parsed["server"]["port_range"].as_integer(), Some(3));
        assert_eq!(parsed["other"]["port"].as_integer(), Some(2));

        let invalid = "[server\nport = 8443\n";
        fs::write(path, invalid).unwrap();
        assert_eq!(service_port(path), None);
        assert!(update_port_in_toml(path, 19443).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), invalid);
    }
}
