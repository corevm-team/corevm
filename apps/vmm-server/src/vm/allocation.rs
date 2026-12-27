//! One atomic policy per PCI function. Never turn saved intent into a live allocation.
use crate::auth::middleware::AppError;
use axum::http::StatusCode;
use rusqlite::{params, Connection, TransactionBehavior};
use std::collections::{BTreeMap, HashSet};
use vmm_core::gpu::{Allocation, AllocationRequest, Policy, Runtime, VmChoice};

pub(crate) mod snapshot;

#[cfg(all(feature = "linux", target_os = "linux"))]
mod broker;
#[cfg(all(feature = "linux", target_os = "linux"))]
pub(crate) use broker::{reserve, Attachment};

pub(crate) fn unavailable() -> AppError {
    AppError(
        StatusCode::SERVICE_UNAVAILABLE,
        "GPU allocation unavailable".into(),
    )
}
fn conflict(reason: &str) -> AppError {
    AppError(StatusCode::CONFLICT, reason.into())
}
fn invalid(reason: &str) -> AppError {
    AppError(StatusCode::UNPROCESSABLE_ENTITY, reason.into())
}

pub(crate) fn assigned(db: &Connection, id: &str) -> Result<bool, AppError> {
    Ok(policies(db)?.values().any(|(_, p)| p.ids().contains(&id)))
}

fn policies(db: &Connection) -> Result<BTreeMap<String, (u64, Policy)>, AppError> {
    let mut stmt = db
        .prepare("SELECT bdf,revision,policy FROM gpu_allocations")
        .map_err(|_| unavailable())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))
        .map_err(|_| unavailable())?;
    let mut result = BTreeMap::new();
    for row in rows {
        let (bdf, rev, json) = row.map_err(|_| unavailable())?;
        result.insert(
            bdf,
            (rev, serde_json::from_str(&json).map_err(|_| unavailable())?),
        );
    }
    Ok(result)
}

#[cfg(all(feature = "linux", target_os = "linux"))]
fn validate(policy: &Policy, capacity: Option<u64>) -> Result<(), AppError> {
    use libcorevm::gpu::ffi::broker::{MAX_SESSIONS, REQUIRED_BYTES};
    if matches!(policy, Policy::Off {}) {
        return Ok(());
    }
    let ids = policy.ids();
    if !(1..=MAX_SESSIONS).contains(&ids.len()) {
        return Err(invalid("InvalidAssignmentCount"));
    }
    if ids
        .iter()
        .any(|id| id.trim() != *id || id.is_empty() || id.chars().any(char::is_control))
    {
        return Err(invalid("InvalidVm"));
    }
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err(invalid("DuplicateVm"));
    }
    let cap = capacity
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("VramUnknown"))?;
    if let Policy::Fixed { assignments } = policy {
        let mut percent = 0u32;
        let mut bytes = 0u128;
        for a in assignments {
            if !(1..=100).contains(&a.time_percent) {
                return Err(invalid("InvalidTimePercent"));
            }
            if a.vram_bytes < REQUIRED_BYTES {
                return Err(invalid("InvalidVram"));
            }
            percent += u32::from(a.time_percent);
            bytes += u128::from(a.vram_bytes);
        }
        if percent > 100 {
            return Err(invalid("TimeOverbooked"));
        }
        if bytes > u128::from(cap) {
            return Err(invalid("VramOverbooked"));
        }
    } else if cap < REQUIRED_BYTES {
        return Err(invalid("VramOverbooked"));
    }
    Ok(())
}
#[cfg(not(all(feature = "linux", target_os = "linux")))]
fn validate(policy: &Policy, _: Option<u64>) -> Result<(), AppError> {
    if matches!(policy, Policy::Off {}) {
        Ok(())
    } else {
        Err(unavailable())
    }
}

