use std::fs;
mod trial;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use std::time::Instant;
use trial::{Backend, Trial};

use crate::common::network::NetworkConfig;
use crate::common::widgets::{SelectList, TextInput};

const RESELECT: &str = "Missing management NIC - select a replacement with Down";

pub enum DialogResult {
    Continue,
    Close,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Interface,
    Mode,
    Address,
    Gateway,
    Dns,
    Hostname,
}

impl Field {
    fn next(self, dhcp: bool) -> Self {
        match self {
            Field::Interface => Field::Mode,
            Field::Mode => {
                if dhcp {
                    Field::Hostname
                } else {
                    Field::Address
                }
            }
            Field::Address => Field::Gateway,
            Field::Gateway => Field::Dns,
            Field::Dns => Field::Hostname,
            Field::Hostname => Field::Interface,
        }
    }
    fn prev(self, dhcp: bool) -> Self {
        match self {
            Field::Interface => Field::Hostname,
            Field::Mode => Field::Interface,
            Field::Address => Field::Mode,
            Field::Gateway => Field::Address,
            Field::Dns => Field::Gateway,
            Field::Hostname => {
                if dhcp {
                    Field::Mode
                } else {
                    Field::Dns
                }
            }
        }
    }
}

pub struct Dialog {
    iface_list: SelectList,
    mode_list: SelectList,
    address: TextInput,
    gateway: TextInput,
    dns: TextInput,
    hostname: TextInput,
    focus: Field,
    message: Option<String>,
    failed: bool,
    io: Backend,
    pending: Option<Trial>,
}

impl Dialog {
    pub fn new() -> Self {
        Self::with_backend(Backend::live())
    }

    pub fn recover_on_start() -> Option<Self> {
        let io = Backend::live();
        if matches!(io.root.join(trial::RECORD).try_exists(), Ok(false)) {
            return None;
        }
        Some(Self::with_backend(io))
    }

