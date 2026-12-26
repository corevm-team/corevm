//! Read-only host GPU diagnostics. A check never allocates a device.
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum GpuCheck {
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
    fn exclusive_cannot_discard_a_requested_limit() {
        assert!(serde_json::from_str::<GpuCheck>(
            r#"{"mode":"exclusive","bdf":"0000:01:00.0","compute_percent":20}"#
        )
        .is_err());
    }
}
