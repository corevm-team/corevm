use std::path::PathBuf;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent};
use ratatui::Frame;

use crate::common::config::ApplianceRole;

mod unattended;
mod welcome;
mod disk;
mod network;
mod timezone;
mod users;
mod ports;
mod api_access;
mod certs;
mod summary;
mod progress;

// ---------------------------------------------------------------------------
// InstallConfig
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct InstallConfig {
    pub role: Option<ApplianceRole>,
    pub language: String,
    pub disk: Option<crate::common::system::DiskInfo>,
    pub network: Option<crate::common::network::NetworkConfig>,
    pub timezone: String,
    pub ntp_enabled: bool,
    pub ntp_server: String,
    pub root_password: String,
    pub username: String,
    pub user_password: String,
    pub server_port: u16,
    pub cluster_port: u16,
    pub cli_access_enabled: bool,
    pub self_signed_cert: bool,
    pub cert_path: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
}

impl InstallConfig {
    fn controller_port(&self) -> Option<u16> {
        (self.role == Some(ApplianceRole::Cluster)).then_some(self.cluster_port)
    }
}

// ---------------------------------------------------------------------------
// Screen enum
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Screen {
    Welcome,
    Disk,
    Network,
    Timezone,
    Users,
    Ports,
    ApiAccess,
    Certs,
    Summary,
    Progress,
}

impl Screen {
    fn next(&self) -> Option<Screen> {
        match self {
            Screen::Welcome   => Some(Screen::Disk),
            Screen::Disk      => Some(Screen::Network),
            Screen::Network   => Some(Screen::Timezone),
            Screen::Timezone  => Some(Screen::Users),
            Screen::Users     => Some(Screen::Summary),
            Screen::Ports     => Some(Screen::ApiAccess),
            Screen::ApiAccess => Some(Screen::Certs),
            Screen::Certs     => Some(Screen::Summary),
            Screen::Summary   => Some(Screen::Progress),
            Screen::Progress  => None,
        }
    }

    fn prev(&self) -> Option<Screen> {
        match self {
            Screen::Welcome   => None,
            Screen::Disk      => Some(Screen::Welcome),
            Screen::Network   => Some(Screen::Disk),
            Screen::Timezone  => Some(Screen::Network),
            Screen::Users     => Some(Screen::Timezone),
            Screen::Ports     => Some(Screen::Summary),
            Screen::ApiAccess => Some(Screen::Ports),
            Screen::Certs     => Some(Screen::ApiAccess),
            Screen::Summary   => Some(Screen::Users),
            Screen::Progress  => Some(Screen::Summary),
        }
    }
}

// ---------------------------------------------------------------------------
// ScreenResult
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ScreenResult {
    Continue,
    Next,
    Prev,
    Quit,
}

// ---------------------------------------------------------------------------
// Per-screen state union
// ---------------------------------------------------------------------------

enum ScreenState {
    Welcome(welcome::WelcomeState),
    Disk(disk::DiskState),
    Network(network::NetworkState),
    Timezone(timezone::TimezoneState),
    Users(users::UsersState),
    Ports(ports::PortsState),
    ApiAccess(api_access::ApiAccessState),
    Certs(certs::CertsState),
    Summary(summary::SummaryState),
    Progress(progress::ProgressState),
}

impl ScreenState {
    fn for_screen(screen: &Screen) -> Self {
        match screen {
            Screen::Welcome   => ScreenState::Welcome(welcome::WelcomeState::new()),
            Screen::Disk      => ScreenState::Disk(disk::DiskState::new()),
            Screen::Network   => ScreenState::Network(network::NetworkState::new()),
            Screen::Timezone  => ScreenState::Timezone(timezone::TimezoneState::new()),
            Screen::Users     => ScreenState::Users(users::UsersState::new()),
            Screen::Ports     => ScreenState::Ports(ports::PortsState::new()),
            Screen::ApiAccess => ScreenState::ApiAccess(api_access::ApiAccessState::new()),
            Screen::Certs     => ScreenState::Certs(certs::CertsState::new()),
            Screen::Summary   => ScreenState::Summary(summary::SummaryState::new()),
            Screen::Progress  => ScreenState::Progress(progress::ProgressState::new()),
        }
    }

