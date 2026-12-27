use super::*;
use crate::services::storage_wizard;
use std::collections::BTreeMap;
use vmm_core::{
    cluster::HostStatus,
    gpu::{Allocation, Runtime},
};

type Reports = BTreeMap<String, (i64, HostStatus)>;
fn usage(total: u128, free: u128) -> Option<f64> {
    (total > 0 && free <= total).then(|| 100. * (total - free) as f64 / total as f64)
}

// Eligibility at poll start is only a filter. The write transaction
// independently checks the current assignment before recording either metric.
#[derive(Default)]
pub(crate) struct PollOwners(BTreeMap<String, String>);

impl PollOwners {
    pub(crate) fn capture(db: &Connection) -> Result<Self> {
        let mut stmt = db.prepare_cached(
            "SELECT id,host_id FROM vms WHERE host_id IS NOT NULL AND state<>'orphaned'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_>>().map(Self)
    }

    pub(crate) fn filter(self, reports: &mut Reports) {
        for (host, (_, status)) in reports {
            status.vms.retain(|vm| self.0.get(&vm.id) == Some(host));
        }
    }
}

// A cluster observation requires a full set from one poll. Never splice old DB counters into it.
pub(crate) fn cycle(db: &Connection, now: i64, reports: &Reports) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let fresh = |id: &str| {
        reports
            .get(id)
            .filter(|(ts, s)| s.node_id == id && *ts >= 0 && *ts <= now && now - *ts <= STALE)
    };
    let mut clusters = BTreeMap::new();
    {
        let mut stmt = tx.prepare("SELECT id,cluster_id FROM hosts")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let host: String = row.get(0)?;
            let cluster: String = row.get(1)?;
            let group = clusters.entry(cluster).or_insert(Some((now, 0u128, 0u128)));
            // A legacy agent's CPU placeholder is indistinguishable from idle
            // without the validity contract. Never refresh the series on None.
            if let Some((ts, status)) = fresh(&host) {
                if let Some(pct) = status.measured_cpu_pct() {
                    Series::new("host", &host, "cpu_usage_pct", "%").record(
                        &tx,
                        now,
                        Some((*ts, f64::from(pct))),
                    )?;
                }
            }
            let ram = fresh(&host).and_then(|(ts, s)| {
                let total = s.hardware.total_ram_mb as u128;
                let free = s.free_ram_mb as u128;
                let pct = usage(total, free)?;
                if let Some((t, a, b)) = group {
                    *t = (*t).min(*ts);
                    *a += total;
                    *b += free
                }
                Some((*ts, pct))
            });
            if ram.is_none() {
                *group = None
            }
            Series::new("host", &host, "ram_used_pct", "%").record(&tx, now, ram)?;
        }
    }
    for (id, group) in clusters {
        let point = group.and_then(|(t, total, free)| Some((t, usage(total, free)?)));
        Series::new("cluster", &id, "ram_used_pct", "%").record(&tx, now, point)?;
    }
    {
        let mut samples = Vec::new();
        let mut observed = BTreeMap::new();
        for host in reports.keys() {
            if let Some((ts, s)) = fresh(host) {
                for vm in &s.vms {
                    observed
                        .entry((host.as_str(), vm.id.as_str()))
                        .and_modify(|v| *v = None)
                        .or_insert(Some((*ts, vm)));
                }
            }
        }
        let mut stmt = tx.prepare(
            "SELECT v.id,v.host_id,
                (SELECT max(s.last_ts) FROM ops_series s
                 WHERE s.scope='vm' AND s.target=v.id AND s.metric IN ('running','uptime_s'))
             FROM vms v WHERE v.host_id IS NOT NULL AND v.state<>'orphaned'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let host: String = row.get(1)?;
            // A stopped VM has no uptime point. Reject older/tied reports
            // as a pair, including when a legacy series is already skewed.
            let latest: Option<i64> = row.get(2)?;
            let vm = observed
                .get(&(host.as_str(), id.as_str()))
                .copied()
                .flatten()
                .filter(|(ts, _)| latest.is_none_or(|last| *ts > last));
            let running = vm.and_then(|(t, v)| match v.state.as_str() {
                "running" => Some((t, 1.)),
                "stopped" | "paused" | "stopping" | "error" => Some((t, 0.)),
                _ => None,
            });
            let uptime = vm
                .filter(|(_, v)| v.state == "running")
                .map(|(t, v)| (t, v.uptime_secs as f64));
            samples.push((id.clone(), "running", "bool", running));
            samples.push((id, "uptime_s", "s", uptime));
        }
        for chunk in samples.chunks(256) {
            record_vm_batch(&tx, now, chunk)?;
        }
    }
    {
        let mut stmt = tx.prepare(
            "SELECT d.id,d.mount_source,d.mount_path,m.san_node_id,h.id
 FROM datastores d LEFT JOIN datastore_hosts m ON d.id=m.datastore_id
 LEFT JOIN hosts h ON h.id=m.host_id AND h.cluster_id=d.cluster_id WHERE d.store_type='coresan'",
        )?;
        let mut rows = stmt.query([])?;
        let mut stores = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let source: String = row.get(1)?;
            let path: String = row.get(2)?;
            let node: Option<String> = row.get(3)?;
            let host: Option<String> = row.get(4)?;
            let point = (|| {
                storage_wizard::identity(&source, &path).ok()?;
                let (ts, s) = fresh(host.as_deref()?)?;
                let v = storage_wizard::volume(s.san.as_ref()?, node.as_deref()?, &source, &path)?;
                Some((*ts, usage(v.total_bytes.into(), v.free_bytes.into())?))
            })();
            let entry = stores.entry(id).or_insert(Some((now, 0f64)));
            *entry = entry
                .zip(point)
                .map(|((t, y), (u, z))| (t.min(u), y.max(z)));
        }
        for (id, point) in stores {
            Series::new("coresan", &id, "used_pct", "%").record(&tx, now, point)?;
        }
    }
    hourly::expire(&tx, now)?;
    tx.execute(
        "DELETE FROM ops_series WHERE seen<?
        AND NOT EXISTS (SELECT 1 FROM ops_hourly WHERE series=ops_series.id)
        AND NOT EXISTS (SELECT 1 FROM alarms WHERE id=ops_series.alarm AND triggered=1)",
        [now - 86400],
    )?;
    tx.commit()
}

