use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;

use crate::common::widgets::{SelectList, TextInput, render_installer_frame};
use super::{InstallConfig, ScreenResult};

// ---------------------------------------------------------------------------
// Continent / city data
// ---------------------------------------------------------------------------

use crate::common::time::{cities_for, valid_ntp_server, CONTINENTS};

#[derive(Debug, Clone, Copy, PartialEq)]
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
            Field::City      => Field::Ntp,
            Field::Ntp       => Field::NtpServer,
            Field::NtpServer => Field::Continent,
        }
    }
    fn prev(self) -> Self {
        match self {
            Field::Continent => Field::NtpServer,
            Field::City      => Field::Continent,
            Field::Ntp       => Field::City,
            Field::NtpServer => Field::Ntp,
        }
    }
}

// ---------------------------------------------------------------------------
// TimezoneState
// ---------------------------------------------------------------------------

pub struct TimezoneState {
    continent_list: SelectList,
    city_list: SelectList,
    ntp_list: SelectList,
    ntp_server: TextInput,
    focus: Field,
    current_continent_idx: usize,
    invalid_ntp: bool,
}

impl TimezoneState {
    pub fn new() -> Self {
        let continent_items: Vec<String> = CONTINENTS.iter().map(|s| s.to_string()).collect();
        let mut continent_list = SelectList::new("Continent:", continent_items);
        continent_list.focused = true;
        // Default to Europe
        let default_continent_idx = CONTINENTS.iter().position(|&c| c == "Europe").unwrap_or(6);
        continent_list.selected = default_continent_idx;

        let city_items = cities_for(CONTINENTS[default_continent_idx]);
        let mut city_list = SelectList::new("City:", city_items);
        // Preserve the historical first city.
        city_list.selected = 0;

        let ntp_list = SelectList::new(
            "NTP:",
            vec!["Enabled".to_string(), "Disabled".to_string()],
        );

        let mut ntp_server = TextInput::new("NTP Server:");
        ntp_server.value = "pool.ntp.org".to_string();
        ntp_server.cursor = ntp_server.value.chars().count();

        Self {
            continent_list,
            city_list,
            ntp_list,
            ntp_server,
            focus: Field::Continent,
            current_continent_idx: default_continent_idx,
            invalid_ntp: false,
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
        if continent == "UTC" { return "UTC".into(); }
        format!("{continent}/{}", self.city_list.selected_item().unwrap_or(""))
    }

    fn set_focus(&mut self, field: Field) {
        self.continent_list.focused = false;
        self.city_list.focused = false;
        self.ntp_list.focused = false;
        self.ntp_server.focused = false;
        match field {
            Field::Continent => self.continent_list.focused = true,
            Field::City      => self.city_list.focused = true,
            Field::Ntp       => self.ntp_list.focused = true,
            Field::NtpServer => self.ntp_server.focused = true,
        }
        self.focus = field;
    }

    pub fn handle_key(&mut self, key: KeyEvent, config: &mut InstallConfig) -> ScreenResult {
        self.invalid_ntp = false;
        match key.code {
            KeyCode::Esc => return ScreenResult::Prev,
            KeyCode::Tab => {
                let next = self.focus.next();
                self.set_focus(if next == Field::NtpServer && self.ntp_list.selected != 0 { Field::Continent } else { next });
            }
            KeyCode::BackTab => {
                let prev = self.focus.prev();
                self.set_focus(if prev == Field::NtpServer && self.ntp_list.selected != 0 { Field::Ntp } else { prev });
            }
            KeyCode::Enter => {
                let server = self.ntp_server.value.trim();
                if self.ntp_list.selected == 0 && !server.is_empty() && !valid_ntp_server(server) {
                    self.invalid_ntp = true;
                    self.set_focus(Field::NtpServer);
                    return ScreenResult::Continue;
                }
                config.timezone = self.timezone_string();
                config.ntp_enabled = self.ntp_list.selected == 0;
                config.ntp_server = self.ntp_server.value.trim().to_string();
                if config.ntp_server.is_empty() {
                    config.ntp_server = "pool.ntp.org".to_string();
                }
                return ScreenResult::Next;
            }
            _ => {
                match self.focus {
                    Field::Continent => {
                        self.continent_list.handle_key(key);
                        self.refresh_cities();
                    }
                    Field::City      => self.city_list.handle_key(key),
                    Field::Ntp       => self.ntp_list.handle_key(key),
                    Field::NtpServer => self.ntp_server.handle_key(key),
                }
            }
        }
        ScreenResult::Continue
    }

    pub fn render(&self, frame: &mut Frame, _config: &InstallConfig) {
        let area = frame.area();
        let buf = frame.buffer_mut();

        let content = render_installer_frame(
            area, buf,
            "Timezone & NTP",
            "[Tab] Next field  [↑↓] Select  [Enter] Continue  [Esc] Back",
            Some((3, 8)),
        );

        let col = centered_horizontal(content, 60);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),   // 0: continent
                Constraint::Length(0),   // 1: gap
                Constraint::Length(5),   // 2: city
                Constraint::Length(0),   // 3: gap
                Constraint::Length(4),   // 4: ntp toggle
                Constraint::Length(3),   // 5: ntp server
                Constraint::Min(0),      // 6: spacer
            ])
            .split(content);

        macro_rules! col_rect {
            ($chunk:expr) => {
                Rect { y: $chunk.y, height: $chunk.height, x: col.x, width: col.width }
            };
        }

        self.continent_list.render(col_rect!(chunks[0]), buf);
        self.city_list.render(col_rect!(chunks[2]), buf);
        self.ntp_list.render(col_rect!(chunks[4]), buf);
        if self.ntp_list.selected == 0 {
            self.ntp_server.render(col_rect!(chunks[5]), buf);
        }

        // Preview
        let tz = self.timezone_string();
        let (hint, color) = if self.invalid_ntp {
            ("Enter one NTP hostname or IP address.".to_string(), Color::Red)
        } else {
            (format!("Selected timezone: {tz}"), Color::Green)
        };
        Paragraph::new(hint)
            .style(Style::default().fg(color))
            .alignment(Alignment::Center)
            .render(chunks[6], buf);
    }
}

fn centered_horizontal(area: Rect, percent: u16) -> Rect {
    let width = (area.width * percent / 100).max(40).min(area.width);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    Rect { x, width, ..area }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::terminal_text;

    #[test]
    fn invalid_ntp_stays_editable_but_disabled_ntp_is_skipped() {
        let mut tz = TimezoneState::new();
        let mut config = InstallConfig::default();
        tz.ntp_server.value = "server with spaces".into();
        assert_eq!(tz.handle_key(KeyCode::Enter.into(), &mut config), ScreenResult::Continue);
        let text = terminal_text(|f| tz.render(f, &config));
        assert!(text.contains("Enter one NTP hostname"), "{text}");
        tz.set_focus(Field::Ntp);
        tz.handle_key(KeyCode::Down.into(), &mut config);
        tz.handle_key(KeyCode::Tab.into(), &mut config);
        assert_eq!(tz.focus, Field::Continent);
        assert_eq!(tz.handle_key(KeyCode::Enter.into(), &mut config), ScreenResult::Next);
        assert!(!config.ntp_enabled);
    }
}
