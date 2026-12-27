use crate::auth::middleware::AppError;
use axum::http::StatusCode;
use libcorevm::gpu::{self, Inventory};

// Nvidia's proprietary driver need not expose mem_info_vram_total in sysfs.
// Never identify a device by product name or the order of the driver list.
fn nvidia_bytes(csv: &str, address: &str) -> Option<u64> {
    let mut matched = None;
    for line in csv.lines() {
        let (bus, mib) = line.split_once(',')?;
        let bus = bus.trim().to_ascii_lowercase();
        let bus = if bus.len() == 16 {
            bus.strip_prefix("0000")?
        } else {
            &bus
        };
        if !vmm_core::gpu::valid_bdf(bus) {
            return None;
        }
        if bus == address {
            if matched.is_some() {
                return None;
            }
            matched = mib.trim().parse::<u64>().ok()?.checked_mul(1 << 20);
            matched.filter(|n| *n > 0)?;
        }
    }
    matched
}

pub(super) async fn discover() -> Result<Inventory, AppError> {
    let mut host = tokio::task::spawn_blocking(gpu::discover)
        .await
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "GPU probe failed".into()))?
        .map_err(|e| AppError(StatusCode::SERVICE_UNAVAILABLE, e.code().into()))?;
    let missing = |d: &gpu::Device| {
        d.vendor == 0x10de && d.vram_bytes.is_none() && d.driver.as_deref() == Some("nvidia")
    };
    if host.devices.iter().any(missing) {
        let mut cmd = tokio::process::Command::new("/usr/bin/nvidia-smi");
        cmd.args([
            "--query-gpu=pci.bus_id,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .kill_on_drop(true);
        if let Ok(Ok(out)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), cmd.output()).await
        {
            if out.status.success() {
                if let Ok(csv) = std::str::from_utf8(&out.stdout) {
                    for d in host.devices.iter_mut().filter(|d| missing(d)) {
                        d.vram_bytes = nvidia_bytes(csv, &d.bdf);
                    }
                }
            }
        }
    }
    Ok(host)
}

#[test]
fn nvidia_total_requires_one_exact_address() {
    let id = "0000:0a:00.0";
    let row = "00000000:0A:00.0, 32607";
    assert_eq!(
        nvidia_bytes(&format!("00000000:01:00.0, 8\n{row}"), id),
        Some(32607u64 << 20)
    );
    for raw in [
        format!("{row}\n{row}"),
        format!("0001{id}, 4"),
        format!("{id}, 0"),
        format!("{id}, N/A"),
        format!("{id}, {}", u64::MAX),
    ] {
        assert_eq!(nvidia_bytes(&raw, id), None);
    }
}
