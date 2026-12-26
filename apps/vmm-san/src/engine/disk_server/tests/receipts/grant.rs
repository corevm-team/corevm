//! Exercise the migration and HA wire contract using the two live UDS
//! writers and the independently read target database of the receipt test.
use super::*;
use vmm_core::cluster::{
    ColdImageSlot, ColdSanGrant, ColdSanIdentity, ColdSanImage, ColdSanOpen, ColdSanProof,
};

fn resolve(state: &CoreSanState, slot: ColdImageSlot, path: &str) -> ColdSanIdentity {
    state
        .db
        .read()
        .query_row(
            "SELECT f.id,f.size_bytes,f.volume_id,f.rel_path FROM file_map f
         JOIN volumes v ON f.volume_id=v.id WHERE v.name='test' AND f.rel_path=?1",
            [path],
            |r| {
                let volume_id: String = r.get(2)?;
                Ok(ColdSanIdentity {
                    slot,
                    uds_socket: Some(format!("/run/vmm-san/{volume_id}.sock")),
                    volume_id,
                    file_id: r.get(0)?,
                    size_bytes: r.get(1)?,
                    rel_path: r.get(3)?,
                })
            },
        )
        .unwrap()
}

pub(super) async fn check(
    src: &Arc<CoreSanState>,
    dst: &CoreSanState,
    target: &Server,
    checkpoint_id: &str,
    evidence: [(&str, &Value, &Value); 2],
) {
    let mut images = Vec::new();
    let mut slots = Vec::new();
    for (index, (path, opened, receipt)) in evidence.into_iter().enumerate() {
        let slot = ColdImageSlot::Disk(index);
        let source = resolve(src, slot, path);
        let pinned = ColdSanIdentity {
            slot,
            volume_id: "v".into(),
            rel_path: path.into(),
            file_id: chunk::deterministic_file_id("v", path),
            size_bytes: 8,
            uds_socket: Some("/run/vmm-san/v.sock".into()),
        };
        let source_open: ColdSanOpen = serde_json::from_value(opened.clone()).unwrap();
        let response = target.post("verify", receipt).await.unwrap();
        source_open
            .recheck(&super::capture::proof(src, source.file_id).await.unwrap())
            .unwrap();
        images.push(ColdSanImage {
            slot,
            path: format!("/vmm/san/test/{path}"),
            volume_id: "v".into(),
        });
        slots.push(ColdSanProof {
            source_open,
            source_pid: std::process::id(),
            confirmed: serde_json::from_value(receipt.clone()).unwrap(),
            verified: serde_json::from_value(response).unwrap(),
            pinned,
            source,
            target: resolve(dst, slot, path),
        });
    }
    let grant = ColdSanGrant {
        checkpoint_id: checkpoint_id.into(),
        task: "task".into(),
        vm: "vm".into(),
        source: "host-a".into(),
        target: "host-b".into(),
        san_nodes: (src.node_id.clone(), dst.node_id.clone()),
        slots,
    };
    let verify = |g: &ColdSanGrant| g.verify("task", "vm", "host-a", "host-b", &images);
    verify(&grant).unwrap();
    let mut mixed = grant.clone();
    mixed.slots[0].verified = grant.slots[1].verified.clone();
    assert!(verify(&mixed).is_err());
    // A matching pair of real receipts still belongs to the other disk.
    mixed.slots[0].confirmed = grant.slots[1].confirmed.clone();
    assert!(verify(&mixed).is_err());
    let mut changed = grant.clone();
    changed.slots[1].source_open = grant.slots[0].source_open.clone();
    assert!(verify(&changed).is_err());
}
