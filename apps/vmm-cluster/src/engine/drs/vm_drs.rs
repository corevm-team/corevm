//! Inventory decisions only. MigrationService::reserve currently admits cold jobs only.
use crate::{
    engine::{ha, scheduler::Scheduler},
    services::{
        drs_service::{
            policy::{self, Mode, Policy},
            DrsRule, DrsService,
        },
        host::{HostInfo, HostService},
        placement,
        vm::{ClusterVm, VmService},
    },
    state::{ClusterState, NodeStatus},
};
use rusqlite::{params, Connection};
use std::collections::HashSet;

fn fresh(state: &ClusterState, h: &HostInfo) -> bool {
    h.status == "online"
        && !h.maintenance_mode
        && h.connection_state == "connected"
        && h.total_ram_mb > 0
        && (0..=h.total_ram_mb).contains(&h.free_ram_mb)
        && h.last_heartbeat
            .as_deref()
            .and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok())
            .is_some_and(|t| {
                (0..=30).contains(&(chrono::Utc::now().timestamp() - t.and_utc().timestamp()))
            })
        && state.nodes.get(&h.id).is_some_and(|n| {
            n.status == NodeStatus::Online && n.missed_heartbeats == 0 && n.node_id == h.id
        })
}

fn measured_cpu(h: &HostInfo) -> Option<f64> {
    (h.cpu_usage_valid && (0.0..=100.0).contains(&h.cpu_usage_pct)).then_some(h.cpu_usage_pct)
}

fn ram(h: &HostInfo) -> f64 {
    100.0 * (1. - h.free_ram_mb as f64 / h.total_ram_mb as f64)
}

enum Action {
    Recommend,
    RequireApproval,
    LiveUnavailable,
}

struct Decision<'a> {
    target: &'a HostInfo,
    reason: String,
    priority: &'a str,
    action: Action,
    cooldown: i64,
}

struct Snapshot<'a> {
    state: &'a ClusterState,
    db: &'a Connection,
    hosts: &'a [HostInfo],
    rules: &'a [DrsRule],
    enabled: bool,
}

