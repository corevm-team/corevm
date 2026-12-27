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
    /// Old agents report a constant zero. Only a measured interval is valid.
    #[serde(default)]
    pub cpu_usage_valid: bool,
    /// Status of all VMs on this host.
    pub vms: Vec<AgentVmStatus>,
    /// Status of all mounted datastores on this host.
    pub datastores: Vec<AgentDatastoreStatus>,
    /// CoreSAN status (if vmm-san daemon is running on this host).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub san: Option<CoreSanNodeStatus>,
}

impl HostStatus {
    pub fn measured_cpu_pct(&self) -> Option<f32> {
        (self.cpu_usage_valid && (0.0..=100.0).contains(&self.cpu_usage_pct))
            .then_some(self.cpu_usage_pct)
    }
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
        return Err(
            "UEFI NVRAM: missing or invalid configuration UUID for the OVMF variable store",
        );
    }
    Err("UEFI NVRAM: latest persistent OVMF variables are not verified on the target. A host-local copy may be stale")
}

/// The disk index is the configuration slot, before omitting empty slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColdImageSlot {
    Disk(usize),
    Iso,
}

/// Captured from the actual backend, never deserialized from a migration
/// command or VM configuration. The socket belongs to the opened volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ColdSanIdentity {
    pub slot: ColdImageSlot,
    pub volume_id: String,
    pub rel_path: String,
    pub file_id: i64,
    pub size_bytes: u64,
    pub uds_socket: Option<String>,
}

/// CoreSAN GET /api/replication/v1/open-disks/{volume_id}/{file_id}.
/// Only an authenticated response from the pinned source may supply this.
/// Local instances, sessions and process IDs are never compared across hosts.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ColdSanOpen {
    format: u32,
    transport: String,
    node_id: String,
    volume_id: String,
    file_id: String,
    rel_path: String,
    local_instance_id: String,
    session_id: String,
    client_pid: u32,
    version: i64,
    writer_epoch: i64,
    flush_id: String,
}

impl ColdSanOpen {
    /// Match the same UDS session even when UUID formatting differs.
    pub fn session_uuid(&self) -> Result<uuid::Uuid, &'static str> {
        ColdSanGrant::proof_uuid(&self.session_id)
    }

    /// Compare FLUSH identities without changing the exact wire representation.
    pub fn flush_uuid(&self) -> Result<uuid::Uuid, &'static str> {
        uuid::Uuid::parse_str(&self.flush_id)
            .ok()
            .filter(|id| !id.is_nil())
            .ok_or("Invalid CoreSAN FLUSH identity")
    }

    /// Pin only alongside the server's actual in-process slot -> OPEN binding.
    /// No new UDS OPEN is allowed to obtain this evidence.
    pub fn check_source(
        &self,
        binding: &ColdSanIdentity,
        node: &str,
        pid: u32,
    ) -> Result<(), &'static str> {
        if self.format != 1
            || self.transport != "coresan-uds"
            || node.trim().is_empty()
            || self.node_id != node
            || pid == 0
            || self.client_pid != pid
            || self.volume_id != binding.volume_id
            || self.rel_path != binding.rel_path
            || binding.file_id < 0
            || self.file_id != binding.file_id.to_string()
            || self.version < 0
            || self.writer_epoch < 0
            || self.flush_uuid().is_err()
            || [&self.local_instance_id, &self.session_id]
                .iter()
                .any(|id| !uuid::Uuid::parse_str(id).is_ok_and(|v| !v.is_nil()))
        {
            return Err("Invalid CoreSAN source OPEN or FLUSH binding");
        }
        binding.check_backend()
    }

    /// A zero generation cannot produce a valid confirmation manifest.
    pub fn check_confirmable(
        &self,
        slot: &ColdSanIdentity,
        source: &str,
        pid: u32,
    ) -> Result<(), &'static str> {
        self.check_source(slot, source, pid)?;
        if self.version <= 0 || self.writer_epoch <= 0 {
            return Err("Missing CoreSAN OPEN version or writer epoch");
        }
        Ok(())
    }

    /// The final cache drain creates a fresh FLUSH on the same connection.
    /// A reconnect, writer transfer or file replacement is a different task.
    pub fn after_drain(&self, latest: &Self) -> Result<(), &'static str> {
        let mut expected = self.clone();
        expected.flush_id = latest.flush_id.clone();
        expected.version = latest.version;
        if expected != *latest
            || latest.version < self.version
            || latest.flush_uuid()? == self.flush_uuid()?
        {
            return Err("Missing fresh CoreSAN FLUSH on the original UDS session");
        }
        Ok(())
    }

    pub fn recheck(&self, latest: &Self) -> Result<(), &'static str> {
        if self != latest {
            return Err("CoreSAN source OPEN or FLUSH changed");
        }
        Ok(())
    }
}

impl ColdSanIdentity {
    /// Check local slot metadata without querying the UDS session.
    pub fn check_backend(&self) -> Result<(), &'static str> {
        let valid = |part: &str| {
            !matches!(part, "" | "." | "..")
                && !part.contains('/')
                && !part.chars().any(char::is_control)
        };
        if !valid(&self.volume_id)
            || self.rel_path.len() > 4096
            || !self.rel_path.split('/').all(valid)
            || self.file_id < 0
            || self.size_bytes == 0
            || matches!(self.slot, ColdImageSlot::Disk(slot) if slot >= 5)
        {
            return Err("Invalid CoreSAN slot or image identity");
        }
        let socket = format!("/run/vmm-san/{}.sock", self.volume_id);
        if self.uds_socket.as_deref() != Some(socket.as_str()) {
            return Err("Invalid CoreSAN UDS backend");
        }
        Ok(())
    }
}

impl ColdImageSlot {
    /// Follow cold_images: ascending occupied disks (gaps allowed), then optional ISO.
    pub fn check_order(slots: impl IntoIterator<Item = Self>) -> Result<(), String> {
        let mut slots = slots.into_iter();
        let Some(mut previous @ Self::Disk(_)) = slots.next() else {
            return Err("CoreSAN inventory must start with a VM disk".into());
        };
        for next in slots {
            match (previous, next) {
                (Self::Disk(a), Self::Disk(b)) if a < b => {}
                (Self::Disk(_), Self::Iso) => {}
                _ => return Err(format!("CoreSAN {next:?}: invalid slot after {previous:?}")),
            }
            previous = next;
        }
        Ok(())
    }

    pub fn uses_coresan(image: &str) -> bool {
        image.starts_with("/vmm/san/")
    }

    /// Check the two independently obtained bindings against the pinned
    /// identity. Equality alone says nothing about FLUSH, generation or leases.
    pub fn compare_coresan(
        self,
        image: &str,
        pinned: &ColdSanIdentity,
        source: &ColdSanIdentity,
        target: &ColdSanIdentity,
    ) -> Result<(), &'static str> {
        let (volume, rel) = image
            .strip_prefix("/vmm/san/")
            .and_then(|path| path.split_once('/'))
            .ok_or("Invalid CoreSAN path")?;
        // A volume display name can change. Both resolvers must still bind
        // the intended slot to the same immutable volume and relative path.
        pinned.check_backend()?;
        if matches!(volume, "" | "." | "..")
            || volume.chars().any(char::is_control)
            || pinned.slot != self
            || pinned.rel_path != rel
        {
            return Err("Invalid CoreSAN slot or image identity");
        }
        if source != pinned {
            return Err("CoreSAN source binding changed");
        }
        if target != pinned {
            return Err("CoreSAN target binding differs");
        }
        Ok(())
    }

    pub fn split(self, image: &str) -> Result<(&str, &str), String> {
        let invalid = || format!("CoreSAN {self:?}: expected /vmm/san/<volume>/<file>");
        let (name, rel) = image
            .strip_prefix("/vmm/san/")
            .and_then(|s| s.split_once('/'))
            .ok_or_else(invalid)?;
        if matches!(self,Self::Disk(i) if i>=5)
            || rel.len() > 4096
            || std::iter::once(name).chain(rel.split('/')).any(|part| {
                matches!(part, "" | "." | "..")
                    || part.trim() != part
                    || part.chars().any(char::is_control)
            })
        {
            return Err(invalid());
        }
        Ok((name, rel))
    }
}