    fn handle_key(&mut self, key: KeyEvent, config: &mut InstallConfig) -> ScreenResult {
        match self {
            ScreenState::Welcome(s)   => s.handle_key(key, config),
            ScreenState::Disk(s)      => s.handle_key(key, config),
            ScreenState::Network(s)   => s.handle_key(key, config),
            ScreenState::Timezone(s)  => s.handle_key(key, config),
            ScreenState::Users(s)     => s.handle_key(key, config),
            ScreenState::Ports(s)     => s.handle_key(key, config),
            ScreenState::ApiAccess(s) => s.handle_key(key, config),
            ScreenState::Certs(s)     => s.handle_key(key, config),
            ScreenState::Summary(s)   => s.handle_key(key, config),
            ScreenState::Progress(s)  => s.handle_key(key, config),
        }
    }

    fn tick(&mut self, config: &mut InstallConfig) -> Option<ScreenResult> {
        match self {
            ScreenState::Network(s)  => s.tick(config),
            ScreenState::Progress(s) => { s.tick(); None }
            _ => None,
        }
    }

    fn render(&mut self, frame: &mut Frame, config: &InstallConfig) {
        match self {
            ScreenState::Welcome(s)   => s.render(frame, config),
            ScreenState::Disk(s)      => s.render(frame, config),
            ScreenState::Network(s)   => s.render(frame, config),
            ScreenState::Timezone(s)  => s.render(frame, config),
            ScreenState::Users(s)     => s.render(frame, config),
            ScreenState::Ports(s)     => s.render(frame, config),
            ScreenState::ApiAccess(s) => s.render(frame, config),
            ScreenState::Certs(s)     => s.render(frame, config),
            ScreenState::Summary(s)   => s.render(frame, config),
            ScreenState::Progress(s)  => s.render(frame, config),
        }
    }
}

// ---------------------------------------------------------------------------
// run()
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::Screen;

    #[test]
    fn test_screen_next_transitions() {
        assert_eq!(Screen::Welcome.next(),   Some(Screen::Disk));
        assert_eq!(Screen::Disk.next(),      Some(Screen::Network));
        assert_eq!(Screen::Network.next(),   Some(Screen::Timezone));
        assert_eq!(Screen::Timezone.next(),  Some(Screen::Users));
        assert_eq!(Screen::Users.next(),     Some(Screen::Summary));
        assert_eq!(Screen::Ports.next(),     Some(Screen::ApiAccess));
        assert_eq!(Screen::ApiAccess.next(), Some(Screen::Certs));
        assert_eq!(Screen::Certs.next(),     Some(Screen::Summary));
        assert_eq!(Screen::Summary.next(),   Some(Screen::Progress));
        assert_eq!(Screen::Progress.next(),  None);
    }

    #[test]
    fn test_screen_prev_transitions() {
        assert_eq!(Screen::Welcome.prev(),   None);
        assert_eq!(Screen::Disk.prev(),      Some(Screen::Welcome));
        assert_eq!(Screen::Network.prev(),   Some(Screen::Disk));
        assert_eq!(Screen::Timezone.prev(),  Some(Screen::Network));
        assert_eq!(Screen::Users.prev(),     Some(Screen::Timezone));
        assert_eq!(Screen::Ports.prev(),     Some(Screen::Summary));
        assert_eq!(Screen::ApiAccess.prev(), Some(Screen::Ports));
        assert_eq!(Screen::Certs.prev(),     Some(Screen::ApiAccess));
        assert_eq!(Screen::Summary.prev(),   Some(Screen::Users));
        assert_eq!(Screen::Progress.prev(),  Some(Screen::Summary));
    }

    #[test]
    fn test_screen_full_forward_traversal() {
        let mut screen = Some(Screen::Welcome);
        let expected = vec![
            Screen::Welcome, Screen::Disk, Screen::Network, Screen::Timezone,
            Screen::Users,
            Screen::Summary, Screen::Progress,
        ];
        let mut visited = Vec::new();
        while let Some(s) = screen {
            screen = s.next();
            visited.push(s);
        }
        assert_eq!(visited, expected);
    }
}

pub fn run() -> anyhow::Result<()> {
    if unattended::run_if_requested()? {
        return Ok(());
    }
    // Suppress kernel messages on console so they don't corrupt the TUI
    let _ = std::process::Command::new("dmesg").arg("-n").arg("1").status();
    let mut terminal = ratatui::init();
    let result = run_inner(&mut terminal);
    ratatui::restore();
    result
}

struct Wizard {
    config: InstallConfig,
    screen: Screen,
    state: ScreenState,
    saved: std::collections::HashMap<Screen, ScreenState>,
    cancel: Option<crate::common::widgets::ConfirmDialog>,
    cancelled: bool,
}

