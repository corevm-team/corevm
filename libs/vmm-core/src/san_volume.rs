//! CoreSAN HTTP contract for removing a node's replica records from one volume.
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct RemoveHostRequest {
    pub node_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveHostResponse {
    pub volume_id: String,
    pub node_id: String,
    pub success: bool,
    pub replicas_removed: u64,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemovalCode {
    #[serde(rename = "coresan_replicas_pending")]
    ReplicasPending,
    #[serde(rename = "coresan_ftt_insufficient")]
    FttInsufficient,
    #[serde(rename = "coresan_no_replicas")]
    NoReplicas,
    #[serde(rename = "coresan_removal_incomplete")]
    RemovalIncomplete,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovalConflict {
    pub code: RemovalCode,
    pub node_id: String,
    pub volume_id: String,
    pub error: String,
}

impl RemovalConflict {
    pub fn new(code: RemovalCode, volume: &str, node: &str) -> Self {
        let message = match code {
            RemovalCode::ReplicasPending => "This host has unresolved replicas or repairs.",
            RemovalCode::FttInsufficient => "Too few distinct nodes would retain synced replicas.",
            RemovalCode::NoReplicas => "No replicas were found for this host and volume.",
            RemovalCode::RemovalIncomplete => "Incomplete replica removal was rolled back.",
        };
        Self {
            code,
            volume_id: volume.to_owned(),
            node_id: node.to_owned(),
            error: message.to_owned(),
        }
    }
}

impl RemoveHostResponse {
    pub fn confirmed(volume: &str, node: &str, removed: u64) -> Self {
        Self {
            volume_id: volume.to_owned(),
            node_id: node.to_owned(),
            success: true,
            replicas_removed: removed,
            message: format!("Removed {removed} replica records for this node and volume."),
        }
    }
}