/// Keep the tuple wire shape. It describes inventory, never an authorization.
pub type ColdMount = (String, String, String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdSanImage {
    pub slot: ColdImageSlot,
    pub path: String,
    pub volume_id: String,
}

pub fn cold_images(config: &serde_json::Value) -> Result<Vec<(ColdImageSlot, &str)>, String> {
    if let Some(bios) = config.get("bios_type") {
        let bios = serde_json::from_value(bios.clone()).map_err(|_| "Invalid VM firmware type")?;
        check_cold_firmware(&bios, config["uuid"].as_str().unwrap_or_default())?;
    }
    if config["net_enabled"] == true && config["net_mode"] == "bridge" {
        return Err("Bridge NIC: host TAP attachment cannot be verified on the target".into());
    }
    let mut list = Vec::new();
    for (i, disk) in config["disk_images"]
        .as_array()
        .ok_or("Missing disk list")?
        .iter()
        .enumerate()
    {
        let path = disk
            .as_str()
            .ok_or_else(|| format!("Invalid disk slot {i}"))?;
        if !path.is_empty() {
            list.push((ColdImageSlot::Disk(i), path));
        }
    }
    if list.is_empty() {
        return Err("No CoreSAN VM disks".into());
    }
    if let Some(iso) = config.get("iso_image") {
        let path = iso.as_str().ok_or("Invalid ISO path")?;
        if !path.is_empty() {
            list.push((ColdImageSlot::Iso, path));
        }
    }
    let mut attached = std::collections::BTreeMap::new();
    for &(slot, path) in &list {
        slot.split(path)?;
        if let Some(first) = attached.insert(path, slot) {
            return Err(format!(
                "CoreSAN {slot:?}: image already attached as writable {first:?}"
            ));
        }
    }
    Ok(list)
}

pub fn cold_inventory(
    config: &serde_json::Value,
    roots: &[ColdMount],
) -> Result<Vec<ColdSanImage>, String> {
    let images = cold_images(config)?;
    if images.len() != roots.len() {
        return Err("Incomplete CoreSAN slot inventory".into());
    }
    let mut attached = std::collections::BTreeMap::new();
    images
        .into_iter()
        .zip(roots)
        .map(|((slot, path), (root, source, kind))| {
            let (name, rel) = slot.split(path)?;
            let id = source.strip_prefix("coresan://").unwrap_or_default();
            if kind != "coresan"
                || root != &format!("/vmm/san/{name}")
                || !uuid::Uuid::parse_str(id).is_ok_and(|v| !v.is_nil() && v.to_string() == id)
            {
                return Err(format!(
                    "CoreSAN {slot:?}: invalid volume UUID, backend or inventory path"
                ));
            }
            if let Some(first) = attached.insert((id, rel), slot) {
                return Err(format!(
                    "CoreSAN {slot:?}: volume file already attached as writable {first:?}"
                ));
            }
            Ok(ColdSanImage {
                slot,
                path: path.to_owned(),
                volume_id: id.to_owned(),
            })
        })
        .collect()
}

/// Exact CoreSAN /confirm and /verify wire format. Never accepted from a
/// cold_v1 requester. A trusted provider obtains both responses independently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdSanReceipt {
    manifest: ColdSanManifest,
    receipt_id: String,
    target_epoch: i64,
    target_tick: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ColdSanManifest {
    format: u32,
    request: ColdSanRequest,
    version: i64,
    writer_epoch: i64,
    flush_id: String,
    size_bytes: u64,
    chunk_size: u64,
    chunk_count: u32,
    manifest_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ColdSanRequest {
    checkpoint_id: String,
    source_node: String,
    target_node: String,
    volume_id: String,
    rel_path: String,
    file_id: i64,
}

impl ColdSanReceipt {
    /// Bind an already confirmed receipt to the independent target inventory.
    /// The returned UUIDs are for batch uniqueness only. Preserve the wire values.
    pub fn check_target(
        &self,
        slot: &ColdSanIdentity,
        source: &str,
        target: &str,
        checkpoint: &str,
    ) -> Result<(uuid::Uuid, uuid::Uuid), &'static str> {
        let manifest = &self.manifest;
        let request = &manifest.request;
        slot.check_backend()?;
        ColdSanGrant::proof_uuid(checkpoint)?;
        if [source, target]
            .iter()
            .any(|id| id.is_empty() || id.trim() != *id || id.chars().any(char::is_control))
            || source == target
            || self.target_epoch < 0
            || self.target_tick < 0
            || manifest.version <= 0
            || manifest.writer_epoch <= 0
            || manifest.chunk_size == 0
            || manifest.size_bytes.div_ceil(manifest.chunk_size) != u64::from(manifest.chunk_count)
            || manifest.manifest_sha256.len() != 64
            || !manifest
                .manifest_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || request.source_node != source
            || request.target_node != target
            || request.checkpoint_id != checkpoint
            || request.volume_id != slot.volume_id
            || request.rel_path != slot.rel_path
            || request.file_id != slot.file_id
            || manifest.size_bytes != slot.size_bytes
            || manifest.format != 1
        {
            return Err("CoreSAN receipt does not match target slot or checkpoint");
        }
        Ok((
            ColdSanGrant::proof_uuid(&self.receipt_id)?,
            ColdSanGrant::proof_uuid(&manifest.flush_id)?,
        ))
    }

    /// Exact generation equality only. The caller must also check the slot and nodes.
    pub fn matches_open_generation(&self, open: &ColdSanOpen) -> bool {
        self.manifest.version == open.version
            && self.manifest.writer_epoch == open.writer_epoch
            && self.manifest.flush_id == open.flush_id
    }

    fn matches(&self, proof: &ColdSanProof, grant: &ColdSanGrant) -> bool {
        self == &proof.verified
            && self.matches_open_generation(&proof.source_open)
            && self
                .check_target(
                    &proof.pinned,
                    &grant.san_nodes.0,
                    &grant.san_nodes.1,
                    &grant.checkpoint_id,
                )
                .is_ok()
    }
}

/// Only a trusted local provider may supply these bindings after checking
/// the pinned generation, writer exclusion and target receipt. No Deserialize.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ColdSanProof {
    /// Source-side binding captured while the UDS handle was still open.
    pub source_open: ColdSanOpen,
    pub source_pid: u32,
    pub confirmed: ColdSanReceipt,
    pub verified: ColdSanReceipt,
    pub pinned: ColdSanIdentity,
    pub source: ColdSanIdentity,
    pub target: ColdSanIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ColdSanGrant {
    /// A single checkpoint spans all slots of this task and VM incarnation.
    pub checkpoint_id: String,
    pub task: String,
    pub vm: String,
    pub source: String,
    pub target: String,
    pub san_nodes: (String, String),
    pub slots: Vec<ColdSanProof>,
}

/// Batch captured by a trusted provider, in the original VM inventory order.
/// Named fields keep the source and destination observations distinct at the call site.
pub struct ColdSanObservations<'a> {
    pub pinned: &'a [ColdSanIdentity],
    pub source_pid: u32,
    pub source: &'a [ColdSanIdentity],
    pub opens: &'a [ColdSanOpen],
    pub confirmed: &'a [ColdSanReceipt],
    pub target: &'a [ColdSanIdentity],
    pub verified: &'a [ColdSanReceipt],
}

impl ColdSanGrant {
    /// Trusted provider only. Pass the original reserved commands and pins, the
    /// source process's OPEN and CONFIRM results, and the target's independently
    /// resolved identities and VERIFY results in VM order. Never derive target
    /// evidence from the source. Receipts do not authenticate task or VM IDs.
    /// This checks consistency, not provenance, drain freshness or writer authority.
    pub fn from_observations<S: Serialize, T: Serialize>(
        source_cmd: &ColdCommand<S>,
        target_cmd: &ColdCommand<T>,
        san_nodes: (&str, &str),
        checkpoint: &str,
        observations: ColdSanObservations<'_>,
    ) -> Result<Self, String> {
        let ColdSanObservations {
            pinned,
            source_pid,
            source,
            opens,
            confirmed,
            target,
            verified,
        } = observations;
        if source_cmd.action != ColdAction::CheckSource
            || target_cmd.action != ColdAction::CheckTarget
            || source_cmd.task != target_cmd.task
            || source_cmd.vm != target_cmd.vm
            || source_cmd.node == target_cmd.node
        {
            return Err("Mismatched CoreSAN preflight commands".into());
        }
        let images = source_cmd.storage_inventory()?;
        if images != target_cmd.storage_inventory()? {
            return Err("CoreSAN preflight inventories differ".into());
        }
        let count = images.len();
        if count == 0
            || [
                pinned.len(),
                source.len(),
                opens.len(),
                confirmed.len(),
                target.len(),
                verified.len(),
            ]
            .into_iter()
            .any(|len| len != count)
        {
            return Err("Incomplete or unexpected CoreSAN slot evidence".into());
        }
        let grant = Self {
            task: source_cmd.task.clone(),
            vm: source_cmd.vm.clone(),
            source: source_cmd.node.clone(),
            target: target_cmd.node.clone(),
            san_nodes: (san_nodes.0.into(), san_nodes.1.into()),
            checkpoint_id: checkpoint.into(),
            slots: (0..count)
                .map(|i| ColdSanProof {
                    pinned: pinned[i].clone(),
                    source: source[i].clone(),
                    source_pid,
                    source_open: opens[i].clone(),
                    confirmed: confirmed[i].clone(),
                    target: target[i].clone(),
                    verified: verified[i].clone(),
                })
                .collect(),
        };
        grant.verify(
            &source_cmd.task,
            &source_cmd.vm,
            &source_cmd.node,
            &target_cmd.node,
            &images,
        )?;
        Ok(grant)
    }

