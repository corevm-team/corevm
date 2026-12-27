//! Status and health endpoints for CoreSAN.

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::Serialize;
use std::sync::Arc;
use crate::state::CoreSanState;

#[derive(Serialize)]
pub struct StatusResponse {
    pub running: bool,
    pub node_id: String,
    pub address: String,
    pub hostname: String,
    pub uptime_secs: u64,
    pub volumes: Vec<VolumeStatusSummary>,
    pub peer_count: u32,
    pub available_disks: u32,
    pub claimed_disks: u32,
    /// Total raw capacity of all claimed disks (sum, not RAID-corrected)
    pub storage_total_bytes: u64,
    /// Free space on all claimed disks (sum, not RAID-corrected)
    pub storage_free_bytes: u64,
    pub benchmark_summary: Option<BenchmarkSummary>,
    pub quorum_status: String,
    pub is_leader: bool,
}

#[derive(Serialize)]
pub struct VolumeStatusSummary {
    pub volume_id: String,
    pub volume_name: String,
    pub ftt: u32,
    pub local_raid: String,
    pub chunk_size_bytes: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub status: String,
    pub backend_count: u32,
    pub total_chunks: u64,
    pub synced_chunks: u64,
    pub stale_chunks: u64,
    pub protected_files: u64,
    pub degraded_files: u64,
}

#[derive(Serialize)]
pub struct BenchmarkSummary {
    pub avg_bandwidth_mbps: f64,
    pub avg_latency_us: f64,
    pub worst_peer: Option<String>,
    pub measured_at: String,
}

#[derive(Serialize)]
pub struct DashboardResponse {
    pub status: StatusResponse,
    pub total_capacity_bytes: u64,
    pub used_capacity_bytes: u64,
    pub total_files: u64,
    pub replication_pending: u64,
    pub integrity_errors: u64,
}

/// GET /api/status — full node status (used by vmm-server heartbeat).
pub async fn status(
    State(state): State<Arc<CoreSanState>>,
) -> Result<Json<StatusResponse>, StatusCode> {
    let mut db = state.db.read();
    let tx = db
        .transaction()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let (volumes, storage_total_bytes, storage_free_bytes) = query_volume_summaries(&tx)?;
    tx.commit().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(node_status(
        &state,
        &db,
        volumes,
        storage_total_bytes,
        storage_free_bytes,
    )))
}

