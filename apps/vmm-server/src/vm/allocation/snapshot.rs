//! Saved host policy only. No runtime, adapter discovery or admission.
use super::{unavailable, validate};
use crate::auth::middleware::AppError;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::HashSet;
use vmm_core::gpu::{valid_bdf, Policy};

#[derive(Serialize)]
pub(crate) struct Revision {
    bdf: String,
    revision: u64,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub(crate) enum Membership {
    Assigned {
        bdf: String,
        revision: u64,
        mode: &'static str,
    },
    Unassigned,
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
    pub defined: bool,
    policy_revisions: Vec<Revision>,
    #[serde(flatten)]
    membership: Membership,
}

/// Read the definition and *all* card revisions from one SQLite snapshot.
/// An empty vector is meaningful only on a successful, complete read.
pub(crate) fn read(db: &mut Connection, vm: &str) -> Result<Snapshot, AppError> {
    let tx = db.transaction().map_err(|_| unavailable())?;
    // A view could hide rows. Only the two authoritative main tables count.
    let tables: u64 = tx.query_row(
        "SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN ('vms','gpu_allocations')",
        [], |row| row.get(0),
    ).map_err(|_| unavailable())?;
    if tables != 2 {
        return Err(unavailable());
    }
    let mut exists = tx
        .prepare("SELECT count(*) FROM main.vms WHERE id=?1")
        .map_err(|_| unavailable())?;
    let mut defined = |id: &str| match exists.query_row([id], |r| r.get::<_, u64>(0)) {
        Ok(0) => Ok(false),
        Ok(1) => Ok(true),
        _ => Err(unavailable()),
    };
    let mut snapshot = Snapshot {
        defined: defined(vm)?,
        policy_revisions: Vec::new(),
        membership: Membership::Unassigned,
    };
    let mut members = HashSet::new();
    let mut stmt = tx
        .prepare("SELECT bdf,revision,policy FROM main.gpu_allocations ORDER BY bdf COLLATE BINARY")
        .map_err(|_| unavailable())?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| unavailable())?;
    for row in rows {
        let (bdf, revision, raw) = row.map_err(|_| unavailable())?;
        if !valid_bdf(&bdf)
            || revision == 0
            || snapshot
                .policy_revisions
                .last()
                .is_some_and(|r| r.bdf == bdf)
        {
            return Err(unavailable());
        }
        let policy: Policy = serde_json::from_str(&raw).map_err(|_| unavailable())?;
        // Only check representability and policy invariants. The actual
        // physical capacity is deliberately outside this read contract.
        validate(&policy, Some(u64::MAX)).map_err(|_| unavailable())?;
        for id in policy.ids() {
            if !members.insert(id.to_owned()) || !defined(id)? {
                return Err(unavailable());
            }
            if id == vm {
                let mode = match policy {
                    Policy::Fixed { .. } => "fixed",
                    Policy::Vdrs { .. } => "vdrs",
                    Policy::Off {} => return Err(unavailable()),
                };
                snapshot.membership = Membership::Assigned {
                    bdf: bdf.clone(),
                    revision,
                    mode,
                };
            }
        }
        snapshot.policy_revisions.push(Revision { bdf, revision });
    }
    drop(stmt);
    drop(exists);
    tx.commit().map_err(|_| unavailable())?;
    Ok(snapshot)
}