    fn proof_uuid(value: &str) -> Result<uuid::Uuid, &'static str> {
        uuid::Uuid::parse_str(value)
            .ok()
            .filter(|id| !id.is_nil())
            .ok_or("Invalid CoreSAN proof UUID")
    }

    /// Both grants must also pass verify() against the same command inventory.
    pub fn verify_drain(&self, final_grant: &Self) -> Result<(), &'static str> {
        if self.task != final_grant.task
            || self.vm != final_grant.vm
            || self.source != final_grant.source
            || self.target != final_grant.target
            || self.san_nodes != final_grant.san_nodes
            || Self::proof_uuid(&self.checkpoint_id)?
                == Self::proof_uuid(&final_grant.checkpoint_id)?
            || self.slots.is_empty()
            || self.slots.len() != final_grant.slots.len()
        {
            return Err("Invalid final CoreSAN checkpoint");
        }
        // Freshness spans the whole VM, including evidence moved to another slot.
        let mut receipts = std::collections::BTreeSet::new();
        let mut flushes = std::collections::BTreeSet::new();
        for slot in &self.slots {
            receipts.insert(Self::proof_uuid(&slot.confirmed.receipt_id)?);
            flushes.insert(slot.source_open.flush_uuid()?);
        }
        for (old, new) in self.slots.iter().zip(&final_grant.slots) {
            if old.pinned != new.pinned
                || receipts.contains(&Self::proof_uuid(&new.confirmed.receipt_id)?)
            {
                return Err("Reused CoreSAN receipt or changed attachment");
            }
            old.source_open.after_drain(&new.source_open)?;
            if flushes.contains(&new.source_open.flush_uuid()?) {
                return Err("Reused CoreSAN FLUSH from another slot");
            }
        }
        Ok(())
    }

    pub fn verify(
        &self,
        task: &str,
        vm: &str,
        source: &str,
        target: &str,
        images: &[ColdSanImage],
    ) -> Result<(), String> {
        if [
            task,
            vm,
            source,
            target,
            &self.san_nodes.0,
            &self.san_nodes.1,
        ]
        .iter()
        .any(|id| id.trim().is_empty() || id.trim() != *id || id.chars().any(char::is_control))
            || source == target
            || self.san_nodes.0 == self.san_nodes.1
            || self.task != task
            || self.vm != vm
            || self.source != source
            || self.target != target
            || self.slots.len() != images.len()
            || images.is_empty()
        {
            return Err("Missing or mismatched CoreSAN handoff binding".into());
        }
        ColdImageSlot::check_order(images.iter().map(|image| image.slot))?;
        let mut files = std::collections::BTreeSet::new();
        let mut paths = std::collections::BTreeMap::new();
        let mut sessions = std::collections::BTreeSet::new();
        let mut flushes = std::collections::BTreeSet::new();
        let mut receipts = std::collections::BTreeSet::new();
        for (binding, image) in self.slots.iter().zip(images) {
            binding.source_open.check_source(
                &binding.source,
                &self.san_nodes.0,
                binding.source_pid,
            )?;
            if binding.source_pid != self.slots[0].source_pid {
                return Err(format!(
                    "CoreSAN {:?}: OPEN belongs to another VM process",
                    image.slot
                ));
            }
            if !sessions.insert(binding.source_open.session_uuid()?) {
                return Err(format!("CoreSAN {:?}: reused OPEN session", image.slot));
            }
            if !flushes.insert(binding.source_open.flush_uuid()?) {
                return Err(format!("CoreSAN {:?}: reused FLUSH", image.slot));
            }
            if !binding.confirmed.matches(binding, self) {
                return Err(format!("CoreSAN {:?}: target receipt does not match checkpoint, source FLUSH or independent verification", image.slot));
            }
            let receipt = uuid::Uuid::parse_str(&binding.confirmed.receipt_id)
                .map_err(|_| format!("CoreSAN {:?}: invalid target receipt", image.slot))?;
            if receipt.is_nil() || !receipts.insert(receipt) {
                return Err(format!(
                    "CoreSAN {:?}: missing or reused target receipt",
                    image.slot
                ));
            }
            if !files.insert((&image.volume_id, binding.pinned.file_id)) {
                return Err(format!("CoreSAN {:?}: duplicate disk identity", image.slot));
            }
            if binding.pinned.volume_id != image.volume_id {
                return Err(format!("CoreSAN {:?}: volume ID changed", image.slot));
            }
            image
                .slot
                .compare_coresan(
                    &image.path,
                    &binding.pinned,
                    &binding.source,
                    &binding.target,
                )
                .map_err(|e| format!("{e} for {:?}", image.slot))?;
            // Direct callers can bypass cold_inventory. Recreating a file may
            // change its ID while both OPENs still refer to the same path.
            let volume = uuid::Uuid::parse_str(&image.volume_id)
                .map(|id| id.to_string())
                .unwrap_or_else(|_| image.volume_id.clone());
            if let Some(first) = paths.insert((volume, &binding.pinned.rel_path), image.slot) {
                return Err(format!(
                    "CoreSAN {:?}: volume file already attached as {first:?}",
                    image.slot
                ));
            }
        }
        Ok(())
    }
}

/// Correlation only. The destination resolves its own authenticated receipts.
/// Neither this intent nor its ACK can be deserialized as a ColdSanGrant.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ColdStopIntent {
    pub cluster: String,
    pub migration_id: i64,
    pub stop_seq: usize,
    pub task: String,
    pub vm: String,
    pub source: String,
    pub target: String,
    pub san_nodes: (String, String),
    pub prior_checkpoint: String,
    pub checkpoint: String,
}

/// Correlates the existing start POST to the already bound final checkpoint.
/// The destination must check its own writer authority before starting.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ColdStartRequest {
    pub cold_start_v1: ColdStopIntent,
}

/// Optional cold_start_v1 member of a successful start response. A generic
/// lifecycle acceptance has no boot identity and cannot substitute for it.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ColdStartAck {
    pub intent: ColdStopIntent,
    pub node: String,
    pub vm_start_id: String,
}

