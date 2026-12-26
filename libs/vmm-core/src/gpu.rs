//! Read-only host GPU diagnostics. A check never allocates a device.
use serde::{Deserialize, Serialize};

/// One proposed session in a single card's read-only budget plan.
#[derive(Serialize, Deserialize)]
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
