//! Read existing CoreSAN UDS sessions while the provider holds ColdUdsCapture.
//! A source observation alone confers no writer or migration authority.
use reqwest::{header::HeaderValue, redirect::Policy, Client, StatusCode};
use std::{net::SocketAddr, time::Duration};
use vmm_core::cluster::{ColdSanIdentity, ColdSanOpen};

const DEADLINE: Duration = Duration::from_secs(2);
const MAX_BODY: usize = 32 * 1024;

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
        if !(1..=6).contains(&slots.len()) {
            return Err("Invalid CoreSAN capture size".into());
        }
        for (i, slot) in slots.iter().enumerate() {
            if slots[..i].iter().any(|other| {
                other.slot == slot.slot
                    || (other.volume_id == slot.volume_id
                        && (other.file_id == slot.file_id || other.rel_path == slot.rel_path))
            }) {
                return Err(format!("CoreSAN {:?}: duplicate slot or disk", slot.slot));
            }
        }
        tokio::time::timeout(DEADLINE, async {
            let mut opens = Vec::with_capacity(slots.len());
            let mut sessions = std::collections::HashSet::new();
            let mut flushes = std::collections::HashSet::new();
            for slot in slots {
                let error = |reason: &str| format!("CoreSAN {:?}: {reason}", slot.slot);
                let response = send(self.request(slot).map_err(error)?)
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

    fn request(&self, slot: &ColdSanIdentity) -> Result<reqwest::Request, &'static str> {
        let volume = uuid::Uuid::parse_str(&slot.volume_id).map_err(|_| "Invalid volume UUID")?;
        if volume.is_nil() || volume.to_string() != slot.volume_id || slot.file_id <= 0 {
            return Err("Invalid CoreSAN disk identity");
        }
        self.client
            .get(format!(
                "http://{}/api/replication/v1/open-disks/{volume}/{}",
                self.address, slot.file_id
            ))
            .header("X-CoreSAN-Secret", self.secret.clone())
            .build()
            .map_err(|_| "Invalid local OPEN request")
    }

    async fn decode(
        &self,
        slot: &ColdSanIdentity,
        mut response: reqwest::Response,
    ) -> Result<(ColdSanOpen, uuid::Uuid), &'static str> {
        match response.status() {
            StatusCode::OK => {}
            StatusCode::CONFLICT => return Err("No matching live OPEN with current FLUSH"),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err("Local OPEN authentication rejected")
            }
            _ => return Err("Unexpected local OPEN response status"),
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Incomplete OPEN response")?
        {
            if chunk.len() > MAX_BODY - body.len() {
                return Err("Oversized OPEN response");
            }
            body.extend_from_slice(&chunk);
        }
        // A positional array can deserialize as a Serde struct but is not
        // an OPEN response. Preserve the original bytes for duplicate checks.
        if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err("Invalid OPEN response shape");
        }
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
