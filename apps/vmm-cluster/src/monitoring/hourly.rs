//! UTC-aligned, bounded rollups. Only accepted points enter these writes.
//! Both producer paths run under the same transaction as raw history.
use super::*;

pub(super) fn bounds(now: i64) -> (i64, i64) {
    let end = now.div_euclid(3600) * 3600;
    (end - 719 * 3600, end)
}

pub(super) fn install(db: &Connection, now: i64) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let installed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='ops_hourly')",
        [],
        |r| r.get(0),
    )?;
    if !installed {
        tx.execute_batch(
            "CREATE TABLE ops_hourly(
            series INTEGER NOT NULL REFERENCES ops_series(id) ON DELETE CASCADE,
            hour INTEGER NOT NULL, low REAL NOT NULL, high REAL NOT NULL,
            total REAL NOT NULL, n INTEGER NOT NULL CHECK(n>0),
            PRIMARY KEY(series,hour)) WITHOUT ROWID;
            CREATE INDEX ops_hourly_expiry ON ops_hourly(hour);",
        )?;
        // Bootstrap once. Repeating this on startup could replace a full
        // bucket with its surviving raw suffix or count that suffix twice.
        tx.execute(
            "INSERT INTO ops_hourly
            SELECT p.series,p.ts/3600*3600,min(p.value),max(p.value),sum(p.value),count(*)
            FROM ops_points p JOIN ops_series s ON p.series=s.id
            WHERE p.ts BETWEEN ? AND ? AND p.value BETWEEN 0 AND 1.7976931348623157e308
              AND (s.unit!='%' OR p.value<=100)
            GROUP BY 1,2",
            params![bounds(now).0.max(0), now],
        )?;
    }
    tx.commit()
}

pub(super) fn expire(db: &Connection, now: i64) -> Result<()> {
    db.prepare_cached("DELETE FROM ops_hourly WHERE hour < ?")?
        .execute([bounds(now).0])?;
    Ok(())
}

const MERGE: &str = "INSERT INTO ops_hourly(series,hour,low,high,total,n)
    SELECT id,ts/3600*3600,v,v,v,1 FROM incoming WHERE true
    ON CONFLICT(series,hour) DO UPDATE SET
    low=min(low,excluded.low),high=max(high,excluded.high),
    total=total+excluded.total,n=n+1";

pub(super) fn point(db: &Connection, id: i64, ts: i64, value: f64) -> Result<()> {
    let sql = format!("WITH incoming(id,ts,v) AS (VALUES(?,?,?)) {MERGE}");
    db.prepare_cached(&sql)?.execute(params![id, ts, value])?;
    Ok(())
}

// Reuse the VM batch payload. One statement per batch, no per-VM trigger.
pub(super) fn batch(db: &Connection, data: &str) -> Result<()> {
    let sql = format!(
        "WITH incoming(id,ts,v) AS (
        SELECT value->>0,value->>1,value->>2 FROM json_each(?)) {MERGE}"
    );
    db.prepare_cached(&sql)?.execute([data])?;
    Ok(())
}
