use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;

use crate::common::system::{detect_disks, is_efi_booted, get_ram_bytes, swap_gib, DiskInfo};
use crate::common::widgets::{SelectList, render_installer_frame};
use super::{InstallConfig, ScreenResult};

pub struct DiskState {
    disks: Vec<DiskInfo>,
    list: SelectList,
    error: Option<String>,
}

fn format_size(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    const TB: u64 = 1_000_000_000_000;
    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else {
        format!("{:.0} GB", bytes as f64 / GB as f64)
    }
}

pub(super) fn partition_preview(bytes: u64) -> String {
    let efi = is_efi_booted();
    let boot = if efi { "EFI 256 MiB" } else { "BIOS 1 MiB" };
    let swap = swap_gib(bytes, efi, get_ram_bytes() >> 30).unwrap_or_default();
    format!("{boot}, boot 512 MiB, swap {swap} GiB, root 8 GiB, rest VM data")
}

impl DiskState {
    pub fn new() -> Self {
        let (disks, error) = match detect_disks() {
            Ok(disks) if disks.is_empty() => (disks, Some("No idle writable disk with sufficient space (use 11 GiB or more).".into())),
            Ok(disks) => (disks, None),
            Err(err) => (vec![], Some(format!("Disk detection failed: {err}"))),
        };

        let items: Vec<String> = disks
            .iter()
            .map(|d| {
                let size = format_size(d.size_bytes);
                let path = d.path.display().to_string();
                if d.model.is_empty() {
                    format!("{} — {}", path, size)
                } else {
                    format!("{} — {} — {}", path, size, d.model)
                }
            })
            .collect();

        let mut list = SelectList::new("Select installation disk:", items);
        list.focused = true;

        Self {
            disks,
            list,
            error,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, config: &mut InstallConfig) -> ScreenResult {
        match key.code {
            KeyCode::Esc => return ScreenResult::Prev,
            KeyCode::F(5) => *self = Self::new(),
            KeyCode::Enter => {
                if let Some(disk) = self.disks.get(self.list.selected) {
                    config.disk = Some(disk.clone());
                    return ScreenResult::Next;
                }
            }
            _ => self.list.handle_key(key),
        }
        ScreenResult::Continue
    }

    pub fn render(&self, frame: &mut Frame, _config: &InstallConfig) {
        let area = frame.area();
        let buf = frame.buffer_mut();

        let content = render_installer_frame(
            area, buf,
            "Disk Selection",
            "[↑↓] Select  [F5] Rescan  [Enter] Continue without writing  [Esc] Back",
            Some((1, 8)),
        );

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(5),      // 0: disk list
                Constraint::Length(1),   // 1: gap
                Constraint::Length(4),   // 2: details
            ])
            .split(content);

        let list_area = centered_horizontal(chunks[0], 100);
        self.list.render(list_area, buf);

        if let Some(err) = &self.error {
            Paragraph::new(err.as_str())
                .style(Style::default().fg(Color::Red))
                .alignment(Alignment::Center)
                .render(chunks[2], buf);
        }

        if let Some(disk) = self.disks.get(self.list.selected) {
            let serial = disk.serial.as_deref().unwrap_or("unavailable");
            let state = if disk.blank { "blank" } else { "contains data or partitions" };
            Paragraph::new(format!(
                "Serial {serial} ({state})\n{}\nThe entire disk will be erased only after final confirmation.",
                partition_preview(disk.size_bytes)
            )).style(Style::default().fg(Color::Yellow)).render(chunks[2], buf);
        }
    }
}

fn centered_horizontal(area: Rect, percent: u16) -> Rect {
    let width = (area.width * percent / 100).max(40).min(area.width);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    Rect { x, width, ..area }
}
