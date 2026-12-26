use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use std::fs;
use std::process::Command;

use crate::common::widgets::{SelectList, TextInput};

pub enum DialogResult {
    Continue,
    Close,
}

use crate::common::time::{cities_for, valid_ntp_server, CONTINENTS};

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Continent,
    City,
    Ntp,
    NtpServer,
}

impl Field {
    fn next(self) -> Self {
        match self {
            Field::Continent => Field::City,
            Field::City => Field::Ntp,
            Field::Ntp => Field::NtpServer,
            Field::NtpServer => Field::Continent,
        }
    }
    fn prev(self) -> Self {
        match self {
            Field::Continent => Field::NtpServer,
            Field::City => Field::Continent,
            Field::Ntp => Field::City,
            Field::NtpServer => Field::Ntp,
        }
    }
}

pub struct Dialog {
    continent_list: SelectList,
    city_list: SelectList,
    ntp_list: SelectList,
    ntp_server: TextInput,
    focus: Field,
    current_continent_idx: usize,
    message: Option<(String, bool)>,
    current_time: String,
}

impl Dialog {
    pub fn new() -> Self {
        Self::from_root(std::path::Path::new("/"))
    }

    fn from_root(root: &std::path::Path) -> Self {
        let zone = fs::read_link(root.join("etc/localtime"))
            .ok()
            .and_then(|path| {
                path.strip_prefix("/usr/share/zoneinfo")
                    .ok()?
                    .to_str()
                    .map(str::to_owned)
            })
            .or_else(|| fs::read_to_string(root.join("etc/timezone")).ok())
            .unwrap_or_else(|| "UTC".into());
        let (region, city) = zone.trim().split_once('/').unwrap_or(("UTC", "UTC"));
        let continent_items: Vec<String> = CONTINENTS.iter().map(|s| s.to_string()).collect();
        let default_idx = CONTINENTS
            .iter()
            .position(|&c| c == region)
            .unwrap_or(CONTINENTS.len() - 1);

        let mut continent_list = SelectList::new("Continent:", continent_items);
        continent_list.selected = default_idx;
        continent_list.focused = true;

        let city_items = cities_for(CONTINENTS[default_idx]);
        let mut city_list = SelectList::new("City:", city_items);
        if CONTINENTS[default_idx] == region && !city_list.items.iter().any(|entry| entry == city) {
            city_list.items.push(city.to_owned());
        }
        city_list.selected = city_list
            .items
            .iter()
            .position(|entry| entry == city)
            .unwrap_or(0);

        let mut ntp_list =
            SelectList::new("NTP:", vec!["Enabled".to_string(), "Disabled".to_string()]);

        let mut ntp_server = TextInput::new("NTP Server:");
        let chrony = fs::read_to_string(root.join("etc/chrony/chrony.conf")).unwrap_or_default();
        let source = chrony.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            matches!(fields.next()?, "server" | "pool")
                .then(|| fields.next())
                .flatten()
        });
        ntp_list.selected = usize::from(source.is_none());
        ntp_server.value = source.unwrap_or("pool.ntp.org").to_string();
        ntp_server.cursor = ntp_server.value.chars().count();

        let current_time = get_current_time();

        Self {
            continent_list,
            city_list,
            ntp_list,
            ntp_server,
            focus: Field::Continent,
            current_continent_idx: default_idx,
            message: None,
            current_time,
        }
    }

    fn refresh_cities(&mut self) {
        let idx = self.continent_list.selected;
        if idx != self.current_continent_idx {
            self.current_continent_idx = idx;
            self.city_list.items = cities_for(CONTINENTS[idx]);
            self.city_list.selected = 0;
        }
    }

    fn timezone_string(&self) -> String {
        let continent = CONTINENTS[self.continent_list.selected];
        if continent == "UTC" {
            return "UTC".into();
        }
        format!(
            "{continent}/{}",
            self.city_list.selected_item().unwrap_or("")
        )
    }

    fn set_focus(&mut self, f: Field) {
        self.continent_list.focused = f == Field::Continent;
        self.city_list.focused = f == Field::City;
        self.ntp_list.focused = f == Field::Ntp;
        self.ntp_server.focused = f == Field::NtpServer;
        self.focus = f;
    }

    fn save(&mut self) {
        let tz = self.timezone_string();
        let ntp_enabled = self.ntp_list.selected == 0;
        let ntp_server = {
            let s = self.ntp_server.value.trim().to_string();
            if s.is_empty() {
                "pool.ntp.org".to_string()
            } else {
                s
            }
        };

        if ntp_enabled && !valid_ntp_server(&ntp_server) {
            self.message = Some(("Enter one NTP hostname or IP address.".into(), true));
            return;
        }
        let root = std::path::Path::new("/");
        let result = (|| -> anyhow::Result<()> {
            crate::common::system::set_timezone(root, &tz)?;
            crate::common::system::configure_chrony(root, ntp_enabled, &ntp_server)?;
            let status = Command::new("systemctl")
                .args(["restart", "chrony.service"])
                .status()?;
            anyhow::ensure!(status.success(), "chrony.service restart failed");
            Ok(())
        })();
        self.current_time = get_current_time();
        self.message = Some(match result {
            Ok(()) => (
                format!("Timezone {tz} saved. Chrony restarted. Verify with chronyc tracking."),
                false,
            ),
            Err(err) => (
                format!("Time settings may be partially applied. Check F7. {err:#}"),
                true,
            ),
        });
    }

    fn sync_now(&mut self) {
        match Command::new("chronyc").arg("makestep").status() {
            Ok(s) if s.success() => {
                self.current_time = get_current_time();
                self.message = Some((
                    "Clock step requested. Verify with chronyc tracking.".to_string(),
                    false,
                ));
            }
            _ => {
                self.message = Some(("chronyc makestep failed.".to_string(), true));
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
            KeyCode::Tab => {
                let next = self.focus.next();
                self.set_focus(next);
            }
            KeyCode::BackTab => {
                let prev = self.focus.prev();
                self.set_focus(prev);
            }
            KeyCode::Char('s' | 'S') if self.focus != Field::NtpServer => self.sync_now(),
            KeyCode::Enter => {
                if self.focus == Field::NtpServer {
                    self.save();
                } else {
                    let next = self.focus.next();
                    self.set_focus(next);
                }
            }
            _ => match self.focus {
                Field::Continent => {
                    self.continent_list.handle_key(key);
                    self.refresh_cities();
                }
                Field::City => self.city_list.handle_key(key),
                Field::Ntp => self.ntp_list.handle_key(key),
                Field::NtpServer => self.ntp_server.handle_key(key),
            },
        }
        DialogResult::Continue
    }

    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let popup_width = area.width.min(65).max(45);
        let popup_height = 30u16.min(area.height);
        let popup = centered_rect(popup_width, popup_height, area);

        let buf = frame.buffer_mut();
        Clear.render(popup, buf);

        let block = Block::default()
            .title(" Time & NTP (F6) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );

        let inner = block.inner(popup);
        block.render(popup, buf);

        if let Some((msg, is_err)) = &self.message {
            let color = if *is_err { Color::Red } else { Color::Green };
            Paragraph::new(format!(
                "{msg}\n\n{}",
                if *is_err {
                    "[Enter] Edit  [Esc] Close"
                } else {
                    "[Enter] Close"
                }
            ))
            .style(Style::default().fg(color))
            .wrap(ratatui::widgets::Wrap { trim: true })
            .render(inner, buf);
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // time display
                Constraint::Length(1), // spacer
                Constraint::Length(5), // continent
                Constraint::Length(5), // city
                Constraint::Length(4), // ntp toggle
                Constraint::Length(4), // ntp server
                Constraint::Min(1),    // spacer
                Constraint::Length(1), // help
            ])
            .split(inner);

        Paragraph::new(format!("Current time: {}", self.current_time))
            .style(Style::default().fg(Color::Green))
            .render(chunks[0], buf);

        self.continent_list.render(chunks[2], buf);
        self.city_list.render(chunks[3], buf);
        self.ntp_list.render(chunks[4], buf);
        self.ntp_server.render(chunks[5], buf);

        Paragraph::new("[Tab] Next  [Enter on server] Save  [S] Step clock  [Esc] Back")
            .style(Style::default().fg(Color::DarkGray))
            .render(chunks[7], buf);
    }
}