impl Wizard {
    fn new() -> Self {
        Self {
            config: InstallConfig {
                server_port: 8443,
                cluster_port: 9443,
                cli_access_enabled: true,
                self_signed_cert: true,
                ..InstallConfig::default()
            },
            screen: Screen::Welcome,
            state: ScreenState::for_screen(&Screen::Welcome),
            saved: Default::default(),
            cancel: None,
            cancelled: false,
        }
    }

    fn go(&mut self, screen: Screen) {
        let next = self.saved.remove(&screen).unwrap_or_else(|| ScreenState::for_screen(&screen));
        let old = std::mem::replace(&mut self.state, next);
        if screen == Screen::Progress {
            self.saved.clear();
        } else if self.screen != Screen::Summary {
            self.saved.insert(self.screen, old);
        }
        self.screen = screen;
    }

    fn navigate(&mut self, result: ScreenResult) {
        let target = match result {
            ScreenResult::Next => self.screen.next(),
            ScreenResult::Prev => self.screen.prev(),
            ScreenResult::Quit => {
                self.cancel = Some(crate::common::widgets::ConfirmDialog::new(
                    " Cancel installation? ",
                    "Discard all entries and return to the start?\nNo disk has been written. Live network changes may remain.",
                ));
                None
            }
            ScreenResult::Continue => None,
        };
        if let Some(screen) = target {
            self.go(screen);
        }
    }

    fn key(&mut self, key: KeyEvent) {
        if self.cancelled {
            if key.code == KeyCode::Enter { self.cancelled = false; }
            return;
        }
        if let Some(dialog) = &mut self.cancel {
            dialog.handle_key(key);
            match dialog.confirmed {
                Some(true) => {
                    *self = Self::new();
                    self.cancelled = true;
                }
                Some(false) => self.cancel = None,
                None => {}
            }
            return;
        }
        if self.screen != Screen::Progress && (key.code == KeyCode::F(10)
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(event::KeyModifiers::CONTROL))) {
            self.navigate(ScreenResult::Quit);
            return;
        }
        if key.code == KeyCode::F(5) && self.screen == Screen::Summary && self.config.disk.is_none() {
            self.saved.remove(&Screen::Disk);
            self.go(Screen::Disk);
            return;
        }
        if key.code == KeyCode::F(2) && matches!(&self.state, ScreenState::Summary(s) if s.reviewing()) {
            self.go(Screen::Ports);
            return;
        }
        let result = self.state.handle_key(key, &mut self.config);
        self.navigate(result);
    }

    fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if self.cancelled {
            use ratatui::widgets::{Paragraph, Widget};
            Paragraph::new("Installation cancelled. Entries discarded. No disk written.\n[Enter] Start again or power off the machine.")
                .render(area, frame.buffer_mut());
            return;
        }
        self.state.render(frame, &self.config);
        if let Some(dialog) = &self.cancel {
            dialog.render(area, frame.buffer_mut());
        }
    }
}