impl ColdStartAck {
    pub fn verify(&self, expected: &ColdStopIntent) -> Result<(), &'static str> {
        if &self.intent != expected || self.node != expected.target {
            return Err(
                "Target start acknowledgement does not match the migration task and checkpoint",
            );
        }
        if !uuid::Uuid::parse_str(&self.vm_start_id)
            .is_ok_and(|id| !id.is_nil() && id.to_string() == self.vm_start_id)
        {
            return Err("Invalid target VM start ID");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case", try_from = "String")]
pub enum ColdStopAction {
    PrepareTarget,
    SealSource,
    BindTarget,
}

impl TryFrom<String> for ColdStopAction {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "prepare_target" => Ok(Self::PrepareTarget),
            "seal_source" => Ok(Self::SealSource),
            "bind_target" => Ok(Self::BindTarget),
            _ => Err("Unknown CoreSAN stop action"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ColdStopRequest {
    pub intent: ColdStopIntent,
    pub action: ColdStopAction,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ColdStopAck {
    pub cold_stop_v1: ColdStopRequest,
    pub node: String,
    pub receipts: Vec<ColdSanReceipt>,
}

impl ColdStopIntent {
    pub fn check(&self, grant: &ColdSanGrant, final_stage: bool) -> Result<(), String> {
        if self.migration_id <= 0
            || self.stop_seq == 0
            || self.cluster.trim().is_empty()
            || self.cluster.trim() != self.cluster
            || self.cluster.chars().any(char::is_control)
            || self.task != grant.task
            || self.vm != grant.vm
            || self.source != grant.source
            || self.target != grant.target
            || self.san_nodes != grant.san_nodes
            || self.prior_checkpoint == self.checkpoint
            || [&self.prior_checkpoint, &self.checkpoint].iter().any(|id| {
                !uuid::Uuid::parse_str(id).is_ok_and(|v| !v.is_nil() && v.to_string() == **id)
            })
            || grant.checkpoint_id
                != *if final_stage {
                    &self.checkpoint
                } else {
                    &self.prior_checkpoint
                }
        {
            return Err("CoreSAN stop intent or checkpoint mismatch".into());
        }
        Ok(())
    }
}

impl ColdStopRequest {
    pub fn node(&self) -> &str {
        match self.action {
            ColdStopAction::SealSource => &self.intent.source,
            _ => &self.intent.target,
        }
    }
    /// Build or compare this only against an independently verified grant.
    pub fn acknowledgement(&self, grant: &ColdSanGrant) -> Result<ColdStopAck, String> {
        self.intent
            .check(grant, self.action != ColdStopAction::PrepareTarget)?;
        if grant.slots.is_empty() {
            return Err("Missing CoreSAN receipts".into());
        }
        Ok(ColdStopAck {
            cold_stop_v1: self.clone(),
            node: self.node().to_owned(),
            receipts: grant.slots.iter().map(|p| p.verified.clone()).collect(),
        })
    }
}

/// The controller forwards the original config including extension fields.
/// The receiving agent decodes it as VmConfig before performing any action.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColdRequest<C = crate::config::VmConfig> {
    pub cold_v1: ColdCommand<C>,
}

/// Correlation only. The local provider must independently associate the
/// verified VARS receipt with this VM start and the immutable OVMF code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdFirmwareGeneration {
    pub config_uuid: String,
    pub vm_start_id: String,
    pub ovmf_code_sha256: String,
    pub vars: ColdSanReceipt,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColdCommand<C = crate::config::VmConfig> {
    pub action: ColdAction,
    pub task: String,
    pub node: String,
    pub vm: String,
    pub config: C,
    pub roots: Vec<ColdMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<ColdFirmwareGeneration>,
}

impl<C: Serialize> ColdCommand<C> {
    /// Even a matching wire claim cannot authorize restore. The provider
    /// must attest the boot ID and the target must support persistent VARS.
    pub fn check_firmware_binding(
        &self,
        verified: Option<(&ColdSanGrant, &ColdFirmwareGeneration)>,
    ) -> Result<(), &'static str> {
        let config =
            serde_json::to_value(&self.config).map_err(|_| "Invalid cold_v1 configuration")?;
        let bios = config
            .get("bios_type")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| "Invalid VM firmware type")?;
        if bios != Some(crate::config::BiosType::Uefi) {
            return if self.firmware.is_some() {
                Err("Unexpected UEFI NVRAM receipt for a non-UEFI profile")
            } else {
                Ok(())
            };
        }
        let uuid = config["uuid"].as_str().unwrap_or_default();
        let Some(claim) = &self.firmware else {
            return check_cold_firmware(&crate::config::BiosType::Uefi, uuid);
        };
        if uuid.is_empty() || claim.config_uuid != uuid {
            return Err("UEFI NVRAM: configuration UUID mismatch");
        }
        let (grant, current) = verified
            .ok_or("UEFI NVRAM: no independently verified VM start and target VARS receipt")?;
        if !uuid::Uuid::parse_str(&claim.vm_start_id)
            .is_ok_and(|id| !id.is_nil() && id.to_string() == claim.vm_start_id)
            || claim.vm_start_id != current.vm_start_id
        {
            return Err("UEFI NVRAM: receipt does not belong to the current VM start");
        }
        let request = &claim.vars.manifest.request;
        if grant.task != self.task
            || grant.vm != self.vm
            || request.checkpoint_id != grant.checkpoint_id
            || request.source_node != grant.san_nodes.0
            || request.target_node != grant.san_nodes.1
            || claim.config_uuid != current.config_uuid
            || claim.vars != current.vars
            || grant.slots.iter().any(|slot| {
                slot.pinned.volume_id == request.volume_id
                    && (slot.pinned.file_id == request.file_id
                        || slot.pinned.rel_path == request.rel_path)
            })
        {
            return Err("UEFI NVRAM: firmware profile or CoreSAN VARS generation mismatch");
        }
        // A matching VARS receipt and identical flash layout cannot identify CODE.
        for digest in [&claim.ovmf_code_sha256, &current.ovmf_code_sha256] {
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err("UEFI OVMF CODE: invalid SHA-256 digest");
            }
        }
        if claim.ovmf_code_sha256 != current.ovmf_code_sha256 {
            return Err("UEFI OVMF CODE: firmware revision mismatch (SHA-256 differs)");
        }
        Err("UEFI NVRAM: native persistent VARS restore is unavailable")
    }

    pub fn storage_inventory(&self) -> Result<Vec<ColdSanImage>, String> {
        self.validate_identity()?;
        if self.firmware.is_some() {
            self.check_firmware_binding(None)?;
        }
        let config =
            serde_json::to_value(&self.config).map_err(|_| "Invalid cold_v1 configuration")?;
        cold_inventory(&config, &self.roots)
    }

    pub fn verify_storage(&self, grant: Option<&ColdSanGrant>) -> Result<(), String> {
        let images = self.storage_inventory()?;
        let grant = grant
            .ok_or("CoreSAN UDS proof and verified target receipt are required for every slot")?;
        let source = matches!(
            self.action,
            ColdAction::CheckSource | ColdAction::Fence | ColdAction::Retire
        );
        let expected = if source { &grant.source } else { &grant.target };
        if &self.node != expected {
            return Err("CoreSAN action sent to the wrong host".into());
        }
        grant.verify(&self.task, &self.vm, &grant.source, &grant.target, &images)
    }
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

/// Component codecs exported by the native checkpoint implementation.
/// These versions are not the effective per-vCPU CPUID or TSC profile.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ColdCheckpointFormats {
    pub ram: u64,
    pub registers: u32,
    pub serial: u32,
    pub ps2: u32,
    pub inputs: u32,
    pub rtc: u32,
    pub ahci_binding: u32,
}

/// Correlates the ordered disk and ISO receipts, never authorizes I/O.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ColdSlotBinding {
    pub checkpoint_id: String,
    pub receipt_ids: Vec<String>,
}

impl ColdSanGrant {
    pub fn slot_binding(&self) -> ColdSlotBinding {
        ColdSlotBinding {
            checkpoint_id: self.checkpoint_id.clone(),
            receipt_ids: self
                .slots
                .iter()
                .map(|s| s.verified.receipt_id.clone())
                .collect(),
        }
    }
}

impl ColdSlotBinding {
    /// Bind a journal observation to the caller's independent task and VM IDs.
    /// This does not establish writer authority.
    pub fn from_journal_for(
        config: &serde_json::Value,
        grant: &serde_json::Value,
        task: &str,
        vm: &str,
    ) -> Option<Self> {
        if grant["task"].as_str()? != task || grant["vm"].as_str()? != vm {
            return None;
        }
        Self::from_journal(config, grant)
    }

    /// Check internal consistency only. Use from_journal_for when matching a task.
    /// Slots are indexed before skipping empty bays, then followed by the ISO.
    pub fn from_journal(config: &serde_json::Value, grant: &serde_json::Value) -> Option<Self> {
        for id in [grant["task"].as_str()?, grant["vm"].as_str()?] {
            if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) {
                return None;
            }
        }
        let checkpoint_id = grant["checkpoint_id"].as_str()?.to_owned();
        ColdSanGrant::proof_uuid(&checkpoint_id).ok()?;
        let [source, target] = grant["san_nodes"].as_array()?.as_slice() else {
            return None;
        };
        let images = cold_images(config).ok()?;
        let slots = grant["slots"].as_array()?;
        if images.len() != slots.len() {
            return None;
        }
        let mut receipt_ids = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for ((slot, path), proof) in images.into_iter().zip(slots) {
            let pinned = &proof["pinned"];
            let (_, rel) = slot.split(path).ok()?;
            let receipt: ColdSanReceipt = serde_json::from_value(proof["verified"].clone()).ok()?;
            // The final receipt must still describe this OPEN, even if a
            // previous task on the same VM used exactly the same file.
            let open: ColdSanOpen = serde_json::from_value(proof["source_open"].clone()).ok()?;
            let manifest = &receipt.manifest;
            let request = &manifest.request;
            if source.as_str()? != request.source_node
                || target.as_str()? != request.target_node
                || open.node_id != request.source_node
                || open.volume_id != request.volume_id
                || open.rel_path != request.rel_path
                || open.file_id != request.file_id.to_string()
                || open.version != manifest.version
                || open.writer_epoch != manifest.writer_epoch
                || open.flush_id != manifest.flush_id
                || pinned["slot"] != serde_json::json!(slot)
                || pinned["rel_path"] != rel
                || pinned != &proof["source"]
                || pinned != &proof["target"]
                || proof["confirmed"] != proof["verified"]
                || request.checkpoint_id != checkpoint_id
                || request.rel_path != rel
                || pinned["volume_id"] != request.volume_id
                || pinned["file_id"] != request.file_id
                || !seen.insert(ColdSanGrant::proof_uuid(&receipt.receipt_id).ok()?)
            {
                return None;
            }
            receipt_ids.push(receipt.receipt_id);
        }
        Some(Self {
            checkpoint_id,
            receipt_ids,
        })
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_binding: Option<ColdSlotBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_formats: Option<ColdCheckpointFormats>,
    /// Separate from the source fence. A target install is not a writer grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_handoff_pending: Option<bool>,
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

