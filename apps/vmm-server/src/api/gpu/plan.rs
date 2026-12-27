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
    // Only a unique address can supply a capacity for this plan.
    let mut matches = host.devices.iter().filter(|d| d.bdf == bdf);
    match matches.next() {
        None => block("DeviceNotFound"),
        Some(_) if matches.next().is_some() => block("AmbiguousDevice"),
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

    fn device(cap: Option<u64>) -> Device {
        Device {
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
        }
    }

    fn check(cap: Option<u64>, assignments: Vec<GpuAssignment>) -> Value {
        let host = Inventory {
            vfio_control: false,
            unsafe_noiommu: None,
            devices: vec![device(cap)],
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
    fn duplicate_address_never_selects_capacity_by_inventory_order() {
        for (first, second) in [(8, 4), (4, 8), (8, 8)] {
            let host = Inventory {
                vfio_control: false,
                unsafe_noiommu: None,
                devices: vec![device(Some(first * GIB)), device(Some(second * GIB))],
            };
            for (time, mem) in [(15, 3), (65, 3), (65, 5)] {
                let plan = [proposal("a", time, mem * GIB), proposal("b", 25, 2 * GIB)];
                assert_eq!(
                    inspect(&host, BDF, &plan),
                    json!({"planning_only":true, "blockers":["AmbiguousDevice"],
                           "total_time_percent":time + 25, "total_vram_bytes":(mem + 2) * GIB})
                );
            }
            let over = [proposal("a", 76, GIB), proposal("b", 25, GIB)];
            assert_eq!(
                inspect(&host, BDF, &over)["blockers"],
                json!(["TimeOverbooked", "AmbiguousDevice"])
            );
        }
    }

    #[test]
    fn only_duplicates_of_the_requested_address_block_the_plan() {
        let other = || Device {
            bdf: "0000:02:00.0".into(),
            ..device(None)
        };
        let host = Inventory {
            vfio_control: false,
            unsafe_noiommu: None,
            devices: vec![other(), device(Some(4 * GIB)), other()],
        };
        let reasons = |bytes| inspect(&host, BDF, &[proposal("a", 100, bytes)])["blockers"].clone();
        assert_eq!(reasons(4 * GIB), json!([]));
        assert_eq!(reasons(4 * GIB + 1), json!(["VramOverbooked"]));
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

#[cfg(test)]
#[tokio::test]
#[ignore = "reads the Linux PCI inventory on a lab host"]
async fn standalone_and_agent_routes_return_the_same_plan() {
    use crate::{auth::jwt, state::AppState};
    use std::sync::{Arc, Mutex};
    use vmm_core::cluster::ManagedNodeConfig;

    let state = Arc::new(AppState {
        vms: Default::default(),
        db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
        config: Default::default(),
        jwt_secret: "test-only".into(),
        started_at: std::time::Instant::now(),
        managed_config: Mutex::new(None),
    });
    let token = jwt::create_access_token(1, "test", "admin", &state.jwt_secret, 1).unwrap();
    let app = crate::api::router().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    // An impossible PCI address keeps the expected result independent of installed cards.
    let plan = json!({"mode":"corevm_vgpu","bdf":"test-only","assignments":[
        {"vm_id":"a","time_percent":90,"vram_bytes":1073741824},
        {"vm_id":"b","time_percent":11,"vram_bytes":2147483648u64}
    ]});
    let direct = client
        .post(format!("{base}/api/system/gpus/check"))
        .bearer_auth(token)
        .json(&plan)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        direct,
        json!({"planning_only":true,"total_time_percent":101,
        "total_vram_bytes":3221225472u64,"blockers":["TimeOverbooked","DeviceNotFound"]})
    );
    *state.managed_config.lock().unwrap() = Some(ManagedNodeConfig {
        managed: true,
        cluster_id: "test".into(),
        cluster_url: String::new(),
        agent_token: "test-agent".into(),
        node_id: "b".into(),
    });
    let agent = client
        .post(format!("{base}/agent/gpus/check"))
        .header("X-Agent-Token", "test-agent")
        .json(&plan)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(agent, direct);
    server.abort();
}
