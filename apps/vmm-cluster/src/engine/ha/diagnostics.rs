//! Admin API and task diagnostics. Never consume a Gap as an authorization.
use super::{fencing, Mode, Value};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct TaskHosts {
    source_host: String,
    target_host: String,
}

// Accept historical metadata without newer fields. Derived structs also
// accept positional sequences, so insist on an object. Duplicate host fields
// must not silently overwrite an earlier host ID.
pub(super) fn task_target(
    db: &rusqlite::Connection,
    vm: &str,
    source: Option<&str>,
    raw: Option<&str>,
) -> rusqlite::Result<Option<String>> {
    let Some(raw) = raw.filter(|s| s.trim_start().starts_with('{')) else {
        return Ok(None);
    };
    let Ok(hosts) = serde_json::from_str::<TaskHosts>(raw) else {
        return Ok(None);
    };
    if source != Some(hosts.source_host.as_str())
        || hosts.target_host == hosts.source_host
        || hosts.target_host.trim().is_empty()
    {
        return Ok(None);
    }
    let registered: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM hosts h JOIN vms v ON v.cluster_id=h.cluster_id
            WHERE v.id=?1 AND h.id=?2 AND v.host_id=?3)",
        rusqlite::params![vm, hosts.target_host, hosts.source_host],
        |row| row.get(0),
    )?;
    Ok(registered.then_some(hosts.target_host))
}

// Wire names match VmHaPolicy.tsx. An unknown host is null, a non-disk
// requirement has no slot. The cluster role does not identify a host.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Code {
    Quorum,
    HostFence,
    VerifyCoresanFlushAndClose,
    UnresolvedRestartReservation,
    AtomicActivation,
    ConsistentCheckpoint,
    DiskInventory,
    ExclusiveWriter,
    CoresanIdentity,
    RemoteGeneration,
    ReceiptVerify,
}

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum Scope<'a> {
    Cluster,
    Source { host_id: Option<&'a str> },
    Target { host_id: Option<&'a str> },
}

#[derive(Serialize)]
pub(crate) struct Gap<'a> {
    code: Code,
    #[serde(flatten)]
    scope: Scope<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slot: Option<usize>,
}

pub(super) fn restart_gap() -> Gap<'static> {
    Gap {
        code: Code::UnresolvedRestartReservation,
        scope: Scope::Cluster,
        slot: None,
    }
}

pub(super) fn close_gap(hold: &super::close::Hold) -> Gap<'_> {
    let host_id = match hold {
        super::close::Hold::Source(host) => Some(host.as_str()),
        super::close::Hold::Unknown => None,
    };
    Gap {
        code: Code::VerifyCoresanFlushAndClose,
        scope: Scope::Source { host_id },
        slot: None,
    }
}

pub(super) fn gaps<'a>(
    mode: Mode,
    config: &Value,
    source: Option<&'a str>,
    target: Option<&'a str>,
    blocked: &std::collections::BTreeMap<usize, &'static str>,
) -> Vec<Gap<'a>> {
    use Code::*;
    if mode == Mode::Off {
        return Vec::new();
    }
    let source = Scope::Source { host_id: source };
    let target = Scope::Target { host_id: target };
    let mut gaps = Vec::new();
    let mut add = |code, scope, slot| gaps.push(Gap { code, scope, slot });
    add(Quorum, Scope::Cluster, None);
    add(HostFence, source, None);
    add(AtomicActivation, target, None);
    if mode == Mode::RamMirror {
        add(ConsistentCheckpoint, source, None);
    }
    let inventory = fencing::inspect(config);
    if inventory.disks.is_empty() && inventory.invalid.is_empty() {
        add(DiskInventory, source, None);
    }
    for slot in inventory.invalid {
        add(DiskInventory, source, Some(slot));
    }
    for (slot, _) in inventory.disks {
        if blocked.contains_key(&slot) {
            add(DiskInventory, source, Some(slot));
        }
        add(ExclusiveWriter, target, Some(slot));
        add(CoresanIdentity, source, Some(slot));
        if mode == Mode::RamMirror {
            add(RemoteGeneration, target, Some(slot));
            add(ReceiptVerify, target, Some(slot));
        }
    }
    gaps
}