    #[test]
    fn cold_coresan_requires_pinned_slot_path_uds_and_exact_ids_on_both_hosts() {
        for slot in [ColdImageSlot::Disk(2), ColdImageSlot::Iso] {
            let path = "/vmm/san/demo/images/system.raw";
            let id = ColdSanIdentity {
                slot,
                volume_id: "vol-1".into(),
                rel_path: "images/system.raw".into(),
                file_id: 9_007_199_254_740_992,
                size_bytes: 4096,
                uds_socket: Some("/run/vmm-san/vol-1.sock".into()),
            };
            assert!(slot.compare_coresan(path, &id, &id, &id).is_ok());

            for wrong in [
                ColdSanIdentity {
                    slot: ColdImageSlot::Disk(0),
                    ..id.clone()
                },
                ColdSanIdentity {
                    volume_id: "vol-2".into(),
                    uds_socket: Some("/run/vmm-san/vol-2.sock".into()),
                    ..id.clone()
                },
                ColdSanIdentity {
                    rel_path: "images/renamed.raw".into(),
                    ..id.clone()
                },
                ColdSanIdentity {
                    size_bytes: 8192,
                    ..id.clone()
                },
                ColdSanIdentity {
                    file_id: id.file_id + 1,
                    ..id.clone()
                },
                ColdSanIdentity {
                    uds_socket: None,
                    ..id.clone()
                },
                ColdSanIdentity {
                    uds_socket: Some("/run/vmm-san/vol-2.sock".into()),
                    ..id.clone()
                },
            ] {
                assert!(slot.compare_coresan(path, &id, &wrong, &id).is_err());
                assert!(slot.compare_coresan(path, &id, &id, &wrong).is_err());
                assert!(slot.compare_coresan(path, &id, &wrong, &wrong).is_err());
            }
            assert!(slot
                .compare_coresan("/vmm/san/renamed/images/system.raw", &id, &id, &id)
                .is_ok());
            for renamed in [
                "/vmm/san/demo/images/../system.raw",
                "/vmm/san/demo/images/copy.raw",
            ] {
                assert!(slot.compare_coresan(renamed, &id, &id, &id).is_err());
            }
            let fallback = ColdSanIdentity {
                uds_socket: None,
                ..id.clone()
            };
            assert!(slot
                .compare_coresan(path, &fallback, &fallback, &fallback)
                .is_err());
        }
    }

    fn two_slot_grant(stage: u128) -> (ColdSanGrant, Vec<ColdSanImage>) {
        slot_grant(stage, 2)
    }

    fn slot_grant(stage: u128, count: usize) -> (ColdSanGrant, Vec<ColdSanImage>) {
        let id = |n: u128| uuid::Uuid::from_u128(0xabc000 + n).to_string();
        let checkpoint = id(stage * 100 + 1);
        let mut grant = ColdSanGrant {
            checkpoint_id: checkpoint.clone(),
            task: "task".into(),
            vm: "vm".into(),
            source: "src".into(),
            target: "dst".into(),
            san_nodes: ("a".into(), "b".into()),
            slots: Vec::new(),
        };
        let mut images = Vec::new();
        for index in 0..count {
            let slot = ColdImageSlot::Disk(index);
            let name = format!("disk-{index}");
            let volume = id(2);
            let file = ColdSanIdentity {
                slot,
                volume_id: volume.clone(),
                rel_path: name.clone(),
                file_id: index as i64 + 10,
                size_bytes: 4096,
                uds_socket: Some(format!("/run/vmm-san/{volume}.sock")),
            };
            let base = 10 + index as u128 * 10;
            let flush = id(stage * 100 + base + 3);
            let source_open = from_value(json!({
                "format":1,"transport":"coresan-uds","node_id":"a",
                "volume_id":volume,"rel_path":name,"file_id":file.file_id.to_string(),
                "local_instance_id":id(base),"session_id":id(base+1),"client_pid":42,
                "version":3,"writer_epoch":4,"flush_id":flush
            }))
            .unwrap();
            let confirmed: ColdSanReceipt = from_value(json!({
                "manifest":{"format":1,"request":{"checkpoint_id":checkpoint,
                    "source_node":"a","target_node":"b","volume_id":volume,
                    "rel_path":name,"file_id":file.file_id},
                    "version":3,"writer_epoch":4,"flush_id":flush,"size_bytes":4096,
                    "chunk_size":4096,"chunk_count":1,"manifest_sha256":"ab".repeat(32)},
                "receipt_id":id(stage*100+base+4),"target_epoch":1,"target_tick":0
            }))
            .unwrap();
            grant.slots.push(ColdSanProof {
                source_open,
                source_pid: 42,
                verified: confirmed.clone(),
                confirmed,
                source: file.clone(),
                target: file.clone(),
                pinned: file,
            });
            images.push(ColdSanImage {
                slot,
                path: format!("/vmm/san/demo/{name}"),
                volume_id: volume,
            });
        }
        (grant, images)
    }

    #[test]
    fn cold_grant_from_observations_requires_both_hosts_and_complete_ordered_evidence() {
        let (original, images) = two_slot_grant(1);
        let mut src = request().cold_v1;
        src.action = ColdAction::CheckSource;
        src.task = original.task.clone();
        src.vm = original.vm.clone();
        src.node = original.source.clone();
        src.config.disk_images = images.iter().map(|img| img.path.clone()).collect();
        src.roots = images
            .iter()
            .map(|img| {
                (
                    "/vmm/san/demo".into(),
                    format!("coresan://{}", img.volume_id),
                    "coresan".into(),
                )
            })
            .collect();
        let mut dst = src.clone();
        dst.action = ColdAction::CheckTarget;
        dst.node = original.target.clone();

        let assemble = |src: &ColdCommand,
                        dst: &ColdCommand,
                        evidence: &ColdSanGrant,
                        truncate: &str,
                        checkpoint: &str| {
            let pinned: Vec<_> = evidence.slots.iter().map(|s| s.pinned.clone()).collect();
            let source: Vec<_> = evidence.slots.iter().map(|s| s.source.clone()).collect();
            let opens: Vec<_> = evidence
                .slots
                .iter()
                .map(|s| s.source_open.clone())
                .collect();
            let confirmed: Vec<_> = evidence.slots.iter().map(|s| s.confirmed.clone()).collect();
            let target: Vec<_> = evidence.slots.iter().map(|s| s.target.clone()).collect();
            let verified: Vec<_> = evidence.slots.iter().map(|s| s.verified.clone()).collect();
            let len = |key| if truncate == key { 1 } else { 2 };
            ColdSanGrant::from_observations(
                src,
                dst,
                (&original.san_nodes.0, &original.san_nodes.1),
                checkpoint,
                ColdSanObservations {
                    pinned: &pinned[..len("pins")],
                    source_pid: 42,
                    source: &source[..len("source")],
                    opens: &opens[..len("opens")],
                    confirmed: &confirmed[..len("confirmed")],
                    target: &target[..len("target")],
                    verified: &verified[..len("verified")],
                },
            )
        };
        let grant = assemble(&src, &dst, &original, "", &original.checkpoint_id).unwrap();
        assert_eq!(grant, original);
        src.verify_storage(Some(&grant)).unwrap();
        dst.verify_storage(Some(&grant)).unwrap();
        for list in ["pins", "source", "opens", "confirmed", "target", "verified"] {
            assert!(
                assemble(&src, &dst, &original, list, &original.checkpoint_id).is_err(),
                "{list}"
            );
        }
        let (other, _) = two_slot_grant(2);
        let drained = assemble(&src, &dst, &other, "", &other.checkpoint_id).unwrap();
        grant.verify_drain(&drained).unwrap();
        // All observations agree with one another, but not with the reservation.
        assert!(assemble(&src, &dst, &other, "", &original.checkpoint_id).is_err());
        for case in ["vm", "task", "host", "action", "order", "short", "root"] {
            let mut changed = dst.clone();
            match case {
                "vm" => changed.vm.push('x'),
                "task" => changed.task.push('x'),
                "host" => changed.node = src.node.clone(),
                "action" => changed.action = ColdAction::Install,
                "order" => changed.config.disk_images.swap(0, 1),
                "short" => {
                    changed.config.disk_images.pop();
                    changed.roots.pop();
                }
                _ => changed.roots[1].1 = "coresan://11223344-1122-4334-8112-123456789012".into(),
            }
            assert!(
                assemble(&src, &changed, &original, "", &original.checkpoint_id).is_err(),
                "{case}"
            );
        }
        for case in [
            "pin", "source", "pid", "open", "confirm", "target", "verify", "node", "swapped",
        ] {
            let mut changed = original.clone();
            let slot = &mut changed.slots[1];
            match case {
                "pin" => slot.pinned.file_id += 1,
                "source" => slot.source.size_bytes += 1,
                "pid" => slot.source_open.client_pid += 1,
                "open" => slot.source_open.version += 1,
                "confirm" => slot.confirmed = other.slots[1].confirmed.clone(),
                "target" => slot.target.file_id += 1,
                "verify" => slot.verified = other.slots[1].verified.clone(),
                "node" => {
                    slot.confirmed.manifest.request.target_node = "new".into();
                    slot.verified.manifest.request.target_node = "new".into();
                }
                _ => changed.slots.swap(0, 1),
            }
            assert!(
                assemble(&src, &dst, &changed, "", &original.checkpoint_id).is_err(),
                "{case}"
            );
        }
    }

