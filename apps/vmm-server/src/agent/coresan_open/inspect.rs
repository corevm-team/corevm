//! One local, read-only snapshot before destination VERIFY. No OPEN or lease.
use super::{ColdSanIdentity, LocalOpenReader, DEADLINE};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use vmm_core::cluster::ColdSanImage;
use vmm_core::san_disk::{
    InspectPath, InspectReply, InspectRequest, SanCommand, SanRequestHeader, SanResponseHeader,
    INSPECT_LIMIT, REQUEST_MAGIC, RESPONSE_MAGIC,
};

const DIR: &str = "/run/vmm-san";
const IO: &str = "CoreSAN inventory transport failed";
const INVALID: &str = "Invalid CoreSAN inventory response";

fn check_peer(stream: &UnixStream, expected_pid: i32, uid: u32) -> Result<(), &'static str> {
    let peer = stream.peer_cred().map_err(|_| IO)?;
    if expected_pid <= 0 || peer.pid() != Some(expected_pid) || peer.uid() != uid {
        return Err("Unexpected local CoreSAN process");
    }
    Ok(())
}

async fn inspect(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    request: &InspectRequest,
) -> Result<InspectReply, &'static str> {
    let body = serde_json::to_vec(request).map_err(|_| INVALID)?;
    if body.len() > INSPECT_LIMIT {
        return Err("CoreSAN inventory request too large");
    }
    let header = SanRequestHeader {
        magic: REQUEST_MAGIC,
        cmd: SanCommand::Inspect as u32,
        file_id: 0,
        offset: 0,
        size: body.len() as u32,
        flags: 0,
    };
    stream.write_all(&header.to_bytes()).await.map_err(|_| IO)?;
    stream.write_all(&body).await.map_err(|_| IO)?;
    let mut raw = [0; SanResponseHeader::SIZE];
    stream.read_exact(&mut raw).await.map_err(|_| IO)?;
    let h = SanResponseHeader::from_bytes(&raw);
    if h.magic != RESPONSE_MAGIC
        || !h.is_ok()
        || h.reserved != 0
        || !(1..=INSPECT_LIMIT).contains(&(h.size as usize))
    {
        return Err(INVALID);
    }
    let mut bytes = vec![0; h.size as usize];
    stream.read_exact(&mut bytes).await.map_err(|_| IO)?;
    // Inspect is one frame on a dedicated connection. Reject trailing data.
    if stream.read(&mut [0]).await.map_err(|_| IO)? != 0 {
        return Err(INVALID);
    }
    let reply: InspectReply = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if serde_json::to_vec(&reply).map_err(|_| INVALID)? != bytes
        || reply.disks.len() != request.disks.len()
        || reply
            .disks
            .iter()
            .zip(&request.disks)
            .any(|(actual, wanted)| {
                actual.volume_id != wanted.volume_id || actual.rel_path != wanted.rel_path
            })
    {
        return Err(INVALID);
    }
    Ok(reply)
}

impl LocalOpenReader {
    /// The caller must pin the PID independently through the local supervisor.
    /// The request identifies files only. Sizes and IDs are read on this node.
    pub(crate) async fn inspect_target(
        &self,
        expected_node: &str,
        expected_pid: i32,
        images: &[ColdSanImage],
        pinned: &[ColdSanIdentity],
    ) -> Result<Vec<ColdSanIdentity>, String> {
        Self::check_slots(pinned)?;
        if expected_node != self.node || expected_pid <= 0 || images.len() != pinned.len() {
            return Err("Invalid local CoreSAN target".into());
        }
        let mut disks = Vec::with_capacity(images.len());
        let mut sockets = Vec::with_capacity(images.len());
        for (image, pin) in images.iter().zip(pinned) {
            Self::check_file(pin)?;
            let (_, rel) = image.slot.split(&image.path)?;
            if image.slot != pin.slot || image.volume_id != pin.volume_id || rel != pin.rel_path {
                return Err("Changed CoreSAN target inventory".into());
            }
            disks.push(InspectPath {
                volume_id: image.volume_id.clone(),
                rel_path: rel.into(),
            });
            sockets.push(Path::new(DIR).join(format!("{}.sock", image.volume_id)));
        }
        tokio::time::timeout(DEADLINE, async {
            // SAFETY: geteuid has no preconditions or arguments.
            let uid = unsafe { libc::geteuid() };
            let dir = tokio::fs::symlink_metadata(DIR).await.map_err(|_| IO)?;
            if !dir.is_dir() || dir.uid() != uid || dir.mode() & 0o022 != 0 {
                return Err("Untrusted CoreSAN socket directory".into());
            }
            let mut first = None;
            for (i, path) in sockets.iter().enumerate() {
                if sockets[..i].contains(path) {
                    continue;
                }
                let meta = tokio::fs::symlink_metadata(path).await.map_err(|_| IO)?;
                if !meta.file_type().is_socket() || meta.uid() != uid {
                    return Err("Invalid local CoreSAN listener".into());
                }
                let stream = UnixStream::connect(path).await.map_err(|_| IO)?;
                check_peer(&stream, expected_pid, uid)?;
                // Check the daemon on every volume. Only one socket gets the batch.
                if i == 0 {
                    first = Some(stream);
                }
            }
            let mut stream = first.ok_or(IO)?;
            let reply = inspect(&mut stream, &InspectRequest { disks }).await?;
            self.bind_inventory(expected_node, images, pinned, &sockets, &reply)
        })
        .await
        .map_err(|_| "CoreSAN target inventory deadline exceeded".to_owned())?
    }

