//! HTTP client for communicating with vmm-server Agent API.
//!
//! The cluster uses this to send commands to nodes and poll their status.

mod gpu;
pub mod types;

use crate::node_client::types::*;
use vmm_core::cluster::{ColdAck, ColdCommand, ColdRequest, ColdStatus};
use vmm_core::cluster::{HostStatus, ProvisionVmRequest, ProvisionVmResponse,
    MountDatastoreRequest, AgentResponse, SetupViSwitchRequest, TeardownViSwitchRequest};

/// Client for a single vmm-server node's Agent API.
pub struct NodeClient {
    http: reqwest::Client,
    base_url: String,
    agent_token: String,
}

impl NodeClient {
    pub fn new(base_url: &str, agent_token: &str) -> Result<Self, String> {
        Self::build(base_url, agent_token, reqwest::Client::builder())
    }

    /// Keep the cold_v1 no-redirect policy scoped to migration clients.
    pub fn for_migration(base_url: &str, agent_token: &str) -> Result<Self, String> {
        let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        Self::build(base_url, agent_token, builder)
    }

    fn build(
        base_url: &str,
        agent_token: &str,
        builder: reqwest::ClientBuilder,
    ) -> Result<Self, String> {
        let http = builder
            .danger_accept_invalid_certs(true)
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;

        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            agent_token: agent_token.to_string(),
        })
    }

    /// POST /agent/migration/receive. Only an exact cold_v1 ACK commits a step.
    pub async fn cold_v1<C: serde::Serialize>(
        &self,
        request: &ColdRequest<C>,
        grant: &vmm_core::cluster::ColdSanGrant,
    ) -> Result<(), String> {
        let cmd = &request.cold_v1;
        cmd.verify_storage(Some(grant))?;
        let action = cmd.action;
        let resp = self
            .http
            .post(format!("{}/agent/migration/receive", self.base_url))
            .header("X-Agent-Token", &self.agent_token)
            .timeout(std::time::Duration::from_secs(15))
            .json(request)
            .send()
            .await
            .map_err(|e| format!("{action:?}: {e}"))?;
        Self::check_cold_response(cmd, resp).await
    }

    async fn check_cold_response<C>(
        cmd: &ColdCommand<C>,
        resp: reqwest::Response,
    ) -> Result<(), String> {
        let action = cmd.action;
        if resp.status() != reqwest::StatusCode::OK {
            return Err(format!(
                "{action:?}: {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            ));
        }
        let ack: ColdAck = resp
            .json()
            .await
            .map_err(|e| format!("{action:?}: invalid migration acknowledgement: {e}"))?;
        cmd.verify_ack(&ack).map_err(|e| format!("{action:?}: {e}"))
    }

    /// Legacy lifecycle replies carry no migration ID. They can acknowledge
    /// acceptance only. A separate VM observation is required before handoff.
    pub async fn cold_power(&self, vm: &str, start: bool) -> Result<AgentResponse, String> {
        let action = if start { "start" } else { "stop" };
        if vm.is_empty() || matches!(vm, "." | "..") {
            return Err("Invalid VM identity".into());
        }
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|e| e.to_string())?;
        url.path_segments_mut()
            .map_err(|_| "Invalid agent endpoint")?
            .pop_if_empty()
            .extend(["agent", "vms", vm, action]);
        let resp = self
            .http
            .post(url)
            .header("X-Agent-Token", &self.agent_token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        Self::check_cold_power(resp).await
    }

    async fn check_cold_power(resp: reqwest::Response) -> Result<AgentResponse, String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PowerReply {
            success: bool,
            error: Option<String>,
        }
        if resp.status() != reqwest::StatusCode::OK {
            return Err(format!("Unconfirmed power request: {}", resp.status()));
        }
        let reply: PowerReply = resp.json().await.map_err(|e| e.to_string())?;
        if !reply.success || reply.error.is_some() {
            return Err("Unconfirmed power request".into());
        }
        Ok(AgentResponse::ok())
    }

    /// Read-only cold_v1 probe. Never forward a raw agent response or URL to the API.
    pub async fn cold_status(
        &self,
        node: &str,
        vm: &str,
        task: Option<&str>,
    ) -> Result<ColdStatus, &'static str> {
        if vm.is_empty() || matches!(vm, "." | "..") || node.trim().is_empty() {
            return Err("invalid_identity");
        }
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|_| "invalid_endpoint")?;
        url.path_segments_mut()
            .map_err(|_| "invalid_endpoint")?
            .pop_if_empty()
            .extend(["agent", "vms", vm, "migration", "status"]);
        url.query_pairs_mut()
            .append_pair("receipt", "v1")
            .append_pair("slots", "v1");
        if let Some(id) = task {
            url.query_pairs_mut().append_pair("task", id);
        }
        let resp = self
            .http
            .get(url)
            .header("X-Agent-Token", &self.agent_token)
            .header("Cache-Control", "no-cache")
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| "unreachable")?;
        Self::check_cold_status(node, vm, resp).await
    }

    async fn check_cold_status(
        node: &str,
        vm: &str,
        resp: reqwest::Response,
    ) -> Result<ColdStatus, &'static str> {
        if resp.status() != reqwest::StatusCode::OK {
            return Err("agent_status_unavailable");
        }
        let status: ColdStatus = resp.json().await.map_err(|_| "invalid_response")?;
        if status.node != node || status.vm != vm {
            return Err("identity_mismatch");
        }
        if let Some(receipt) = &status.receipt {
            use vmm_core::cluster::ColdAction::{Fence, Install, Retire};
            if receipt.vm != vm || receipt.node != node {
                return Err("identity_mismatch");
            }
            if !matches!(receipt.cold_v1, Fence | Install | Retire)
                || receipt.task.is_empty()
                || receipt.task.trim() != receipt.task
                || receipt.task.chars().any(char::is_control)
            {
                return Err("invalid_response");
            }
        }
        Ok(status)
    }

    /// GET /agent/status — full host status (heartbeat payload).
    pub async fn get_status(&self) -> Result<HostStatus, String> {
        let resp = self.http.get(format!("{}/agent/status", &self.base_url))
            .header("X-Agent-Token", &self.agent_token)
            .send().await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Status request failed: {}", resp.status()));
        }

        resp.json().await.map_err(|e| format!("Invalid response: {}", e))
    }

    /// POST /agent/vms/provision — provision a VM on this node.
    pub async fn provision_vm(&self, req: &ProvisionVmRequest) -> Result<ProvisionVmResponse, String> {
        let resp = self.http.post(format!("{}/agent/vms/provision", &self.base_url))
            .header("X-Agent-Token", &self.agent_token)
            .json(req)
            .send().await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            return Err(format!("Provision failed: {}", err));
        }

        resp.json().await.map_err(|e| format!("Invalid response: {}", e))
    }

    /// POST /agent/vms/{id}/start
    pub async fn start_vm(&self, vm_id: &str) -> Result<AgentResponse, String> {
        self.post_agent(&format!("/agent/vms/{}/start", vm_id)).await
    }

    /// POST /agent/vms/{id}/stop
    pub async fn stop_vm(&self, vm_id: &str) -> Result<AgentResponse, String> {
        self.post_agent(&format!("/agent/vms/{}/stop", vm_id)).await
    }

    /// POST /agent/vms/{id}/force-stop
    pub async fn force_stop_vm(&self, vm_id: &str) -> Result<AgentResponse, String> {
        self.post_agent(&format!("/agent/vms/{}/force-stop", vm_id)).await
    }

    /// POST /agent/vms/{id}/destroy
    pub async fn destroy_vm(&self, vm_id: &str) -> Result<AgentResponse, String> {
        self.post_agent(&format!("/agent/vms/{}/destroy", vm_id)).await
    }

    /// POST /agent/storage/mount
    pub async fn mount_datastore(&self, req: &MountDatastoreRequest) -> Result<AgentResponse, String> {
        self.post_agent_json("/agent/storage/mount", req).await
    }

    /// POST /agent/storage/unmount
    pub async fn unmount_datastore(&self, req: &vmm_core::cluster::UnmountDatastoreRequest) -> Result<AgentResponse, String> {
        self.post_agent_json("/agent/storage/unmount", req).await
    }

    /// POST /agent/network/bridge/setup — Set up a bridge on this node.
    pub async fn setup_bridge(&self, req: &vmm_core::cluster::SetupBridgeRequest) -> Result<AgentResponse, String> {
        self.post_agent_json("/agent/network/bridge/setup", req).await
    }

    /// POST /agent/network/bridge/teardown — Remove a bridge from this node.
    pub async fn teardown_bridge(&self, req: &vmm_core::cluster::TeardownBridgeRequest) -> Result<AgentResponse, String> {
        self.post_agent_json("/agent/network/bridge/teardown", req).await
    }

    /// POST /agent/network/viswitch/setup — Set up a viSwitch on this node.
    pub async fn setup_viswitch(&self, req: &SetupViSwitchRequest) -> Result<AgentResponse, String> {
        self.post_agent_json("/agent/network/viswitch/setup", req).await
    }

    /// POST /agent/network/viswitch/teardown — Remove a viSwitch from this node.
    pub async fn teardown_viswitch(&self, req: &TeardownViSwitchRequest) -> Result<AgentResponse, String> {
        self.post_agent_json("/agent/network/viswitch/teardown", req).await
    }

    /// POST /agent/network/configure-ip — Set static IP or DHCP on a NIC.
    pub async fn configure_nic_ip(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let resp = self.http.post(format!("{}/agent/network/configure-ip", &self.base_url))
            .header("X-Agent-Token", &self.agent_token)
            .json(req)
            .send().await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            return Err(format!("Configure IP failed: {}", err));
        }

        resp.json().await.map_err(|e| format!("Invalid response: {}", e))
    }

    /// GET /agent/network/interfaces — list network interfaces on this node.
    pub async fn get_network_interfaces(&self) -> Result<serde_json::Value, String> {
        let resp = self.http.get(format!("{}/agent/network/interfaces", &self.base_url))
            .header("X-Agent-Token", &self.agent_token)
            .send().await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Interface request failed: {}", resp.status()));
        }

        resp.json().await.map_err(|e| format!("Invalid response: {}", e))
    }

    /// GET /agent/logs — fetch service log files from this host.
    pub async fn get_logs(&self, service: Option<&str>, lines: Option<usize>) -> Result<serde_json::Value, String> {
        let mut url = format!("{}/agent/logs?", &self.base_url);
        if let Some(s) = service { url.push_str(&format!("service={}&", s)); }
        if let Some(n) = lines { url.push_str(&format!("lines={}", n)); }

        let resp = self.http.get(&url)
            .header("X-Agent-Token", &self.agent_token)
            .send().await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Log request failed: {}", resp.status()));
        }

        resp.json().await.map_err(|e| format!("Invalid response: {}", e))
    }

    /// Generic POST to an agent endpoint (no body).
    async fn post_agent(&self, path: &str) -> Result<AgentResponse, String> {
        let resp = self.http.post(format!("{}{}", &self.base_url, path))
            .header("X-Agent-Token", &self.agent_token)
            .send().await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            return Ok(AgentResponse::err(err));
        }

        resp.json().await.map_err(|e| format!("Invalid response: {}", e))
    }

    /// Generic POST with a JSON body, returning AgentResponse.
    /// Handles non-2xx responses gracefully instead of failing to deserialize.
    async fn post_agent_json<T: serde::Serialize>(&self, path: &str, body: &T) -> Result<AgentResponse, String> {
        let resp = self.http.post(format!("{}{}", &self.base_url, path))
            .header("X-Agent-Token", &self.agent_token)
            .json(body)
            .send().await
            .map_err(|e| format!("Connection failed: {}", e))?;

        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            return Ok(AgentResponse::err(err));
        }

        resp.json().await.map_err(|e| format!("Invalid response: {}", e))
    }
}

