//! One policy lookup for the admin API and every HA decision. Only an absent
//! row permits legacy interpretation. A database error never selects restart.

use super::mirror;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", try_from = "String")]
pub(crate) enum Mode {
    Off,
    Restart,
    RamMirror,
}

impl TryFrom<String> for Mode {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "off" => Ok(Self::Off),
            "restart" => Ok(Self::Restart),
            "ram_mirror" => Ok(Self::RamMirror),
            _ => Err("Expected off, restart or ram_mirror"),
        }
    }
}

impl Mode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Restart => "restart",
            Self::RamMirror => "ram_mirror",
        }
    }
}

pub(super) const DURABILITY_REQUIRED: &str =
    "HA requires durable SQLite journaling and synchronous=FULL or EXTRA";

// A controller crash must not erase a task or reservation already acted on
// by an agent. Inspect the shared connection without changing its settings.
fn durable(db: &Connection) -> rusqlite::Result<bool> {
    let sync: i64 = db.query_row("PRAGMA main.synchronous", [], |row| row.get(0))?;
    let journal: String = db.query_row("PRAGMA main.journal_mode", [], |row| row.get(0))?;
    let file_backed = db.path().is_some_and(|p| !p.is_empty());
    let persistent =
        file_backed && matches!(journal.as_str(), "delete" | "truncate" | "persist" | "wal");
    #[cfg(test)]
    let persistent = persistent || (journal == "memory" && db.path() == Some(""));
    Ok(matches!(sync, 2 | 3) && persistent)
}

pub(crate) struct Policy {
    pub(super) source_inventory: super::inventory::Inventory,
    pub(super) durable: bool,
    pub mode: Option<Mode>,
    pub updated_at: Option<String>,
    pub protected: bool,
    pub cluster_enabled: bool,
    pub monitoring: bool,
    pub busy: bool,
    pub(super) assignment_error: Option<String>,
    pub(super) close_hold: Option<super::close::Hold>,
    pub recovery_needs_review: bool,
    pub orphaned_restart: bool,
    pub activation_review: bool,
    pub config: Value,
    pub source_host: Option<String>,
    pub target_host: Option<String>,
    pub recovery_running: bool,
}

impl Policy {
    pub(crate) fn load(db: &Connection, id: &str) -> rusqlite::Result<Option<Self>> {
        let durable = durable(db)?;
        let close_hold = super::close::hold(db, id)?;
        let orphaned_restart = super::fencing::orphaned_restart(db, id)?;
        // A restart hold must not suppress a separate activation warning.
        let orphaned_generation = super::fencing::orphaned_generation(db, id)?;
        let orphaned = orphaned_restart || orphaned_generation;
        db.query_row(
            "SELECT p.mode,p.updated_at,v.ha_protected,v.config_json,
                c.ha_enabled IS 1,c.ha_host_monitoring IS 1,
                EXISTS(SELECT 1 FROM tasks WHERE target_type='vm' AND target_id=v.id
                    AND status IN ('queued','pending','running','needs_review'))
                OR EXISTS(SELECT 1 FROM migrations WHERE vm_id=v.id
                    AND status IN ('pending','in_progress','needs_review')),
                EXISTS(SELECT 1 FROM tasks WHERE target_type='vm' AND target_id=v.id
                    AND task_type IN ('vm.ha_restart','vm.ha_restore') AND status='needs_review'),
                (SELECT h.id FROM hosts h WHERE h.id=v.host_id AND h.cluster_id=v.cluster_id
                    AND trim(h.id)<>''),
                (SELECT CASE WHEN count(*)=1 THEN max(details_json) END FROM tasks
                   WHERE target_type='vm' AND target_id=v.id AND task_type IN ('vm.ha_restart','vm.ha_restore')
                   AND status IN ('running','needs_review')),
                EXISTS(SELECT 1 FROM tasks WHERE target_type='vm' AND target_id=v.id
                    AND task_type IN ('vm.ha_restart','vm.ha_restore') AND status='running'),v.cluster_id
             FROM vms v LEFT JOIN vm_ha_policy p ON p.vm_id=v.id
             LEFT JOIN clusters c ON c.id=v.cluster_id WHERE v.id=?1",
            [id],
            |row| {
                let stored: Option<String> = row.get(0)?;
                let protected: i64 = row.get(2)?;
                let config: Value =
                    serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or(Value::Null);
                // Optional inventory rows can veto a conflicting attachment.
                // Absence of rows never confirms an actual CoreSAN OPEN.
                let cluster: String = row.get(11)?;
                let assignment_error = crate::services::placement::check_disk_assignments(
                    db, &cluster, id, &config,
                ).err();
                let mode = match stored {
                    Some(raw) => Mode::try_from(raw).ok(),
                    None if protected == 0 => Some(Mode::Off),
                    None if protected == 1 && config.is_object() => match config.get("ha_mode") {
                        None => Some(Mode::Restart),
                        Some(raw) => serde_json::from_value(raw.clone()).ok(),
                    },
                    None => None,
                };
                let source_host: Option<String> = row.get(8)?;
                let target_host = super::diagnostics::task_target(
                    db,id,source_host.as_deref(),row.get::<_,Option<String>>(9)?.as_deref()
                )?;
                let activation_review = orphaned_generation || row.get(7)?;
                Ok(Self {
                    source_inventory:super::inventory::Inventory::load(db,&config,source_host.as_deref())?,
                    durable,
                    source_host,
                    target_host,
                    recovery_running: row.get(10)?,
                    mode,
                    updated_at: row.get(1)?,
                    protected: protected == 1,
                    cluster_enabled: row.get(4)?,
                    monitoring: row.get(5)?,
                    busy: orphaned || close_hold.is_some() || row.get(6)?,
                    assignment_error,
                    close_hold,
                    orphaned_restart,
                    activation_review,
                    recovery_needs_review: activation_review || orphaned_restart,
                    config,
                })
            },
        )
        .optional()
    }

