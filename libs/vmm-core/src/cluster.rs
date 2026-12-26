//! Cluster communication types shared between vmm-server (Agent) and vmm-cluster (Authority).
//!
//! These types define the protocol for cluster ↔ node communication.
//! vmm-cluster is the central authority (like vCenter), vmm-server nodes are agents (like ESXi).

use serde::{Serialize, Deserialize};

// ── Backend Mode ────────────────────────────────────────────────────────

/// Backend mode reported in /api/system/info.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendMode {
    /// Standalone vmm-server (no cluster).
    Standalone,
    /// vmm-server managed by a cluster (agent mode).
    Managed,
    /// vmm-cluster central authority.
    Cluster,
}

// ── Agent Registration (Cluster → Node) ─────────────────────────────────

/// Request sent from vmm-cluster to vmm-server to register it as a managed agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentRegisterRequest {
    pub cluster_id: String,
    pub cluster_url: String,
    pub agent_token: String,
    pub node_id: String,
}

/// Response from vmm-server after successful registration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentRegisterResponse {
    pub node_id: String,
    pub hostname: String,
    pub version: String,
}

// ── Host Hardware Info (Node → Cluster) ─────────────────────────────────

/// Static hardware information reported by the agent on registration and heartbeat.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostHardwareInfo {
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub cpu_threads: u32,
    pub total_ram_mb: u64,
    pub hw_virtualization: bool,
}

// ── Heartbeat / Status (Node → Cluster) ─────────────────────────────────

/// Full host status returned by GET /agent/status.
/// This is the heartbeat payload — the cluster polls this every 10 seconds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostStatus {
    pub node_id: String,
    pub hostname: String,
    pub version: String,
    pub uptime_secs: u64,
    /// Hardware info (static, but included for convenience).
    pub hardware: HostHardwareInfo,
    /// Current free RAM in MB.
    pub free_ram_mb: u64,
    /// CPU usage as percentage (0.0–100.0).
    pub cpu_usage_pct: f32,
    /// Status of all VMs on this host.
    pub vms: Vec<AgentVmStatus>,
    /// Status of all mounted datastores on this host.
    pub datastores: Vec<AgentDatastoreStatus>,
    /// CoreSAN status (if vmm-san daemon is running on this host).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub san: Option<CoreSanNodeStatus>,
}

/// Runtime status of a single VM on the agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentVmStatus {
    pub id: String,
    /// "running", "stopped", "paused", "stopping", "error"
    pub state: String,
    pub cpu_usage_pct: f32,
    pub ram_used_mb: u32,
    pub uptime_secs: u64,
}

/// Status of a single datastore mount on the agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentDatastoreStatus {
    pub datastore_id: String,
    pub mount_path: String,
    pub mounted: bool,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

// ── VM Provisioning Commands (Cluster → Node) ───────────────────────────

/// Command to provision (create) a VM on a host.
/// The cluster is the authority — it tells the node exactly what to create.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProvisionVmRequest {
    pub vm_id: String,
    pub config: serde_json::Value,
}

/// Response from the agent after provisioning a VM.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProvisionVmResponse {
    pub vm_id: String,
    pub success: bool,
    pub error: Option<String>,
}

// ── Storage Commands (Cluster → Node) ───────────────────────────────────

/// Command to mount a datastore on a host.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MountDatastoreRequest {
    pub datastore_id: String,
    pub store_type: String,
    pub mount_source: String,
    pub mount_opts: String,
    pub mount_path: String,
}

/// Command to unmount a datastore on a host.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnmountDatastoreRequest {
    pub datastore_id: String,
    pub mount_path: String,
}

/// Command to create a disk image on a host.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateDiskRequest {
    pub disk_id: String,
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    pub format: String,
}

/// Command to resize a disk image on a host.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResizeDiskRequest {
    pub path: String,
    pub new_size_bytes: u64,
}

// ── Network / Bridge Commands (Cluster → Node) ─────────────────────────

/// Command to set up a bridge + optional VXLAN overlay on a node.
/// Sent when a virtual network is created or a new node joins the cluster.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetupBridgeRequest {
    /// Unique network ID from the cluster (used for naming: e.g. "sdn42").
    pub network_id: i64,
    /// Linux bridge name to create (e.g. "sdn42").
    pub bridge_name: String,
    /// Subnet in CIDR notation (e.g. "10.0.50.0/24") — for informational use.
    pub subnet: String,
    /// Optional VLAN ID (1–4094). If set, the bridge is VLAN-tagged.
    pub vlan_id: Option<i32>,
    /// Optional VXLAN configuration for cross-host overlay networking.
    pub vxlan: Option<VxlanConfig>,
}