#[cfg(test)]
mod cold_v1_tests {
    use super::*;
    use vmm_core::cluster::ColdAction;

    #[tokio::test]
    async fn cold_status_requires_the_requested_node_and_vm() {
        let reply = || -> reqwest::Response {
            axum::http::Response::builder().status(200)
                .body(r#"{"node":"a","vm":"v","defined":false,"runtime":"absent","fence":{"state":"unknown"}}"#)
                .unwrap().into()
        };
        assert!(NodeClient::check_cold_status("a", "v", reply())
            .await
            .is_ok());
        for (node, vm) in [("b", "v"), ("a", "other")] {
            assert_eq!(
                NodeClient::check_cold_status(node, vm, reply()).await,
                Err("identity_mismatch")
            );
        }
        for (node, vm, task, action, error) in [
            ("b", "v", "t", "install", "identity_mismatch"),
            ("a", "w", "t", "install", "identity_mismatch"),
            ("a", "v", " ", "retire", "invalid_response"),
            ("a", "v", "t", "check_target", "invalid_response"),
        ] {
            let body = serde_json::json!({
                "node":"a","vm":"v","defined":false,"runtime":"absent","fence":{"state":"clear"},
                "receipt":{"node":node,"vm":vm,"task":task,"cold_v1":action}
            });
            let response = axum::http::Response::builder()
                .status(200)
                .body(body.to_string())
                .unwrap()
                .into();
            assert_eq!(
                NodeClient::check_cold_status("a", "v", response).await,
                Err(error)
            );
        }
        let incomplete = axum::http::Response::builder()
            .status(200)
            .body(r#"{"node":"a","vm":"v","defined":true,"runtime":"stopped"}"#)
            .unwrap()
            .into();
        assert_eq!(
            NodeClient::check_cold_status("a", "v", incomplete).await,
            Err("invalid_response")
        );
    }

    #[tokio::test]
    async fn cold_power_refuses_ambiguous_acceptance() {
        for (code, body, accepted) in [
            (200, r#"{"success":true}"#, true),
            (202, r#"{"success":true}"#, false),
            (200, r#"{"success":true,"error":"not started"}"#, false),
            (200, r#"{"success":true,"vm":"other"}"#, false),
            (200, r#"{"success":false,"success":true}"#, false),
        ] {
            let response = axum::http::Response::builder()
                .status(code)
                .body(body)
                .unwrap()
                .into();
            assert_eq!(
                NodeClient::check_cold_power(response).await.is_ok(),
                accepted
            );
        }
    }

    #[tokio::test]
    async fn cold_v1_requires_http_success_and_exact_ack() {
        let cmd = ColdCommand {
            action: ColdAction::Install,
            task: "t".into(),
            node: "n".into(),
            vm: "v".into(),
            config: (),
            firmware: None,
            roots: vec![],
        };
        let response = |status: u16, body: &'static str| {
            axum::http::Response::builder()
                .status(status)
                .body(body)
                .unwrap()
                .into()
        };
        let valid = r#"{"cold_v1":"install","task":"t","node":"n","vm":"v"}"#;
        assert!(NodeClient::check_cold_response(&cmd, response(200, valid))
            .await
            .is_ok());
        assert!(NodeClient::check_cold_response(&cmd, response(202, valid))
            .await
            .is_err());
        assert!(NodeClient::check_cold_response(&cmd, response(409, valid))
            .await
            .is_err());
        for body in [
            "",
            r#"{"success":true}"#,
            r#"{"cold_v1":"install","task":"t","node":"n"}"#,
            r#"{"cold_v1":"install","task":"t","node":"n","vm":"v","error":"failed"}"#,
            r#"{"cold_v1":"install","task":"t","node":"n","vm":"v","vm":"v"}"#,
            r#"{"cold_v1":"retire","task":"t","node":"n","vm":"v"}"#,
            r#"{"cold_v1":"install","task":"t","node":"wrong","vm":"v"}"#,
        ] {
            assert!(
                NodeClient::check_cold_response(&cmd, response(200, body))
                    .await
                    .is_err(),
                "{body}"
            );
        }
    }
}