impl<'a> Snapshot<'a> {
    fn decide(&self, vm: &ClusterVm, p: &Policy) -> Result<Decision<'a>, String> {
        let db = self.db;
        let id = &vm.id;
        let unknown = |_: rusqlite::Error| "Unable to verify DRS safety checks";
        if !self.enabled {
            return Err("Cluster DRS disabled".into());
        }
        if p.mode == Mode::Excluded
            || vm.drs_automation == "excluded"
            || policy::excluded(db, id).map_err(unknown)?
        {
            return Err("VM or resource group excluded".into());
        }
        if vm.state != "running" {
            return Err("Only running VMs considered; no cold fallback".into());
        }
        if !p.valid(db, id).map_err(unknown)? {
            return Err("Invalid policy or removed target".into());
        }
        let busy: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE target_id=?1
                AND status NOT IN ('completed','failed','cancelled','canceled'))
             OR EXISTS(SELECT 1 FROM migrations WHERE vm_id=?1
                AND status NOT IN ('completed','failed','cancelled','canceled'))
             OR EXISTS(SELECT 1 FROM drs_recommendations WHERE vm_id=?1 AND status='applying')",
                [id],
                |r| r.get(0),
            )
            .map_err(unknown)?;
        if self.state.active_vms.contains(id) || busy {
            return Err("VM operation in progress or awaiting review".into());
        }
        if (vm.ha_protected && p.mode == Mode::Automatic)
            || ha::orphaned_reservation(db, id).map_err(unknown)?
            || ha::unresolved_close(db, id).map_err(unknown)?
            || db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM vm_ha_policy WHERE vm_id=?1 AND mode<>'off')",
                    [id],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(unknown)?
        {
            return Err("HA protection or unresolved writer history".into());
        }
        let raw: String = db
            .query_row("SELECT config_json FROM vms WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .map_err(unknown)?;
        let config: serde_json::Value =
            serde_json::from_str(&raw).map_err(|_| "Invalid VM configuration")?;
        if config
            .as_object()
            .ok_or("Invalid VM configuration")?
            .iter()
            .any(|(key, value)| {
                (key.to_ascii_lowercase().contains("vgpu")
                    || matches!(
                        key.as_str(),
                        "gpu_passthrough" | "pci_passthrough" | "gpu_device" | "gpu_profile"
                    ))
                    && !value.is_null()
                    && value.as_bool() != Some(false)
                    && !value.as_array().is_some_and(Vec::is_empty)
            })
        {
            return Err("vGPU or device assignment requires review".into());
        }
        if vm.ram_mb == 0
            || config["ram_mb"].as_u64() != Some(vm.ram_mb.into())
            || vm.cpu_cores == 0
            || config
                .get("cpu_cores")
                .is_some_and(|v| v.as_u64() != Some(vm.cpu_cores.into()))
        {
            return Err("Invalid VM resource data".into());
        }
        let src = self
            .hosts
            .iter()
            .find(|h| {
                Some(&h.id) == vm.host_id.as_ref()
                    && h.cluster_id == vm.cluster_id
                    && fresh(self.state, h)
            })
            .ok_or("Source unavailable, in maintenance or stale telemetry")?;
        let cpu = measured_cpu(src);
        let memory = ram(src);
        // After agent restart RAM may already be current while CPU still needs
        // a second sample. Only a measured RAM trigger may justify a manual
        // recommendation in that interval. Both metrics are required on targets.
        let cpu_high = cpu.is_some_and(|pct| pct >= p.cpu_threshold_pct as f64);
        let ram_high = memory >= p.ram_threshold_pct as f64;
        if cpu.is_none()
            && (p.mode != Mode::Manual
                || !(ram_high
                    || self
                        .rules
                        .iter()
                        .any(|r| r.metric == "ram_usage" && memory >= r.threshold)))
        {
            return Err("Source CPU measurement unavailable".into());
        }
        let load = cpu_high || ram_high;
        let outside = !p.allows(&src.id);
        let mut targets: Vec<_> = self
            .hosts
            .iter()
            .filter(|h| {
                h.cluster_id == vm.cluster_id
                    && h.id != src.id
                    && p.allows(&h.id)
                    && fresh(self.state, h)
                    && measured_cpu(h).is_some()
                    && i64::from(h.cpu_cores) >= i64::from(vm.cpu_cores)
                    && h.free_ram_mb >= i64::from(vm.ram_mb)
            })
            .collect();
        targets.sort_by(|a, b| {
            Scheduler::host_utilization(a)
                .total_cmp(&Scheduler::host_utilization(b))
                .then(a.id.cmp(&b.id))
        });
        let mut why = "No allowed, fresh target with sufficient capacity".to_string();
        for target in targets {
            let mut matched = Vec::new();
            for r in self.rules {
                let value = match r.metric.as_str() {
                    "cpu_usage" => cpu,
                    "ram_usage" => Some(memory),
                    "vm_count_imbalance" => Some((src.vm_count - target.vm_count) as f64),
                    _ => return Err("Unsupported cluster rule".into()),
                };
                if !r.threshold.is_finite()
                    || r.threshold < 0.
                    || r.cooldown_secs < 0
                    || !matches!(r.action.as_str(), "recommend" | "auto_migrate")
                {
                    return Err("Invalid cluster rule".into());
                }
                if value.is_some_and(|v| v >= r.threshold) {
                    matched.push(r)
                }
            }
            let count = matched.iter().any(|r| r.metric == "vm_count_imbalance")
                && src.vm_count > target.vm_count + 1;
            if !load && !outside && matched.is_empty() {
                why = "Below DRS thresholds".into();
                continue;
            }
            let projected_ram = ram(target) + 100. * vm.ram_mb as f64 / target.total_ram_mb as f64;
            let projected_cpu =
                target.cpu_usage_pct + 100. * vm.cpu_cores as f64 / target.cpu_cores as f64;
            // Keep at least five percentage points of improvement on a triggered metric.
            let cpu_better = (cpu_high || matched.iter().any(|r| r.metric == "cpu_usage"))
                && cpu.is_some_and(|pct| projected_cpu + 5. <= pct);
            let ram_better = (ram_high || matched.iter().any(|r| r.metric == "ram_usage"))
                && projected_ram + 5. <= memory;
            if projected_ram >= p.ram_threshold_pct as f64
                || projected_cpu >= p.cpu_threshold_pct as f64
                || (cpu.is_none() && !ram_better)
                || !(outside || count || cpu_better || ram_better)
            {
                why = "Insufficient projected headroom or improvement".into();
                continue;
            }
            if let Err(e) = placement::check_disk_assignments(db, &vm.cluster_id, id, &config)
                .and_then(|_| {
                    placement::image_mounts(db, &vm.cluster_id, &src.id, &target.id, &config)
                })
            {
                why = format!("CoreSAN inventory: {e}");
                continue;
            }
            let cooldown = matched
                .iter()
                .map(|r| r.cooldown_secs)
                .fold(i64::from(p.cooldown_secs), i64::max);
            let cooling:bool=db.query_row(
            "SELECT EXISTS(SELECT 1 FROM drs_vm_policy WHERE vm_id=?1 AND last_recommendation>unixepoch()-max(?2,coalesce(recommendation_cooldown,0)))
            OR EXISTS(SELECT 1 FROM migrations WHERE vm_id=?1 AND
              (coalesce(unixepoch(coalesce(completed_at,started_at)),unixepoch())>unixepoch()-?2
              OR (source_host_id=?3 AND target_host_id=?4 AND status='completed'
              AND coalesce(unixepoch(completed_at),unixepoch())>unixepoch()-max(1800,?2))))",
            params![id,cooldown,target.id,src.id],|r|r.get(0)
            ).map_err(unknown)?;
            if cooling {
                why = "Cooldown or recent reverse migration".into();
                continue;
            }
            // A second candidate must not consume the same headroom on the
            // next tick while an earlier decision is still outstanding.
            let reserved: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM drs_recommendations r
                    JOIN drs_vm_policy p ON p.vm_id=r.vm_id AND p.recommendation_id=r.id
                    WHERE r.vm_id<>?1 AND r.cluster_id=?2 AND r.status='pending'
                    AND r.target_host_id=?3 AND p.last_recommendation>unixepoch()-p.recommendation_cooldown)
                 OR EXISTS(SELECT 1 FROM migrations WHERE target_host_id=?3
                    AND status IN ('pending','in_progress','needs_review'))",
                    params![id, vm.cluster_id, target.id],
                    |r| r.get(0),
                )
                .map_err(unknown)?;
            if reserved {
                why = "Target already reserved or recommended".into();
                continue;
            }
            let priority = matched
                .iter()
                .map(|r| r.priority.as_str())
                .max_by_key(|s| match *s {
                    "critical" => 3,
                    "high" => 2,
                    "medium" => 1,
                    _ => 0,
                })
                .unwrap_or("medium");
            let trigger = if outside {
                "host policy".into()
            } else if matched.is_empty() {
                "VM thresholds".into()
            } else {
                matched
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let source_cpu = cpu.map_or_else(|| "unavailable".into(), |pct| format!("{pct:.1}%"));
            let reason=format!(
                "{} -> {}: CPU {source_cpu}, RAM {memory:.1}%, projected target CPU {projected_cpu:.1}%, RAM {projected_ram:.1}%; {trigger}",
                src.id,target.id
            );
            let action = if p.mode == Mode::Manual {
                Action::Recommend
            } else if matched.iter().any(|r| r.action == "recommend") {
                Action::RequireApproval
            } else {
                Action::LiveUnavailable
            };
            return Ok(Decision {
                target,
                reason,
                priority,
                action,
                cooldown,
            });
        }
        Err(why)
    }
}