    fn bind_inventory(
        &self,
        expected_node: &str,
        images: &[ColdSanImage],
        pinned: &[ColdSanIdentity],
        sockets: &[PathBuf],
        reply: &InspectReply,
    ) -> Result<Vec<ColdSanIdentity>, String> {
        if reply.disks.len() != sockets.len() {
            return Err(INVALID.into());
        }
        let measured: Vec<_> = reply
            .disks
            .iter()
            .zip(sockets)
            .map(|(disk, socket)| super::LocalTargetDisk {
                node_id: &reply.node_id,
                volume_id: &disk.volume_id,
                rel_path: &disk.rel_path,
                file_id: disk.file_id,
                size_bytes: disk.size_bytes,
                socket,
            })
            .collect();
        self.check_target_slots(expected_node, images, pinned, &measured)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;
    use vmm_core::san_disk::InspectedDisk;

    #[tokio::test]
    async fn pin_pid_and_uid_before_sending_a_path() {
        let (stream, _other) = UnixStream::pair().unwrap();
        let peer = stream.peer_cred().unwrap();
        let pid = i32::try_from(std::process::id()).unwrap();
        assert!(check_peer(&stream, pid, peer.uid()).is_ok());
        assert!(check_peer(&stream, pid + 1, peer.uid()).is_err());
        assert!(check_peer(&stream, pid, peer.uid() ^ 1).is_err());
        assert!(check_peer(&stream, 0, peer.uid()).is_err());
    }

    #[tokio::test]
    async fn inspect_rejects_bad_frames_and_out_of_order_results() {
        let query = InspectRequest {
            disks: ["a", "b"]
                .map(|p| InspectPath {
                    volume_id: "volume".into(),
                    rel_path: p.into(),
                })
                .into(),
        };
        let mut reply = InspectReply {
            node_id: "target".into(),
            disks: ["a", "b"]
                .into_iter()
                .enumerate()
                .map(|(i, p)| InspectedDisk {
                    volume_id: "volume".into(),
                    rel_path: p.into(),
                    file_id: i as i64 + 1,
                    size_bytes: 4096,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&reply).unwrap();
        reply.disks.reverse();
        for case in [
            "valid", "size", "magic", "reserved", "failed", "short", "extra", "order", "missing",
            "array",
        ] {
            let (mut client, mut server) = duplex(1024);
            let mut payload = match case {
                "order" => serde_json::to_vec(&reply).unwrap(),
                "missing" => serde_json::to_vec(&InspectReply {
                    node_id: "target".into(),
                    disks: vec![],
                })
                .unwrap(),
                "array" => serde_json::to_vec(&("target", &reply.disks)).unwrap(),
                _ => bytes.clone(),
            };
            let mut h = SanResponseHeader::ok(payload.len() as u32);
            match case {
                "size" => h.size = INSPECT_LIMIT as u32 + 1,
                "magic" => h.magic = 0,
                "reserved" => h.reserved = 1,
                "failed" => h.status = 3,
                "short" => {
                    payload.pop();
                }
                "extra" => payload.push(0),
                _ => {}
            }
            server.write_all(&h.to_bytes()).await.unwrap();
            server.write_all(&payload).await.unwrap();
            server.shutdown().await.unwrap();
            let result = inspect(&mut client, &query).await;
            assert_eq!(result.is_ok(), case == "valid", "{case}");
            let mut header = [0; SanRequestHeader::SIZE];
            server.read_exact(&mut header).await.unwrap();
            let request = SanRequestHeader::from_bytes(&header);
            assert!(request.magic == REQUEST_MAGIC && request.cmd == 6);
            assert!(request.file_id == 0 && request.flags == 0 && request.offset == 0);
            let mut sent = vec![0; request.size as usize];
            server.read_exact(&mut sent).await.unwrap();
            assert_eq!(sent, serde_json::to_vec(&query).unwrap());
        }
    }
}
