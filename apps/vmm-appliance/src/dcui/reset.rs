use crate::common::config::{write_default_config, ApplianceConfig, ApplianceRole};
use crate::common::widgets::{ConfirmDialog, SelectList};
use anyhow::{ensure, Context, Result};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::fs;
use std::path::Path;
use std::process::Command;

pub enum DialogResult {
    Continue,
    Close,
}

pub struct Dialog {
    scope: SelectList,
    review: Option<ConfirmDialog>,
    result: Option<Result<()>>,
    role: Result<ApplianceRole>,
}

impl Dialog {
    pub fn new() -> Self {
        let role = ApplianceConfig::load(Path::new("/etc/vmm/appliance.toml")).map(|cfg| cfg.role);
        Self::for_role(role)
    }

    fn for_role(role: Result<ApplianceRole>) -> Self {
        let mut scope = SelectList::new("Choose what to reset:", vec![
            "Reset settings and keep VM images".into(),
            "Reset settings and DELETE local VM images".into(),
        ]);
        scope.focused = true;
        Self { scope, review: None, result: None, role }
    }

    fn review(&self, role: &ApplianceRole) -> ConfirmDialog {
        let service = match role {
            ApplianceRole::Cluster => "vmm-cluster",
            ApplianceRole::Server => "vmm-server",
        };
        let images = if self.scope.selected == 1 {
            "DELETE ALL files in /var/lib/vmm/images/ permanently."
        } else {
            "Keep /var/lib/vmm/images/ and its contents."
        };
        ConfirmDialog::new(" Final reset review ", &format!(
            "Stop services and restore {service} and appliance defaults.\n\
             Remove legacy vmm.db and vmm-cluster.db in /var/lib/vmm/.\n\
             {images}\n\
             Current account databases and networking are retained.\n\
             Back up first. This cannot be undone.\n\
             Backspace: change selection"
        ))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult {
        if self.result.is_some() || key.code == KeyCode::Esc || self.role.is_err() {
            return DialogResult::Close;
        }
        if let Some(dialog) = &mut self.review {
            if key.code == KeyCode::Backspace {
                self.review = None;
                return DialogResult::Continue;
            }
            dialog.handle_key(key);
            match dialog.confirmed {
                Some(true) => {
                    self.result = Some(reset(self.role.as_ref().unwrap(), self.scope.selected == 1));
                }
                Some(false) => return DialogResult::Close,
                None => {}
            }
        } else if key.code == KeyCode::Enter {
            self.review = Some(self.review(self.role.as_ref().unwrap()));
        } else {
            self.scope.handle_key(key);
        }
        DialogResult::Continue
    }

    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        if let Some(dialog) = &self.review {
            if self.result.is_none() {
                dialog.render(area, frame.buffer_mut());
                return;
            }
        }
        let width = area.width.min(68);
        let height = area.height.min(12);
        let popup = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 2, width, height);
        let block = Block::default().title(" Reset settings ").borders(Borders::ALL);
        let inner = block.inner(popup);
        let buf = frame.buffer_mut();
        Clear.render(popup, buf);
        block.render(popup, buf);
        let message = match (&self.role, &self.result) {
            (Err(err), _) => format!("Cannot determine appliance role. Reset blocked.\n{err}"),
            (_, Some(Err(err))) => format!("Reset failed. Check service and data state before retrying.\n{err:#}"),
            (_, Some(Ok(()))) => "Settings reset. Check services with F5 and firewall ports.".into(),
            _ => {
                let [intro, list, help] = Layout::vertical([
                    Constraint::Length(2), Constraint::Min(3), Constraint::Length(1),
                ]).areas(inner);
                Paragraph::new("Stop workloads and back up configuration and images first.").render(intro, buf);
                self.scope.render(list, buf);
                Paragraph::new("[↑↓] Select  [Enter] Review  [Esc] Cancel").render(help, buf);
                return;
            }
        };
        Paragraph::new(format!("{message}\n\n[Enter] Close")).wrap(Wrap { trim: true }).render(inner, buf);
    }
}

fn reset(role: &ApplianceRole, delete_images: bool) -> Result<()> {
    ensure!(!cfg!(test), "Reset disabled in tests");
    let images = Path::new("/var/lib/vmm/images");
    if delete_images {
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        ensure!(!images.is_symlink() && !mounts.lines().filter_map(|s| s.split_whitespace().nth(4))
            .any(|path| Path::new(path).starts_with(images)), "Refusing mounted or linked image directory");
    }
    let mut services = vec!["vmm-server"];
    if role == &ApplianceRole::Cluster {
        services.push("vmm-cluster");
    }
    let service_action = |action: &str| -> Result<()> {
        let status = Command::new("systemctl").arg(action).args(&services).status()?;
        ensure!(status.success(), "Service {action} failed. Check F5 and F7.");
        Ok(())
    };
    service_action("stop")?;
    write_default_config(Path::new("/"), role)?;
    for legacy in ["/var/lib/vmm/vmm.db", "/var/lib/vmm/vmm-cluster.db"] {
        if Path::new(legacy).try_exists()? {
            fs::remove_file(legacy).with_context(|| format!("Cannot delete {legacy}"))?;
        }
    }
    if delete_images && images.try_exists()? {
        fs::remove_dir_all(images)?;
        fs::create_dir(images)?;
    }
    service_action("start")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::terminal_text;

    #[test]
    fn reset_escape_always_cancels_even_with_delete_selected() {
        let mut dialog = Dialog::for_role(Ok(ApplianceRole::Server));
        dialog.handle_key(KeyCode::Down.into());
        dialog.handle_key(KeyCode::Enter.into());
        let review = terminal_text(|f| dialog.render(f));
        assert!(review.contains("DELETE ALL") && review.contains("/var/lib/vmm/images/"), "{review}");
        assert!(review.contains("vmm-server") && review.contains("Esc: cancel"));
        dialog.handle_key(KeyCode::Left.into());
        assert!(matches!(dialog.handle_key(KeyCode::Esc.into()), DialogResult::Close));
        assert!(dialog.result.is_none());
    }

    #[test]
    fn reset_review_defaults_to_keep_and_no() {
        let mut dialog = Dialog::for_role(Ok(ApplianceRole::Cluster));
        dialog.handle_key(KeyCode::Enter.into());
        let review = terminal_text(|f| dialog.render(f));
        assert!(review.contains("Keep /var/lib/vmm/images/") && review.contains("vmm-cluster"), "{review}");
        dialog.handle_key(KeyCode::Backspace.into());
        assert!(dialog.review.is_none());
        dialog.handle_key(KeyCode::Enter.into());
        assert!(matches!(dialog.handle_key(KeyCode::Enter.into()), DialogResult::Close));
        assert!(dialog.result.is_none());
    }
}
