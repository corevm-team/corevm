//! CoreSAN v1, matching vmm-san/src/api/receipts.rs. The checkpoint must
//! pin the complete /confirm body. The target must re-read and verify it
//! before opening any writable disk. No fallback to /seal or a cached ACK.

use super::{DiskPoint, PausedRestore, Permit};
use serde::Deserialize;
use std::{collections::BTreeSet, time::Instant};
use uuid::Uuid;

const VERIFY: &str = "/api/replication/v1/verify";

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Request {
    checkpoint_id: String,
    source_node: String,
    target_node: String,
    volume_id: String,
    rel_path: String,
    file_id: i64,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    request: Request,
    version: i64,
    writer_epoch: i64,
    flush_id: String,
    size_bytes: u64,
    chunk_size: u64,
    chunk_count: u32,
    manifest_sha256: String,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    manifest: Manifest,
    receipt_id: String,
    target_epoch: i64,
    target_tick: i64,
}

// Only an authenticated, non-redirecting transport may supply this response.
// peer is the independently verified SAN identity, never an echoed JSON field.
pub(super) struct Response {
    pub peer: String,
    pub status: u16,
    pub body: Vec<u8>,
}

pub(super) trait Verifier {
    async fn post(&self, target: &str, path: &str, pinned: &[u8]) -> Result<Response, String>;
}

// Provisioned out of band by the trusted adapter for this specific node.
// Never construct from VM JSON or the untrusted SAN URL in a heartbeat.
// The shared peer key alone is not node authentication.
pub(super) struct Target {
    pub node: String,
    pub origin: reqwest::Url,
    pub node_root: reqwest::Certificate,
    pub peer_key: reqwest::header::HeaderValue,
}

const MAX_BODY: usize = 64 * 1024;
impl Verifier for Target {
    async fn post(&self, target: &str, path: &str, pinned: &[u8]) -> Result<Response, String> {
        use std::time::Duration;
        let mut url = self.origin.clone();
        if self.node != target
            || target.is_empty()
            || path != VERIFY
            || url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || self.peer_key.as_bytes().iter().all(u8::is_ascii_whitespace)
        {
            return Err("Missing authenticated CoreSAN target binding".into());
        }
        url.set_path(VERIFY);
        let mut key = self.peer_key.clone();
        key.set_sensitive(true);
        let unavailable = |_: reqwest::Error| "CoreSAN verification unavailable".to_string();
        let http = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .tls_built_in_root_certs(false)
            .add_root_certificate(self.node_root.clone())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(unavailable)?;
        let mut reply = http
            .post(url)
            .header("X-CoreSAN-Secret", key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(pinned.to_vec())
            .send()
            .await
            .map_err(unavailable)?;
        let status = reply.status().as_u16();
        if status != 200 {
            return Err(format!("CoreSAN verification rejected (HTTP {status})"));
        }
        let mut body = Vec::new();
        while let Some(bytes) = reply.chunk().await.map_err(unavailable)? {
            if bytes.len() > MAX_BODY - body.len() {
                return Err("Oversized CoreSAN receipt".into());
            }
            body.extend_from_slice(&bytes);
        }
        Ok(Response {
            peer: self.node.clone(),
            status,
            body,
        })
    }
}

fn parse(body: &[u8]) -> Result<Receipt, String> {
    // Check object shape separately: derived Serde structs also accept arrays.
    // Decode the original bytes so duplicate fields are never collapsed.
    if body.len() > MAX_BODY {
        return Err("Oversized CoreSAN receipt".into());
    }
    let invalid = || "Malformed CoreSAN v1 receipt".to_string();
    let shape: serde_json::Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    if !shape["manifest"]["request"].is_object() {
        return Err(invalid());
    }
    serde_json::from_slice(body).map_err(|_| invalid())
}

fn uuid_v4(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| {
        id.get_version_num() == 4
            && id.get_variant() == uuid::Variant::RFC4122
            && id.to_string() == value
    })
}

impl Receipt {
    fn check(
        &self,
        permit: &Permit<'_>,
        checkpoint: &str,
        slot: usize,
        disk: &DiskPoint,
    ) -> Result<(), String> {
        let m = &self.manifest;
        let r = &m.request;
        if m.format != 1
            || !uuid_v4(&self.receipt_id)
            || !uuid_v4(&m.flush_id)
            || self.target_epoch < 0
            || self.target_tick < 0
            || m.writer_epoch <= 0
            || m.version <= 0
            || m.size_bytes == 0
            || m.chunk_size == 0
            || m.size_bytes.div_ceil(m.chunk_size) != u64::from(m.chunk_count)
            || m.manifest_sha256.len() != 64
            || !m
                .manifest_sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
        {
            return Err("Invalid CoreSAN receipt format, generation or layout".into());
        }
        // File IDs are supplied by the independently verified UDS binding.
        // CoreSAN itself also recomputes the ID from volume and relative path.
        if r.checkpoint_id != checkpoint
            || checkpoint.trim().is_empty()
            || checkpoint.len() > 256
            || r.source_node != permit.source_storage_node()
            || r.target_node != permit.storage_node()
            || r.source_node == r.target_node
            || r.volume_id != disk.volume
            || r.file_id < 0
            || r.file_id.to_string() != disk.file
            || !permit.covers(slot, &disk.volume, &disk.file)
            || permit.coresan_rel_path(slot) != Some(r.rel_path.as_str())
            || r.rel_path != disk.rel_path
            || r.rel_path.len() > 4096
            || r.rel_path.contains('\0')
            || r.rel_path.split('/').any(|p| matches!(p, "" | "." | ".."))
        {
            return Err("CoreSAN receipt bound to wrong checkpoint, node or disk".into());
        }
        // CoreSAN file version and local writer epoch are not the checkpoint
        // sequence or the cluster-wide fencing epoch.
        if m.version != disk.file_version
            || m.writer_epoch != disk.local_epoch
            || m.flush_id != disk.flush_id
            || m.manifest_sha256 != disk.chunk_manifest
            || m.size_bytes != disk.size_bytes
            || m.chunk_size != disk.chunk_size
        {
            return Err("CoreSAN receipt does not match the checkpoint flush".into());
        }
        Ok(())
    }
}

