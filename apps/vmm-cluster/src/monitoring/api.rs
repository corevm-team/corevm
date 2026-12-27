use super::*;
use crate::{
    auth::middleware::{AppError, AuthUser},
    state::ClusterState,
};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use serde_json::Value;
use std::sync::Arc;

type Reply = std::result::Result<Json<Value>, AppError>;
fn unavailable(_: impl std::fmt::Display) -> AppError {
    AppError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Monitoring unavailable".into(),
    )
}

pub(crate) async fn overview(State(state): State<Arc<ClusterState>>, user: AuthUser) -> Reply {
    let admin = user.is_admin();
    let (now, data) = {
        let db = state.db.lock().map_err(unavailable)?;
        (
            chrono::Utc::now().timestamp(),
            snapshot(&db, admin).map_err(unavailable)?,
        )
    };
    render(data, now, admin).map(Json).map_err(unavailable)
}

// Own SQLite columns before releasing the controller mutex. The join and
// visibility predicate share a single snapshot, even during acknowledgement.
pub(super) struct Reading {
    id: i64,
    scope: String,
    target: String,
    metric: String,
    unit: String,
    ts: Option<i64>,
    value: Option<f64>,
    analysis: String,
    alarm: Option<Incident>,
}
struct Incident {
    id: i64,
    triggered: bool,
    acknowledged: bool,
    name: String,
}

pub(super) fn snapshot(db: &Connection, admin: bool) -> Result<Vec<Reading>> {
    let mut stmt = db.prepare_cached(
        "SELECT s.id,s.scope,s.target,s.metric,s.unit,s.last_ts,s.value,s.analysis,
         a.id,a.triggered,a.acknowledged,a.name
         FROM ops_series s LEFT JOIN alarms a ON a.id=s.alarm
         WHERE s.scope!='vgpu' OR ? ORDER BY s.id",
    )?;
    let rows = stmt.query_map([admin], |r| {
        let alarm = if let Some(id) = r.get(8)? {
            Some(Incident {
                id,
                triggered: r.get(9)?,
                acknowledged: r.get(10)?,
                name: r.get(11)?,
            })
        } else {
            None
        };
        Ok(Reading {
            id: r.get(0)?,
            scope: r.get(1)?,
            target: r.get(2)?,
            metric: r.get(3)?,
            unit: r.get(4)?,
            ts: r.get(5)?,
            value: r.get(6)?,
            analysis: r.get(7)?,
            alarm,
        })
    })?;
    rows.collect()
}

#[cfg(test)]
pub(super) fn summary(db: &Connection, now: i64, admin: bool) -> Result<Value> {
    render(snapshot(db, admin)?, now, admin)
}