fn node_status(
    state: &CoreSanState,
    db: &rusqlite::Connection,
    volumes: Vec<VolumeStatusSummary>,
    storage_total_bytes: u64,
    storage_free_bytes: u64,
) -> StatusResponse {
    let peer_count = state.peers.len() as u32;
    let benchmark_summary = query_benchmark_summary(db);
    // Count disks via discover_disks (now correctly reads claimed_disks table)
    let disks = crate::storage::disk::discover_disks(db);
    let available_disks = disks
        .iter()
        .filter(|d| {
            matches!(
                d.status,
                crate::storage::disk::DiskStatus::Available
                    | crate::storage::disk::DiskStatus::HasData { .. }
            )
        })
        .count() as u32;
    let claimed_disks = disks
        .iter()
        .filter(|d| matches!(d.status, crate::storage::disk::DiskStatus::Claimed { .. }))
        .count() as u32;

    let local_addr = format!(
        "http://{}:{}",
        crate::engine::discovery::get_local_ip_cached(),
        state.config.server.port
    );

    let quorum_status = format!("{:?}", *state.quorum_status.read().unwrap()).to_lowercase();
    let is_leader = state.is_leader.load(std::sync::atomic::Ordering::Relaxed);

    StatusResponse {
        running: true,
        node_id: state.node_id.clone(),
        address: local_addr,
        hostname: state.hostname.clone(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        volumes,
        peer_count,
        available_disks,
        claimed_disks,
        storage_total_bytes,
        storage_free_bytes,
        benchmark_summary,
        quorum_status,
        is_leader,
    }
}

/// GET /api/health — minimal health check.
pub async fn health() -> StatusCode {
    StatusCode::OK
}

/// GET /api/dashboard — aggregated dashboard data.
pub async fn dashboard(
    State(state): State<Arc<CoreSanState>>,
) -> Result<Json<DashboardResponse>, StatusCode> {
    let mut db = state.db.read();
    // Read pool capacity, redundancy and outstanding work from one snapshot.
    let tx = db
        .transaction()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let (volumes, storage_total_bytes, storage_free_bytes) = query_volume_summaries(&tx)?;
    let (total_files, replication_pending, integrity_errors) = dashboard_counts(&tx)?;
    tx.commit().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let total_capacity_bytes = checked_sum(volumes.iter().map(|v| v.total_bytes))?;
    let free_bytes = checked_sum(volumes.iter().map(|v| v.free_bytes))?;
    let used_capacity_bytes = total_capacity_bytes.saturating_sub(free_bytes);
    let status = node_status(
        &state,
        &db,
        volumes,
        storage_total_bytes,
        storage_free_bytes,
    );

    Ok(Json(DashboardResponse {
        status,
        total_capacity_bytes,
        used_capacity_bytes,
        total_files,
        replication_pending,
        integrity_errors,
    }))
}

fn dashboard_counts(db: &rusqlite::Connection) -> Result<(u64, u64, u64), StatusCode> {
    db.query_row(
        "SELECT (SELECT COUNT(*) FROM file_map),
                (SELECT COUNT(*) FROM chunk_replicas WHERE state != 'synced'),
                (SELECT COUNT(*) FROM integrity_log WHERE passed = 0)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn checked_sum(mut bytes: impl Iterator<Item = u64>) -> Result<u64, StatusCode> {
    bytes
        .try_fold(0u64, u64::checked_add)
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn query_volume_summaries(
    db: &rusqlite::Connection,
) -> Result<(Vec<VolumeStatusSummary>, u64, u64), StatusCode> {
    let db_error = |_| StatusCode::INTERNAL_SERVER_ERROR;
    // Use the same decoded pool for raw totals and per-volume RAID capacity.
    let backends = super::volumes::capacity_backends(db).map_err(db_error)?;
    let total_bytes = checked_sum(backends.iter().map(|b| b.0))?;
    let free_bytes = checked_sum(backends.iter().map(|b| b.1))?;
    let mut stmt = db.prepare(
        "SELECT id, name, ftt, local_raid, chunk_size_bytes, status FROM volumes"
    ).map_err(db_error)?;

    let rows = stmt.query_map([], |row| {
        let vol_id: String = row.get(0)?;
        let ftt: u32 = row.get(2)?;
        Ok((vol_id, row.get(1)?, ftt, row.get::<_, String>(3)?, row.get::<_, u64>(4)?,
            row.get::<_, String>(5)?))
    }).map_err(db_error)?;
    let mut volumes = Vec::new();
    for row in rows {
        let (vol_id, name, ftt, local_raid, chunk_size, status) = row.map_err(db_error)?;
        let (total, free) = super::volumes::compute_raid_capacity(&backends, &local_raid);
        let (total_chunks, synced_chunks, stale_chunks) = query_chunk_counts(db, &vol_id).map_err(db_error)?;
        let (protected_files, degraded_files) = query_protection_counts(db, &vol_id, ftt).map_err(db_error)?;
        volumes.push(VolumeStatusSummary {
            volume_id: vol_id,
            volume_name: name,
            ftt,
            local_raid,
            chunk_size_bytes: chunk_size,
            total_bytes: total,
            free_bytes: free,
            status,
            backend_count: backends.len() as u32,
            total_chunks,
            synced_chunks,
            stale_chunks,
            protected_files,
            degraded_files,
        });
    }
    Ok((volumes, total_bytes, free_bytes))
}

#[test]
fn heartbeat_uses_claimed_online_inventory_for_thin_volumes() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch(
        "INSERT INTO volumes(id,name,status) VALUES ('v','test','online');
         INSERT INTO file_map(id,volume_id,rel_path,size_bytes) VALUES (1,'v','sparse',1073741824);
         INSERT INTO backends(id,node_id,path,total_bytes,free_bytes,status,claimed_disk_id) VALUES
           ('root','local','unclaimed',1000,900,'online',''),
           ('old','local','offline',1000,900,'offline','old');"
    ).unwrap();
    let capacity = || {
        let v = query_volume_summaries(&db).unwrap().0.pop().unwrap();
        assert_eq!(v.total_chunks, 0);
        (v.backend_count, v.total_bytes, v.free_bytes)
    };
    assert_eq!(capacity(), (0, 0, 0));
    db.execute_batch(
        "INSERT INTO backends(id,node_id,path,total_bytes,free_bytes,claimed_disk_id) VALUES
           ('a','local','first',100,100,'a'), ('b','local','second',80,40,'b');"
    ).unwrap();
    for (raid, total, free) in [("stripe",180,140), ("mirror",80,40), ("stripe_mirror",90,70)] {
        db.execute("UPDATE volumes SET local_raid=?1", [raid]).unwrap();
        assert_eq!(capacity(), (2, total, free));
    }
}

fn query_benchmark_summary(db: &rusqlite::Connection) -> Option<BenchmarkSummary> {
    let row = db.query_row(
        "SELECT AVG(bandwidth_mbps), AVG(latency_us), MAX(measured_at)
         FROM benchmark_results
         WHERE measured_at > datetime('now', '-10 minutes')",
        [], |row| {
            Ok((
                row.get::<_, Option<f64>>(0)?,
                row.get::<_, Option<f64>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        },
    ).ok()?;

    let (avg_bw, avg_lat, measured_at) = row;
    let avg_bw = avg_bw?;
    let measured_at = measured_at?;

    // Find worst peer (highest latency)
    let worst_peer: Option<String> = db.query_row(
        "SELECT to_node_id FROM benchmark_results
         WHERE measured_at > datetime('now', '-10 minutes')
         ORDER BY latency_us DESC LIMIT 1",
        [], |row| row.get(0),
    ).ok();

    Some(BenchmarkSummary {
        avg_bandwidth_mbps: avg_bw,
        avg_latency_us: avg_lat.unwrap_or(0.0),
        worst_peer,
        measured_at,
    })
}

fn query_chunk_counts(db: &rusqlite::Connection, volume_id: &str) -> rusqlite::Result<(u64, u64, u64)> {
    let total: u64 = db.query_row(
        "SELECT COUNT(*) FROM file_chunks fc JOIN file_map fm ON fm.id = fc.file_id WHERE fm.volume_id = ?1",
        rusqlite::params![volume_id], |row| row.get(0),
    )?;

    let synced: u64 = db.query_row(
        "SELECT COUNT(DISTINCT fc.id) FROM file_chunks fc
         JOIN file_map fm ON fm.id = fc.file_id
         JOIN chunk_replicas cr ON cr.chunk_id = fc.id
         WHERE fm.volume_id = ?1 AND cr.state = 'synced'",
        rusqlite::params![volume_id], |row| row.get(0),
    )?;

    let stale: u64 = db.query_row(
        "SELECT COUNT(DISTINCT fc.id) FROM file_chunks fc
         JOIN file_map fm ON fm.id = fc.file_id
         JOIN chunk_replicas cr ON cr.chunk_id = fc.id
         WHERE fm.volume_id = ?1 AND cr.state IN ('stale', 'syncing')",
        rusqlite::params![volume_id], |row| row.get(0),
    )?;

    Ok((total, synced, stale))
}

fn query_protection_counts(db: &rusqlite::Connection, volume_id: &str, ftt: u32) -> rusqlite::Result<(u64, u64)> {
    if ftt == 0 {
        return Ok((0, 0));
    }

    let protected: u64 = db.query_row(
        "SELECT COUNT(*) FROM file_map fm
         WHERE fm.volume_id = ?1 AND fm.protection_status = 'protected'",
        rusqlite::params![volume_id], |row| row.get(0),
    )?;

    let degraded: u64 = db.query_row(
        "SELECT COUNT(*) FROM file_map fm
         WHERE fm.volume_id = ?1 AND fm.protection_status = 'degraded'",
        rusqlite::params![volume_id], |row| row.get(0),
    )?;

    Ok((protected, degraded))
}

// ── Network Configuration ────────────────────────────────────────────

#[derive(Serialize)]
pub struct NetworkConfigResponse {
    pub san_interface: String,
    pub san_ip: String,
    pub san_netmask: String,
    pub san_gateway: String,
    pub san_mtu: u32,
    pub san_teaming: String,
}

#[derive(Serialize)]
pub struct NetworkInterface {
    pub name: String,
    pub mac: String,
    pub ipv4: String,
    pub state: String,
    pub speed_mbps: Option<u32>,
    pub mtu: u32,
}

/// GET /api/network/config — current SAN network configuration.
pub async fn get_network_config(
    State(state): State<Arc<CoreSanState>>,
) -> Json<NetworkConfigResponse> {
    Json(NetworkConfigResponse {
        san_interface: state.config.network.san_interface.clone(),
        san_ip: state.config.network.san_ip.clone(),
        san_netmask: state.config.network.san_netmask.clone(),
        san_gateway: state.config.network.san_gateway.clone(),
        san_mtu: state.config.network.san_mtu,
        san_teaming: state.config.network.san_teaming.clone(),
    })
}

/// PUT /api/network/config — update SAN network configuration from cluster.
/// Used by vmm-cluster to push viSwitch SAN interface assignments.
pub async fn update_network_config(
    State(state): State<Arc<CoreSanState>>,
    axum::Json(body): axum::Json<UpdateNetworkConfigRequest>,
) -> axum::Json<serde_json::Value> {
    // Update in-memory config (state.config is read-only after load, so we log the change)
    // In production, this would persist to the TOML config file and trigger rebind.
    tracing::info!(
        "[san-network] Config update from cluster: interfaces={:?}, teaming={}, mtu={}",
        body.interfaces, body.teaming, body.mtu
    );

    // Write to config file for persistence across restarts
    let san_interface = body.interfaces.join(",");
    let san_ip = body.san_ip.as_deref().unwrap_or("");
    let san_netmask = body.san_netmask.as_deref().unwrap_or("");
    let san_gateway = body.san_gateway.as_deref().unwrap_or("");
    let config_updates = format!(
        "\n[network]\nsan_interface = \"{}\"\nsan_ip = \"{}\"\nsan_netmask = \"{}\"\nsan_gateway = \"{}\"\nsan_teaming = \"{}\"\nsan_mtu = {}\n",
        san_interface, san_ip, san_netmask, san_gateway, body.teaming, body.mtu
    );

    // Try to update the config file
    let config_path = state.config_path.as_ref().map(|p| p.as_path());
    if let Some(path) = config_path {
        if let Ok(mut content) = std::fs::read_to_string(path) {
            // Remove existing [network] section if present
            if let Some(start) = content.find("[network]") {
                let end = content[start + 9..].find("\n[")
                    .map(|e| start + 9 + e)
                    .unwrap_or(content.len());
                content.replace_range(start..end, "");
            }
            content.push_str(&config_updates);
            if let Err(e) = std::fs::write(path, &content) {
                tracing::warn!("[san-network] Failed to write config: {}", e);
            }
        }
    }

    axum::Json(serde_json::json!({"ok": true, "san_interface": san_interface}))
}

#[derive(serde::Deserialize)]
pub struct UpdateNetworkConfigRequest {
    /// List of interface names to bind SAN traffic to.
    pub interfaces: Vec<String>,
    /// Teaming policy: "none", "roundrobin", "failover".
    #[serde(default)]
    pub teaming: String,
    /// Static IP for SAN (optional — if empty, keep existing/DHCP).
    pub san_ip: Option<String>,
    /// Subnet mask (e.g. "/24" or "255.255.255.0").
    pub san_netmask: Option<String>,
    /// Gateway for SAN network.
    pub san_gateway: Option<String>,
    /// MTU for SAN traffic.
    #[serde(default)]
    pub mtu: u32,
}

/// GET /api/network/interfaces — list all network interfaces on this host.
pub async fn list_interfaces() -> Json<Vec<NetworkInterface>> {
    let interfaces = discover_interfaces();
    Json(interfaces)
}

fn discover_interfaces() -> Vec<NetworkInterface> {
    let sys_net = std::path::Path::new("/sys/class/net");
    let entries = match std::fs::read_dir(sys_net) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut result = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "lo" { continue; }

        let iface_path = sys_net.join(&name);

        let mac = std::fs::read_to_string(iface_path.join("address"))
            .map(|s| s.trim().to_string()).unwrap_or_default();

        let state = std::fs::read_to_string(iface_path.join("operstate"))
            .map(|s| s.trim().to_string()).unwrap_or_else(|_| "unknown".into());

        let mtu: u32 = std::fs::read_to_string(iface_path.join("mtu"))
            .ok().and_then(|s| s.trim().parse().ok()).unwrap_or(1500);

        let speed_mbps: Option<u32> = std::fs::read_to_string(iface_path.join("speed"))
            .ok().and_then(|s| s.trim().parse().ok());

        // Get IPv4 from ip command
        let ipv4 = std::process::Command::new("ip")
            .args(["-4", "-o", "addr", "show", &name])
            .output().ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.split_whitespace().nth(3).map(|ip| ip.to_string()))
            .unwrap_or_default();

        result.push(NetworkInterface {
            name, mac, ipv4, state, speed_mbps, mtu,
        });
    }

    result
}

#[test]
fn status_pool_read_failure_is_not_empty_capacity() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    let (volumes, total, free) = query_volume_summaries(&db).unwrap();
    assert!(volumes.is_empty());
    assert_eq!((total, free), (0, 0));
    db.execute_batch(
        "INSERT INTO backends(id,node_id,path,total_bytes,free_bytes,claimed_disk_id)
         VALUES('a','local','a',100,70,'a'),('b','local','b',200,-1,'b');",
    )
    .unwrap();
    assert!(matches!(
        query_volume_summaries(&db),
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    ));
    db.execute("UPDATE backends SET free_bytes=80 WHERE id='b'", [])
        .unwrap();
    let (_, total, free) = query_volume_summaries(&db).unwrap();
    assert_eq!((total, free), (300, 150));
    db.execute_batch("ALTER TABLE backends RENAME TO unavailable")
        .unwrap();
    assert!(matches!(
        query_volume_summaries(&db),
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    ));
}

#[test]
fn status_counter_read_errors_are_not_healthy_zeroes() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch("INSERT INTO volumes(id,name,status,ftt) VALUES('v','v','online',1);
        INSERT INTO file_map(id,volume_id,rel_path,protection_status) VALUES(1,'v','disk','degraded');
        INSERT INTO file_chunks(id,file_id,chunk_index,offset_bytes,size_bytes) VALUES(2,1,0,0,8);
        INSERT INTO chunk_replicas(chunk_id,node_id,backend_id,state) VALUES(2,'local','b','stale');").unwrap();
    let counts = || {
        query_volume_summaries(&db).map(|(mut volumes, _, _)| {
            let v = volumes.pop().unwrap();
            (
                v.total_chunks,
                v.synced_chunks,
                v.stale_chunks,
                v.protected_files,
                v.degraded_files,
            )
        })
    };
    let expected = Ok((1, 0, 1, 0, 1));
    assert_eq!(counts(), expected);
    db.execute_batch("CREATE TEMP VIEW chunk_replicas AS SELECT chunk_id,abs(-9223372036854775808) AS state FROM main.chunk_replicas").unwrap();
    let chunks = counts();
    db.execute_batch("DROP VIEW temp.chunk_replicas;
        CREATE TEMP VIEW file_map AS SELECT id,volume_id,abs(-9223372036854775808) AS protection_status FROM main.file_map").unwrap();
    let protection = counts();
    db.execute_batch("DROP VIEW temp.file_map").unwrap();
    assert_eq!(counts(), expected);
    assert_eq!(
        [chunks, protection],
        [Err(StatusCode::INTERNAL_SERVER_ERROR); 2]
    );
}

#[test]
fn dashboard_count_failure_never_reports_zero_pending_work() {
    for missing in ["integrity_log", "chunk_replicas", "file_map"] {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        assert_eq!(dashboard_counts(&db), Ok((0, 0, 0)));
        db.execute_batch(&format!("ALTER TABLE {missing} RENAME TO missing"))
            .unwrap();
        assert_eq!(
            dashboard_counts(&db),
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        );
    }
}