// Only this module can turn a paused restore into a reverified restore.
pub(super) struct Verified(PausedRestore);

impl Verified {
    pub(super) fn paused(&self) -> &PausedRestore {
        &self.0
    }
}
pub(super) async fn verify_all(
    permit: &Permit<'_>,
    restore: PausedRestore,
    verifier: &impl Verifier,
) -> Result<Verified, String> {
    if restore.disks.is_empty() {
        return Err("Missing pinned CoreSAN receipts".into());
    }
    let mut slots = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut flushes = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut pins = Vec::new();
    for (slot, disk) in &restore.disks {
        let receipt = parse(&disk.pinned_receipt)?;
        receipt.check(permit, &restore.manifest, *slot, disk)?;
        if !files.insert(receipt.manifest.request.file_id)
            || !slots.insert(*slot)
            || !ids.insert(receipt.receipt_id.clone())
            || !flushes.insert(receipt.manifest.flush_id.clone())
            || !paths.insert((&disk.volume, &disk.rel_path))
        {
            return Err("Reused CoreSAN receipt, flush or disk path".into());
        }
        pins.push(receipt);
    }
    for ((_, disk), pin) in restore.disks.iter().zip(pins) {
        permit.check_live(Instant::now())?;
        let reply = verifier
            .post(permit.storage_node(), VERIFY, &disk.pinned_receipt)
            .await?;
        permit.check_live(Instant::now())?;
        if reply.status != 200 || reply.peer != permit.storage_node() || parse(&reply.body)? != pin
        {
            return Err("Target did not verify the exact pinned CoreSAN receipt".into());
        }
    }
    Ok(Verified(restore))
}

#[cfg(test)]
pub(super) fn test_disk(slot: usize) -> DiskPoint {
    use serde_json::json;
    let file = super::fencing::test_file_id(slot);
    let rel_path = format!("disk-{slot}");
    let digest = format!("{:064x}", slot + 1);
    let flush_id = super::fencing::test_flush(slot);
    let receipt = json!({
        "manifest":{"format":1,"request":{
            "checkpoint_id":"checkpoint","source_node":"a","target_node":"b",
            "volume_id":super::fencing::TEST_VOLUME,"rel_path":rel_path,"file_id":file
        },"version":17,"writer_epoch":31,"flush_id":flush_id,
            "size_bytes":4097,"chunk_size":4096,"chunk_count":2,"manifest_sha256":digest},
        "receipt_id":Uuid::new_v4().to_string(),"target_epoch":0,"target_tick":0
    });
    DiskPoint {
        volume: super::fencing::TEST_VOLUME.into(),
        file: file.to_string(),
        rel_path,
        file_version: 17,
        local_epoch: 31,
        flush_id,
        size_bytes: 4097,
        chunk_size: 4096,
        chunk_manifest: digest,
        generation: 9,
        pinned_receipt: serde_json::to_vec(&receipt).unwrap(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn rejects_missing_extra_duplicate_positional_and_invalid_numeric_fields() {
        let bytes = test_disk(0).pinned_receipt;
        let mut value: Value = serde_json::from_slice(&bytes).unwrap();
        let raw = String::from_utf8(bytes).unwrap();
        for bad in [
            raw.replace("\"target_tick\":0", "\"target_tick\":0,\"target_tick\":0"),
            raw.replace("\"version\":17", "\"version\":17,\"version\":17"),
            raw.replace("\"version\":17", "\"version\":17.0"),
            raw.replace("\"target_epoch\":0", "\"target_epoch\":9223372036854775808"),
            raw.replace("\"format\":1", "\"format\":1,\"approved\":true"),
            raw.replace("\"volume_id\":", "\"extra\":1,\"volume_id\":"),
        ] {
            assert!(parse(bad.as_bytes()).is_err());
        }
        value.as_object_mut().unwrap().remove("receipt_id");
        assert!(parse(&serde_json::to_vec(&value).unwrap()).is_err());
        assert!(
            parse(&serde_json::to_vec(&json!([value["manifest"], "fake", 0, 0])).unwrap()).is_err()
        );
        assert!(parse(&vec![b' '; MAX_BODY + 1]).is_err());
    }
}
