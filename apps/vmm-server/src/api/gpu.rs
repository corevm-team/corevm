//! Host inventory for standalone admins and authenticated cluster agents.
use crate::{
    agent::auth::AgentAuth,
    auth::middleware::{require_admin, AppError, AuthUser},
};
use axum::{http::StatusCode, Json};
use libcorevm::gpu::{self, Inventory, Mode, Request};
use serde_json::{json, Value};
use vmm_core::gpu::GpuCheck;

#[cfg(all(feature = "linux", target_os = "linux"))]
mod plan;

type Reply = Result<Json<Value>, AppError>;

fn blockers(host: &Inventory, bdf: &str, mode: Mode<'_>) -> Vec<&'static str> {
    host.blockers(Request { bdf, mode })
        .into_iter()
        .map(|b| b.code())
        .collect()
}

fn inspect(host: &Inventory, check: Option<GpuCheck>) -> Value {
    if let Some(check) = check {
        let reasons = match check {
            #[cfg(all(feature = "linux", target_os = "linux"))]
            GpuCheck::CoreVmVgpu { bdf, assignments } => {
                return plan::inspect(host, &bdf, &assignments);
            }
            // discover() already rejects unsupported hosts before inspecting a request.
            #[cfg(not(all(feature = "linux", target_os = "linux")))]
            GpuCheck::CoreVmVgpu { .. } => vec!["UnsupportedHost"],
            GpuCheck::Exclusive { bdf } => blockers(host, &bdf, Mode::Exclusive),
            GpuCheck::Shared {
                bdf,
                profile,
                compute_percent,
                vram_bytes,
            } => blockers(
                host,
                &bdf,
                Mode::Shared {
                    profile: &profile,
                    compute_percent,
                    vram_bytes,
                },
            ),
        };
        return json!({"blockers":reasons});
    }
    let devices:Vec<_>=host.devices.iter().map(|d|{
        let profiles=d.profiles.as_ref().map(|ps|ps.iter().map(|p|json!({
            "id":p.id,"name":p.name,"available_instances":p.available_instances
        })).collect::<Vec<_>>());
        json!({"bdf":d.bdf,"vendor":format!("{:04x}",d.vendor),"device":format!("{:04x}",d.device),
            "model":d.model,"driver":d.driver,"vram_bytes":d.vram_bytes,
            "iommu_group":d.group.as_ref().map(|g|g.id),
            "group_members":d.group.as_ref().map(|g|g.members.as_slice()).unwrap_or_default(),
            "profiles":profiles,"exclusive_blockers":blockers(host,&d.bdf,Mode::Exclusive)})
    }).collect();
    json!({"devices":devices})
}

async fn read(check: Option<GpuCheck>) -> Reply {
    tokio::task::spawn_blocking(move || gpu::discover().map(|host| Json(inspect(&host, check))))
        .await
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "GPU probe failed".into()))?
        .map_err(|e| AppError(StatusCode::SERVICE_UNAVAILABLE, e.code().into()))
}

pub async fn list(user: AuthUser) -> Reply {
    require_admin(&user)?;
    read(None).await
}
pub async fn check(user: AuthUser, Json(q): Json<GpuCheck>) -> Reply {
    require_admin(&user)?;
    read(Some(q)).await
}
pub async fn agent_list(_: AgentAuth) -> Reply {
    read(None).await
}
pub async fn agent_check(_: AgentAuth, Json(q): Json<GpuCheck>) -> Reply {
    read(Some(q)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absent_card_cannot_pass_budget_check() {
        let host = Inventory {
            devices: vec![],
            vfio_control: false,
            unsafe_noiommu: None,
        };
        let q = GpuCheck::Shared {
            bdf: "0000:01:00.0".into(),
            profile: String::new(),
            compute_percent: 20,
            vram_bytes: 4 << 30,
        };
        assert_eq!(
            inspect(&host, Some(q)),
            json!({"blockers":["DeviceNotFound"]})
        );
        assert_eq!(inspect(&host, None), json!({"devices":[]}));
    }
}