// State and uptime have no capacity model or alarm transitions. Keep their
// samples in the same heartbeat transaction, with bounded JSON input per batch.
type VmSample = (String, &'static str, &'static str, Option<Point>);
fn record_vm_batch(db: &rusqlite::Transaction<'_>, now: i64, samples: &[VmSample]) -> Result<()> {
    let payload = serde_json::to_string(samples).map_err(internal)?;
    db.prepare_cached(
        "INSERT INTO ops_series(scope,target,metric,unit,seen)
        SELECT 'vm',value->>0,value->>1,value->>2,?2 FROM json_each(?1) WHERE true
        ON CONFLICT(scope,target,metric) DO UPDATE SET seen=max(seen,excluded.seen)",
    )?
    .execute(params![payload, now])?;

    let mut lookup = db.prepare_cached(
        "SELECT j.key,s.id,s.last_ts,s.analysis
        FROM json_each(?1) j CROSS JOIN ops_series s
        WHERE s.scope='vm' AND s.target=j.value->>0 AND s.metric=j.value->>1",
    )?;
    let mut rows = lookup.query([payload])?;
    let mut accepted = Vec::new();
    let mut history =
        db.prepare_cached("SELECT ts FROM ops_points WHERE series=? ORDER BY ts DESC LIMIT ?")?;
    while let Some(row) = rows.next()? {
        let Some((ts, value)) = samples[row.get::<_, usize>(0)?].3 else {
            continue;
        };
        let id: i64 = row.get(1)?;
        let previous: Option<i64> = row.get(2)?;
        if previous.is_some_and(|p| p >= ts) {
            continue;
        }
        let mut a: Analysis = if previous.is_some() {
            serde_json::from_str(&row.get::<_, String>(3)?).map_err(internal)?
        } else {
            Analysis::default()
        };
        // An uninterrupted window cannot lose any gaps when its oldest
        // point expires. Recompute from retained timestamps in every other case.
        if previous.is_none() {
            a = analyze(&[(ts, value)], false, None);
        } else if a.missing == 0 && a.samples > 0 && previous.is_some_and(|p| ts - p < 15) {
            a.samples = (a.samples + 1).min(WINDOW);
        } else {
            let mut points = history
                .query_map(params![id, (WINDOW - 1) as i64], |r| Ok((r.get(0)?, 0.)))?
                .collect::<Result<Vec<Point>>>()?;
            points.reverse();
            points.push((ts, value));
            a = analyze(&points, false, None);
        }
        accepted.push((id, ts, value, a));
    }
    if accepted.is_empty() {
        return Ok(());
    }
    let data = serde_json::to_string(&accepted).map_err(internal)?;
    db.prepare_cached(
        "INSERT INTO ops_points SELECT value->>0,value->>1,value->>2 FROM json_each(?)",
    )?
    .execute([&data])?;
    hourly::batch(db, &data)?;
    // One point at most was added per distinct series. Seek the overflow
    // timestamp through the composite primary key, never scan other targets.
    db.prepare_cached(
        "DELETE FROM ops_points WHERE (series,ts) IN (
        SELECT j.value->>0,(SELECT ts FROM ops_points WHERE series=j.value->>0
        ORDER BY ts DESC LIMIT 1 OFFSET 720) FROM json_each(?) j)",
    )?
    .execute([&data])?;
    db.prepare_cached(
        "UPDATE ops_series AS s SET last_ts=j.value->>1,value=j.value->>2,
        analysis=j.value->3,streak=0 FROM json_each(?) j WHERE s.id=j.value->>0",
    )?
    .execute([&data])?;
    Ok(())
}

