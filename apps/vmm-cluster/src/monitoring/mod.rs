//! Controller-local monitoring. Only observation and reporting, no actuators.
mod api;
mod collect;
mod hourly;
mod model;
#[cfg(test)]
mod tests;
use crate::services::task::TaskService;
pub(crate) use api::{history, overview};
pub(crate) use collect::{cycle, gpu, PollOwners};
// Producer is supplied by CoreNET once measured counters are available.
#[allow(unused_imports)]
pub(crate) use collect::link_utilization;
use model::*;
use rusqlite::{params, Connection, Result};
use serde_json::json;

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "
 CREATE TABLE IF NOT EXISTS ops_series(
 id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL,target TEXT NOT NULL,
 metric TEXT NOT NULL,unit TEXT NOT NULL,seen INTEGER NOT NULL,
 last_ts INTEGER,value REAL,analysis TEXT NOT NULL DEFAULT '{}',
 streak INTEGER NOT NULL DEFAULT 0,alarm INTEGER REFERENCES alarms(id),
 UNIQUE(scope,target,metric));
 CREATE TABLE IF NOT EXISTS ops_points(
 series INTEGER NOT NULL REFERENCES ops_series(id) ON DELETE CASCADE,
 ts INTEGER NOT NULL,value REAL NOT NULL,PRIMARY KEY(series,ts)) WITHOUT ROWID;",
    )?;
    hourly::install(db, chrono::Utc::now().timestamp())
}

fn internal(e: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(std::io::Error::other(e.to_string()).into())
}

struct Series<'a> {
    scope: &'a str,
    target: &'a str,
    metric: &'a str,
    unit: &'a str,
}
impl<'a> Series<'a> {
    fn new(scope: &'a str, target: &'a str, metric: &'a str, unit: &'a str) -> Self {
        Self {
            scope,
            target,
            metric,
            unit,
        }
    }
    // Caller owns the transaction, including alarm and activity writes.
    fn record(&self, db: &Connection, now: i64, sample: Option<Point>) -> Result<()> {
        let Self {
            scope,
            target,
            metric,
            unit,
        } = *self;
        let (id, previous, raw, streak, alarm): (i64, Option<i64>, String, i64, Option<i64>) = db
            .prepare_cached(
                "INSERT INTO ops_series(scope,target,metric,unit,seen) VALUES(?,?,?,?,?)
 ON CONFLICT(scope,target,metric) DO UPDATE SET seen=max(seen,excluded.seen)
 RETURNING id,last_ts,analysis,streak,alarm",
            )?
            .query_row(params![scope, target, metric, unit, now], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
        let Some((ts, value)) = sample else {
            return Ok(());
        };
        if ts < 0
            || ts > now
            || now - ts > STALE
            || previous.is_some_and(|p| p >= ts)
            || !value.is_finite()
            || value < 0.
            || (unit == "%" && value > 100.)
        {
            return Ok(());
        }
        // A delayed report must not bridge a gap the controller already saw.
        if unit == "%" {
            let bridges_gap =
                previous.is_some_and(|p| now - p >= TWO_MISSED && ts - p < TWO_MISSED);
            if now - ts >= TWO_MISSED || bridges_gap {
                return Ok(());
            }
        }
        db.prepare_cached("INSERT INTO ops_points VALUES(?,?,?)")?
            .execute(params![id, ts, value])?;
        hourly::point(db, id, ts, value)?;
        db.prepare_cached(
            "DELETE FROM ops_points WHERE series=?1 AND ts <=
            (SELECT ts FROM ops_points WHERE series=?1 ORDER BY ts DESC LIMIT 1 OFFSET 720)",
        )?
        .execute([id])?;
        let mut points = db
            .prepare_cached(
                "SELECT ts,value FROM ops_points WHERE series=? ORDER BY ts DESC LIMIT ?",
            )?
            .query_map(params![id, WINDOW as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<Point>>>()?;
        points.reverse();
        let active = if let Some(key) = alarm {
            db.query_row("SELECT triggered FROM alarms WHERE id=?", [key], |r| {
                r.get::<_, bool>(0)
            })?
        } else {
            false
        };
        let old: Analysis = if previous.is_some() {
            serde_json::from_str(&raw).map_err(internal)?
        } else {
            Analysis::default()
        };
        // Do not train a persistent anomaly into normality, including across restart.
        let held = old.hold > 0 && (active || previous.is_some_and(|p| ts - p <= STALE));
        let ram = metric == "ram_used_pct" && matches!(scope, "host" | "cluster");
        let mut a = analyze_metric(
            &points,
            unit == "%",
            if held { old.baseline } else { None },
            ram,
        );
        if a.status == "anomaly" {
            a.hold = if streak > 0 || active { WINDOW } else { 1 }
        } else if held {
            a.hold = old.hold.saturating_sub(usize::from(a.status != "warming"));
        }
        let bad = matches!(a.status.as_str(), "anomaly" | "forecast");
        // A missing expected heartbeat interrupts both confirmation counts.
        let streak = if previous.is_some_and(|p| ts - p >= 15) {
            0
        } else {
            streak
        };
        let streak = match a.status.as_str() {
            "warming" => 0,
            _ if bad => (streak.max(0) + 1).min(3),
            _ => (streak.min(0) - 1).max(-3),
        };
        let key = if (streak == 3 && !active) || (streak == -3 && active) {
            self.transition(db, alarm, (ts, value), &a, bad)?
        } else {
            alarm
        };
        db.prepare_cached(
            "UPDATE ops_series SET last_ts=?,value=?,analysis=?,streak=?,alarm=? WHERE id=?",
        )?
        .execute(params![
            ts,
            value,
            serde_json::to_string(&a).map_err(internal)?,
            streak,
            key,
            id
        ])?;
        Ok(())
    }

    fn transition(
        &self,
        db: &Connection,
        mut key: Option<i64>,
        (ts, value): Point,
        a: &Analysis,
        bad: bool,
    ) -> Result<Option<i64>> {
        let Self {
            scope,
            target,
            metric,
            unit,
        } = *self;
        let reason = if bad { a.status.as_str() } else { "recovered" };
        let name = format!("Operations {metric} {reason}");
        if let Some(k) = key {
            db.execute(
                "UPDATE alarms SET name=?1,triggered=?2,acknowledged=0,
 triggered_at=CASE WHEN ?2 THEN datetime(?3,'unixepoch') END WHERE id=?4",
                params![name, bad, ts, k],
            )?;
        } else {
            db.execute("INSERT INTO alarms(name,target_type,target_id,condition_type,triggered,triggered_at)
 VALUES(?,?,?,'operations',1,datetime(?,'unixepoch'))",params![name,scope,target,ts])?;
            key = Some(db.last_insert_rowid());
        }
        // EventService::log would also dispatch webhooks and mail.
        db.execute(
            "INSERT INTO events(severity,category,message,target_type,target_id)
 VALUES(?,'operations',?,?,?)",
            params![
                if bad { "warning" } else { "info" },
                format!("{name} ({value:.2}{unit})"),
                scope,
                target
            ],
        )?;
        let details=json!({"alarm_id":key,"metric":metric,"reason":reason,"analysis":a,"value":value,"ts":ts}).to_string();
        let task = TaskService::create(
            db,
            "operations.evaluate",
            scope,
            target,
            None,
            Some(&details),
        )
        .map_err(internal)?;
        TaskService::start(db, &task).map_err(internal)?;
        TaskService::complete(db, &task).map_err(internal)?;
        Ok(key)
    }
}
