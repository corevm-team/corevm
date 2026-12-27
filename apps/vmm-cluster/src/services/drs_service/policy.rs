//! Per-VM policy and last evaluation. Call inside the caller's transaction.
use rusqlite::{params, Connection, OptionalExtension, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Manual,
    Automatic,
    Excluded,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub mode: Mode,
    pub cpu_threshold_pct: u8,
    pub ram_threshold_pct: u8,
    pub allowed_host_ids: Vec<String>,
    pub cooldown_secs: u32,
}

#[derive(Serialize)]
pub struct View {
    #[serde(flatten)]
    pub policy: Policy,
    pub last_reason: Option<String>,
    pub last_blocker: Option<String>,
    pub last_evaluated_at: Option<String>,
}

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS drs_vm_policy(
        vm_id TEXT PRIMARY KEY REFERENCES vms(id) ON DELETE CASCADE,
        policy TEXT, reason TEXT, blocker TEXT, evaluated TEXT,
        last_recommendation INTEGER, recommendation_id INTEGER, recommendation_cooldown INTEGER);
        -- A complete maintenance interval can fall between two DRS ticks.
        -- Retire only outstanding proposals for the affected destination.
        CREATE TRIGGER IF NOT EXISTS drs_expire_maintenance_target
        AFTER UPDATE OF maintenance_mode,status ON hosts
        WHEN (NEW.maintenance_mode<>0 OR NEW.status='maintenance')
          AND OLD.maintenance_mode=0 AND OLD.status<>'maintenance'
        BEGIN
            UPDATE drs_recommendations SET status='expired'
            WHERE target_host_id=NEW.id AND status='pending';
        END;",
    )
}

pub fn read(db: &Connection, id: &str) -> Result<Option<View>> {
    // GET and apply must remain read-only before the first engine tick.
    let initialized: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='drs_vm_policy' COLLATE NOCASE)",
        [],
        |r| r.get(0),
    )?;
    let sql = if initialized {
        "SELECT v.drs_automation,p.policy,p.reason,p.blocker,p.evaluated
        FROM vms v LEFT JOIN main.drs_vm_policy p ON p.vm_id=v.id WHERE v.id=?1"
    } else {
        "SELECT drs_automation,NULL,NULL,NULL,NULL FROM vms WHERE id=?1"
    };
    db.query_row(sql, [id], |r| {
        let legacy: String = r.get(0)?;
        let policy = match r.get::<_, Option<String>>(1)? {
            Some(data) => serde_json::from_str(&data).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
            // Never opt an existing VM into automatic migration implicitly.
            None => Policy {
                mode: match legacy.as_str() {
                    "manual" | "automatic" => Mode::Manual,
                    _ => Mode::Excluded,
                },
                cpu_threshold_pct: 80,
                ram_threshold_pct: 85,
                allowed_host_ids: vec![],
                cooldown_secs: 900,
            },
        };
        Ok(View {
            policy,
            last_reason: r.get(2)?,
            last_blocker: r.get(3)?,
            last_evaluated_at: r.get(4)?,
        })
    })
    .optional()
}

impl Policy {
    pub fn allows(&self, target: &str) -> bool {
        self.mode != Mode::Excluded
            && (self.allowed_host_ids.is_empty()
                || self.allowed_host_ids.iter().any(|id| id == target))
    }
    /// An empty allowlist still requires a real target in the VM's cluster.
    /// A partially stale list must not silently become a narrower policy.
    pub fn valid_target(&self, db: &Connection, id: &str, target: &str) -> Result<bool> {
        if !self.allows(target) || !self.valid(db, id)? {
            return Ok(false);
        }
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM vms v JOIN hosts h ON h.cluster_id=v.cluster_id
             WHERE v.id=?1 AND h.id=?2 AND trim(h.id)<>'' AND h.maintenance_mode=0 AND h.status<>'maintenance')",
            [id, target],
            |r| r.get(0),
        )
    }

    pub fn valid(&self, db: &Connection, id: &str) -> Result<bool> {
        if !(1..=100).contains(&self.cpu_threshold_pct)
            || !(1..=100).contains(&self.ram_threshold_pct)
            || !(60..=86400).contains(&self.cooldown_secs)
        {
            return Ok(false);
        }
        let hosts = serde_json::to_string(&self.allowed_host_ids).unwrap();
        db.query_row(
            "SELECT count(DISTINCT h.id)=json_array_length(?2)
            FROM json_each(?2) j JOIN hosts h ON j.value=h.id
            JOIN vms v ON v.cluster_id=h.cluster_id WHERE v.id=?1 AND trim(h.id)<>''",
            params![id, hosts],
            |r| r.get(0),
        )
    }
    pub fn save(&self, db: &Connection, id: &str) -> Result<()> {
        db.execute(
            "INSERT INTO drs_vm_policy(vm_id,policy,blocker) VALUES(?1,?2,?3)
            ON CONFLICT(vm_id) DO UPDATE SET policy=excluded.policy,reason=NULL,
            blocker=excluded.blocker,evaluated=NULL",
            params![
                id,
                serde_json::to_string(self).unwrap(),
                match self.mode {
                    Mode::Automatic => Some(LIVE_BLOCK),
                    Mode::Excluded => Some("VM excluded"),
                    _ => None,
                }
            ],
        )?;
        db.execute(
            "UPDATE vms SET drs_automation=?2 WHERE id=?1",
            params![
                id,
                match self.mode {
                    Mode::Automatic => "automatic",
                    Mode::Excluded => "excluded",
                    Mode::Manual => "manual",
                }
            ],
        )?;
        db.execute(
            "UPDATE drs_recommendations SET status='expired' WHERE vm_id=?1 AND status='pending'",
            [id],
        )?;
        Ok(())
    }
}