/// VXLAN overlay configuration for cross-host VM communication.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VxlanConfig {
    /// VXLAN Network Identifier (VNI) — must be unique per virtual network.
    pub vni: u32,
    /// Multicast group for BUM traffic (e.g. "239.1.1.1"), or empty for unicast.
    pub group: String,
    /// UDP port for VXLAN (default: 4789).
    pub port: u16,
    /// Local IP to use as VTEP source (the host's main IP).
    pub local_ip: String,
}

/// Command to tear down a bridge on a node.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeardownBridgeRequest {
    pub network_id: i64,
    pub bridge_name: String,
}

// ── viSwitch Commands (Cluster → Node) ─────────────────────────────────

/// Describes a single uplink attached to a viSwitch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViSwitchUplink {
    /// Uplink index (0–127), used for ordering and bonding.
    pub uplink_index: u32,
    /// "physical" (host NIC) or "virtual" (VXLAN to a VirtualNetwork).
    pub uplink_type: String,
    /// Physical NIC name (e.g. "eth0"). Empty for virtual uplinks.
    pub physical_nic: String,
    /// VirtualNetwork ID for virtual uplinks. None for physical.
    pub network_id: Option<i64>,
    /// VXLAN config for virtual uplinks. None for physical.
    pub vxlan: Option<VxlanConfig>,
    /// For failover policy: true = active, false = standby.
    pub active: bool,
    /// Comma-separated traffic types: "vm", "san", "vm,san".
    pub traffic_types: String,
}

/// Command to set up a viSwitch (bridge + bonding + uplinks) on a node.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetupViSwitchRequest {
    pub viswitch_id: i64,
    /// Linux bridge name (e.g. "vs42").
    pub bridge_name: String,
    pub mtu: u32,
    /// Uplink teaming policy: "roundrobin", "failover", "rulebased".
    pub uplink_policy: String,
    /// JSON rules for rule-based policy (empty/[] for other modes).
    pub uplink_rules: String,
    /// All configured uplinks for this viSwitch.
    pub uplinks: Vec<ViSwitchUplink>,
}

/// Command to tear down a viSwitch on a node.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeardownViSwitchRequest {
    pub viswitch_id: i64,
    pub bridge_name: String,
}

// ── Generic Agent Response ──────────────────────────────────────────────

/// Simple success/error response from agent operations.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl AgentResponse {
    pub fn ok() -> Self {
        Self { success: true, error: None }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self { success: false, error: Some(msg.into()) }
    }
}

// ── Managed Mode Info ───────────────────────────────────────────────────

/// Persistent cluster configuration stored on the managed node.
/// Saved to `cluster.json` in the node's config directory.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedNodeConfig {
    pub managed: bool,
    pub cluster_id: String,
    pub cluster_url: String,
    pub agent_token: String,
    pub node_id: String,
}

// ── Shared-storage cold migration (cold_v1) ────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", try_from = "String")]
pub enum ColdAction {
    CheckSource,
    CheckTarget,
    Fence,
    Install,
    Retire,
}

// Serde's default enum decoder also accepts {"fence":null}. cold_v1
// requires a plain string, both for commands and for acknowledgements.
impl TryFrom<String> for ColdAction {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "check_source" => Ok(Self::CheckSource),
            "check_target" => Ok(Self::CheckTarget),
            "fence" => Ok(Self::Fence),
            "install" => Ok(Self::Install),
            "retire" => Ok(Self::Retire),
            _ => Err("Unknown cold_v1 action"),
        }
    }
}

/// cold_v1 transports disk mounts only. A host-local OVMF image, even
/// one named after the same configuration UUID, may be an older copy.
pub fn check_cold_firmware(bios: &crate::config::BiosType, uuid: &str) -> Result<(), &'static str> {
    if *bios != crate::config::BiosType::Uefi {
        return Ok(());
    }
    if uuid.trim().is_empty()
        || uuid.trim() != uuid
        || uuid.contains(['/', '\\'])
        || uuid.chars().any(char::is_control)
        || matches!(uuid, "." | "..")
    {
        return Err("UEFI NVRAM: missing or invalid configuration UUID for the OVMF variable store");
    }
    Err("UEFI NVRAM: latest persistent OVMF variables are not verified on the target. A host-local copy may be stale")
}

/// One entry per occupied disk slot, then the optional ISO. Order on the
/// wire is [mount point, mount source, datastore type].
pub type ColdMount = (String, String, String);

/// The controller forwards the original config including extension fields.
/// The receiving agent decodes it as VmConfig before performing any action.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColdRequest<C = crate::config::VmConfig> {
    pub cold_v1: ColdCommand<C>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColdCommand<C = crate::config::VmConfig> {
    pub action: ColdAction,
    pub task: String,
    pub node: String,
    pub vm: String,
    pub config: C,
    pub roots: Vec<ColdMount>,
}