    fn with_backend(io: Backend) -> Self {
        let message = match io.recover() {
            Ok(false) => None,
            Ok(true) => Some("Interrupted F1 change. Previous files restored and networkd restarted. Check IP and access.".into()),
            Err(err) => Some(format!("ROLLBACK FAILED: {err:#}. Check /etc/vmm/f1-rollback.json in F10. Reopen F1 to retry.")),
        };
        let interfaces = (io.interfaces)().unwrap_or_default();
        let iface_names = interfaces.iter().map(|i| i.name.clone()).collect();

        let mut iface_list = SelectList::new("Interface:", iface_names);
        iface_list.focused = true;

        let mut mode_list =
            SelectList::new("Mode:", vec!["DHCP".to_string(), "Static".to_string()]);

        let mut address = TextInput::new("Address (CIDR):");
        let mut gateway = TextInput::new("Gateway:");
        let mut dns = TextInput::new("DNS (comma-separated):");
        let mut hostname = TextInput::new("Hostname:");

        // Try to load current config
        let net_path = io.root.join("etc/systemd/network/10-management.network");
        if let Ok(content) = fs::read_to_string(net_path) {
            if let Some(name) = crate::common::network::management_interface(&content, &interfaces)
            {
                if let Some(index) = interfaces.iter().position(|nic| nic.name == name) {
                    iface_list.selected = index;
                }
            } else {
                iface_list.items.insert(0, RESELECT.into());
            }
            for line in content.lines() {
                if let Some(v) = line.strip_prefix("Address=") {
                    mode_list.selected = 1;
                    address.value = v.trim().to_string();
                    address.cursor = address.value.chars().count();
                } else if let Some(v) = line.strip_prefix("Gateway=") {
                    gateway.value = v.trim().to_string();
                    gateway.cursor = gateway.value.chars().count();
                } else if let Some(v) = line.strip_prefix("DNS=") {
                    if dns.value.is_empty() {
                        dns.value = v.trim().to_string();
                    } else {
                        dns.value.push(',');
                        dns.value.push_str(v.trim());
                    }
                    dns.cursor = dns.value.chars().count();
                }
            }
        }

        // Older appliances may have configured DNS only in the regular resolver file.
        let resolver = io.root.join("etc/resolv.conf");
        if dns.value.is_empty() && !resolver.is_symlink() {
            if let Ok(contents) = fs::read_to_string(resolver) {
                dns.value = contents
                    .lines()
                    .filter_map(|line| {
                        let mut fields = line.split_whitespace();
                        if fields.next()? != "nameserver" {
                            return None;
                        }
                        fields.next()
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                dns.cursor = dns.value.len();
            }
        }

        if let Ok(h) = fs::read_to_string(io.root.join("etc/hostname")) {
            hostname.value = h.trim().to_string();
            hostname.cursor = hostname.value.chars().count();
        }

        Self {
            iface_list,
            mode_list,
            address,
            gateway,
            dns,
            hostname,
            focus: Field::Interface,
            io,
            pending: None,
            message,
            failed: false,
        }
    }

    fn is_dhcp(&self) -> bool {
        self.mode_list.selected == 0
    }

    fn set_focus(&mut self, f: Field) {
        self.iface_list.focused = f == Field::Interface;
        self.mode_list.focused = f == Field::Mode;
        self.address.focused = f == Field::Address;
        self.gateway.focused = f == Field::Gateway;
        self.dns.focused = f == Field::Dns;
        self.hostname.focused = f == Field::Hostname;
        self.focus = f;
    }

    fn save(&mut self) {
        self.failed = true;
        let dhcp = self.is_dhcp();
        let Some(iface) = self.iface_list.selected_item().map(str::to_owned) else {
            self.message = Some("No NIC found. Check the link and reopen F1.".into());
            return;
        };
        if iface == RESELECT {
            self.message = Some(RESELECT.into());
            self.set_focus(Field::Interface);
            return;
        }
        let hostname = self.hostname.value.trim().to_string();

        let dns_list: Vec<String> = self
            .dns
            .value
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let config = NetworkConfig {
            interface: iface,
            dhcp,
            address: if dhcp {
                None
            } else {
                Some(self.address.value.trim().to_string())
            },
            gateway: (!dhcp && !self.gateway.value.trim().is_empty())
                .then(|| self.gateway.value.trim().to_string()),
            dns: if dhcp { Vec::new() } else { dns_list },
            hostname: hostname.clone(),
        };

        match Trial::start(&self.io, config) {
            Ok(trial) => self.pending = Some(trial),
            Err(err) => self.message = Some(format!("{err:#}")),
        }
    }

    pub fn tick(&mut self, now: Instant, key: Option<KeyCode>) {
        if let Some(trial) = &mut self.pending {
            if let Some((failed, message)) = trial.update(&self.io, now, key) {
                self.pending = None;
                self.failed = failed;
                self.message = Some(message);
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult {
        if self.pending.is_some() {
            self.tick(Instant::now(), Some(key.code));
            return DialogResult::Continue;
        }
        // If there's a result message, any key dismisses it
        if self.message.is_some() {
            self.message = None;
            return if self.failed && key.code != KeyCode::Esc {
                DialogResult::Continue
            } else {
                DialogResult::Close
            };
        }

        match key.code {
            KeyCode::Esc => return DialogResult::Close,
            KeyCode::Tab => {
                let dhcp = self.is_dhcp();
                let next = self.focus.next(dhcp);
                self.set_focus(next);
            }
            KeyCode::BackTab => {
                let dhcp = self.is_dhcp();
                let prev = self.focus.prev(dhcp);
                self.set_focus(prev);
            }
            KeyCode::Enter => {
                if self.focus == Field::Hostname {
                    self.save();
                } else {
                    let dhcp = self.is_dhcp();
                    let next = self.focus.next(dhcp);
                    self.set_focus(next);
                }
            }
            _ => match self.focus {
                Field::Interface => self.iface_list.handle_key(key),
                Field::Mode => self.mode_list.handle_key(key),
                Field::Address => self.address.handle_key(key),
                Field::Gateway => self.gateway.handle_key(key),
                Field::Dns => self.dns.handle_key(key),
                Field::Hostname => self.hostname.handle_key(key),
            },
        }
        DialogResult::Continue
    }

    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let popup_width = area.width.min(70).max(50);
        let popup_height = if self.is_dhcp() { 18u16 } else { 28u16 }.min(area.height);
        let popup = centered_rect(popup_width, popup_height, area);

        let buf = frame.buffer_mut();
        Clear.render(popup, buf);

        let block = Block::default()
            .title(" Network Configuration (F1) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );

        let inner = block.inner(popup);
        block.render(popup, buf);

        if let Some(trial) = &self.pending {
            Paragraph::new(trial.prompt())
                .style(Style::default().fg(Color::Yellow))
                .wrap(ratatui::widgets::Wrap { trim: true })
                .render(inner, buf);
            return;
        }

        if let Some(msg) = &self.message {
            Paragraph::new(format!(
                "{}\n\n{}",
                msg,
                if self.failed {
                    "[Enter] Edit  [Esc] Close"
                } else {
                    "[Enter] Close"
                }
            ))
            .style(Style::default().fg(if self.failed {
                Color::Red
            } else {
                Color::Green
            }))
            .wrap(ratatui::widgets::Wrap { trim: true })
            .render(inner, buf);
            return;
        }

        let dhcp = self.is_dhcp();
        let constraints = if dhcp {
            vec![
                Constraint::Length(3), // iface
                Constraint::Length(3), // mode
                Constraint::Length(3), // hostname
                Constraint::Min(1),    // spacer
                Constraint::Length(1), // help
            ]
        } else {
            vec![
                Constraint::Length(3), // iface
                Constraint::Length(3), // mode
                Constraint::Length(3), // address
                Constraint::Length(3), // gateway
                Constraint::Length(3), // dns
                Constraint::Length(3), // hostname
                Constraint::Min(1),    // spacer
                Constraint::Length(1), // help
            ]
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(inner);

        if dhcp {
            self.iface_list.render(chunks[0], buf);
            self.mode_list.render(chunks[1], buf);
            self.hostname.render(chunks[2], buf);
            Paragraph::new("[Tab] Next  [Enter on Hostname] Try for 60s  [Esc] Cancel")
                .style(Style::default().fg(Color::DarkGray))
                .render(chunks[4], buf);
        } else {
            self.iface_list.render(chunks[0], buf);
            self.mode_list.render(chunks[1], buf);
            self.address.render(chunks[2], buf);
            self.gateway.render(chunks[3], buf);
            self.dns.render(chunks[4], buf);
            self.hostname.render(chunks[5], buf);
            Paragraph::new("[Tab] Next  [Enter on Hostname] Try for 60s  [Esc] Cancel")
                .style(Style::default().fg(Color::DarkGray))
                .render(chunks[7], buf);
        }
    }
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect {
        x,
        y,
        width: width.min(area.width),
        height: height.min(area.height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::terminal_text;

    #[test]
    fn invalid_static_address_returns_to_editing() {
        let dir = TestDir::new();
        let mut dialog = Dialog::with_backend(fake(&dir));
        dialog.iface_list.items = vec!["ens3".into()];
        dialog.iface_list.selected = 0;
        dialog.mode_list.selected = 1;
        dialog.address.value = "10.0.0.1/44".into();
        dialog.hostname.value = "node1".into();
        dialog.set_focus(Field::Hostname);
        dialog.handle_key(KeyCode::Enter.into());
        let text = terminal_text(|f| dialog.render(f));
        assert!(
            text.contains("Invalid management") && text.contains("Edit"),
            "{text}"
        );
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter.into()),
            DialogResult::Continue
        ));
        let edit = terminal_text(|f| dialog.render(f));
        assert!(
            edit.contains("10.0.0.1/44") && edit.contains("node1") && edit.contains("Cancel"),
            "{edit}"
        );
        assert!(matches!(
            dialog.handle_key(KeyCode::Esc.into()),
            DialogResult::Close
        ));
    }
    use crate::common::{fixtures::TestDir, network::NetworkInterface};
    use std::{path::Path, time::Duration};

    const NETWORK: &str = "etc/systemd/network/10-management.network";
    const OLD: &str = "[Match]\nMACAddress=52:54:00:77:00:11\n\n[Network]\nAddress=10.77.0.11/24\n";

    fn fake(root: &Path) -> Backend {
        Backend {
            root: root.into(),
            interfaces: || {
                Ok(vec![NetworkInterface {
                    name: "ens3".into(),
                    mac: "52:54:00:77:00:11".into(),
                    has_link: true,
                }])
            },
            reload: || Ok(()),
            probe: |_| Ok(Some("10.77.0.21".into())),
            check_dns: |_, _| Ok(()),
        }
    }

    fn fixture() -> (TestDir, Dialog) {
        let dir = TestDir::new();
        fs::create_dir_all(dir.join("etc/systemd/network")).unwrap();
        fs::write(dir.join(NETWORK), OLD).unwrap();
        fs::write(dir.join("etc/resolv.conf"), "nameserver 10.77.0.1\n").unwrap();
        fs::write(dir.join("etc/hosts"), "127.0.1.1 old\n").unwrap();
        fs::write(dir.join("etc/hostname"), "old\n").unwrap();
        let mut d = Dialog::with_backend(fake(&dir));
        d.address.value = "10.77.0.21/24".into();
        d.hostname.value = "new".into();
        d.dns.value = "10.77.0.2".into();
        d.set_focus(Field::Hostname);
        (dir, d)
    }

    fn restored(dir: &Path) {
        for (file, before) in [
            (NETWORK, OLD),
            ("etc/resolv.conf", "nameserver 10.77.0.1\n"),
            ("etc/hosts", "127.0.1.1 old\n"),
            ("etc/hostname", "old\n"),
        ] {
            assert_eq!(fs::read_to_string(dir.join(file)).unwrap(), before);
        }
        assert!(!dir.join(trial::RECORD).exists());
    }

    #[test]
    fn only_explicit_confirmation_keeps_verified_settings() {
        let (dir, mut d) = fixture();
        d.handle_key(KeyCode::Enter.into());
        assert!(dir.join(trial::RECORD).exists());
        d.tick(Instant::now(), None);
        let text = terminal_text(|f| d.render(f));
        for label in [
            "10.77.0.21/24",
            "10.77.0.2",
            "ens3",
            "[K] Keep",
            "[Esc] Restore",
            "rollback",
        ] {
            assert!(text.contains(label), "{text}");
        }
        d.handle_key(KeyCode::Enter.into());
        assert_eq!(
            fs::read_to_string(dir.join("etc/hostname")).unwrap(),
            "old\n"
        );
        assert!(d.pending.is_some());
        d.handle_key(KeyCode::Char('k').into());
        assert!(!d.failed && d.pending.is_none());
        assert!(!fake(&dir).recover().unwrap());
        assert!(fs::read_to_string(dir.join(NETWORK))
            .unwrap()
            .contains("10.77.0.21/24"));
        assert_eq!(
            fs::read_to_string(dir.join("etc/hostname")).unwrap(),
            "new\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("etc/hosts")).unwrap(),
            "127.0.1.1\tnew\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("etc/resolv.conf")).unwrap(),
            "nameserver 10.77.0.2\n"
        );
    }

    #[test]
    fn escape_timeout_and_late_confirmation_restore_files() {
        for key in [Some(KeyCode::Esc), None, Some(KeyCode::Char('k'))] {
            let (dir, mut d) = fixture();
            d.save();
            d.tick(Instant::now(), None);
            let delay = if key == Some(KeyCode::Esc) { 0 } else { 61 };
            d.tick(Instant::now() + Duration::from_secs(delay), key);
            assert!(d.failed && d.message.as_ref().unwrap().contains("restored"));
            restored(&dir);
        }
    }

    #[test]
    fn missing_ip_blocks_confirmation_and_changed_nic_aborts() {
        let (dir, mut d) = fixture();
        d.io.probe = |_| Ok(None);
        d.save();
        d.handle_key(KeyCode::Char('K').into());
        assert!(d.pending.is_some());
        assert!(terminal_text(|f| d.render(f)).contains("Cannot confirm"));
        d.io.interfaces = || Ok(Vec::new());
        d.tick(Instant::now(), None);
        assert!(d.failed && d.pending.is_none());
        restored(&dir);
    }

    #[test]
    fn interrupted_trial_recovers_on_reopen_and_preserves_resolver_symlink() {
        let (dir, mut d) = fixture();
        fs::rename(dir.join("etc/resolv.conf"), dir.join("etc/dns")).unwrap();
        std::os::unix::fs::symlink("dns", dir.join("etc/resolv.conf")).unwrap();
        d.save();
        assert!(d.pending.is_none());
        assert!(d.message.take().unwrap().contains("symlink"));
        d.dns.value.clear();
        d.save();
        assert!(d.pending.is_some());
        drop(d);
        let reopened = Dialog::with_backend(fake(&dir));
        assert!(reopened.message.unwrap().contains("Interrupted"));
        assert!(dir.join("etc/resolv.conf").is_symlink());
        restored(&dir);
    }

    #[test]
    fn failed_restart_retains_backup_until_successful_retry() {
        let (dir, mut d) = fixture();
        d.io.reload = || anyhow::bail!("mock restart failed");
        d.save();
        assert!(d.pending.is_none());
        assert!(d.message.unwrap().contains("ROLLBACK FAILED"));
        assert!(dir.join(trial::RECORD).exists());
        assert_eq!(fs::read_to_string(dir.join(NETWORK)).unwrap(), OLD);
        assert!(fake(&dir).recover().unwrap());
        restored(&dir);
    }

    #[test]
    fn hostname_failure_restores_partial_write_and_original_absence() {
        let (dir, mut d) = fixture();
        fs::remove_file(dir.join("etc/hosts")).unwrap();
        fs::remove_file(dir.join("etc/resolv.conf")).unwrap();
        d.save();
        d.tick(Instant::now(), None);
        d.handle_key(KeyCode::Char('K').into());
        assert!(d.failed && d.message.unwrap().contains("restored"));
        assert_eq!(
            fs::read_to_string(dir.join("etc/hostname")).unwrap(),
            "old\n"
        );
        assert_eq!(fs::read_to_string(dir.join(NETWORK)).unwrap(), OLD);
        assert!(!dir.join("etc/resolv.conf").exists());
        assert!(!dir.join("etc/hosts").exists());
    }

    #[test]
    fn dhcp_without_lease_or_carrier_cannot_be_kept() {
        let (dir, mut d) = fixture();
        d.mode_list.selected = 0;
        d.io.probe = |cfg| {
            assert!(cfg.dhcp && cfg.address.is_none());
            Ok(None)
        };
        d.save();
        d.tick(Instant::now(), None);
        assert!(fs::read_to_string(dir.join(NETWORK))
            .unwrap()
            .contains("DHCP=ipv4"));
        d.handle_key(KeyCode::Char('k').into());
        d.io.interfaces = || {
            Ok(vec![NetworkInterface {
                name: "ens3".into(),
                mac: "52:54:00:77:00:11".into(),
                has_link: false,
            }])
        };
        d.io.probe = |_| panic!("no carrier");
        d.handle_key(KeyCode::Char('k').into());
        assert!(d.pending.is_some());
        d.tick(Instant::now() + Duration::from_secs(60), None);
        restored(&dir);
    }

    #[test]
    fn damaged_backup_prevents_new_writes() {
        let (dir, mut d) = fixture();
        fs::create_dir_all(dir.join("etc/vmm")).unwrap();
        fs::write(dir.join(trial::RECORD), b"broken").unwrap();
        d.save();
        assert!(d.pending.is_none());
        let next = Dialog::with_backend(fake(&dir));
        assert!(next.message.unwrap().contains("ROLLBACK FAILED"));
        assert_eq!(
            fs::read_to_string(dir.join(trial::RECORD)).unwrap(),
            "broken"
        );
        assert_eq!(fs::read_to_string(dir.join(NETWORK)).unwrap(), OLD);
    }

    #[test]
    fn both_resolved_links_support_site_dns_and_rollback_without_following_links() {
        for target in [
            "/run/systemd/resolve/resolv.conf",
            "/run/systemd/resolve/stub-resolv.conf",
        ] {
            let (dir, mut d) = fixture();
            let resolver = dir.join("etc/resolv.conf");
            fs::remove_file(&resolver).unwrap();
            std::os::unix::fs::symlink(target, &resolver).unwrap();
            d.hostname.value = "node1.site.example".into();
            d.save();
            assert!(d.pending.is_some(), "{:?}", d.message);
            assert!(fs::read_to_string(dir.join(NETWORK))
                .unwrap()
                .contains("DNS=10.77.0.2"));
            d.handle_key(KeyCode::Esc.into());
            assert_eq!(fs::read_link(&resolver).unwrap(), Path::new(target));
            assert_eq!(fs::read_to_string(dir.join(NETWORK)).unwrap(), OLD);
            d.handle_key(KeyCode::Enter.into());
            d.save();
            d.tick(Instant::now(), None);
            d.handle_key(KeyCode::Char('k').into());
            assert!(!d.failed);
            assert_eq!(fs::read_link(&resolver).unwrap(), Path::new(target));
            assert_eq!(
                fs::read_to_string(dir.join("etc/hosts")).unwrap(),
                "127.0.1.1\tnode1.site.example node1\n"
            );
        }
    }

    #[test]
    fn legacy_resolver_and_replaced_mac_require_selection_and_recover_on_failure() {
        let (dir, _) = fixture();
        let old = OLD.replace("00:11", "00:99");
        fs::write(dir.join(NETWORK), &old).unwrap();
        fs::write(
            dir.join("etc/resolv.conf"),
            "nameserver 10.77.0.1\nsearch site.example\noptions timeout:2\n",
        )
        .unwrap();
        let mut io = fake(&dir);
        io.check_dns = trial::verify_dns;
        let mut d = Dialog::with_backend(io);
        assert_eq!(d.dns.value, "10.77.0.1");
        assert_eq!(d.iface_list.selected_item(), Some(RESELECT));
        d.save();
        assert!(!dir.join(trial::RECORD).exists());
        d.handle_key(KeyCode::Enter.into());
        d.handle_key(KeyCode::Down.into());
        d.dns.value = "10.77.0.2".into();
        d.save();
        assert!(d.pending.is_some());
        d.tick(Instant::now(), None);
        fs::write(dir.join("etc/resolv.conf"), "# nameserver 10.77.0.2\n").unwrap();
        d.handle_key(KeyCode::Char('k').into());
        assert!(d.failed);
        let reason = d.message.as_ref().unwrap();
        assert!(
            reason.contains("DNS server") && reason.contains("Old NIC not found"),
            "{reason}"
        );
        assert_eq!(fs::read_to_string(dir.join(NETWORK)).unwrap(), old);
        assert_eq!(
            fs::read_to_string(dir.join("etc/resolv.conf")).unwrap(),
            "nameserver 10.77.0.1\nsearch site.example\noptions timeout:2\n"
        );
        d.handle_key(KeyCode::Enter.into());
        d.save();
        d.tick(Instant::now(), None);
        d.handle_key(KeyCode::Char('k').into());
        assert!(!d.failed);
        assert_eq!(
            fs::read_to_string(dir.join("etc/resolv.conf")).unwrap(),
            "nameserver 10.77.0.2\nsearch site.example\noptions timeout:2\n"
        );
        let updated = fs::read_to_string(dir.join(NETWORK)).unwrap();
        assert!(updated.contains("00:11") && updated.contains("DNS=10.77.0.2"));
    }
}