pub const LIVE_BLOCK: &str =
    "Automatic migration blocked: no confirmed CoreSAN live migration with per-slot runtime proof";

pub fn excluded(db: &Connection, id: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM vms v LEFT JOIN resource_groups g ON g.id=v.resource_group_id
          WHERE v.id=?1 AND (v.drs_excluded<>0 OR g.drs_excluded<>0 OR v.drs_automation='excluded'))
          OR EXISTS(SELECT 1 FROM vms v JOIN drs_exclusions e ON e.cluster_id=v.cluster_id
          WHERE v.id=?1 AND ((e.exclusion_type='vm' AND e.target_id=v.id)
          OR (e.exclusion_type='resource_group' AND e.target_id=CAST(v.resource_group_id AS TEXT))))",
        [id],|r|r.get(0)
    )
}

pub fn record(
    db: &Connection,
    id: &str,
    reason: Option<&str>,
    blocker: Option<&str>,
    recommendation: Option<(i64, i64)>,
) -> Result<()> {
    db.execute("INSERT INTO drs_vm_policy(vm_id,reason,blocker,evaluated,last_recommendation,recommendation_id,recommendation_cooldown)
        VALUES(?1,?2,?3,strftime('%Y-%m-%dT%H:%M:%SZ','now'),CASE WHEN ?4 IS NOT NULL THEN unixepoch() END,?4,?5)
        ON CONFLICT(vm_id) DO UPDATE SET reason=excluded.reason,blocker=excluded.blocker,
        recommendation_id=coalesce(excluded.recommendation_id,recommendation_id),
        recommendation_cooldown=coalesce(excluded.recommendation_cooldown,recommendation_cooldown),
        evaluated=excluded.evaluated,last_recommendation=coalesce(excluded.last_recommendation,last_recommendation)",
        params![id,reason,blocker,recommendation.map(|r|r.0),recommendation.map(|r|r.1)])?;
    Ok(())
}

impl super::DrsService {
    /// Called by reservation capture AND final recheck with VmOperation held.
    /// Never acquire a second guard or a second database connection here.
    pub(crate) fn check_reservation(
        db: &Connection,
        recommendation: i64,
        vm: &str,
        source: &str,
        target: &str,
    ) -> std::result::Result<(), String> {
        if db.is_autocommit() {
            return Err("DRS recheck requires reservation transaction".into());
        }
        let unknown = |_: rusqlite::Error| "Unable to verify current DRS policy";
        let pending: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM drs_recommendations r
             JOIN vms v ON v.id=r.vm_id AND v.cluster_id=r.cluster_id AND v.host_id=r.source_host_id
             JOIN clusters c ON c.id=v.cluster_id AND c.drs_enabled=1
             JOIN hosts h ON h.id=r.target_host_id AND h.cluster_id=v.cluster_id
             WHERE r.id=?1 AND r.vm_id=?2 AND r.source_host_id=?3 AND r.target_host_id=?4
             AND h.maintenance_mode=0 AND h.status<>'maintenance'
             AND r.status='pending' AND r.source_host_id<>r.target_host_id)",
                params![recommendation, vm, source, target],
                |r| r.get(0),
            )
            .map_err(unknown)?;
        if !pending {
            return Err("Stale DRS recommendation".into());
        }
        if excluded(db, vm).map_err(unknown)? {
            return Err("VM or resource group excluded".into());
        }
        let view = read(db, vm).map_err(unknown)?.ok_or("Missing DRS VM")?;
        if !view.policy.valid(db, vm).map_err(unknown)? || !view.policy.allows(target) {
            return Err("DRS policy excludes this placement".into());
        }
        Ok(())
    }
}