fn run_inner(terminal: &mut ratatui::DefaultTerminal) -> anyhow::Result<()> {
    let mut wizard = Wizard::new();
    loop {
        if wizard.cancel.is_none() {
            if let Some(result) = wizard.state.tick(&mut wizard.config) {
                wizard.navigate(result);
            }
        }
        let size = terminal.size()?;
        let small = (size.width < 80 || size.height < 24) && wizard.screen != Screen::Progress;
        terminal.draw(|frame| {
            if small {
                frame.render_widget(ratatui::widgets::Paragraph::new("Resize terminal to at least 80 x 24."), frame.area());
            } else {
                wizard.render(frame);
            }
        })?;
        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(key) = event::read()? {
                if !small && key.kind == crossterm::event::KeyEventKind::Press {
                    wizard.key(key);
                }
            }
        }
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;
    use crate::common::{network::NetworkConfig, system::DiskInfo, terminal_text};
    use crossterm::event::KeyCode::*;

    fn key(wizard: &mut Wizard, code: KeyCode) {
        wizard.key(KeyEvent::from(code));
    }

    fn type_text(wizard: &mut Wizard, text: &str) {
        for c in text.chars() {
            key(wizard, Char(c));
        }
    }

    fn at_users() -> Wizard {
        let mut wizard = Wizard::new();
        wizard.config.role = Some(ApplianceRole::Cluster);
        wizard.config.disk = Some(DiskInfo {
            path: "/dev/vda".into(), size_bytes: 16 << 30,
            model: "Test disk".into(), serial: Some("fixture-17".into()),
            sequence: 17, blank: true,
        });
        wizard.config.network = Some(NetworkConfig {
            interface: "ens3".into(), hostname: "controller".into(),
            address: Some("10.77.0.13/24".into()), gateway: None,
            dns: Vec::new(), dhcp: false,
        });
        wizard.go(Screen::Users);
        type_text(&mut wizard, "private-fixture");
        key(&mut wizard, Tab);
        type_text(&mut wizard, "private-fixture");
        wizard
    }

    #[test]
    fn back_preserves_password_fields_and_review_hides_secrets() {
        let mut w = at_users();
        let users = terminal_text(|frame| w.render(frame));
        assert!(users.contains("Confirm User Password") && users.contains("*****"), "{users}");
        assert!(!users.contains("private-fixture"));
        key(&mut w, Enter);
        assert_eq!(w.screen, Screen::Summary);
        let text = terminal_text(|frame| w.render(frame));
        for label in ["ALL DATA ON /dev/vda", "fixture-17", "Test disk", "16.0 GiB", "10.77.0.13/24", "9443", "F2", "F10"] {
            assert!(text.contains(label), "missing {label} in {text}");
        }
        assert!(!text.contains("private-fixture"));
        key(&mut w, Esc);
        assert_eq!(w.screen, Screen::Users);
        key(&mut w, Enter);
        assert_eq!(w.screen, Screen::Summary);
    }

    #[test]
    fn expert_settings_are_optional_and_reversible() {
        let mut w = at_users();
        key(&mut w, Enter);
        key(&mut w, F(2));
        assert_eq!(w.screen, Screen::Ports);
        key(&mut w, Backspace);
        key(&mut w, Char('8'));
        key(&mut w, Enter);
        assert_eq!(w.config.server_port, 8448);
        key(&mut w, Esc);
        let ports = terminal_text(|frame| w.render(frame));
        assert!(ports.contains("8448"), "{ports}");
        for _ in 0..3 {
            key(&mut w, Enter);
        }
        assert_eq!(w.screen, Screen::Summary);
        assert!(w.config.self_signed_cert && w.config.cli_access_enabled);
        key(&mut w, F(2));
        key(&mut w, Esc);
        assert_eq!(w.screen, Screen::Summary);
        key(&mut w, Esc);
        assert_eq!(w.screen, Screen::Users);
    }

    #[test]
    fn repeated_enter_and_wrong_word_never_start_installation() {
        let mut w = at_users();
        for _ in 0..5 { key(&mut w, Enter); }
        assert_eq!(w.screen, Screen::Summary);
        type_text(&mut w, "erase");
        key(&mut w, Enter);
        let text = terminal_text(|frame| w.render(frame));
        assert!(text.contains("did not match"), "{text}");
        key(&mut w, Esc);
        key(&mut w, Enter);
        type_text(&mut w, "ERASE");
        key(&mut w, Esc);
        assert_eq!(w.screen, Screen::Summary);
        key(&mut w, Enter);
        type_text(&mut w, "ERASE");
        let selected = w.config.disk.clone().unwrap();
        let ScreenState::Summary(review) = &mut w.state else { panic!("expected review") };
        let result = review.handle_with_scan(Enter.into(), &mut w.config, || Ok(vec![selected]));
        w.navigate(result);
        // Never render Progress in a test. It starts the real installer.
        assert_eq!(w.screen, Screen::Progress);
    }

    #[test]
    fn cancellation_defaults_to_no_and_clears_input_on_yes() {
        let mut w = at_users();
        key(&mut w, F(10));
        assert!(terminal_text(|frame| w.render(frame)).contains("Discard all entries"));
        key(&mut w, Enter);
        assert_eq!(w.screen, Screen::Users);
        key(&mut w, Enter);
        key(&mut w, F(10));
        key(&mut w, Left);
        key(&mut w, Enter);
        assert!(w.cancelled && w.config.root_password.is_empty() && w.saved.is_empty());
        assert!(terminal_text(|frame| w.render(frame)).contains("Installation cancelled"));
        key(&mut w, Enter);
        let welcome = terminal_text(|frame| w.render(frame));
        assert!(welcome.contains("Standalone Server") && welcome.contains("Deutsch"), "{welcome}");
    }

    #[test]
    fn invalid_optional_user_keeps_form_editable() {
        let mut w = at_users();
        key(&mut w, Tab);
        type_text(&mut w, "-bad");
        key(&mut w, Enter);
        let text = terminal_text(|frame| w.render(frame));
        assert!(text.contains("non-root Linux name") && text.contains("-bad"), "{text}");
    }
}