// Piggyback on existing read-only admin requests. Fixed allocations contain
// budget values, and vDRS may return zero for an absent sample.
pub(crate) fn gpu(db: &Connection, now: i64, host: &str, bdf: &str, a: &Allocation) -> Result<()> {
    if a.bdf != bdf || !vmm_core::gpu::valid_bdf(bdf) {
        return Ok(());
    }
    let Runtime::Active { sessions } = &a.runtime else {
        return Ok(());
    };
    if sessions.is_empty() {
        return Ok(());
    }
    let tx = db.unchecked_transaction()?;
    hourly::expire(&tx, now)?;
    Series::new("vgpu", &format!("{host}/{bdf}"), "active_sessions", "count").record(
        &tx,
        now,
        Some((now, sessions.len() as f64)),
    )?;
    tx.commit()
}

/// CoreNET producer hook for measured link utilization. No synthetic stub counters.
#[allow(dead_code)]
pub(crate) fn link_utilization(
    db: &Connection,
    now: i64,
    target: &str,
    ts: i64,
    pct: f64,
) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    hourly::expire(&tx, now)?;
    Series::new("corenet", target, "link_used_pct", "%").record(&tx, now, Some((ts, pct)))?;
    tx.commit()
}

#[cfg(test)]
mod cpu_tests {
    use super::*;
    use serde_json::json;

    fn sample(valid: Option<bool>, pct: f32) -> HostStatus {
        let mut wire = json!({
            "node_id":"h","hostname":"h","version":"fixture","uptime_secs":10,
            "hardware":{"cpu_model":"","cpu_cores":2,"cpu_threads":2,
                "total_ram_mb":1024,"hw_virtualization":false},
            "free_ram_mb":512,"cpu_usage_pct":pct,"vms":[],"datastores":[]
        });
        if let Some(flag) = valid {
            wire["cpu_usage_valid"] = json!(flag)
        }
        serde_json::from_value(wire).unwrap()
    }

    fn controller() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db.execute_batch(
            "INSERT INTO clusters(id,name) VALUES('c','c');
         INSERT INTO hosts(id,hostname,address,cluster_id,agent_token) VALUES('h','h','h','c','');",
        )
        .unwrap();
        db
    }
    fn observe(db: &Connection, t: i64, valid: Option<bool>, pct: f32) {
        let reports = Reports::from([("h".to_owned(), (t, sample(valid, pct)))]);
        cycle(db, t + 2, &reports).unwrap();
    }
    #[test]
    fn only_confirmed_cpu_including_idle_shares_ram_timestamp() {
        let db = controller();
        observe(&db, 100, None, 0.);
        observe(&db, 110, Some(false), 98.);
        observe(&db, 120, Some(true), 0.);
        observe(&db, 130, Some(true), 52.5);
        observe(&db, 140, None, 63.);
        observe(&db, 150, Some(false), 0.);
        let mut stmt = db
            .prepare(
                "SELECT p.ts,p.value FROM ops_points p JOIN ops_series s ON p.series=s.id
          WHERE s.scope='host' AND s.target='h' AND s.metric='cpu_usage_pct' ORDER BY p.ts",
            )
            .unwrap();
        let data = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(data, vec![(120, 0.), (130, 52.5)]);
        let snapshot = api::summary(&db, 162, false).unwrap();
        let host = |name: &str| {
            snapshot["series"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["scope"] == "host" && s["metric"] == name)
                .unwrap()
        };
        assert_eq!(host("ram_used_pct")["last_ts"], 150);
        assert_eq!(host("cpu_usage_pct")["status"], "stale");
        assert_eq!(host("cpu_usage_pct")["age_s"], 32);
        assert!(host("cpu_usage_pct")["forecast"].is_null());
    }

    #[test]
    fn confirmed_cpu_trend_warns_and_missing_data_cannot_clear() {
        let db = controller();
        for i in 0..14 {
            observe(&db, i * 10, Some(true), 50. + i as f32)
        }
        let snapshot = api::summary(&db, 132, false).unwrap();
        let cpu = snapshot["series"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["metric"] == "cpu_usage_pct")
            .unwrap();
        assert_eq!(cpu["forecast"]["lead_s"], 370);
        assert_eq!(cpu["alarm"]["triggered"], true);
        for i in 14..30 {
            observe(&db, i * 10, Some(false), 0.)
        }
        let alarms = crate::services::alarm::AlarmService::list(&db).unwrap();
        assert_eq!(alarms.len(), 1);
        assert!(alarms[0].triggered);
    }
}