pub(super) fn render(data: Vec<Reading>, now: i64, admin: bool) -> Result<Value> {
    let mut series = Vec::with_capacity(data.len());
    for Reading {
        id,
        scope,
        target,
        metric,
        unit,
        ts,
        value,
        analysis,
        alarm,
    } in data
    {
        let age = ts.map(|t| now - t);
        let mut a: Analysis = if ts.is_none() {
            Analysis::default()
        } else {
            serde_json::from_str(&analysis).map_err(internal)?
        };
        if let Some(age) = age {
            a.missing = (a.missing + (age.saturating_sub(5) / 10).max(0)).min(WINDOW as i64);
            if !(0..=STALE).contains(&age) {
                a.status = "stale".into();
                a.forecast = None;
            } else if age >= TWO_MISSED && unit == "%" {
                a.status = "missing".into();
                a.forecast = None;
            }
        } else {
            a.status = "missing".into();
            a.missing = 1;
        }
        let alarm = if let Some(Incident {
            id,
            triggered,
            acknowledged,
            name,
        }) = alarm
        {
            // The name records the confirmed opening cause. A later reading
            // can explain current risk without creating a second incident.
            let current = if !triggered {
                None
            } else {
                Some(match a.status.as_str() {
                    "anomaly" if value == Some(100.) => "saturation",
                    "normal" => "recovering",
                    status => status,
                })
            };
            Some(json!({
                "id":id, "triggered":triggered, "acknowledged":acknowledged,
                "reason":name, "current_condition":current
            }))
        } else {
            None
        };
        let mut item = json!({
            "id":id,"scope":scope,"target_id":target,"metric":metric,"unit":unit,
            "last_ts":ts,"age_s":age,"value":value,"status":a.status,
            "samples":a.samples,"missing":a.missing,"baseline":a.baseline,"forecast":a.forecast
        });
        item["alarm"] = alarm.unwrap_or(Value::Null);
        series.push(item);
    }
    let sources: Vec<_> = ["cluster", "host", "vm", "coresan", "corenet", "vgpu"]
        .iter()
        .map(|&scope| {
            let available = series
                .iter()
                .any(|s| s["scope"] == scope && s["status"] != "missing" && s["status"] != "stale");
            let reason = match scope {
                "vgpu" if !admin => "admin required",
                "vgpu" => "no fresh active session report",
                "corenet" => "no measured link samples",
                _ => "no fresh measurements",
            };
            json!({"scope":scope,"available":available,"reason":(!available).then_some(reason)})
        })
        .collect();
    let mut result = json!({"now":now,"min_samples":MIN,"stale_after_s":STALE,"sources":sources});
    result["series"] = Value::Array(series);
    Ok(result)
}

#[derive(serde::Deserialize)]
pub(crate) struct History {
    pub id: i64,
    pub bucket_s: Option<i64>,
    pub limit: Option<i64>,
}

pub(crate) async fn history(
    State(state): State<Arc<ClusterState>>,
    user: AuthUser,
    Query(q): Query<History>,
) -> Reply {
    let db = state.db.lock().map_err(unavailable)?;
    read(&db, q, user.is_admin())
}

pub(super) fn read(db: &Connection, q: History, admin: bool) -> Reply {
    read_at(db, q, admin, chrono::Utc::now().timestamp())
}

pub(super) fn read_at(db: &Connection, q: History, admin: bool, now: i64) -> Reply {
    let bucket = q.bucket_s.unwrap_or(0);
    let limit = q.limit.unwrap_or(144);
    if !matches!(bucket, 0 | 60 | 300 | 3600) || !(1..=720).contains(&limit) || q.id <= 0 {
        return Err(AppError(
            StatusCode::BAD_REQUEST,
            "Invalid history range".into(),
        ));
    }
    let found: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ops_series WHERE id=? AND (scope!='vgpu' OR ?))",
            params![q.id, admin],
            |r| r.get(0),
        )
        .map_err(unavailable)?;
    if !found {
        return Err(AppError(StatusCode::NOT_FOUND, "Unknown series".into()));
    }
    let (sql, args) = if bucket == 3600 {
        let (first, last) = hourly::bounds(now);
        (
            "SELECT hour,low,high,total/n,n FROM ops_hourly
          WHERE series=? AND hour BETWEEN ? AND ? ORDER BY hour DESC LIMIT ?",
            vec![q.id, first, last, limit],
        )
    } else {
        (
            "SELECT ts/?1*?1,min(value),max(value),avg(value),count(*)
          FROM ops_points WHERE series=?2 GROUP BY 1 ORDER BY 1 DESC LIMIT ?3",
            vec![bucket.max(1), q.id, limit],
        )
    };
    let mut stmt = db.prepare(sql).map_err(unavailable)?;
    let mut points = stmt
        .query_map(rusqlite::params_from_iter(args), |r| {
            Ok(json!({
                "ts":r.get::<_,i64>(0)?, "min":r.get::<_,f64>(1)?,
                "max":r.get::<_,f64>(2)?, "avg":r.get::<_,f64>(3)?,
                "count":r.get::<_,i64>(4)?
            }))
        })
        .map_err(unavailable)?
        .collect::<Result<Vec<_>>>()
        .map_err(unavailable)?;
    points.reverse();
    Ok(Json(json!({"id":q.id,"bucket_s":bucket,"points":points})))
}