    fn set_flush(slot: &mut ColdSanProof, flush: String) {
        slot.source_open.flush_id = flush.clone();
        slot.confirmed.manifest.flush_id = flush;
        slot.verified = slot.confirmed.clone();
    }

    #[test]
    fn cold_flush_uuid_normalizes_identity_but_preserves_wire_equality() {
        let (grant, _) = two_slot_grant(0);
        let proof = &grant.slots[0];
        let open = &proof.source_open;
        let mut alias = proof.clone();
        alias.source_open.flush_id = open.flush_id.replace('-', "").to_uppercase();
        assert_ne!(alias.source_open.flush_id, open.flush_id);
        assert_eq!(
            alias.source_open.flush_uuid().unwrap(),
            open.flush_uuid().unwrap()
        );
        assert!(open.after_drain(&alias.source_open).is_err());
        assert!(open.recheck(&alias.source_open).is_err());
        assert!(!alias.confirmed.matches(&alias, &grant));
        for invalid in ["", "invalid", "00000000-0000-0000-0000-000000000000"] {
            alias.source_open.flush_id = invalid.into();
            assert!(alias.source_open.flush_uuid().is_err());
            assert!(alias
                .source_open
                .check_source(&proof.source, &grant.san_nodes.0, proof.source_pid)
                .is_err());
            assert!(open.after_drain(&alias.source_open).is_err());
        }
    }

    #[test]
    fn cold_journal_requires_distinct_receipts_valid_checkpoint_and_expected_task() {
        let (grant, images) = two_slot_grant(0);
        let config = json!({"disk_images":[images[0].path, images[1].path]});
        let read = |g: &ColdSanGrant| {
            ColdSlotBinding::from_journal_for(
                &config,
                &to_value(g).unwrap(),
                &grant.task,
                &grant.vm,
            )
        };
        assert_eq!(read(&grant), Some(grant.slot_binding()));
        let mut changed = grant.clone();
        changed.task = "previous".into();
        assert_eq!(read(&changed), None);
        let mut changed = grant.clone();
        changed.vm = "other".into();
        assert_eq!(read(&changed), None);

        let first = &grant.slots[0].verified.receipt_id;
        let nil = uuid::Uuid::nil().to_string();
        for id in [
            String::new(),
            nil.clone(),
            first.clone(),
            first.to_uppercase(),
        ] {
            let mut changed = grant.clone();
            let second = &mut changed.slots[1];
            second.confirmed.receipt_id = id;
            second.verified = second.confirmed.clone();
            assert_eq!(read(&changed), None);
        }
        for id in [String::new(), nil] {
            // Keep both copies of each manifest consistent with the header.
            let mut changed = grant.clone();
            changed.checkpoint_id = id.clone();
            for proof in &mut changed.slots {
                proof.confirmed.manifest.request.checkpoint_id = id.clone();
                proof.verified = proof.confirmed.clone();
            }
            assert_eq!(read(&changed), None);
        }
        for field in ["task", "vm"] {
            let mut raw = to_value(&grant).unwrap();
            raw[field] = json!("");
            assert_eq!(ColdSlotBinding::from_journal(&config, &raw), None);
        }
    }

    #[test]
    fn cold_journal_rejects_stale_open_or_changed_host_pair() {
        let (prior, _) = two_slot_grant(0);
        let (current, images) = two_slot_grant(1);
        let config = json!({"disk_images":[images[0].path, images[1].path]});
        let read = |grant: &ColdSanGrant| {
            ColdSlotBinding::from_journal(&config, &to_value(grant).unwrap())
        };
        assert_eq!(read(&current), Some(current.slot_binding()));
        let mut mixed = current.clone();
        mixed.slots[1].source_open = prior.slots[1].source_open.clone();
        assert_eq!(read(&mixed), None);
        for nodes in [("other", "b"), ("a", "other")] {
            let mut moved = current.clone();
            moved.san_nodes = (nodes.0.into(), nodes.1.into());
            assert_eq!(read(&moved), None);
        }
    }

    #[test]
    fn cold_direct_inventory_requires_ordered_disks_and_optional_trailing_iso() {
        use ColdImageSlot::{Disk, Iso};
        let check = |slots: &[ColdImageSlot]| {
            let (mut grant, mut images) = slot_grant(0, slots.len());
            for ((proof, image), &slot) in grant.slots.iter_mut().zip(&mut images).zip(slots) {
                image.slot = slot;
                proof.pinned.slot = slot;
                proof.source.slot = slot;
                proof.target.slot = slot;
            }
            grant.verify("task", "vm", "src", "dst", &images)
        };
        check(&[Disk(4)]).unwrap();
        check(&[Disk(1), Disk(4), Iso]).unwrap();
        check(&[Disk(0), Disk(1), Disk(2), Disk(3), Disk(4), Iso]).unwrap();
        for slots in [
            &[Disk(2), Disk(2)][..],
            &[Disk(4), Disk(1)],
            &[Disk(5)],
            &[Iso],
            &[Iso, Disk(0)],
            &[Disk(1), Iso, Iso],
            &[Disk(0), Iso, Disk(2)],
        ] {
            assert!(check(slots).is_err(), "{slots:?}");
        }
    }

    #[test]
    fn cold_multislot_rejects_recreated_file_under_volume_alias() {
        let (mut grant, mut images) = two_slot_grant(0);
        images[1].path = "/vmm/san/alias/disk-1".into();
        grant.verify("task", "vm", "src", "dst", &images).unwrap();

        // Keep both independent OPENs and file IDs. Only the path coincides.
        let path = grant.slots[0].pinned.rel_path.clone();
        let second = &mut grant.slots[1];
        images[1].path = format!("/vmm/san/alias/{path}");
        second.pinned.rel_path = path.clone();
        second.source = second.pinned.clone();
        second.target = second.pinned.clone();
        second.source_open.rel_path = path.clone();
        second.confirmed.manifest.request.rel_path = path;
        second.verified = second.confirmed.clone();
        let error = grant
            .verify("task", "vm", "src", "dst", &images)
            .unwrap_err();
        assert_eq!(
            error,
            "CoreSAN Disk(1): volume file already attached as Disk(0)"
        );
    }

    #[test]
    fn cold_start_requires_exact_stop_intent_target_and_canonical_generation() {
        let request: ColdStartRequest = from_value(json!({"cold_start_v1":{
            "cluster":"c","migration_id":1,"stop_seq":8,"task":"task","vm":"vm",
            "source":"src","target":"dst","san_nodes":["a","b"],
            "prior_checkpoint":uuid::Uuid::from_u128(1).to_string(),
            "checkpoint":uuid::Uuid::from_u128(2).to_string()
        }}))
        .unwrap();
        let intent = &request.cold_start_v1;
        let boot = uuid::Uuid::from_u128(0xabc).to_string();
        let wire = json!({"intent":intent,"node":"dst","vm_start_id":boot});
        let ack: ColdStartAck = from_value(wire.clone()).unwrap();
        ack.verify(intent).unwrap();
        assert_eq!(to_value(&ack).unwrap(), wire);
        for (field, value) in [
            ("/node", json!("src")),
            ("/intent/task", json!("other")),
            ("/intent/vm", json!("other")),
            ("/intent/source", json!("other")),
            ("/intent/target", json!("other")),
            ("/intent/stop_seq", json!(9)),
            ("/intent/checkpoint", json!(intent.prior_checkpoint)),
            ("/intent/san_nodes", json!(["b", "a"])),
            ("/vm_start_id", json!(uuid::Uuid::nil().to_string())),
            ("/vm_start_id", json!(boot.to_uppercase())),
        ] {
            let mut changed = wire.clone();
            *changed.pointer_mut(field).unwrap() = value;
            let foreign: ColdStartAck = from_value(changed).unwrap();
            assert!(foreign.verify(intent).is_err(), "{field}");
        }
        let mut missing = wire;
        missing.as_object_mut().unwrap().remove("vm_start_id");
        assert!(from_value::<ColdStartAck>(missing).is_err());
        assert!(
            from_value::<ColdStartRequest>(json!({"cold_start_v1":intent,"start":true})).is_err()
        );
    }