/// The original receiver returns the action directly under cold_v1.
/// Keep exact matching, including rejection of additional response fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdAck {
    pub cold_v1: ColdAction,
    pub task: String,
    pub node: String,
    pub vm: String,
}

impl<C> ColdCommand<C> {
    pub fn validate_identity(&self) -> Result<(), &'static str> {
        for id in [&self.task, &self.node, &self.vm] {
            if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) {
                return Err("Invalid migration task, node or VM identity");
            }
        }
        Ok(())
    }

    pub fn acknowledgement(&self) -> ColdAck {
        ColdAck {
            cold_v1: self.action,
            task: self.task.clone(),
            node: self.node.clone(),
            vm: self.vm.clone(),
        }
    }

    pub fn verify_ack(&self, ack: &ColdAck) -> Result<(), &'static str> {
        self.validate_identity()?;
        if *ack != self.acknowledgement() {
            return Err("Migration acknowledgement does not match action, task, node and VM");
        }
        Ok(())
    }
}

/// Read-only cold_v1 observation. The local start interlock is not a storage lease.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ColdFence {
    Unknown,
    Clear,
    Held { task: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ColdStatus {
    pub node: String,
    pub vm: String,
    pub defined: bool,
    /// Absent means no in-memory instance. It does not confirm a stopped VM.
    pub runtime: ColdRuntime,
    pub fence: ColdFence,
    /// Optional local history requested with receipt=v1. Never a controller ACK.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ColdAck>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ColdRuntime {
    Absent,
    Stopped,
    Running,
    Paused,
    Stopping,
    Unknown,
}

// ── Direct Host-to-Host Migration ───────────────────────────────────────

/// Command from cluster to source host: send VM disks to target host.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MigrationSendRequest {
    pub vm_id: String,
    /// One-time token for this migration (expires after use).
    pub migration_token: String,
    /// Target host address to send disks to.
    pub target_address: String,
    /// Disk paths to transfer.
    pub disk_paths: Vec<String>,
    /// VM config JSON to send along with disks.
    pub config_json: String,
}

/// Command from cluster to target host: expect incoming migration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MigrationReceiveRequest {
    pub vm_id: String,
    /// One-time token — must match the source's token.
    pub migration_token: String,
    /// Source host address to expect connection from.
    pub source_address: String,
}

/// Progress report from agent during migration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MigrationProgress {
    pub vm_id: String,
    pub migration_token: String,
    pub bytes_sent: u64,
    pub bytes_total: u64,
    pub status: String,  // "transferring", "completed", "failed"
    pub error: Option<String>,
}

// ── CoreSAN (Software-Defined Storage) ──────────────────────────────────

/// CoreSAN volume status reported by the vmm-san daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoreSanVolumeStatus {
    pub volume_id: String,
    pub volume_name: String,
    #[serde(default)]
    pub ftt: u32,
    #[serde(default)]
    pub local_raid: String,
    #[serde(default)]
    pub chunk_size_bytes: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub status: String,             // online, degraded, offline
    #[serde(default)]
    pub backend_count: u32,
    #[serde(default)]
    pub total_chunks: u64,
    #[serde(default)]
    pub synced_chunks: u64,
    #[serde(default)]
    pub stale_chunks: u64,
    #[serde(default)]
    pub protected_files: u64,
    #[serde(default)]
    pub degraded_files: u64,
}

/// CoreSAN node status, included in HostStatus heartbeat.
///
/// Deserialized from the vmm-san `/api/status` response — extra fields
/// (hostname, uptime_secs, quorum_status, is_leader, …) are silently ignored.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoreSanNodeStatus {
    pub running: bool,
    pub address: String,
    pub node_id: String,
    #[serde(default)]
    pub volumes: Vec<CoreSanVolumeStatus>,
    #[serde(default)]
    pub peer_count: u32,
    #[serde(default)]
    pub available_disks: u32,
    #[serde(default)]
    pub claimed_disks: u32,
    #[serde(default)]
    pub benchmark_summary: Option<CoreSanBenchmarkSummary>,
}

/// Aggregated benchmark metrics from the CoreSAN benchmark engine.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoreSanBenchmarkSummary {
    pub avg_bandwidth_mbps: f64,
    pub avg_latency_us: f64,
    pub worst_peer: Option<String>,
    pub measured_at: String,
}

// ── UDP Network Discovery ───────────────────────────────────────────────

/// Magic header for discovery packets: "CVMD" (CoreVM Discovery).
pub const DISCOVERY_MAGIC: &[u8; 4] = b"CVMD";

