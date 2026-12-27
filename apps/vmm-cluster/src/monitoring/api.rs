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
    let db = state.db.lock().map_err(unavailable)?;
    summary(&db, chrono::Utc::now().timestamp(), user.is_admin())
        .map(Json)
        .map_err(unavailable)
}

pub(super) fn summary(db: &Connection, now: i64, admin: bool) -> Result<Value> {
    let mut stmt=db.prepare("SELECT s.id,s.scope,s.target,s.metric,s.unit,s.last_ts,s.value,s.analysis,a.id,a.triggered,a.acknowledged,a.name
 FROM ops_series s LEFT JOIN alarms a ON a.id=s.alarm WHERE s.scope!='vgpu' OR ? ORDER BY s.id")?;
    let mut rows = stmt.query([admin])?;
    let mut series = Vec::new();
    while let Some(row) = rows.next()? {
        let ts: Option<i64> = row.get(5)?;
        let age = ts.map(|t| now - t);
        let mut a: Analysis = if ts.is_none() {
            Analysis::default()
        } else {
            serde_json::from_str(&row.get::<_, String>(7)?).map_err(internal)?
        };
        if let Some(age) = age {
            a.missing = (a.missing + (age.saturating_sub(5) / 10).max(0)).min(WINDOW as i64);
            if !(0..=STALE).contains(&age) {
                a.status = "stale".into();
                a.forecast = None;
            } else if age >= TWO_MISSED && row.get::<_, String>(4)? == "%" {
                a.status = "missing".into();
                a.forecast = None;
            }
        } else {
            a.status = "missing".into();
            a.missing = 1;
        }
        let alarm = if let Some(id) = row.get::<_, Option<i64>>(8)? {
            // The name records the confirmed opening cause. A later reading
            // can explain current risk without creating a second incident.
            let triggered = row.get::<_, bool>(9)?;
            let current = if !triggered {
                None
            } else {
                Some(match a.status.as_str() {
                    "anomaly" if row.get::<_, Option<f64>>(6)? == Some(100.) => "saturation",
                    "normal" => "recovering",
                    status => status,
                })
            };
            Some(json!({
                "id":id, "triggered":triggered, "acknowledged":row.get::<_,bool>(10)?,
                "reason":row.get::<_,String>(11)?, "current_condition":current
            }))
        } else {
            None
        };
        series.push(json!({"id":row.get::<_,i64>(0)?,"scope":row.get::<_,String>(1)?,"target_id":row.get::<_,String>(2)?,
 "metric":row.get::<_,String>(3)?,"unit":row.get::<_,String>(4)?,"last_ts":ts,"age_s":age,"value":row.get::<_,Option<f64>>(6)?,
 "status":a.status,"samples":a.samples,"missing":a.missing,"baseline":a.baseline,"forecast":a.forecast,"alarm":alarm}));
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
    Ok(json!({"now":now,"min_samples":MIN,"stale_after_s":STALE,"series":series,"sources":sources}))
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
    let mut stmt = db
        .prepare(
            "SELECT ts/?1*?1,min(value),max(value),avg(value),count(*)
         FROM ops_points WHERE series=?2 GROUP BY 1 ORDER BY 1 DESC LIMIT ?3",
        )
        .map_err(unavailable)?;
    let mut points = stmt
        .query_map(params![bucket.max(1), q.id, limit], |r| {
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