    #[test]
    fn cold_stop_actions_bind_role_checkpoint_and_ordered_receipts() {
        use ColdStopAction::{BindTarget, PrepareTarget, SealSource};
        let (prior, images) = two_slot_grant(0);
        let (final_grant, _) = two_slot_grant(1);
        for grant in [&prior, &final_grant] {
            grant.verify("task", "vm", "src", "dst", &images).unwrap();
        }
        prior.verify_drain(&final_grant).unwrap();
        let intent = ColdStopIntent {
            cluster: "cluster".into(),
            migration_id: 1,
            stop_seq: 8,
            task: prior.task.clone(),
            vm: prior.vm.clone(),
            source: prior.source.clone(),
            target: prior.target.clone(),
            san_nodes: prior.san_nodes.clone(),
            prior_checkpoint: prior.checkpoint_id.clone(),
            checkpoint: final_grant.checkpoint_id.clone(),
        };
        for (action, wire, node, expected, wrong) in [
            (PrepareTarget, "prepare_target", "dst", &prior, &final_grant),
            (SealSource, "seal_source", "src", &final_grant, &prior),
            (BindTarget, "bind_target", "dst", &final_grant, &prior),
        ] {
            let request = ColdStopRequest {
                intent: intent.clone(),
                action,
            };
            assert_eq!(to_value(&request).unwrap()["action"], wire);
            assert!(request.acknowledgement(wrong).is_err());
            let ack = request.acknowledgement(expected).unwrap();
            assert_eq!(ack.node, node);
            assert_eq!(ack.cold_stop_v1, request);
            assert_eq!(
                ack.receipts,
                expected
                    .slots
                    .iter()
                    .map(|s| s.verified.clone())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                from_value::<ColdStopAck>(to_value(&ack).unwrap()).unwrap(),
                ack
            );
            for field in ["source", "target", "task", "vm"] {
                let mut changed = to_value(&request).unwrap();
                changed["intent"][field] = json!("foreign");
                assert!(from_value::<ColdStopRequest>(changed)
                    .unwrap()
                    .acknowledgement(expected)
                    .is_err());
            }
            let mut swapped = request.clone();
            swapped.intent.san_nodes = ("b".into(), "a".into());
            assert!(swapped.acknowledgement(expected).is_err());
        }
        let mut reused = intent.clone();
        reused.checkpoint = intent.prior_checkpoint;
        assert!(reused.check(&prior, true).is_err());
        assert!(from_value::<ColdStopAction>(json!("start")).is_err());
    }

    #[test]
    fn cold_multislot_requires_one_process_and_distinct_open_and_flush() {
        let (grant, images) = two_slot_grant(0);
        let verify = |g: &ColdSanGrant| g.verify("task", "vm", "src", "dst", &images);
        verify(&grant).unwrap();
        let first = &grant.slots[0].source_open;
        for reason in ["another VM process", "reused OPEN", "reused FLUSH"] {
            let mut changed = grant.clone();
            let second = &mut changed.slots[1];
            match reason {
                "another VM process" => {
                    second.source_pid = 43;
                    second.source_open.client_pid = 43;
                }
                "reused OPEN" => second.source_open.session_id = first.session_id.to_uppercase(),
                _ => set_flush(second, first.flush_id.replace('-', "")),
            }
            // Each slot must still be a valid proof in isolation.
            for (slot, image) in changed.slots.iter().zip(&images) {
                let single = ColdSanGrant {
                    slots: vec![slot.clone()],
                    ..changed.clone()
                };
                single
                    .verify("task", "vm", "src", "dst", std::slice::from_ref(image))
                    .unwrap();
            }
            assert!(verify(&changed).unwrap_err().contains(reason), "{reason}");
        }
    }

    #[test]
    fn cold_multislot_rejects_confirmed_receipt_after_second_source_flush() {
        let (mut grant, images) = two_slot_grant(0);
        let verify = |g: &ColdSanGrant| g.verify("task", "vm", "src", "dst", &images);
        assert_eq!(images[0].volume_id, images[1].volume_id);
        verify(&grant).unwrap();

        // The target still returns the exact pinned receipt. Only the second
        // source FLUSH changes, even its file version and writer epoch stay put.
        let second = &mut grant.slots[1];
        let pinned = second.source_open.clone();
        let reply = serde_json::to_vec(&second.verified).unwrap();
        second.source_open.flush_id = uuid::Uuid::new_v4().to_string();
        second.verified = serde_json::from_slice(&reply).unwrap();
        assert_eq!(second.verified, second.confirmed);
        second
            .verified
            .check_target(
                &second.target,
                &grant.san_nodes.0,
                &grant.san_nodes.1,
                &grant.checkpoint_id,
            )
            .unwrap();
        pinned.after_drain(&second.source_open).unwrap();
        assert!(pinned.recheck(&second.source_open).is_err());

        let reason = verify(&grant).unwrap_err();
        assert!(
            reason.contains("Disk(1)") && reason.contains("source FLUSH"),
            "{reason}"
        );
    }

    #[test]
    fn cold_multislot_drain_rejects_old_uuid_on_another_slot() {
        let (prior, images) = two_slot_grant(0);
        let (drained, _) = two_slot_grant(1);
        let verify = |g: &ColdSanGrant| g.verify("task", "vm", "src", "dst", &images).unwrap();
        verify(&prior);
        verify(&drained);
        prior.verify_drain(&drained).unwrap();
        let mut same_checkpoint = drained.clone();
        same_checkpoint.checkpoint_id = prior.checkpoint_id.to_uppercase();
        for proof in &mut same_checkpoint.slots {
            proof.confirmed.manifest.request.checkpoint_id = same_checkpoint.checkpoint_id.clone();
            proof.verified = proof.confirmed.clone();
        }
        verify(&same_checkpoint);
        assert!(prior.verify_drain(&same_checkpoint).is_err());

        let old = &prior.slots[0];
        for index in [0, 1] {
            let mut changed = drained.clone();
            let new = &mut changed.slots[index];
            new.confirmed.receipt_id = old.confirmed.receipt_id.to_uppercase();
            new.verified = new.confirmed.clone();
            verify(&changed);
            assert!(prior.verify_drain(&changed).is_err());
        }
        let mut changed = drained.clone();
        set_flush(
            &mut changed.slots[1],
            old.source_open.flush_id.to_uppercase(),
        );
        verify(&changed);
        assert!(prior.verify_drain(&changed).is_err());
    }

    #[test]
    fn cold_open_proof_rejects_recreated_file_or_changed_session() {
        let binding = ColdSanIdentity {
            slot: ColdImageSlot::Disk(2),
            volume_id: "vol".into(),
            rel_path: "disk".into(),
            file_id: 9_007_199_254_740_993,
            size_bytes: 4096,
            uds_socket: Some("/run/vmm-san/vol.sock".into()),
        };
        let uuid = || uuid::Uuid::new_v4().to_string();
        let data = json!({"format":1,"transport":"coresan-uds","node_id":"source","volume_id":"vol",
            "file_id":"9007199254740993","rel_path":"disk","local_instance_id":uuid(),
            "session_id":uuid(),"client_pid":42,"version":3,"writer_epoch":4,"flush_id":uuid()});
        let pinned: ColdSanOpen = from_value(data.clone()).unwrap();
        assert!(pinned.check_source(&binding, "source", 42).is_ok());
        assert!(pinned.check_source(&binding, "other", 42).is_err());
        assert!(pinned.check_source(&binding, "source", 43).is_err());
        assert!(pinned.recheck(&pinned).is_ok());
        for (field, wrong) in [
            ("transport", json!("fuse")),
            ("file_id", json!("9007199254740992")),
            ("volume_id", json!("other")),
            ("rel_path", json!("renamed")),
            ("session_id", json!(uuid())),
            ("local_instance_id", json!(uuid())),
            ("writer_epoch", json!(5)),
            ("flush_id", json!(uuid())),
            ("version", json!(4)),
        ] {
            let mut changed = data.clone();
            changed[field] = wrong;
            let latest: ColdSanOpen = from_value(changed).unwrap();
            assert!(pinned.recheck(&latest).is_err(), "{field}");
            if matches!(field, "transport" | "file_id" | "volume_id" | "rel_path") {
                assert!(latest.check_source(&binding, "source", 42).is_err());
            }
        }
        let mut numeric = data;
        numeric["file_id"] = json!(9007199254740993_i64);
        assert!(from_value::<ColdSanOpen>(numeric).is_err());
    }