pub(crate) fn access(
    db: &mut Connection,
    bdf: &str,
    request: Option<AllocationRequest>,
    capacity: Option<u64>,
) -> Result<Allocation, AppError> {
    let behavior = if request.is_some() {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = db
        .transaction_with_behavior(behavior)
        .map_err(|_| unavailable())?;
    let mut hosts = policies(&tx)?;
    let (mut revision, mut policy) = hosts.remove(bdf).unwrap_or((0, Policy::Off {}));
    let vms = {
        let mut stmt = tx
            .prepare("SELECT id,name FROM vms ORDER BY name,id")
            .map_err(|_| unavailable())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(VmChoice {
                    id: r.get(0)?,
                    name: r.get(1)?,
                })
            })
            .map_err(|_| unavailable())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| unavailable())?
    };
    if let Some(req) = request {
        #[cfg(all(feature = "linux", target_os = "linux"))]
        if broker::busy(bdf) {
            return Err(conflict("PoolInUse"));
        }
        if req.revision != revision {
            return Err(conflict("StaleRevision"));
        }
        validate(&req.policy, capacity)?;
        let ids = req.policy.ids();
        if ids.iter().any(|id| !vms.iter().any(|v| v.id == *id)) {
            return Err(invalid("InvalidVm"));
        }
        if hosts
            .values()
            .any(|(_, other)| other.ids().iter().any(|id| ids.contains(id)))
        {
            return Err(conflict("VmAlreadyAssigned"));
        }
        // Serialize policy writes with the migration fence transaction.
        for id in ids {
            crate::agent::handlers::check_unfenced(&tx, id)?;
        }
        policy = req.policy;
        revision = revision.checked_add(1).ok_or_else(unavailable)?;
        let encoded = serde_json::to_string(&policy).map_err(|_| unavailable())?;
        let count = tx
            .execute(
                "INSERT INTO gpu_allocations(bdf,revision,policy) VALUES(?1,?2,?3)
            ON CONFLICT(bdf) DO UPDATE SET revision=excluded.revision, policy=excluded.policy
            WHERE gpu_allocations.revision=?4",
                params![bdf, revision, encoded, req.revision],
            )
            .map_err(|_| unavailable())?;
        if count != 1
            || !matches!(policies(&tx)?.get(bdf),Some((r,p)) if *r==revision && p==&policy)
        {
            return Err(unavailable());
        }
    }
    tx.commit().map_err(|_| unavailable())?;
    let runtime = if matches!(policy, Policy::Off {}) {
        Runtime::Inactive { sessions: [] }
    } else {
        Runtime::Pending { sessions: [] }
    };
    #[cfg(all(feature = "linux", target_os = "linux"))]
    let runtime = broker::live(bdf, revision).unwrap_or(runtime);
    Ok(Allocation {
        bdf: bdf.into(),
        revision,
        policy,
        vms,
        runtime,
    })
}

