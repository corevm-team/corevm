//! Local CoreSAN observations only. Neither an existing source OPEN nor
//! a verified target receipt confers writer or migration authority.
use reqwest::{header::HeaderValue, redirect::Policy, Client, StatusCode};
use std::{net::SocketAddr, time::Duration};
use vmm_core::cluster::{ColdSanIdentity, ColdSanOpen, ColdSanReceipt};

const DEADLINE: Duration = Duration::from_secs(2);
const MAX_BODY: usize = 32 * 1024;

mod inspect;

/// Supplied only by the trusted local provider, never decoded from a command
/// or receipt. The socket path comes from local backend resolution.
#[derive(Clone, Copy)]
pub(crate) struct LocalTargetDisk<'a> {
    pub node_id: &'a str,
    pub volume_id: &'a str,
    pub rel_path: &'a str,
    pub file_id: i64,
    pub size_bytes: u64,
    pub socket: &'a std::path::Path,
}

pub(crate) struct LocalOpenReader {
    client: Client,
    address: SocketAddr,
    node: String,
    secret: HeaderValue,
}

impl LocalOpenReader {
    /// All parameters must come from trusted local service configuration.
    /// Never accept an endpoint, credential or expected node from a VM request.
    pub(crate) fn new(address: SocketAddr, node: &str, secret: &str) -> Result<Self, &'static str> {
        if !address.ip().is_loopback() || address.port() == 0 {
            return Err("CoreSAN OPEN requires a local loopback endpoint");
        }
        if node.trim().is_empty()
            || node.trim() != node
            || secret.trim().is_empty()
            || secret.trim() != secret
        {
            return Err("Missing or invalid local CoreSAN configuration");
        }
        let mut secret = HeaderValue::from_str(secret).map_err(|_| "Invalid CoreSAN credential")?;
        secret.set_sensitive(true);
        let client = Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0)
            .redirect(Policy::none())
            .build()
            .map_err(|_| "Cannot initialize local CoreSAN reader")?;
        Ok(Self {
            client,
            address,
            node: node.into(),
            secret,
        })
    }

    /// Keep capture order and discard all observations if any slot fails.
    /// The deadline covers the entire batch, including response bodies.
    pub(crate) async fn read_slots(
        &self,
        slots: &[ColdSanIdentity],
    ) -> Result<Vec<ColdSanOpen>, String> {
        self.read_with(slots, |request| self.client.execute(request))
            .await
    }

    async fn read_with<F>(
        &self,
        slots: &[ColdSanIdentity],
        mut send: impl FnMut(reqwest::Request) -> F,
    ) -> Result<Vec<ColdSanOpen>, String>
    where
        F: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        Self::check_slots(slots)?;
        tokio::time::timeout(DEADLINE, async {
            // Build every request first so a malformed late slot cannot
            // cause even a partial read of the source sessions.
            let mut requests = Vec::with_capacity(slots.len());
            for slot in slots {
                let request = self
                    .request(slot)
                    .map_err(|e| format!("CoreSAN {:?}: {e}", slot.slot))?;
                requests.push(request);
            }
            let mut opens = Vec::with_capacity(slots.len());
            let mut sessions = std::collections::HashSet::new();
            let mut flushes = std::collections::HashSet::new();
            for (slot, request) in slots.iter().zip(requests) {
                let error = |reason: &str| format!("CoreSAN {:?}: {reason}", slot.slot);
                let response = send(request)
                    .await
                    .map_err(|_| error("Local OPEN query failed"))?;
                let (open, session) = self.decode(slot, response).await.map_err(error)?;
                if !sessions.insert(session) || !flushes.insert(open.flush_uuid().map_err(error)?) {
                    return Err(error("Reused OPEN session or FLUSH"));
                }
                opens.push(open);
            }
            Ok(opens)
        })
        .await
        .map_err(|_| "CoreSAN OPEN deadline exceeded".to_owned())?
    }

    fn check_slots(slots: &[ColdSanIdentity]) -> Result<(), String> {
        // Native AHCI reserves port 1 for the ISO. Disk indices 0..5 map
        // to ports 0, 2, 3, 4, 5 in the paused capture.
        const DISK_PORTS: usize = 5;
        if !(1..=DISK_PORTS + 1).contains(&slots.len()) {
            return Err("Invalid CoreSAN capture size".into());
        }
        for (i, slot) in slots.iter().enumerate() {
            if matches!(slot.slot, vmm_core::cluster::ColdImageSlot::Disk(index) if index >= DISK_PORTS)
            {
                return Err(format!(
                    "CoreSAN {:?}: invalid native AHCI disk index",
                    slot.slot
                ));
            }
            if slots[..i].iter().any(|other| {
                other.slot == slot.slot
                    || (other.volume_id == slot.volume_id
                        && (other.file_id == slot.file_id || other.rel_path == slot.rel_path))
            }) {
                return Err(format!("CoreSAN {:?}: duplicate slot or disk", slot.slot));
            }
        }
        vmm_core::cluster::ColdImageSlot::check_order(slots.iter().map(|slot| slot.slot))
    }

    /// Compare complete captures against the same pinned inventory before a
    /// second CONFIRM. Checkpoint and receipt freshness still require verify_drain.
    pub(crate) fn check_drained_opens(
        &self,
        slots: &[ColdSanIdentity],
        prior: &[ColdSanOpen],
        latest: &[ColdSanOpen],
    ) -> Result<(), String> {
        let old_flushes = self.check_confirm_opens(slots, prior)?;
        self.check_confirm_opens(slots, latest)?;
        for ((slot, old), new) in slots.iter().zip(prior).zip(latest) {
            let error = |reason: &str| format!("CoreSAN {:?}: {reason}", slot.slot);
            old.after_drain(new).map_err(error)?;
            if old_flushes.contains(&new.flush_uuid().map_err(error)?) {
                return Err(error("Reused CoreSAN FLUSH from another slot"));
            }
        }
        Ok(())
    }

    fn check_confirm_opens(
        &self,
        slots: &[ColdSanIdentity],
        opens: &[ColdSanOpen],
    ) -> Result<std::collections::HashSet<uuid::Uuid>, String> {
        Self::check_slots(slots)?;
        if opens.len() != slots.len() {
            return Err("Incomplete CoreSAN OPEN list".into());
        }
        let mut sessions = std::collections::HashSet::new();
        let mut flushes = std::collections::HashSet::new();
        for (slot, open) in slots.iter().zip(opens) {
            let error = |reason: &str| format!("CoreSAN {:?}: {reason}", slot.slot);
            Self::check_file(slot).map_err(error)?;
            open.check_confirmable(slot, &self.node, std::process::id())
                .map_err(error)?;
            if !sessions.insert(open.session_uuid().map_err(error)?)
                || !flushes.insert(open.flush_uuid().map_err(error)?)
            {
                return Err(error("Reused OPEN session or FLUSH"));
            }
        }
        Ok(flushes)
    }

    /// Confirm only a complete, trusted local capture. A failed batch may have
    /// sealed individual receipts remotely. Never retry it or grant authority here.
    pub(crate) async fn confirm_slots(
        &self,
        target: &str,
        checkpoint: &str,
        slots: &[ColdSanIdentity],
        opens: &[ColdSanOpen],
    ) -> Result<Vec<ColdSanReceipt>, String> {
        self.confirm_with(target, checkpoint, slots, opens, |req| {
            self.client.execute(req)
        })
        .await
    }

    async fn confirm_with<F>(
        &self,
        target: &str,
        checkpoint: &str,
        slots: &[ColdSanIdentity],
        opens: &[ColdSanOpen],
        mut send: impl FnMut(reqwest::Request) -> F,
    ) -> Result<Vec<ColdSanReceipt>, String>
    where
        F: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        self.check_confirm_opens(slots, opens)?;
        if self.node == target
            || [&self.node[..], target, checkpoint].into_iter().any(|id| {
                !uuid::Uuid::parse_str(id).is_ok_and(|v| !v.is_nil() && v.to_string() == id)
            })
        {
            return Err("Invalid CoreSAN confirm nodes or checkpoint".into());
        }
        tokio::time::timeout(DEADLINE, async {
            let mut requests = Vec::with_capacity(slots.len());
            for slot in slots {
                let error = |reason: &str| format!("CoreSAN {:?}: {reason}", slot.slot);
                let request = self
                    .client
                    .post(format!(
                        "http://{}/api/replication/v1/confirm",
                        self.address
                    ))
                    .header("X-CoreSAN-Secret", self.secret.clone())
                    .json(&serde_json::json!({
                        "checkpoint_id":checkpoint,"source_node":self.node,"target_node":target,
                        "volume_id":slot.volume_id,"rel_path":slot.rel_path,"file_id":slot.file_id
                    }))
                    .build()
                    .map_err(|_| error("Invalid local confirm request"))?;
                requests.push(request);
            }

            let mut confirmed = Vec::with_capacity(slots.len());
            let mut ids = std::collections::HashSet::new();
            for ((slot, open), request) in slots.iter().zip(opens).zip(requests) {
                let error = |reason: &str| format!("CoreSAN {:?}: {reason}", slot.slot);
                let response = send(request)
                    .await
                    .map_err(|_| error("Local confirm query failed"))?;
                if response.status() != StatusCode::OK {
                    return Err(error("Source did not confirm the pinned OPEN"));
                }
                let receipt = Self::receipt_body(response).await.map_err(error)?;
                let (id, _) = receipt
                    .check_target(slot, &self.node, target, checkpoint)
                    .map_err(error)?;
                if !receipt.matches_open_generation(open) || !ids.insert(id) {
                    return Err(error("Changed OPEN generation or reused receipt"));
                }
                confirmed.push(receipt);
            }
            Ok(confirmed)
        })
        .await
        .map_err(|_| "CoreSAN confirm deadline exceeded".to_owned())?
    }

    async fn receipt_body(response: reqwest::Response) -> Result<ColdSanReceipt, &'static str> {
        let body = Self::object_body(response).await?;
        let invalid = "Invalid or changed CoreSAN target receipt";
        // Typed decoding rejects duplicate keys, shape comparison rejects positional arrays.
        let receipt: ColdSanReceipt = serde_json::from_slice(&body).map_err(|_| invalid)?;
        if serde_json::from_slice::<serde_json::Value>(&body).map_err(|_| invalid)?
            != serde_json::to_value(&receipt).map_err(|_| invalid)?
        {
            return Err(invalid);
        }
        Ok(receipt)
    }

    /// Bind independent target measurements before VERIFY or OPEN. A socket
    /// filesystem entry alone cannot establish peer identity or writer rights.
    pub(crate) fn check_target_slots(
        &self,
        expected_node: &str,
        images: &[vmm_core::cluster::ColdSanImage],
        pinned: &[ColdSanIdentity],
        measured: &[LocalTargetDisk<'_>],
    ) -> Result<Vec<ColdSanIdentity>, String> {
        self.target_slots_with(expected_node, images, pinned, measured, |path| {
            std::fs::symlink_metadata(path)
        })
    }

    fn target_slots_with(
        &self,
        expected_node: &str,
        images: &[vmm_core::cluster::ColdSanImage],
        pinned: &[ColdSanIdentity],
        measured: &[LocalTargetDisk<'_>],
        stat: impl Fn(&std::path::Path) -> std::io::Result<std::fs::Metadata>,
    ) -> Result<Vec<ColdSanIdentity>, String> {
        use std::os::unix::fs::FileTypeExt;
        if expected_node != self.node
            || !uuid::Uuid::parse_str(expected_node)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == expected_node)
        {
            return Err("Wrong local CoreSAN target node".into());
        }
        Self::check_slots(pinned)?;
        if images.len() != pinned.len() || measured.len() != pinned.len() {
            return Err("Incomplete or unexpected CoreSAN target inventory".into());
        }
        let mut targets = Vec::with_capacity(images.len());
        for ((image, pin), disk) in images.iter().zip(pinned).zip(measured) {
            let error = |why: &str| format!("CoreSAN {:?}: {why}", image.slot);
            let (_, rel) = image.slot.split(&image.path)?;
            if disk.node_id != expected_node
                || disk.volume_id != image.volume_id
                || disk.rel_path != rel
            {
                return Err(error("Local target node, volume or path differs"));
            }
            let target = ColdSanIdentity {
                slot: image.slot,
                volume_id: disk.volume_id.into(),
                rel_path: disk.rel_path.into(),
                file_id: disk.file_id,
                size_bytes: disk.size_bytes,
                uds_socket: disk.socket.to_str().map(str::to_owned),
            };
            Self::check_file(&target).map_err(error)?;
            if &target != pin {
                return Err(error("Local target differs from reserved slot"));
            }
            targets.push(target);
        }
        // Only inspect paths after validating the whole batch. Never connect.
        for (target, disk) in targets.iter().zip(measured) {
            if !stat(disk.socket).is_ok_and(|m| m.file_type().is_socket()) {
                return Err(format!(
                    "CoreSAN {:?}: missing or invalid local target socket",
                    target.slot
                ));
            }
        }
        Ok(targets)
    }

    /// The trusted provider supplies the original slot order and the matching
    /// /confirm responses. No target session or new receipt is created here.
    pub(crate) async fn verify_slots(
        &self,
        source: &str,
        checkpoint: &str,
        slots: &[ColdSanIdentity],
        confirmed: &[ColdSanReceipt],
    ) -> Result<Vec<ColdSanReceipt>, String> {
        self.verify_with(source, checkpoint, slots, confirmed, |req| {
            self.client.execute(req)
        })
        .await
    }

    async fn verify_with<F>(
        &self,
        source: &str,
        checkpoint: &str,
        slots: &[ColdSanIdentity],
        confirmed: &[ColdSanReceipt],
        mut send: impl FnMut(reqwest::Request) -> F,
    ) -> Result<Vec<ColdSanReceipt>, String>
    where
        F: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        Self::check_slots(slots)?;
        if confirmed.len() != slots.len() {
            return Err("Incomplete CoreSAN receipt list".into());
        }
        let mut receipts = std::collections::HashSet::new();
        let mut flushes = std::collections::HashSet::new();
        for (slot, pinned) in slots.iter().zip(confirmed) {
            let (id, flush) = pinned
                .check_target(slot, source, &self.node, checkpoint)
                .map_err(|e| format!("CoreSAN {:?}: {e}", slot.slot))?;
            if !receipts.insert(id) || !flushes.insert(flush) {
                return Err(format!("CoreSAN {:?}: reused receipt or FLUSH", slot.slot));
            }
        }

        tokio::time::timeout(DEADLINE, async {
            let mut verified = Vec::with_capacity(slots.len());
            for (slot, pinned) in slots.iter().zip(confirmed) {
                let error = |reason: &str| format!("CoreSAN {:?}: {reason}", slot.slot);
                let request = self
                    .client
                    .post(format!("http://{}/api/replication/v1/verify", self.address))
                    .header("X-CoreSAN-Secret", self.secret.clone())
                    .json(pinned)
                    .build()
                    .map_err(|_| error("Invalid local verify request"))?;
                let response = send(request)
                    .await
                    .map_err(|_| error("Local verify query failed"))?;
                if response.status() != StatusCode::OK {
                    return Err(error("Target did not verify the pinned receipt"));
                }
                let current = Self::receipt_body(response).await.map_err(error)?;
                if &current != pinned {
                    return Err(error("Invalid or changed CoreSAN target receipt"));
                }
                verified.push(current);
            }
            Ok(verified)
        })
        .await
        .map_err(|_| "CoreSAN verify deadline exceeded".to_owned())?
    }

    fn check_file(slot: &ColdSanIdentity) -> Result<uuid::Uuid, &'static str> {
        slot.check_backend()?;
        let volume = uuid::Uuid::parse_str(&slot.volume_id).map_err(|_| "Invalid volume UUID")?;
        if volume.is_nil() || volume.to_string() != slot.volume_id || slot.file_id <= 0 {
            return Err("Invalid CoreSAN disk identity");
        }
        Ok(volume)
    }

    fn request(&self, slot: &ColdSanIdentity) -> Result<reqwest::Request, &'static str> {
        let volume = Self::check_file(slot)?;
        self.client
            .get(format!(
                "http://{}/api/replication/v1/open-disks/{volume}/{}",
                self.address, slot.file_id
            ))
            .header("X-CoreSAN-Secret", self.secret.clone())
            .build()
            .map_err(|_| "Invalid local OPEN request")
    }

    async fn object_body(mut response: reqwest::Response) -> Result<Vec<u8>, &'static str> {
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Incomplete CoreSAN response")?
        {
            if chunk.len() > MAX_BODY - body.len() {
                return Err("Oversized CoreSAN response");
            }
            body.extend_from_slice(&chunk);
        }
        // A positional array can deserialize as a Serde struct but is not
        // a CoreSAN response. Preserve the original bytes for duplicate checks.
        if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err("Invalid CoreSAN response shape");
        }
        Ok(body)
    }

    async fn decode(
        &self,
        slot: &ColdSanIdentity,
        response: reqwest::Response,
    ) -> Result<(ColdSanOpen, uuid::Uuid), &'static str> {
        match response.status() {
            StatusCode::OK => {}
            StatusCode::CONFLICT => return Err("No matching live OPEN with current FLUSH"),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err("Local OPEN authentication rejected")
            }
            _ => return Err("Unexpected local OPEN response status"),
        }
        let body = Self::object_body(response).await?;
        let open: ColdSanOpen =
            serde_json::from_slice(&body).map_err(|_| "Invalid OPEN or missing FLUSH")?;
        open.check_source(slot, &self.node, std::process::id())?;
        let session = open.session_uuid()?;
        Ok((open, session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use uuid::Uuid;
    use vmm_core::cluster::ColdImageSlot;

    fn reader() -> LocalOpenReader {
        LocalOpenReader::new(
            "127.0.0.1:8081".parse().unwrap(),
            "local",
            &Uuid::new_v4().to_string(),
        )
        .unwrap()
    }

    fn disk(index: usize) -> ColdSanIdentity {
        let volume_id = "11223344-1122-4334-8112-123456789012".to_owned();
        ColdSanIdentity {
            slot: ColdImageSlot::Disk(index),
            uds_socket: Some(format!("/run/vmm-san/{volume_id}.sock")),
            volume_id,
            file_id: 42 + index as i64,
            rel_path: format!("vm/disk-{index}"),
            size_bytes: 4096,
        }
    }

    fn proof(slot: &ColdSanIdentity) -> Value {
        json!({
            "format":1, "transport":"coresan-uds", "node_id":"local",
            "volume_id":slot.volume_id,"file_id":slot.file_id.to_string(),"rel_path":slot.rel_path,
            "local_instance_id":Uuid::new_v4(),"session_id":Uuid::new_v4(),
            "client_pid":std::process::id(),"version":3,"writer_epoch":1,"flush_id":Uuid::new_v4()
        })
    }

    fn reply(status: u16, body: impl Into<String>) -> reqwest::Response {
        axum::http::Response::builder()
            .status(status)
            .body(body.into())
            .unwrap()
            .into()
    }

    fn confirmed(slot: &ColdSanIdentity, checkpoint: &str) -> ColdSanReceipt {
        serde_json::from_value(json!({
            "manifest": {
                "format": 1,
                "request": {
                    "source_node":"source", "target_node":"local","checkpoint_id":checkpoint,
                    "volume_id":slot.volume_id,"file_id":slot.file_id,"rel_path":slot.rel_path
                },
                "version":3,"writer_epoch":1,"flush_id":Uuid::new_v4(),
                "size_bytes":slot.size_bytes,"chunk_size":4096,"chunk_count":1,
                "manifest_sha256":"ab".repeat(32)
            },
            "receipt_id":Uuid::new_v4(),"target_epoch":1,"target_tick":0
        }))
        .unwrap()
    }

    const SOURCE: &str = "31000000-0000-4000-8000-000000000001";
    const TARGET: &str = "31000000-0000-4000-8000-000000000002";

    fn target_fixture() -> (
        LocalOpenReader,
        [vmm_core::cluster::ColdSanImage; 2],
        [ColdSanIdentity; 2],
        [LocalTargetDisk<'static>; 2],
    ) {
        let reader = LocalOpenReader::new(
            "127.0.0.1:8081".parse().unwrap(),
            TARGET,
            &Uuid::new_v4().to_string(),
        )
        .unwrap();
        let pins = [disk(0), disk(2)];
        let images = pins.each_ref().map(|pin| vmm_core::cluster::ColdSanImage {
            slot: pin.slot,
            path: format!("/vmm/san/demo/{}", pin.rel_path),
            volume_id: pin.volume_id.clone(),
        });
        let first = LocalTargetDisk {
            node_id: TARGET,
            volume_id: "11223344-1122-4334-8112-123456789012",
            rel_path: "vm/disk-0",
            file_id: 42,
            size_bytes: 4096,
            socket: std::path::Path::new("/run/vmm-san/11223344-1122-4334-8112-123456789012.sock"),
        };
        let second = LocalTargetDisk {
            rel_path: "vm/disk-2",
            file_id: 44,
            ..first
        };
        (reader, images, pins, [first, second])
    }

    #[test]
    fn local_target_checks_node_and_every_measurement_before_socket_lookup() {
        let (reader, images, pins, measured) = target_fixture();
        let reject = |node: &str,
                      images: &[vmm_core::cluster::ColdSanImage],
                      pins: &[ColdSanIdentity],
                      disks: &[LocalTargetDisk<'_>]| {
            reader
                .target_slots_with(node, images, pins, disks, |_| {
                    panic!("Unexpected target socket lookup")
                })
                .unwrap_err()
        };
        reject(TARGET, &images, &pins, &measured[..1]);
        reject(TARGET, &images, &pins, &[measured[1], measured[0]]);
        reject(TARGET, &images, &pins, &[measured[0], measured[0]]);
        let mut foreign = measured;
        for disk in &mut foreign {
            disk.node_id = SOURCE;
        }
        reject(SOURCE, &images, &pins, &foreign);
        reject(TARGET, &images, &pins, &foreign);
        let mut swapped = images.clone();
        swapped.reverse();
        reject(TARGET, &swapped, &pins, &measured);
        let mut wrong_pin = pins.clone();
        wrong_pin[1].size_bytes += 1;
        reject(TARGET, &images, &wrong_pin, &measured);
        let last = measured[1];
        for bad in [
            LocalTargetDisk {
                node_id: SOURCE,
                ..last
            },
            LocalTargetDisk {
                volume_id: SOURCE,
                ..last
            },
            LocalTargetDisk {
                rel_path: "vm/other",
                ..last
            },
            LocalTargetDisk {
                file_id: 42,
                ..last
            },
            LocalTargetDisk {
                size_bytes: 4097,
                ..last
            },
            LocalTargetDisk {
                socket: std::path::Path::new(""),
                ..last
            },
            LocalTargetDisk {
                socket: std::path::Path::new("/run/vmm-san/other.sock"),
                ..last
            },
        ] {
            assert!(reject(TARGET, &images, &pins, &[measured[0], bad]).contains("Disk(2)"));
        }
    }

    #[test]
    fn local_target_requires_socket_for_every_slot_without_connecting() {
        use std::{cell::Cell, fs::File, os::fd::OwnedFd, os::unix::net::UnixStream};
        let (reader, images, pins, measured) = target_fixture();
        // Anonymous socket pair supplies real socket metadata without a listener.
        let (socket, _peer) = UnixStream::pair().unwrap();
        let file = File::from(OwnedFd::from(socket));
        for mode in ["ok", "missing", "regular"] {
            let calls = Cell::new(0);
            let result = reader.target_slots_with(TARGET, &images, &pins, &measured, |path| {
                let i = calls.get();
                assert_eq!(path, measured[i].socket);
                calls.set(i + 1);
                match (i, mode) {
                    (1, "missing") => Err(std::io::ErrorKind::NotFound.into()),
                    (1, "regular") => std::fs::metadata(std::env::current_exe()?),
                    _ => file.metadata(),
                }
            });
            assert_eq!(calls.get(), 2);
            if mode == "ok" {
                assert_eq!(result.unwrap(), pins);
            } else {
                assert!(result.unwrap_err().contains("Disk(2)"));
            }
        }
    }

    fn confirm_pair() -> (
        LocalOpenReader,
        String,
        [ColdSanIdentity; 2],
        [ColdSanOpen; 2],
        [Value; 2],
    ) {
        let reader = LocalOpenReader::new(
            "127.0.0.1:8081".parse().unwrap(),
            SOURCE,
            &Uuid::new_v4().to_string(),
        )
        .unwrap();
        let checkpoint = Uuid::new_v4().to_string();
        let slots = [disk(0), disk(2)];
        let mut responses = slots
            .each_ref()
            .map(|slot| serde_json::to_value(confirmed(slot, &checkpoint)).unwrap());
        let opens = [0, 1].map(|i| {
            let mut observed = proof(&slots[i]);
            observed["node_id"] = json!(SOURCE);
            let manifest = &mut responses[i]["manifest"];
            manifest["request"]["source_node"] = json!(SOURCE);
            manifest["request"]["target_node"] = json!(TARGET);
            manifest["flush_id"] = observed["flush_id"].clone();
            serde_json::from_value(observed).unwrap()
        });
        (reader, checkpoint, slots, opens, responses)
    }

    fn drained_pair(prior: &[ColdSanOpen; 2]) -> [ColdSanOpen; 2] {
        let mut next = serde_json::to_value(prior).unwrap();
        // One disk advanced, the clean disk still needs a fresh FLUSH.
        next[0]["version"] = json!(4);
        for i in 0..2 {
            next[i]["flush_id"] = json!(Uuid::new_v4());
        }
        serde_json::from_value(next).unwrap()
    }

    #[test]
    fn local_drain_rejects_another_slots_previous_flush_before_confirm() {
        let (reader, _, slots, prior, _) = confirm_pair();
        let latest = drained_pair(&prior);
        reader.check_drained_opens(&slots, &prior, &latest).unwrap();
        let mut moved = serde_json::to_value(&latest).unwrap();
        moved[1]["flush_id"] = json!(prior[0].flush_uuid().unwrap().simple().to_string());
        let moved: [ColdSanOpen; 2] = serde_json::from_value(moved).unwrap();
        // Both individual transitions and the new batch alone are valid.
        for (old, new) in prior.iter().zip(&moved) {
            old.after_drain(new).unwrap();
        }
        reader.check_confirm_opens(&slots, &moved).unwrap();
        let error = reader
            .check_drained_opens(&slots, &prior, &moved)
            .unwrap_err();
        assert!(error.contains("Disk(2)") && error.contains("another slot"));
    }

    #[test]
    fn local_drain_requires_local_pid_even_if_both_lists_agree() {
        let (reader, _, slots, prior, _) = confirm_pair();
        let mut other = serde_json::to_value(&prior).unwrap();
        other[1]["client_pid"] = json!(std::process::id() + 1);
        let other: [ColdSanOpen; 2] = serde_json::from_value(other).unwrap();
        let latest = drained_pair(&other);
        other[1].after_drain(&latest[1]).unwrap();
        assert!(reader
            .check_drained_opens(&slots, &other, &latest)
            .unwrap_err()
            .contains("Disk(2)"));
        assert!(reader.check_drained_opens(&slots, &prior, &latest).is_err());
    }

    #[test]
    fn local_drain_requires_two_complete_ordered_original_sessions() {
        let (reader, _, slots, prior, _) = confirm_pair();
        let latest = drained_pair(&prior);
        let check = |old: &[ColdSanOpen], new: &[ColdSanOpen]| {
            assert!(reader.check_drained_opens(&slots, old, new).is_err());
        };
        check(&prior[..1], &latest);
        check(&prior, &latest[..1]);
        check(&prior, &[latest[1].clone(), latest[0].clone()]);
        check(&prior, &[latest[0].clone(), prior[1].clone()]);
        for (field, value) in [
            ("session_id", json!(Uuid::new_v4())),
            ("local_instance_id", json!(Uuid::new_v4())),
            ("writer_epoch", json!(2)),
            ("version", json!(2)),
            ("node_id", json!(TARGET)),
            ("flush_id", json!(latest[0].flush_uuid().unwrap())),
        ] {
            let mut bad = serde_json::to_value(&latest).unwrap();
            bad[1][field] = value;
            let bad: [ColdSanOpen; 2] = serde_json::from_value(bad).unwrap();
            check(&prior, &bad);
        }
    }

    #[tokio::test]
    async fn local_confirm_posts_once_per_open_and_discards_first_on_second_conflict() {
        let (reader, checkpoint, slots, opens, responses) = confirm_pair();
        for status in [200, 409, 307, 201] {
            let mut calls = 0;
            let result = reader
                .confirm_with(TARGET, &checkpoint, &slots, &opens, |req| {
                    let i = calls;
                    calls += 1;
                    assert_eq!(req.method(), reqwest::Method::POST);
                    assert_eq!(
                        req.url().as_str(),
                        "http://127.0.0.1:8081/api/replication/v1/confirm"
                    );
                    assert!(req.headers()["X-CoreSAN-Secret"].is_sensitive());
                    assert_eq!(req.headers()["X-CoreSAN-Secret"], reader.secret);
                    assert_eq!(req.headers()["content-type"], "application/json");
                    assert_eq!(
                        serde_json::from_slice::<Value>(req.body().unwrap().as_bytes().unwrap())
                            .unwrap(),
                        responses[i]["manifest"]["request"]
                    );
                    std::future::ready(Ok(reply(
                        if i == 0 { 200 } else { status },
                        responses[i].to_string(),
                    )))
                })
                .await;
            assert_eq!(calls, 2);
            if status == 200 {
                assert_eq!(
                    serde_json::to_value(result.unwrap()).unwrap(),
                    json!(responses)
                );
            } else {
                assert!(result.unwrap_err().contains("Disk(2)"));
            }
        }
    }

    #[tokio::test]
    async fn local_confirm_validates_every_open_before_dispatch() {
        let (reader, checkpoint, slots, opens, _) = confirm_pair();
        let check =
            async |target: &str, id: &str, slots: &[ColdSanIdentity], opens: &[ColdSanOpen]| {
                let result = reader
                    .confirm_with(
                        target,
                        id,
                        slots,
                        opens,
                        |_| -> std::future::Ready<reqwest::Result<reqwest::Response>> {
                            panic!("Unexpected confirm request")
                        },
                    )
                    .await;
                assert!(result.is_err());
            };
        check(SOURCE, &checkpoint, &slots, &opens).await;
        check("invalid", &checkpoint, &slots, &opens).await;
        check(TARGET, &Uuid::nil().to_string(), &slots, &opens).await;
        check(TARGET, &checkpoint, &slots, &opens[..1]).await;
        let mut reversed = opens.clone();
        reversed.reverse();
        check(TARGET, &checkpoint, &slots, &reversed).await;
        let mut reversed_slots = slots.clone();
        reversed_slots.reverse();
        check(TARGET, &checkpoint, &reversed_slots, &reversed).await;
        let mut bad = slots.clone();
        bad[1].uds_socket = None;
        check(TARGET, &checkpoint, &bad, &opens).await;
        let first = serde_json::to_value(&opens[0]).unwrap();
        for (key, value) in [
            ("node_id", json!(TARGET)),
            ("client_pid", json!(std::process::id() + 1)),
            ("version", json!(0)),
            ("writer_epoch", json!(0)),
            ("flush_id", json!(Uuid::nil())),
            (
                "session_id",
                json!(first["session_id"].as_str().unwrap().to_uppercase()),
            ),
            (
                "flush_id",
                json!(first["flush_id"].as_str().unwrap().to_uppercase()),
            ),
            ("local_instance_id", json!(Uuid::nil())),
            ("file_id", first["file_id"].clone()),
        ] {
            let mut changed = serde_json::to_value(&opens).unwrap();
            changed[1][key] = value;
            let bad: Vec<ColdSanOpen> = serde_json::from_value(changed).unwrap();
            check(TARGET, &checkpoint, &slots, &bad).await;
        }
    }

    #[tokio::test]
    async fn local_confirm_binds_reply_to_observed_generation_and_slot() {
        let (reader, checkpoint, slots, opens, responses) = confirm_pair();
        let mut bodies = vec![
            "{}".into(),
            "[]".into(),
            " ".repeat(MAX_BODY + 1),
            responses[0].to_string(),
        ];
        for (path, value) in [
            ("/manifest/version", json!(4)),
            ("/manifest/writer_epoch", json!(2)),
            ("/manifest/flush_id", json!(Uuid::new_v4())),
            ("/manifest/request/checkpoint_id", json!(Uuid::new_v4())),
            ("/manifest/request/target_node", json!(Uuid::new_v4())),
            ("/manifest/request/source_node", json!(Uuid::new_v4())),
            ("/manifest/request/file_id", json!(42)),
            ("/receipt_id", responses[0]["receipt_id"].clone()),
        ] {
            let mut changed = responses[1].clone();
            *changed.pointer_mut(path).unwrap() = value;
            bodies.push(changed.to_string());
        }
        for last in bodies {
            let mut replies = [responses[0].to_string(), last].into_iter();
            let result = reader
                .confirm_with(TARGET, &checkpoint, &slots, &opens, |_| {
                    std::future::ready(Ok(reply(200, replies.next().unwrap())))
                })
                .await;
            assert!(result.unwrap_err().contains("Disk(2)"));
            assert!(replies.next().is_none());
        }
    }

    #[tokio::test]
    async fn local_confirm_has_one_deadline_for_both_posts() {
        let (reader, checkpoint, slots, opens, responses) = confirm_pair();
        let mut calls = 0;
        let result = reader
            .confirm_with(TARGET, &checkpoint, &slots, &opens, |_| {
                let body = responses[calls].to_string();
                calls += 1;
                async move {
                    tokio::time::sleep(DEADLINE * 3 / 5).await;
                    Ok(reply(200, body))
                }
            })
            .await;
        assert_eq!(calls, 2);
        assert_eq!(result.unwrap_err(), "CoreSAN confirm deadline exceeded");
    }

    #[tokio::test]
    async fn local_confirm_stops_on_first_conflict_without_retry() {
        let (reader, checkpoint, slots, opens, responses) = confirm_pair();
        let mut calls = 0;
        let result = reader
            .confirm_with(TARGET, &checkpoint, &slots, &opens, |_| {
                calls += 1;
                std::future::ready(Ok(reply(409, responses[0].to_string())))
            })
            .await;
        assert_eq!(calls, 1);
        assert!(result.unwrap_err().contains("Disk(0)"));
    }

    #[tokio::test]
    async fn local_verify_posts_only_pinned_receipts_in_slot_order() {
        let reader = reader();
        let checkpoint = Uuid::new_v4().to_string();
        let mut iso = disk(3);
        iso.slot = ColdImageSlot::Iso;
        let slots = [disk(0), disk(2), iso];
        let pinned = slots.each_ref().map(|s| confirmed(s, &checkpoint));
        let mut calls = 0;
        let result = reader
            .verify_with("source", &checkpoint, &slots, &pinned, |req| {
                assert_eq!(req.method(), reqwest::Method::POST);
                assert_eq!(
                    req.url().as_str(),
                    "http://127.0.0.1:8081/api/replication/v1/verify"
                );
                assert_eq!(req.headers()["content-type"], "application/json");
                assert!(req.headers()["X-CoreSAN-Secret"].is_sensitive());
                assert_eq!(req.headers()["X-CoreSAN-Secret"], reader.secret);
                let expected = &pinned[calls];
                assert_eq!(
                    req.body().unwrap().as_bytes().unwrap(),
                    serde_json::to_vec(expected).unwrap()
                );
                calls += 1;
                std::future::ready(Ok(reply(
                    200,
                    serde_json::to_string_pretty(expected).unwrap(),
                )))
            })
            .await
            .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(result, pinned);

        // Whole pairs still match individually when both lists are permuted.
        for pair in [(0, 1), (1, 2)] {
            let mut reordered = slots.clone();
            let mut receipts = pinned.clone();
            reordered.swap(pair.0, pair.1);
            receipts.swap(pair.0, pair.1);
            let mut sent = 0;
            let result = reader
                .verify_with("source", &checkpoint, &reordered, &receipts, |_| {
                    sent += 1;
                    std::future::ready(Ok(reply(409, "")))
                })
                .await;
            assert_eq!(sent, 0, "{pair:?}");
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn local_verify_rejects_foreign_or_incomplete_pins_before_post() {
        let reader = reader();
        let checkpoint = Uuid::new_v4().to_string();
        let slots = [disk(0), disk(2)];
        let first = confirmed(&slots[0], &checkpoint);
        for case in [
            "target_node",
            "source_node",
            "checkpoint_id",
            "file_id",
            "rel_path",
            "missing",
            "reused",
            "swapped",
            "target_epoch",
            "target_tick",
            "version",
            "writer_epoch",
            "chunk_size",
            "chunk_count",
            "manifest_sha256",
        ] {
            let mut last = serde_json::to_value(confirmed(&slots[1], &checkpoint)).unwrap();
            let mut pins = vec![first.clone()];
            match case {
                "reused" => {
                    last["receipt_id"] = serde_json::to_value(&first).unwrap()["receipt_id"].clone()
                }
                "file_id" => last["manifest"]["request"][case] = json!(slots[0].file_id),
                "target_epoch" | "target_tick" => last[case] = json!(-1),
                "version" | "writer_epoch" | "chunk_size" | "chunk_count" => {
                    last["manifest"][case] = json!(0)
                }
                "manifest_sha256" => last["manifest"][case] = json!("AA".repeat(32)),
                "missing" | "swapped" => {}
                _ => last["manifest"]["request"][case] = json!("foreign"),
            }
            if case != "missing" {
                pins.push(serde_json::from_value(last).unwrap());
            }
            if case == "swapped" {
                pins.swap(0, 1);
            }
            let mut calls = 0;
            let result = reader
                .verify_with("source", &checkpoint, &slots, &pins, |_| {
                    calls += 1;
                    std::future::ready(Ok(reply(409, "")))
                })
                .await;
            assert!(result.is_err(), "{case}");
            assert_eq!(calls, 0, "{case}");
        }
    }

    #[tokio::test]
    async fn local_verify_stops_on_first_conflict_without_retry() {
        let reader = reader();
        let checkpoint = Uuid::new_v4().to_string();
        let slots = [disk(0), disk(2)];
        let pinned = slots.each_ref().map(|slot| confirmed(slot, &checkpoint));
        let mut calls = 0;
        let result = reader
            .verify_with("source", &checkpoint, &slots, &pinned, |req| {
                calls += 1;
                assert_eq!(
                    req.body().unwrap().as_bytes().unwrap(),
                    serde_json::to_vec(&pinned[0]).unwrap()
                );
                std::future::ready(Ok(reply(409, "missing or superseded receipt")))
            })
            .await;
        assert_eq!(calls, 1);
        assert!(result.unwrap_err().contains("Disk(0)"));
    }

    #[tokio::test]
    async fn local_verify_discards_batch_on_changed_or_invalid_last_reply() {
        let reader = reader();
        let checkpoint = Uuid::new_v4().to_string();
        let slots = [disk(0), disk(2)];
        let pinned = slots.each_ref().map(|s| confirmed(s, &checkpoint));
        let first = serde_json::to_string(&pinned[0]).unwrap();
        let last = serde_json::to_string(&pinned[1]).unwrap();
        let mut nested = serde_json::to_value(&pinned[1]).unwrap();
        let request = &nested["manifest"]["request"];
        let positional = [
            "checkpoint_id",
            "source_node",
            "target_node",
            "volume_id",
            "rel_path",
            "file_id",
        ]
        .map(|field| request[field].clone());
        nested["manifest"]["request"] = json!(positional);
        let object = serde_json::to_value(&pinned[1]).unwrap();
        let array = ["manifest", "receipt_id", "target_epoch", "target_tick"]
            .map(|field| object[field].clone());
        for (status, body) in [
            (201, last.clone()),
            (307, last.clone()),
            (409, last.clone()),
            (503, last.clone()),
            (200, first.clone()),
            (200, last.replace("local", "other")),
            (
                200,
                last.replace(r#""target_tick":0"#, r#""target_tick":1"#),
            ),
            (200, last.replacen('{', r#"{"target_tick":0,"#, 1)),
            (200, nested.to_string()),
            (200, json!(array).to_string()),
            (200, format!("{last}{}", " ".repeat(MAX_BODY))),
            (200, "{".into()),
        ] {
            let mut replies = [reply(200, first.clone()), reply(status, body)].into_iter();
            let result = reader
                .verify_with("source", &checkpoint, &slots, &pinned, |_| {
                    std::future::ready(Ok(replies.next().unwrap()))
                })
                .await;
            assert!(result.unwrap_err().contains("Disk(2)"));
            assert!(replies.next().is_none());
        }
    }

    #[tokio::test]
    async fn local_verify_shares_one_deadline_for_all_slots() {
        let reader = reader();
        let checkpoint = Uuid::new_v4().to_string();
        let slots = [disk(0), disk(2)];
        let pinned = slots.each_ref().map(|s| confirmed(s, &checkpoint));
        let mut calls = 0;
        let result = reader
            .verify_with("source", &checkpoint, &slots, &pinned, |_| {
                let body = serde_json::to_string(&pinned[calls]).unwrap();
                calls += 1;
                async move {
                    tokio::time::sleep(DEADLINE * 3 / 5).await;
                    Ok(reply(200, body))
                }
            })
            .await;
        assert_eq!(calls, 2);
        assert_eq!(result.unwrap_err(), "CoreSAN verify deadline exceeded");
    }

    #[tokio::test]
    async fn local_open_only_builds_authenticated_loopback_gets() {
        let secret = Uuid::new_v4().to_string();
        for address in ["0.0.0.0:80", "[::]:80", "192.0.2.1:80", "127.0.0.1:0"] {
            assert!(LocalOpenReader::new(address.parse().unwrap(), "local", &secret).is_err());
        }
        let address = "[::1]:8081".parse().unwrap();
        for invalid in ["", " ", "bad\r\nheader"] {
            assert!(LocalOpenReader::new(address, "local", invalid).is_err());
        }
        let reader = LocalOpenReader::new(address, "local", &secret).unwrap();
        let mut slot = disk(0);
        let req = reader.request(&slot).unwrap();
        assert_eq!(req.method(), reqwest::Method::GET);
        assert!(req.body().is_none());
        assert_eq!(
            req.url().as_str(),
            format!(
                "http://[::1]:8081/api/replication/v1/open-disks/{}/42",
                slot.volume_id
            )
        );
        let header = &req.headers()["X-CoreSAN-Secret"];
        assert!(header.is_sensitive());
        assert_eq!(header.as_bytes(), secret.as_bytes());
        slot.volume_id = "../other?redirect".into();
        assert!(reader.read_slots(&[slot]).await.is_err());
        assert!(reader.read_slots(&[]).await.is_err());
    }

    #[tokio::test]
    async fn local_open_binds_each_response_to_its_runtime_slot() {
        let reader = reader();
        let slots = [disk(0), disk(1)];
        for (i, slot) in slots.iter().enumerate() {
            let body = proof(slot);
            let (open, _) = reader
                .decode(slot, reply(200, body.to_string()))
                .await
                .unwrap();
            assert_eq!(serde_json::to_value(open).unwrap(), body);
            assert!(reader
                .decode(&slots[1 - i], reply(200, body.to_string()))
                .await
                .is_err());
            for (field, wrong) in [
                ("node_id", json!("foreign")),
                ("client_pid", json!(std::process::id() + 1)),
                ("rel_path", json!("vm/stale")),
                ("session_id", json!(Uuid::nil())),
                ("flush_id", json!(Uuid::nil())),
                ("transport", json!("local")),
            ] {
                let mut changed = body.clone();
                changed[field] = wrong;
                assert!(
                    reader
                        .decode(slot, reply(200, changed.to_string()))
                        .await
                        .is_err(),
                    "{field}"
                );
            }
        }
    }

    #[tokio::test]
    async fn local_open_rejects_missing_flush_and_invalid_replies() {
        let reader = reader();
        let slot = disk(0);
        let mut body = proof(&slot);
        for status in [204, 307, 401, 409, 503] {
            assert!(reader
                .decode(&slot, reply(status, body.to_string()))
                .await
                .is_err());
        }
        let positional = [
            "format",
            "transport",
            "node_id",
            "volume_id",
            "file_id",
            "rel_path",
            "local_instance_id",
            "session_id",
            "client_pid",
            "version",
            "writer_epoch",
            "flush_id",
        ]
        .map(|field| body[field].clone());
        let array = serde_json::to_string(&positional).unwrap();
        assert!(reader.decode(&slot, reply(200, array)).await.is_err());
        let oversized = format!("{}{}", body, " ".repeat(MAX_BODY));
        body.as_object_mut().unwrap().remove("flush_id");
        for invalid in [body.to_string(), "{".into(), oversized] {
            assert!(reader.decode(&slot, reply(200, invalid)).await.is_err());
        }
    }

    #[tokio::test]
    async fn local_open_rejects_bad_last_identity_before_any_get() {
        let reader = reader();
        for case in ["volume", "socket", "missing socket", "path", "size", "file"] {
            let mut last = disk(2);
            match case {
                "volume" => {
                    last.volume_id = "invalid".into();
                    last.uds_socket = Some("/run/vmm-san/invalid.sock".into());
                }
                "socket" => last.uds_socket = Some("/run/vmm-san/other.sock".into()),
                "missing socket" => last.uds_socket = None,
                "path" => last.rel_path = "vm/../disk-2".into(),
                "size" => last.size_bytes = 0,
                _ => last.file_id = 0,
            }
            let slots = [disk(0), last];
            let mut calls = 0;
            let result = reader
                .read_with(&slots, |_| {
                    let body = proof(&slots[calls]);
                    calls += 1;
                    std::future::ready(Ok(reply(200, body.to_string())))
                })
                .await;
            assert_eq!(calls, 0, "{case}");
            assert!(result.unwrap_err().contains("Disk(2)"), "{case}");
        }
    }

    #[tokio::test]
    async fn local_open_checks_native_ahci_capacity_before_queries() {
        let reader = reader();
        let mut slots: Vec<_> = (0..5).map(disk).collect();
        let mut iso = disk(6);
        iso.slot = ColdImageSlot::Iso;
        slots.push(iso);
        assert!(LocalOpenReader::check_slots(&slots).is_ok());

        let mut seventh = slots.clone();
        seventh.push(disk(5));
        slots[4] = disk(5);
        for invalid in [slots, seventh] {
            let mut calls = 0;
            let result = reader
                .read_with(&invalid, |_| {
                    calls += 1;
                    std::future::ready(Ok(reply(409, "")))
                })
                .await;
            assert!(result.is_err());
            assert_eq!(calls, 0);
        }
    }

    #[tokio::test]
    async fn local_open_requires_a_complete_distinct_batch() {
        let reader = reader();
        let slots = [disk(0), disk(2)];
        let first = proof(&slots[0]);
        let second = proof(&slots[1]);
        let mut duplicate = slots.clone();
        duplicate[1].slot = slots[0].slot;
        let result = reader
            .read_with(&duplicate, |_| {
                std::future::ready(Ok(reply(200, first.to_string())))
            })
            .await;
        assert!(result.unwrap_err().contains("duplicate slot"));
        for case in ["valid", "session_id", "flush_id", "unavailable"] {
            let mut last = second.clone();
            if matches!(case, "session_id" | "flush_id") {
                last[case] = json!(first[case]
                    .as_str()
                    .unwrap()
                    .replace('-', "")
                    .to_uppercase());
            }
            let mut replies = [
                reply(200, first.to_string()),
                reply(
                    if case == "unavailable" { 503 } else { 200 },
                    last.to_string(),
                ),
            ]
            .into_iter();
            let mut paths = Vec::new();
            let result = reader
                .read_with(&slots, |req| {
                    paths.push(req.url().path().to_owned());
                    std::future::ready(Ok(replies.next().unwrap()))
                })
                .await;
            assert_eq!(paths.len(), 2);
            assert!(paths[0].ends_with("/42") && paths[1].ends_with("/44"));
            if case == "valid" {
                assert_eq!(
                    serde_json::to_value(result.unwrap()).unwrap(),
                    json!([first, second])
                );
            } else {
                assert!(result.unwrap_err().contains("Disk(2)"), "{case}");
            }
        }
    }

    #[tokio::test]
    async fn local_open_shares_one_deadline_for_all_slots() {
        let reader = reader();
        let slots = [disk(0), disk(2)];
        let mut calls = 0;
        let result = reader
            .read_with(&slots, |_| {
                let body = proof(&slots[calls]);
                calls += 1;
                async move {
                    tokio::time::sleep(DEADLINE * 3 / 5).await;
                    Ok(reply(200, body.to_string()))
                }
            })
            .await;
        assert_eq!(calls, 2);
        assert_eq!(result.unwrap_err(), "CoreSAN OPEN deadline exceeded");
    }
}