    fn request() -> ColdRequest {
        ColdRequest {
            cold_v1: ColdCommand {
                action: ColdAction::Fence,
                task: "t".into(),
                node: "n".into(),
                vm: "v".into(),
                config: crate::config::VmConfig {
                    disk_images: vec!["/vmm/san/demo/system".into()],
                    ..Default::default()
                },
                firmware: None,
                roots: vec![(
                    "/vmm/san/demo".into(),
                    "coresan://11223344-1122-4334-8112-123456789012".into(),
                    "coresan".into(),
                )],
            },
        }
    }

    #[test]
    fn cold_v1_detects_code_only_change_before_restore_on_both_sides() {
        // Debian Bookworm and the repository image have 3,653,632 CODE bytes
        // and the same 540,672-byte VARS template. These are test vectors only.
        const DEBIAN: &str = "b157d97b1f69729514feb7f201d2cbe4957f23ab77920e361fe9f822ba49ca4c";
        const REPOSITORY: &str = "75c62e7229b94ac1bbc26d516c9dfcb424407276b9678c11dbd0a1c041942ded";
        let uuid = || uuid::Uuid::new_v4().to_string();
        let mut cmd = request().cold_v1;
        cmd.action = ColdAction::CheckTarget;
        cmd.config.bios_type = crate::config::BiosType::Uefi;
        cmd.config.uuid = uuid();
        let grant = ColdSanGrant {
            checkpoint_id: uuid(),
            task: cmd.task.clone(),
            vm: cmd.vm.clone(),
            source: "source".into(),
            target: cmd.node.clone(),
            san_nodes: ("a".into(), "b".into()),
            // Isolate firmware correlation. No disk grant is authorized here.
            slots: vec![],
        };
        let current = ColdFirmwareGeneration {
            config_uuid: cmd.config.uuid.clone(),
            vm_start_id: uuid(),
            ovmf_code_sha256: DEBIAN.into(),
            vars: from_value(json!({
                "manifest":{"format":1,"request":{"checkpoint_id":grant.checkpoint_id,
                    "source_node":"a","target_node":"b","volume_id":uuid(),
                    "rel_path":"firmware/vars","file_id":456},
                    "version":3,"writer_epoch":4,"flush_id":uuid(),"size_bytes":544768,
                    "chunk_size":1048576,"chunk_count":1,"manifest_sha256":"ab".repeat(32)},
                "receipt_id":uuid(),"target_epoch":1,"target_tick":0
            }))
            .unwrap(),
        };
        let verified = Some((&grant, &current));
        assert!(to_value(&cmd).unwrap().get("firmware").is_none());
        let mut stale = current.clone();
        stale.vm_start_id = uuid();
        cmd.firmware = Some(stale);
        assert!(cmd
            .check_firmware_binding(verified)
            .unwrap_err()
            .contains("current VM start"));
        let mut other = current.clone();
        other.vars.manifest.request.checkpoint_id = uuid();
        cmd.firmware = Some(other);
        assert!(cmd
            .check_firmware_binding(verified)
            .unwrap_err()
            .contains("VARS generation mismatch"));
        cmd.firmware = Some(current.clone());
        assert!(cmd
            .check_firmware_binding(verified)
            .unwrap_err()
            .contains("restore is unavailable"));
        cmd.firmware.as_mut().unwrap().ovmf_code_sha256 = REPOSITORY.into();
        let controller: ColdCommand<Value> = from_value(to_value(&cmd).unwrap()).unwrap();
        let agent: ColdCommand = from_value(to_value(&controller).unwrap()).unwrap();
        let error = "UEFI OVMF CODE: firmware revision mismatch (SHA-256 differs)";
        assert_eq!(controller.check_firmware_binding(verified), Err(error));
        assert_eq!(agent.check_firmware_binding(verified), Err(error));
        assert!(agent
            .storage_inventory()
            .unwrap_err()
            .contains("independently verified"));
        cmd.firmware.as_mut().unwrap().ovmf_code_sha256.truncate(8);
        assert_eq!(
            cmd.check_firmware_binding(verified),
            Err("UEFI OVMF CODE: invalid SHA-256 digest")
        );
    }

    #[test]
    fn cold_command_requires_independent_proof_and_rejects_mixed_roots_and_bridge() {
        let mut cmd = request().cold_v1;
        assert!(cmd.storage_inventory().is_ok());
        assert!(cmd.verify_storage(None).is_err());
        cmd.config.net_enabled = true;
        cmd.config.net_mode = crate::config::NetMode::Bridge;
        assert!(cmd.storage_inventory().unwrap_err().contains("Bridge NIC"));
        cmd.config.net_enabled = false;
        assert!(cmd.storage_inventory().is_ok());
        cmd.config.iso_image = "/vmm/san/demo/setup.iso".into();
        cmd.roots.push(cmd.roots[0].clone());
        assert!(cmd.storage_inventory().is_ok());
        for kind in ["local", "nfs", "cephfs", "glusterfs", "vsan"] {
            cmd.roots[1].2 = kind.into();
            assert!(cmd.storage_inventory().unwrap_err().contains("Iso"));
        }
        cmd.roots[1] = cmd.roots[0].clone();
        cmd.roots[1].0 = "/vmm/san/other".into();
        assert!(cmd.storage_inventory().is_err());
        cmd.roots[1] = cmd.roots[0].clone();
        cmd.roots[1].1 = "coresan://localhost:7443".into();
        assert!(cmd.storage_inventory().is_err());
        cmd.config.iso_image = "/tmp/local.iso".into();
        assert!(cmd.storage_inventory().unwrap_err().contains("Iso"));
    }

    #[test]
    fn cold_v1_rejects_duplicate_disk_and_iso_even_under_a_volume_alias() {
        let mut cmd = request().cold_v1;
        let path = cmd.config.disk_images[0].clone();
        cmd.config.disk_images.extend([String::new(), path.clone()]);
        cmd.roots.push(cmd.roots[0].clone());
        let error = cmd.storage_inventory().unwrap_err();
        assert!(error.contains("Disk(2)") && error.contains("Disk(0)"));
        cmd.config.disk_images.pop();
        cmd.config.iso_image = path.clone();
        let error = cmd.storage_inventory().unwrap_err();
        assert!(error.contains("Iso") && error.contains("Disk(0)"));
        cmd.config.iso_image = path.replace("/demo/", "/alias/");
        cmd.roots[1].0 = "/vmm/san/alias".into();
        assert!(cmd.storage_inventory().unwrap_err().contains("Iso"));
        cmd.config.iso_image.push_str(".iso");
        assert!(cmd.storage_inventory().is_ok());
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
                "config":req.cold_v1.config,"roots":[["/vmm/san/demo","coresan://11223344-1122-4334-8112-123456789012","coresan"]]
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
    fn cold_status_writer_is_unknown_on_legacy_or_null_response() {
        let mut wire = json!({
            "node":"a","vm":"v","defined":true,"runtime":"stopped","fence":{"state":"clear"}
        });
        let old: ColdStatus = from_value(wire.clone()).unwrap();
        assert_eq!(old.writer_handoff_pending, None);
        assert_eq!(to_value(old).unwrap(), wire);
        for pending in [None, Some(true), Some(false)] {
            wire["writer_handoff_pending"] = json!(pending);
            let status: ColdStatus = from_value(wire.clone()).unwrap();
            assert_eq!(status.writer_handoff_pending, pending);
        }
        wire["writer_handoff_pending"] = json!("false");
        assert!(from_value::<ColdStatus>(wire).is_err());
    }

    #[test]
    fn cold_status_legacy_cpu_metadata_never_supplies_a_paused_profile() {
        let mut wire = json!({
            "node":"a","vm":"v","defined":true,"runtime":"paused",
            "fence":{"state":"clear"}
        });
        let missing: ColdStatus = from_value(wire.clone()).unwrap();
        assert!(missing.checkpoint_formats.is_none());
        assert!(to_value(missing)
            .unwrap()
            .get("checkpoint_formats")
            .is_none());

        // Older agents can identify a codec. This does not carry a registered
        // pause or the authenticated register frame required by CpuProfile.
        wire["checkpoint_formats"] = json!({
            "ram":1,"registers":1,"serial":1,"ps2":1,"inputs":1,"rtc":1,"ahci_binding":1
        });
        let old: ColdStatus = from_value(wire.clone()).unwrap();
        assert_eq!(to_value(&old).unwrap(), wire);
        assert!(old.receipt.is_none() && old.slot_binding.is_none());
        wire["checkpoint_formats"]
            .as_object_mut()
            .unwrap()
            .remove("registers");
        assert!(from_value::<ColdStatus>(wire).is_err());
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
