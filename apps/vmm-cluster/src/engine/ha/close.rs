//! The agent's close_intent and closed are local phases. The controller
//! cannot infer either from a timeout, stopped status or a held local fence.
//! This journal check can only veto HA. Never reconstruct a grant from JSON.
use crate::services::migration::read_journal;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

pub(super) const BLOCKER: &str =
    "CoreSAN migration unresolved: verify final FLUSH, CLOSE and source fencing before HA";

fn exists(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    let kind: Option<String> = db.query_row(
        "SELECT type FROM main.sqlite_schema WHERE name=?1 COLLATE NOCASE AND type IN ('table','view')",
        [name], |r| r.get(0)).optional()?;
    match kind.as_deref() {
        None => Ok(false),
        Some("table") => Ok(true),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

pub(super) enum Hold {
    Unknown,
    Source(String),
}

// Keep both directions of a broken VM association, including orphan journal
// rows. UNION deduplicates identities, not migration IDs: conflicting tasks or
// hosts must survive. Both subsequent lookups are by unique primary key.
const HISTORIES: &str = "
    WITH candidates AS (
        SELECT migration_id,task_id,source_host_id,target_host_id
        FROM migration_ack_journal WHERE vm_id=?1
        UNION
        SELECT j.migration_id,j.task_id,j.source_host_id,j.target_host_id
        FROM migrations m JOIN migration_ack_journal j ON j.migration_id=m.id
        WHERE m.vm_id=?1
    )
    SELECT j.migration_id,j.task_id,j.source_host_id,j.target_host_id,
        COALESCE(m.status='completed' AND t.target_id=?1 AND t.target_type='vm'
         AND t.task_type='vm.migrate' AND t.status='completed' AND t.progress_pct=100,0),
        COALESCE(m.vm_id=?1 AND m.source_host_id=j.source_host_id AND m.target_host_id=j.target_host_id,0)
    FROM candidates j LEFT JOIN migrations m ON m.id=j.migration_id
    LEFT JOIN tasks t ON t.id=j.task_id";

// The controller journal is created lazily. Neither a newer task nor a
// terminal status by itself resolves an older stop or fencing intent.
pub(super) fn hold(db: &Connection, vm: &str) -> rusqlite::Result<Option<Hold>> {
    let journal = exists(db, "migration_ack_journal")?;
    let checkpoints = exists(db, "migration_stop_checkpoints")?;
    let unknown: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM migrations WHERE vm_id=?1
        AND status NOT IN ('completed','failed','pending','in_progress','needs_review'))",
        [vm],
        |r| r.get(0),
    )?;
    if unknown {
        return Ok(Some(Hold::Unknown));
    }
    // A v1 task and its first receipt were committed together. A lost
    // table/row must not silently downgrade that task to the legacy path.
    let mut tasks = db.prepare(
        "SELECT id,details_json FROM tasks WHERE target_type='vm'
         AND task_type='vm.migrate' AND target_id=?1",
    )?;
    let mut linked = tasks.query([vm])?;
    while let Some(row) = linked.next()? {
        let Some(raw) = row.get::<_, Option<String>>(1)? else {
            continue;
        };
        let Ok(details) = serde_json::from_str::<Value>(&raw) else {
            return Ok(Some(Hold::Unknown));
        };
        if details.get("ack_journal_version").is_none()
            && details.get("stop_checkpoint_version").is_none()
        {
            continue;
        }
        if !journal
            || details["ack_journal_version"] != 1
            || details
                .get("stop_checkpoint_version")
                .is_some_and(|v| v != 1)
        {
            return Ok(Some(Hold::Unknown));
        }
        let Some(id) = details["migration_id"].as_i64() else {
            return Ok(Some(Hold::Unknown));
        };
        let found: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM migration_ack_journal WHERE migration_id=?1
             AND task_id=?2 AND vm_id=?3 AND source_host_id=?4 AND target_host_id=?5 AND seq=1)",
            params![
                id,
                row.get::<_, String>(0)?,
                vm,
                details["source_host"].as_str(),
                details["target_host"].as_str()
            ],
            |r| r.get(0),
        )?;
        if !found {
            return Ok(Some(Hold::Unknown));
        }
    }
    if checkpoints {
        // A missing stop row must not turn a truncated journal into a
        // harmless preflight failure. Never interpret another VM's log.
        let sql = if journal {
            "SELECT EXISTS(SELECT 1 FROM migrations m JOIN migration_stop_checkpoints c ON c.migration_id=m.id
             WHERE m.vm_id=?1 AND NOT EXISTS(SELECT 1 FROM migration_ack_journal j
             WHERE j.migration_id=c.migration_id AND j.task_id=c.task_id AND j.seq=c.stop_seq
             AND j.vm_id=m.vm_id AND j.step='stop_intent'))"
        } else {
            "SELECT EXISTS(SELECT 1 FROM migrations m JOIN migration_stop_checkpoints c
             ON c.migration_id=m.id WHERE m.vm_id=?1)"
        };
        if db.query_row(sql, [vm], |r| r.get::<_, bool>(0))? {
            return Ok(Some(Hold::Unknown));
        }
    }
    if !journal {
        return Ok(None);
    }
    let mut stmt = db.prepare(HISTORIES)?;
    let mut rows = stmt.query([vm])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let task: String = row.get(1)?;
        let source: String = row.get(2)?;
        let target: String = row.get(3)?;
        if !row.get::<_, bool>(5)? {
            return Ok(Some(Hold::Unknown));
        }
        let Ok(history) = read_journal(db, id, vm, &task, &source, &target) else {
            return Ok(Some(Hold::Unknown));
        };
        let stop = history.iter().find(|r| r.step == "stop_intent");
        let completed = row.get::<_, bool>(4)?;
        if !completed && stop.is_none() && !history.iter().any(|r| r.step == "fence_intent") {
            continue;
        }
        if !completed || history.last().map(|r| r.step) != Some("source_retired") {
            return Ok(Some(Hold::Source(source)));
        }
        // This release has no typed stop checkpoint verifier. Even a
        // completed legacy RUNNING journal cannot attest a durable CLOSE.
        if stop.is_some() {
            return Ok(Some(Hold::Source(source)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREVIOUS: &str = "SELECT DISTINCT j.migration_id,j.task_id,j.source_host_id,j.target_host_id,
        COALESCE(m.status='completed' AND t.target_id=?1 AND t.target_type='vm'
         AND t.task_type='vm.migrate' AND t.status='completed' AND t.progress_pct=100,0),
        COALESCE(m.vm_id=?1 AND m.source_host_id=j.source_host_id AND m.target_host_id=j.target_host_id,0)
        FROM migration_ack_journal j LEFT JOIN migrations m ON m.id=j.migration_id
        LEFT JOIN tasks t ON t.id=j.task_id WHERE j.vm_id=?1 OR m.vm_id=?1";

    #[test]
    fn union_preserves_both_vm_associations_and_conflicting_identities() -> rusqlite::Result<()> {
        let (state, _) = crate::engine::ha::tests::fixture();
        let db = state.db.lock().unwrap();
        // Keep orphaned rows possible in this isolated fixture. Production
        // columns are NOT NULL, but also exercise damaged legacy VM IDs.
        db.execute_batch(
            "CREATE TABLE migration_ack_journal(
                migration_id INTEGER,seq INTEGER,vm_id TEXT,task_id TEXT,
                source_host_id TEXT,target_host_id TEXT,step TEXT,recorded_at TEXT,
                PRIMARY KEY(migration_id,seq), UNIQUE(migration_id,step));
             INSERT INTO migrations(id,vm_id,vm_name,source_host_id,target_host_id,status)
             VALUES(1,'vm','guest','a','c','completed'),(2,'other','guest','a','c','completed'),
                   (3,'vm','guest','a','c','failed'),(4,'vm','guest','a','c','completed');
             INSERT INTO tasks(id,task_type,target_type,target_id,status,progress_pct)
             VALUES('t','vm.migrate','vm','vm','completed',100);
             INSERT INTO migration_ack_journal
               (migration_id,seq,vm_id,task_id,source_host_id,target_host_id) VALUES
               (1,1,'vm','t','a','c'),(1,2,'vm','t','a','c'),
               (1,3,'vm','missing','a','c'),(1,4,'vm','t','a','b'),
               (2,1,'vm','t','a','c'),(3,1,'other','t','a','c'),
               (4,1,NULL,'t','a','c'),(5,1,'vm','t','a','c'),
               (6,1,'other','t','a','c');",
        )?;
        let rows = |sql: &str, vm: &str| -> rusqlite::Result<_> {
            let mut stmt = db.prepare(sql)?;
            let mut rows = stmt
                .query_map([vm], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, bool>(4)?,
                        r.get::<_, bool>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.sort();
            Ok(rows)
        };
        for (vm, count) in [("vm", 7), ("other", 3), ("absent", 0)] {
            let actual = rows(HISTORIES, vm)?;
            assert_eq!(actual, rows(PREVIOUS, vm)?, "{vm}");
            assert_eq!(actual.len(), count);
        }
        assert!(hold(&db, "vm")?.is_some());
        assert!(hold(&db, "other")?.is_some());
        assert!(hold(&db, "absent")?.is_none());
        Ok(())
    }
}