fn get_current_time() -> String {
    Command::new("date")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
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
    use crate::common::fixtures::TestDir;

    #[test]
    fn f6_loads_site_settings_and_accepts_s_in_server() {
        let dir = TestDir::new();
        fs::create_dir_all(dir.join("etc/chrony")).unwrap();
        fs::write(dir.join("etc/timezone"), "America/Argentina/Buenos_Aires\n").unwrap();
        fs::write(
            dir.join("etc/chrony/chrony.conf"),
            "server ntp.site iburst\n",
        )
        .unwrap();
        let mut d = Dialog::from_root(&dir);
        assert_eq!(d.timezone_string(), "America/Argentina/Buenos_Aires");
        assert_eq!(d.ntp_list.selected, 0);
        d.set_focus(Field::NtpServer);
        d.handle_key(KeyCode::Char('s').into());
        assert_eq!(d.ntp_server.value, "ntp.sites");
        assert!(d.message.is_none());
        d.ntp_server.value = "ntp..".into();
        d.handle_key(KeyCode::Enter.into());
        assert!(d.message.as_ref().unwrap().1);
        assert!(matches!(
            d.handle_key(KeyCode::Enter.into()),
            DialogResult::Continue
        ));
        fs::write(dir.join("etc/chrony/chrony.conf"), "# NTP disabled\n").unwrap();
        std::os::unix::fs::symlink("/usr/share/zoneinfo/UTC", dir.join("etc/localtime")).unwrap();
        let d = Dialog::from_root(&dir);
        assert_eq!(d.timezone_string(), "UTC");
        assert_eq!(d.ntp_list.selected, 1);
    }
}