/// Default UDP port for discovery broadcasts.
pub const DISCOVERY_PORT: u16 = 7445;

/// Discovery beacon sent periodically by vmm-server and vmm-san via UDP broadcast.
/// Allows vmm-cluster to auto-discover unmanaged nodes on the network.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscoveryBeacon {
    /// Service type: "vmm-server" or "vmm-san"
    pub service: String,
    /// Hostname of the sending node
    pub hostname: String,
    /// HTTP API address (e.g. "http://192.168.1.10:8443")
    pub address: String,
    /// Version string
    pub version: String,
    /// true if this node is already managed by a cluster
    pub managed: bool,
    /// Cluster ID if managed (empty if free)
    pub cluster_id: String,
    /// For vmm-san: the CoreSAN node UUID
    pub san_node_id: String,
    /// For vmm-san: number of volumes
    pub san_volumes: u32,
    /// Timestamp (UTC ISO 8601)
    pub timestamp: String,
}

#[cfg(test)]
mod cold_v1_tests {
    use super::*;
    use serde_json::{from_value, json, to_value, Value};

    fn request() -> ColdRequest {
        ColdRequest {
            cold_v1: ColdCommand {
                action: ColdAction::Fence,
                task: "t".into(),
                node: "n".into(),
                vm: "v".into(),
                config: crate::config::VmConfig::default(),
                roots: vec![("/shared".into(), "server:/export".into(), "nfs".into())],
            },
        }
    }

    #[test]
    fn cold_v1_preserves_request_and_ack_wire_shapes() {
        let mut req = request();
        for (action, name) in [
            (ColdAction::CheckSource, "check_source"),
            (ColdAction::CheckTarget, "check_target"),
            (ColdAction::Fence, "fence"),
            (ColdAction::Install, "install"),
            (ColdAction::Retire, "retire"),
        ] {
            req.cold_v1.action = action;
            let wire = json!({"cold_v1": {
                "action":name,"task":"t","node":"n","vm":"v",
                "config":req.cold_v1.config,"roots":[["/shared","server:/export","nfs"]]
            }});
            assert_eq!(to_value(&req).unwrap(), wire);
            let decoded: ColdRequest = from_value(wire).unwrap();
            let ack = decoded.cold_v1.acknowledgement();
            let reply = json!({"cold_v1":name,"task":"t","node":"n","vm":"v"});
            assert_eq!(to_value(&ack).unwrap(), reply);
            req.cold_v1.verify_ack(&from_value(reply).unwrap()).unwrap();
        }
    }

    #[test]
    fn cold_v1_forwards_config_extensions_to_typed_receiver() {
        let mut wire = to_value(request()).unwrap();
        wire["cold_v1"]["config"]["extension"] = json!({"value": 7});
        let outgoing: ColdRequest<Value> = from_value(wire.clone()).unwrap();
        assert_eq!(to_value(&outgoing).unwrap(), wire);
        let incoming: ColdRequest = from_value(to_value(outgoing).unwrap()).unwrap();
        assert_eq!(
            incoming.cold_v1.config.uuid,
            wire["cold_v1"]["config"]["uuid"]
        );
    }

    #[test]
    fn cold_v1_rejects_bad_actions_in_both_directions() {
        let req = request();
        for action in [
            json!("start"),
            json!("Fence"),
            json!(null),
            json!(1),
            json!({"fence":null}),
        ] {
            let mut wire = to_value(&req).unwrap();
            wire["cold_v1"]["action"] = action.clone();
            assert!(from_value::<ColdRequest>(wire).is_err(), "{action}");
            let mut ack = to_value(req.cold_v1.acknowledgement()).unwrap();
            ack["cold_v1"] = action.clone();
            assert!(from_value::<ColdAck>(ack).is_err(), "{action}");
        }
    }

    #[test]
    fn cold_v1_rejects_mismatches_and_invalid_identities_even_if_echoed() {
        let req = request();
        for field in ["task", "node", "vm", "cold_v1"] {
            let mut ack = to_value(req.cold_v1.acknowledgement()).unwrap();
            ack[field] = json!("retire");
            assert!(req.cold_v1.verify_ack(&from_value(ack).unwrap()).is_err());
        }
        for field in ["task", "node", "vm"] {
            for id in ["", "  ", "x\ny", "v "] {
                let mut wire = to_value(&req).unwrap();
                wire["cold_v1"][field] = Value::String(id.into());
                let cmd = from_value::<ColdRequest>(wire).unwrap().cold_v1;
                assert!(cmd.validate_identity().is_err());
                assert!(cmd.verify_ack(&cmd.acknowledgement()).is_err());
            }
        }
    }
}
