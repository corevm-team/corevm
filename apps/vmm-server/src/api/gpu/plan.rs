//! Check one proposed CVG1 pool without starting a worker or reserving a device.
use libcorevm::gpu::{
    ffi::broker::{MAX_SESSIONS, REQUIRED_BYTES},
    Inventory,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use vmm_core::gpu::GpuAssignment;

pub(super) fn inspect(host: &Inventory, bdf: &str, assignments: &[GpuAssignment]) -> Value {
    let mut blockers = Vec::new();
    let mut ids = HashSet::new();
    let mut time = 0u64;
    let mut bytes = 0u128;
    let mut block = |reason| {
        if !blockers.contains(&reason) {
            blockers.push(reason);
        }
    };
    if !(1..=MAX_SESSIONS).contains(&assignments.len()) {
        block("InvalidAssignmentCount");
    }
    for a in assignments {
        if a.vm_id.is_empty() || a.vm_id.trim() != a.vm_id || a.vm_id.chars().any(char::is_control)
        {
            block("InvalidVm");
        } else if !ids.insert(&a.vm_id) {
            block("DuplicateVm");
        }
        if !(1..=100).contains(&a.time_percent) {
            block("InvalidTimePercent");
        }
        if a.vram_bytes < REQUIRED_BYTES {
            block("InvalidVram");
        }
        time += u64::from(a.time_percent);
        bytes += u128::from(a.vram_bytes);
    }
    if time > 100 {
        block("TimeOverbooked");
    }
    match host.devices.iter().find(|d| d.bdf == bdf) {
        None => block("DeviceNotFound"),
        Some(device) => match device.vram_bytes {
            None | Some(0) => block("VramUnknown"),
            Some(cap) if bytes > u128::from(cap) => block("VramOverbooked"),
            Some(_) => (),
        },
    }
    // A total wider than the wire type can never fit in the broker's u64 pool.
    if bytes > u128::from(u64::MAX) {
        block("VramOverbooked");
    }
    json!({"planning_only":true,"blockers":blockers,"total_time_percent":time,
           "total_vram_bytes":u64::try_from(bytes).unwrap_or(u64::MAX)})
}

#[cfg(test)]
mod tests {
    use super::*;
    use libcorevm::gpu::Device;
    use vmm_core::gpu::GpuCheck;

    const BDF: &str = "0000:01:00.0";
    const GIB: u64 = 1 << 30;

    fn proposal(id: &str, time_percent: u8, vram_bytes: u64) -> GpuAssignment {
        GpuAssignment {
            vm_id: id.into(),
            time_percent,
            vram_bytes,
        }
    }

    fn check(cap: Option<u64>, assignments: Vec<GpuAssignment>) -> Value {
        let host = Inventory {
            vfio_control: false,
            unsafe_noiommu: None,
            devices: vec![Device {
                bdf: BDF.into(),
                vendor: 0x10de,
                device: 1,
                model: None,
                driver: Some("nvidia".into()),
                boot_vga: Some(true),
                vram_bytes: cap,
                group: None,
                sriov_total_vfs: None,
                sriov_num_vfs: None,
                physical_function: None,
                profiles: Some(vec![]),
            }],
        };
        super::super::inspect(
            &host,
            Some(GpuCheck::CoreVmVgpu {
                bdf: BDF.into(),
                assignments,
            }),
        )
    }

    #[test]
    fn independent_budgets_need_no_mediated_profile() {
        for (share, mem) in [(12, 6), (12, 2), (70, 2), (35, 3)] {
            let result = check(
                Some(8 * GIB),
                vec![
                    proposal("a", share, mem * GIB),
                    proposal("b", 100 - share, (8 - mem) * GIB),
                ],
            );
            assert_eq!(
                result,
                json!({"planning_only":true,"blockers":[],
                "total_time_percent":100,"total_vram_bytes":8 * GIB})
            );
        }
    }

    #[test]
    fn reports_either_or_both_limits_even_on_overflow() {
        let pair = |time, bytes| {
            check(
                Some(8 * GIB),
                vec![proposal("a", 70, 3 * GIB), proposal("b", time, bytes)],
            )
        };
        assert_eq!(pair(31, GIB)["blockers"], json!(["TimeOverbooked"]));
        assert_eq!(pair(30, 5 * GIB + 1)["blockers"], json!(["VramOverbooked"]));
        let result = pair(31, u64::MAX);
        assert_eq!(
            result["blockers"],
            json!(["TimeOverbooked", "VramOverbooked"])
        );
        assert_eq!(result["total_vram_bytes"], u64::MAX);
    }

    #[test]
    fn rejects_invalid_sessions_and_unverified_capacity() {
        let invalid = check(
            None,
            vec![
                proposal(" x", 0, REQUIRED_BYTES - 1),
                proposal("a", 101, GIB),
                proposal("a", 1, GIB),
            ],
        );
        assert_eq!(
            invalid["blockers"],
            json!([
                "InvalidVm",
                "InvalidTimePercent",
                "InvalidVram",
                "DuplicateVm",
                "TimeOverbooked",
                "VramUnknown"
            ])
        );
        let host = Inventory {
            devices: vec![],
            vfio_control: false,
            unsafe_noiommu: None,
        };
        assert_eq!(
            inspect(&host, BDF, &[proposal("a", 10, GIB)])["blockers"],
            json!(["DeviceNotFound"])
        );
        for count in [0, MAX_SESSIONS, MAX_SESSIONS + 1] {
            let result = check(
                Some(GIB),
                (0..count)
                    .map(|n| proposal(&n.to_string(), 1, REQUIRED_BYTES))
                    .collect(),
            );
            let expected = if count == MAX_SESSIONS {
                json!([])
            } else {
                json!(["InvalidAssignmentCount"])
            };
            assert_eq!(result["blockers"], expected);
        }
    }
}