    /// Missing provider evidence only. No path, token or raw task data is exposed.
    pub(crate) fn evidence_gaps(&self, mode: Option<Mode>) -> Vec<super::diagnostics::Gap<'_>> {
        let mut gaps = mode
            .map(|m| {
                super::diagnostics::gaps(
                    m,
                    &self.config,
                    self.source_host.as_deref(),
                    self.target_host.as_deref(),
                    &self.source_inventory.blocked,
                )
            })
            .unwrap_or_default();
        if let Some(hold) = &self.close_hold {
            gaps.push(super::diagnostics::close_gap(hold));
        }
        if self.orphaned_restart {
            gaps.push(super::diagnostics::restart_gap());
        }
        gaps
    }

    pub(crate) fn blockers(&self, mode: Mode) -> Vec<String> {
        let mut errors = Vec::new();
        if self.close_hold.is_some() {
            errors.push(super::close::BLOCKER.into());
        }
        if !self.durable {
            errors.push(DURABILITY_REQUIRED.into());
        }
        if mode == Mode::Off {
            return errors;
        }
        if let Some(error) = &self.assignment_error {
            errors.push(error.clone());
        }
        for (slot, why) in &self.source_inventory.blocked {
            errors.push(format!("Disk slot {slot}: {why}"));
        }
        if !self.cluster_enabled {
            errors.push("Cluster HA disabled or unavailable".into())
        }
        if !self.monitoring {
            errors.push("Host monitoring disabled or unavailable".into())
        }
        if self.config["ram_mb"]
            .as_u64()
            .is_none_or(|n| n == 0 || n > u32::MAX as u64)
        {
            errors.push("Invalid VM RAM size".into())
        }
        if mode == Mode::RamMirror {
            errors.extend(mirror::blockers(&self.config));
        } else {
            if let Err(reason) = super::fencing::disks(&self.config) {
                errors.push(reason);
            }
            if self
                .config
                .get("iso_image")
                .is_some_and(|iso| !iso.is_string())
            {
                errors.push("Invalid ISO image".into())
            }
        }
        errors
    }
}

/// Call under VmOperation and the DB lock *before* replacing config_json.
/// Copy only the previous policy, never a value from the incoming edit.
/// Preserving a blocked mirror request cannot authorize a restore.
pub(crate) fn preserve_legacy(db: &Connection, id: &str) -> Result<(), String> {
    let current = Policy::load(db, id)
        .map_err(|e| e.to_string())?
        .ok_or("VM not found")?;
    if current.updated_at.is_some() {
        return Ok(());
    }
    let mode = current
        .mode
        .ok_or("Unknown legacy HA policy; resolve via the HA admin API before editing")?;
    db.execute(
        "INSERT INTO vm_ha_policy(vm_id,mode) VALUES(?1,?2)",
        rusqlite::params![id, mode.name()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}
