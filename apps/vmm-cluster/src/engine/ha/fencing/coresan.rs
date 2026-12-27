//! Input is captured before host loss and pinned by the authority. Never
//! reopen a disk to reconstruct a lost FLUSH. Target resolution must not open
//! a writer before verification. Only the authenticated adapter supplies this.
use super::Binding;
use vmm_core::cluster::{ColdImageSlot, ColdSanIdentity, ColdSanOpen};

pub(super) struct Evidence {
    pub pinned: ColdSanIdentity,
    source: ColdSanIdentity,
    target: ColdSanIdentity,
    process: u32,
    pub(super) opened: ColdSanOpen,
    // Same-session response at the final barrier, including the exact FLUSH.
    barrier: Vec<u8>,
}

#[derive(serde::Deserialize)]
pub(super) struct Flush {
    pub version: i64,
    pub writer_epoch: i64,
    pub flush_id: String,
    pub session_id: String,
}

impl Evidence {
    pub(super) fn check(&self, binding: &Binding, node: &str) -> Result<Flush, String> {
        ColdImageSlot::Disk(binding.slot).compare_coresan(
            &binding.image,
            &self.pinned,
            &self.source,
            &self.target,
        )?;
        if binding.domain != self.pinned.volume_id
            || binding.file != self.pinned.file_id.to_string()
        {
            return Err("CoreSAN writer domain or file differs from OPEN".into());
        }
        self.opened.check_source(&self.source, node, self.process)?;
        if self.barrier.len() > 65536
            || self.barrier.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{')
        {
            return Err("Invalid CoreSAN OPEN response".into());
        }
        let latest: ColdSanOpen =
            serde_json::from_slice(&self.barrier).map_err(|_| "Invalid CoreSAN OPEN")?;
        self.opened.recheck(&latest)?;
        serde_json::from_slice(&self.barrier).map_err(|_| "Missing CoreSAN FLUSH".into())
    }
}

#[cfg(test)]
pub(super) fn fixture(slot: usize, volume: &str) -> Evidence {
    let pinned = ColdSanIdentity {
        slot: ColdImageSlot::Disk(slot),
        volume_id: volume.into(),
        rel_path: format!("disk-{slot}"),
        file_id: super::test_file_id(slot),
        size_bytes: 4097,
        uds_socket: Some(format!("/run/vmm-san/{volume}.sock")),
    };
    let barrier = serde_json::to_vec(&serde_json::json!({
        "format":1,"transport":"coresan-uds","node_id":"a","volume_id":volume,
        "file_id":pinned.file_id.to_string(),"rel_path":pinned.rel_path,
        "local_instance_id":uuid::Uuid::new_v4(),"session_id":uuid::Uuid::new_v4(),
        "client_pid":42,"version":17,"writer_epoch":31,"flush_id":super::test_flush(slot)
    }))
    .unwrap();
    Evidence {
        source: pinned.clone(),
        target: pinned.clone(),
        pinned,
        process: 42,
        opened: serde_json::from_slice(&barrier).unwrap(),
        barrier,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mount_fallback_or_recreated_disk_invalidates_open() {
        let config = serde_json::json!({"disk_images":["/vmm/san/demo/disk-0"]});
        let request = super::super::tests::attempt(&config);
        let now = std::time::Instant::now();
        for field in [
            "local_instance_id",
            "session_id",
            "flush_id",
            "client_pid",
            "transport",
            "version",
            "writer_epoch",
            "file_id",
            "rel_path",
            "node_id",
            "volume_id",
        ] {
            let mut proof = super::super::fixture(&request, now);
            let san = &mut proof.bindings[0].san;
            let mut body: serde_json::Value = serde_json::from_slice(&san.barrier).unwrap();
            body[field] = if body[field].is_number() {
                999.into()
            } else {
                uuid::Uuid::new_v4().to_string().into()
            };
            san.barrier = serde_json::to_vec(&body).unwrap();
            assert!(
                super::super::authorize(&request, proof, now).is_err(),
                "{field}"
            );
        }
        for change in [
            |e: &mut Evidence| e.target.uds_socket = None,
            |e: &mut Evidence| e.source.uds_socket = None,
            |e: &mut Evidence| e.target.file_id += 1,
            |e: &mut Evidence| e.process += 1,
        ] {
            let mut proof = super::super::fixture(&request, now);
            change(&mut proof.bindings[0].san);
            assert!(super::super::authorize(&request, proof, now).is_err());
        }
    }
}
