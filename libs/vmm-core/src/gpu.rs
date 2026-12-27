//! GPU diagnostics and host-local virtual GPU allocation contracts.
use serde::{Deserialize, Serialize};

/// One proposed session in a single card's read-only budget plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuAssignment {
    pub vm_id: String,
    pub time_percent: u8,
    pub vram_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum GpuCheck {
    #[serde(rename = "corevm_vgpu")]
    CoreVmVgpu {
        bdf: String,
        assignments: Vec<GpuAssignment>,
    },
    Exclusive {
        bdf: String,
    },
    Shared {
        bdf: String,
        profile: String,
        compute_percent: u8,
        vram_bytes: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cluster_forwarding_preserves_both_budgets_and_rejects_profile_fields() {
        let mut plan = serde_json::json!({"mode":"corevm_vgpu","bdf":"0000:01:00.0",
            "assignments":[{"vm_id":"a","time_percent":35,"vram_bytes":2147483648u64}]});
        let check: GpuCheck = serde_json::from_value(plan.clone()).unwrap();
        assert_eq!(serde_json::to_value(check).unwrap(), plan);
        plan["assignments"][0]["compute_percent"] = 20.into();
        assert!(serde_json::from_value::<GpuCheck>(plan).is_err());
    }

    #[test]
    fn exclusive_cannot_discard_a_requested_limit() {
        assert!(serde_json::from_str::<GpuCheck>(
            r#"{"mode":"exclusive","bdf":"0000:01:00.0","compute_percent":20}"#
        )
        .is_err());
    }
}

/// Host-local assignments. Dynamic membership deliberately has no per-VM quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum Policy {
    Off {},
    Fixed { assignments: Vec<GpuAssignment> },
    Vdrs { vm_ids: Vec<String> },
}

impl Policy {
    pub fn ids(&self) -> Vec<&str> {
        match self {
            Self::Off {} => Vec::new(),
            Self::Fixed { assignments } => assignments.iter().map(|a| a.vm_id.as_str()).collect(),
            Self::Vdrs { vm_ids } => vm_ids.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationRequest {
    pub revision: u64,
    pub policy: Policy,
}

#[derive(Serialize, Deserialize)]
pub struct VmChoice {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub struct Allocation {
    pub bdf: String,
    pub revision: u64,
    pub policy: Policy,
    pub vms: Vec<VmChoice>,
    pub runtime: Runtime,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Runtime {
    Inactive { sessions: [Session; 0] },
    Pending { sessions: [Session; 0] },
    Active { sessions: Vec<Session> },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub vm_id: String,
    pub time_percent: u8,
    pub vram_bytes: u64,
    pub used_bytes: u64,
}

pub fn valid_bdf(bdf: &str) -> bool {
    let b = bdf.as_bytes();
    b.len() == 12
        && b[8] <= b'1'
        && b[11] <= b'7'
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b':',
            10 => *c == b'.',
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        })
}
