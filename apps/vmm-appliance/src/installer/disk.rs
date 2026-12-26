use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;

use crate::common::system::{detect_disks, is_efi_booted, get_ram_bytes, swap_gib, DiskInfo};
use crate::common::widgets::{SelectList, ConfirmDialog, render_installer_frame};
use super::{InstallConfig, ScreenResult};

#[derive(Debug, Clone, Copy, PartialEq)]
enum DiskFocus {
    List,
    Confirm,
}

pub struct DiskState {
    disks: Vec<DiskInfo>,
    list: SelectList,
    confirm: Option<ConfirmDialog>,
    focus: DiskFocus,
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

fn build_partition_preview(disk_path: &str, disk_size_bytes: u64, efi: bool) -> String {
    let ram_gib = get_ram_bytes() / (1024 * 1024 * 1024);
    let swap_gb = swap_gib(disk_size_bytes, efi, ram_gib).expect("filtered disk");

    let mut lines = Vec::new();
    if efi {
        lines.push("  /boot/efi  — 256 MiB  (EFI System)".to_string());
    } else {
        lines.push("  BIOS boot  — 1 MiB".to_string());
    }
    lines.push("  /boot      — 512 MiB".to_string());
    lines.push(format!("  swap       — {} GiB", swap_gb));
    lines.push("  /          — 8 GiB".to_string());
    lines.push("  /var/lib/vmm — remainder".to_string());

    format!(
        "ALL DATA on {} will be ERASED!\n\nPartition layout:\n{}",
        disk_path,
        lines.join("\n")
    )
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
            confirm: None,
            focus: DiskFocus::List,
            error,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, config: &mut InstallConfig) -> ScreenResult {
        match self.focus {
            DiskFocus::Confirm => {
                if let Some(dialog) = self.confirm.as_mut() {
                    dialog.handle_key(key);
                    if let Some(confirmed) = dialog.confirmed {
                        if confirmed {
                            let disk = &self.disks[self.list.selected];
                            config.disk = Some(disk.clone());
                            self.confirm = None;
                            self.focus = DiskFocus::List;
                            return ScreenResult::Next;
                        } else {
                            self.confirm = None;
                            self.focus = DiskFocus::List;
                            self.list.focused = true;
                        }
                    }
                }
            }
            DiskFocus::List => {
                match key.code {
                    KeyCode::Esc => return ScreenResult::Prev,
                    KeyCode::Enter => {
                        if !self.disks.is_empty() {
                            let disk = &self.disks[self.list.selected];
                            let path_str = disk.path.display().to_string();
                            let efi = is_efi_booted();
                            let msg = build_partition_preview(&path_str, disk.size_bytes, efi);
                            self.confirm = Some(ConfirmDialog::new(
                                " Confirm Disk Erasure ",
                                &msg,
                            ));
                            self.focus = DiskFocus::Confirm;
                            self.list.focused = false;
                        }
                    }
                    _ => {
                        self.list.handle_key(key);
                    }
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
            "Disk Selection",
            "[↑↓] Select disk  [Enter] Confirm  [Esc] Back",
            Some((1, 8)),
        );

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(5),      // 0: disk list
                Constraint::Length(1),   // 1: gap
                Constraint::Length(1),   // 2: error or blank
            ])
            .split(content);

        let list_area = centered_horizontal(chunks[0], 70);
        self.list.render(list_area, buf);

        if let Some(err) = &self.error {
            Paragraph::new(err.as_str())
                .style(Style::default().fg(Color::Red))
                .alignment(Alignment::Center)
                .render(chunks[2], buf);
        }

        if let Some(dialog) = &self.confirm {
            dialog.render(area, buf);
        }
    }
}

fn centered_horizontal(area: Rect, percent: u16) -> Rect {
    let width = (area.width * percent / 100).max(40).min(area.width);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    Rect { x, width, ..area }
}
