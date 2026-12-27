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
            "SELECT id,host_id FROM vms WHERE host_id IS NOT NULL AND state<>'orphaned'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let host: String = row.get(1)?;
            let vm = observed
                .get(&(host.as_str(), id.as_str()))
                .copied()
                .flatten();
            Series::new("vm", &id, "running", "bool").record(
                &tx,
                now,
                vm.and_then(|(t, v)| match v.state.as_str() {
                    "running" => Some((t, 1.)),
                    "stopped" | "paused" | "stopping" | "error" => Some((t, 0.)),
                    _ => None,
                }),
            )?;
            Series::new("vm", &id, "uptime_s", "s").record(
                &tx,
                now,
                vm.filter(|(_, v)| v.state == "running")
                    .map(|(t, v)| (t, v.uptime_secs as f64)),
            )?;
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
    tx.execute("DELETE FROM ops_series WHERE seen<? AND NOT EXISTS (SELECT 1 FROM alarms WHERE id=ops_series.alarm AND triggered=1)",[now-86400])?;
    tx.commit()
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