#[cfg(all(test, feature = "linux", target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    const A: &str = "0000:01:00.0";
    const B: &str = "0000:02:00.0";
    fn change(revision: u64, policy: Value) -> Option<AllocationRequest> {
        Some(AllocationRequest {
            revision,
            policy: serde_json::from_value(policy).unwrap(),
        })
    }
    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE vms(id TEXT PRIMARY KEY, name TEXT NOT NULL);
            INSERT INTO vms VALUES('a','Debian'),('b','Windows');
            CREATE TABLE gpu_allocations(bdf TEXT PRIMARY KEY,revision INTEGER NOT NULL,policy TEXT NOT NULL);").unwrap();
        db
    }
    fn dynamic() -> Value {
        json!({"mode":"vdrs","vm_ids":["a","b"]})
    }
    fn fixed(time: u8, mib: u64) -> Value {
        json!({"mode":"fixed","assignments":[
            {"vm_id":"a","time_percent":15,"vram_bytes": 4 << 20},
            {"vm_id":"b","time_percent":time,"vram_bytes":mib << 20}
        ]})
    }
    #[test]
    fn vdrs_replaces_every_fixed_quota_and_rejects_stale_saves() {
        let mut db = db();
        let initial = access(&mut db, A, None, None).ok().unwrap();
        assert_eq!(initial.revision, 0);
        assert!(matches!(initial.runtime, Runtime::Inactive { .. }));
        assert_eq!(initial.vms[0].name, "Debian");
        for (i, p) in [fixed(85, 12), fixed(45, 12), fixed(45, 6), dynamic()]
            .into_iter()
            .enumerate()
        {
            let saved = access(&mut db, A, change(i as u64, p.clone()), Some(16 << 20))
                .ok()
                .unwrap();
            assert!(matches!(saved.runtime, Runtime::Pending { .. }));
            assert_eq!(saved.revision, i as u64 + 1);
            assert_eq!(serde_json::to_value(saved.policy).unwrap(), p);
        }
        let off = json!({"mode":"off"});
        assert_eq!(
            access(&mut db, A, change(3, off.clone()), None)
                .err()
                .unwrap()
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            access(&mut db, B, change(0, dynamic()), Some(16 << 20))
                .err()
                .unwrap()
                .1,
            "VmAlreadyAssigned"
        );
        assert_eq!(
            serde_json::to_value(access(&mut db, A, None, None).ok().unwrap().policy).unwrap(),
            dynamic()
        );
        assert_eq!(
            access(&mut db, A, change(4, off), None)
                .ok()
                .unwrap()
                .revision,
            5
        );
        assert!(access(&mut db, B, change(0, dynamic()), Some(16 << 20)).is_ok());
    }
    #[test]
    fn invalid_allocations_do_not_create_a_policy() {
        let mut db = db();
        for (p, reason) in [
            (fixed(86, 12), "TimeOverbooked"),
            (fixed(85, 13), "VramOverbooked"),
            (json!({"mode":"vdrs","vm_ids":["a","a"]}), "DuplicateVm"),
            (json!({"mode":"vdrs","vm_ids":["gone"]}), "InvalidVm"),
            (json!({"mode":"vdrs","vm_ids":[]}), "InvalidAssignmentCount"),
        ] {
            assert_eq!(
                access(&mut db, A, change(0, p), Some(16 << 20))
                    .err()
                    .unwrap()
                    .1,
                reason
            );
        }
        for p in [
            json!({"mode":"vdrs","vm_ids":["a"],"assignments":[]}),
            json!({"mode":"off","vm_ids":["a"]}),
        ] {
            assert!(serde_json::from_value::<Policy>(p).is_err());
        }
        assert!(policies(&db).ok().unwrap().is_empty());
    }
    #[test]
    fn ignored_write_and_failed_commit_are_not_confirmations() {
        let mut db = db();
        db.execute_batch(
            "CREATE TRIGGER skip BEFORE INSERT ON gpu_allocations BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert!(access(&mut db, A, change(0, dynamic()), Some(16 << 20)).is_err());
        db.execute_batch("DROP TRIGGER skip; PRAGMA foreign_keys=ON;
            CREATE TABLE reject(id TEXT REFERENCES vms(id) DEFERRABLE INITIALLY DEFERRED);
            CREATE TRIGGER fault AFTER INSERT ON gpu_allocations BEGIN INSERT INTO reject VALUES('missing'); END;").unwrap();
        assert!(access(&mut db, A, change(0, dynamic()), Some(16 << 20)).is_err());
        assert!(policies(&db).ok().unwrap().is_empty());
    }
}

// Resolve the saved assignment at every standalone start, including guest reboots.
// The stored display configuration is preserved when a policy is disabled.
pub(crate) fn start_local(
    state: &crate::state::AppState,
    id: &str,
    config: &vmm_core::config::VmConfig,
) -> Result<super::manager::RunningVm, String> {
    #[cfg(all(feature = "linux", target_os = "linux"))]
    {
        let gpu = {
            let db = state.db.lock().map_err(|_| "VM database unavailable")?;
            reserve(&db, id)?
        };
        start_assigned(config, &state.config.vms.bios_search_paths, gpu)
    }
    #[cfg(not(all(feature = "linux", target_os = "linux")))]
    super::manager::start_vm(config, &state.config.vms.bios_search_paths)
}
#[cfg(all(feature = "linux", target_os = "linux"))]
pub(crate) fn start_assigned(
    config: &vmm_core::config::VmConfig,
    bios: &[std::path::PathBuf],
    gpu: Option<Attachment>,
) -> Result<super::manager::RunningVm, String> {
    if gpu.is_none() {
        return super::manager::start_vm(config, bios);
    }
    let mut launch = config.clone();
    launch.gpu_model = vmm_core::config::GpuModel::VirtioGpu;
    super::manager::start_vm_with_gpu(&launch, bios, gpu)
}