pub(super) fn tick(state: &ClusterState) -> Result<(), String> {
    let mut db = state.db.lock().map_err(|_| "DB lock")?;
    let err = |e: rusqlite::Error| e.to_string();
    let mut tx = db.transaction().map_err(err)?;
    policy::init(&tx).map_err(err)?;
    let hosts = HostService::list(&tx)?;
    let mut vms = VmService::list(&tx)?;
    vms.sort_by_key(|v| v.ram_mb);
    let mut used = HashSet::new();
    for cluster in crate::services::cluster::ClusterService::list(&tx)? {
        let rules = DrsService::active_rules(&tx, &cluster.id)?;
        for vm in vms.iter().filter(|v| v.cluster_id == cluster.id) {
            let id = &vm.id;
            let sp = tx.savepoint().map_err(err)?;
            let view = policy::read(&sp, id).map_err(err)?.ok_or("VM missing")?;
            let context = Snapshot {
                state,
                db: &sp,
                hosts: &hosts,
                rules: &rules,
                enabled: cluster.drs_enabled,
            };
            match context.decide(vm, &view.policy) {
                Err(e) => {
                    let message = if view.policy.mode == Mode::Automatic && vm.state == "running" {
                        format!("{e}. {}", policy::LIVE_BLOCK)
                    } else {
                        e
                    };
                    policy::record(&sp, id, None, Some(&message), None).map_err(err)?
                }
                Ok(d) => {
                    let src = vm.host_id.as_deref().ok_or("Missing source")?;
                    let target = &d.target.id;
                    let (recommend, blocker) = match d.action {
                        Action::LiveUnavailable => (false, Some(policy::LIVE_BLOCK)),
                        _ if used.contains(src) || used.contains(target) => {
                            (false, Some("Host already selected this cycle"))
                        }
                        Action::RequireApproval => {
                            (true, Some("Cluster rule requires manual approval"))
                        }
                        Action::Recommend => (true, None),
                    };
                    if recommend {
                        let placement = params![cluster.id, id, src, target];
                        sp.execute("UPDATE drs_recommendations SET status='expired' WHERE cluster_id=?1 AND vm_id=?2
                            AND source_host_id=?3 AND target_host_id=?4 AND status='pending'",placement).map_err(err)?;
                        if !matches!(sp.execute("INSERT INTO drs_recommendations(cluster_id,vm_id,source_host_id,target_host_id,reason,priority)
                            VALUES(?1,?2,?3,?4,?5,?6)",params![cluster.id,id,src,target,d.reason,d.priority]),Ok(1)){
                            tracing::warn!("DRS recommendation rolled back for VM {id}");continue
                        }
                        used.insert(src.to_owned());
                        used.insert(target.clone());
                    }
                    policy::record(
                        &sp,
                        id,
                        Some(&d.reason),
                        blocker,
                        recommend.then(|| (sp.last_insert_rowid(), d.cooldown)),
                    )
                    .map_err(err)?;
                }
            }
            sp.commit().map_err(err)?;
        }
    }
    tx.commit().map_err(err)
}

#[cfg(test)]
mod tests;
