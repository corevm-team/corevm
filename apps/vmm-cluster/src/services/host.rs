//! Host management service — registration, status tracking, maintenance mode.
//!
//! The cluster is the authority. Hosts are registered by the cluster admin,
//! and the cluster pushes configuration to them.

use rusqlite::Connection;
use serde::Serialize;

pub struct HostService;

#[derive(Debug, Serialize, Clone)]
pub struct HostInfo {
    pub id: String,
    pub hostname: String,
    pub address: String,
    pub cluster_id: String,
    pub cpu_model: String,
    pub cpu_cores: i32,
    pub cpu_threads: i32,
    pub total_ram_mb: i64,
    pub free_ram_mb: i64,
    pub cpu_usage_pct: f64,
    pub cpu_usage_valid: bool,
    pub hw_virtualization: bool,
    pub status: String,
    pub maintenance_mode: bool,
    pub connection_state: String,
    pub last_heartbeat: Option<String>,
    pub version: String,
    pub vm_count: i64,
    pub registered_at: String,
    // CoreSAN auto-discovery (populated via heartbeat)
    pub san_enabled: bool,
    pub san_node_id: String,
    pub san_address: String,
    pub san_volumes: i64,
    pub san_peers: i64,
}

impl HostService {
    pub fn list(db: &Connection) -> Result<Vec<HostInfo>, String> {
        let mut stmt = db.prepare(
            "SELECT h.id, h.hostname, h.address, h.cluster_id,
                    h.cpu_model, h.cpu_cores, h.cpu_threads, h.total_ram_mb,
                    h.free_ram_mb, h.cpu_usage_pct, h.hw_virtualization,
                    h.status, h.maintenance_mode, h.connection_state,
                    h.last_heartbeat, h.version, h.registered_at,
                    (SELECT COUNT(*) FROM vms v WHERE v.host_id = h.id) as vm_count,
                    h.san_enabled, h.san_node_id, h.san_address, h.san_volumes, h.san_peers,
                    CASE WHEN h.cpu_usage_valid=1 AND h.cpu_usage_pct BETWEEN 0 AND 100
                         AND h.connection_state='connected' AND h.status IN ('online','maintenance')
                         AND unixepoch()-unixepoch(h.last_heartbeat) BETWEEN 0 AND 30 THEN 1 ELSE 0 END
             FROM hosts h ORDER BY h.hostname"
        ).map_err(|e| e.to_string())?;

        let hosts = stmt.query_map([], |row| {
            Ok(HostInfo {
                id: row.get(0)?, hostname: row.get(1)?, address: row.get(2)?,
                cluster_id: row.get(3)?, cpu_model: row.get(4)?,
                cpu_cores: row.get(5)?, cpu_threads: row.get(6)?,
                total_ram_mb: row.get(7)?, free_ram_mb: row.get(8)?,
                cpu_usage_pct: row.get(9)?, hw_virtualization: row.get::<_, i32>(10)? != 0,
                status: row.get(11)?, maintenance_mode: row.get::<_, i32>(12)? != 0,
                connection_state: row.get(13)?, last_heartbeat: row.get(14)?,
                version: row.get(15)?, registered_at: row.get(16)?,
                vm_count: row.get(17)?,
                san_enabled: row.get::<_, i32>(18)? != 0,
                san_node_id: row.get(19)?,
                san_address: row.get(20)?,
                san_volumes: row.get(21)?,
                san_peers: row.get(22)?, cpu_usage_valid: row.get(23)?,
            })
        }).map_err(|e| e.to_string())?
        .filter_map(|r| r.ok()).collect();
        Ok(hosts)
    }

    pub fn get(db: &Connection, id: &str) -> Result<HostInfo, String> {
        db.query_row(
            "SELECT h.id, h.hostname, h.address, h.cluster_id,
                    h.cpu_model, h.cpu_cores, h.cpu_threads, h.total_ram_mb,
                    h.free_ram_mb, h.cpu_usage_pct, h.hw_virtualization,
                    h.status, h.maintenance_mode, h.connection_state,
                    h.last_heartbeat, h.version, h.registered_at,
                    (SELECT COUNT(*) FROM vms v WHERE v.host_id = h.id),
                    h.san_enabled, h.san_node_id, h.san_address, h.san_volumes, h.san_peers,
                    CASE WHEN h.cpu_usage_valid=1 AND h.cpu_usage_pct BETWEEN 0 AND 100
                         AND h.connection_state='connected' AND h.status IN ('online','maintenance')
                         AND unixepoch()-unixepoch(h.last_heartbeat) BETWEEN 0 AND 30 THEN 1 ELSE 0 END
             FROM hosts h WHERE h.id = ?1",
            rusqlite::params![id],
            |row| {
                Ok(HostInfo {
                    id: row.get(0)?, hostname: row.get(1)?, address: row.get(2)?,
                    cluster_id: row.get(3)?, cpu_model: row.get(4)?,
                    cpu_cores: row.get(5)?, cpu_threads: row.get(6)?,
                    total_ram_mb: row.get(7)?, free_ram_mb: row.get(8)?,
                    cpu_usage_pct: row.get(9)?, hw_virtualization: row.get::<_, i32>(10)? != 0,
                    status: row.get(11)?, maintenance_mode: row.get::<_, i32>(12)? != 0,
                    connection_state: row.get(13)?, last_heartbeat: row.get(14)?,
                    version: row.get(15)?, registered_at: row.get(16)?,
                    vm_count: row.get(17)?,
                    san_enabled: row.get::<_, i32>(18)? != 0,
                    san_node_id: row.get(19)?,
                    san_address: row.get(20)?,
                    san_volumes: row.get(21)?,
                    san_peers: row.get(22)?, cpu_usage_valid: row.get(23)?,
                })
            },
        ).map_err(|_| "Host not found".to_string())
    }

    /// Insert a new host record after successful registration.
    pub fn insert(db: &Connection, id: &str, hostname: &str, address: &str,
                  cluster_id: &str, agent_token: &str, version: &str) -> Result<(), String> {
        db.execute(
            "INSERT INTO hosts (id, hostname, address, cluster_id, agent_token, version) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, hostname, address, cluster_id, agent_token, version],
        ).map_err(|e| {
            if e.to_string().contains("UNIQUE") { "Host already registered".into() }
            else { e.to_string() }
        })?;
        Ok(())
    }

    /// Remove a host record (deregistration).
    pub fn delete(db: &Connection, id: &str) -> Result<(), String> {
        let vm_count: i64 = db.query_row(
            "SELECT COUNT(*) FROM vms WHERE host_id = ?1 AND state != 'stopped'",
            rusqlite::params![id], |row| row.get(0),
        ).unwrap_or(0);
        if vm_count > 0 {
            return Err(format!("Cannot remove host: {} VMs still running", vm_count));
        }

        let affected = db.execute("DELETE FROM hosts WHERE id = ?1", rusqlite::params![id])
            .map_err(|e| e.to_string())?;
        if affected == 0 { Err("Host not found".into()) } else { Ok(()) }
    }

    /// Update host hardware and status from heartbeat data.
    pub fn update_heartbeat(db: &Connection, node_id: &str, status: &vmm_core::cluster::HostStatus) -> Result<(), String> {
        let cpu = status.measured_cpu_pct();
        db.execute(
            "UPDATE hosts SET
                cpu_model = ?1, cpu_cores = ?2, cpu_threads = ?3,
                total_ram_mb = ?4, hw_virtualization = ?5,
                free_ram_mb = ?6, cpu_usage_pct = ?7, cpu_usage_valid = ?11,
                hostname = ?8, version = ?9,
                status = CASE WHEN maintenance_mode = 1 THEN 'maintenance' ELSE 'online' END,
                connection_state = 'connected',
                last_heartbeat = datetime('now')
             WHERE id = ?10",
            rusqlite::params![
                status.hardware.cpu_model,
                status.hardware.cpu_cores,
                status.hardware.cpu_threads,
                status.hardware.total_ram_mb,
                status.hardware.hw_virtualization as i32,
                status.free_ram_mb,
                cpu.unwrap_or_default(),
                status.hostname,
                status.version,
                node_id,
                cpu.is_some(),
            ],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Set maintenance mode for a host.
    pub fn set_maintenance(db: &Connection, id: &str, enabled: bool) -> Result<(), String> {
        let status = if enabled { "maintenance" } else { "online" };
        db.execute(
            "UPDATE hosts SET maintenance_mode = ?1, status = CASE WHEN status IN ('online','maintenance') THEN ?2 ELSE status END WHERE id = ?3",
            rusqlite::params![enabled as i32, status, id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Rename a host (set custom display name).
    pub fn rename(db: &Connection, id: &str, display_name: &str) -> Result<(), String> {
        db.execute("UPDATE hosts SET display_name = ?1 WHERE id = ?2",
            rusqlite::params![display_name, id]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Mark a host as offline (missed heartbeats).
    pub fn mark_offline(db: &Connection, id: &str) -> Result<(), String> {
        db.execute(
            "UPDATE hosts SET status = 'offline', connection_state = 'disconnected' WHERE id = ?1",
            rusqlite::params![id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Get the agent token for a host (for RMM communication).
    pub fn get_agent_token(db: &Connection, id: &str) -> Result<String, String> {
        db.query_row(
            "SELECT agent_token FROM hosts WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        ).map_err(|_| "Host not found".to_string())
    }

    /// Import existing VMs from a newly registered host via Agent API.
    /// Uses VmService for DB operations — no direct DB access here.
    pub async fn import_vms_from_agent(
        state: &std::sync::Arc<crate::state::ClusterState>,
        address: &str,
        agent_token: &str,
        cluster_id: &str,
        node_id: &str,
    ) -> i32 {
        let client = match reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
        {
            Ok(c) => c,
            Err(_) => return 0,
        };

        let resp = match client.get(format!("{}/agent/vms", address))
            .header("X-Agent-Token", agent_token)
            .send().await
        {
            Ok(r) => r,
            Err(_) => return 0,
        };

        let agent_vms: Vec<vmm_core::cluster::AgentVmStatus> = match resp.json().await {
            Ok(v) => v,
            Err(_) => return 0,
        };

        let mut imported = 0;
        if let Ok(db) = state.db.lock() {
            for agent_vm in &agent_vms {
                // Use VmService to check existence
                if crate::services::vm::VmService::get(&db, &agent_vm.id).is_ok() {
                    continue; // Already known
                }

                let config_json = serde_json::json!({
                    "uuid": agent_vm.id,
                    "name": agent_vm.id,
                    "ram_mb": agent_vm.ram_used_mb,
                    "cpu_cores": 1,
                    "guest_os": "other", "guest_arch": "x64",
                    "disk_images": [], "iso_image": "",
                    "boot_order": "diskfirst", "bios_type": "seabios",
                    "gpu_model": "stdvga", "vram_mb": 16,
                    "nic_model": "e1000", "net_enabled": false,
                    "net_mode": "usermode", "net_host_nic": "",
                    "mac_mode": "dynamic", "mac_address": "",
                    "audio_enabled": false, "usb_tablet": false,
                    "ram_alloc": "ondemand", "diagnostics": false,
                    "disk_cache_mb": 0, "disk_cache_mode": "none",
                }).to_string();

                // Use VmService to create
                if crate::services::vm::VmService::create(
                    &db, &agent_vm.id, &agent_vm.id, "",
                    cluster_id, &config_json, 0,
                ).is_ok() {
                    // Assign to host
                    let _ = crate::services::vm::VmService::assign_host(&db, &agent_vm.id, node_id);
                    let _ = crate::services::vm::VmService::update_state(&db, &agent_vm.id, &agent_vm.state);
                    imported += 1;
                }
            }

            if imported > 0 {
                crate::services::event::EventService::log(&db, "info", "host",
                    &format!("Imported {} VMs from host", imported),
                    Some("host"), Some(node_id), Some(node_id));
            }
        }
        imported
    }
}

#[test]
fn maintenance_preserves_disconnected_state() {
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch("INSERT INTO clusters(id,name) VALUES ('c','maintenance-test');
        INSERT INTO hosts(id,hostname,address,cluster_id,agent_token,status)
        VALUES('a','host','addr','c','t','online');").unwrap();
    HostService::set_maintenance(&db, "a", true).unwrap();
    assert_eq!(HostService::get(&db, "a").unwrap().status, "maintenance");
    HostService::mark_offline(&db, "a").unwrap();
    HostService::set_maintenance(&db, "a", false).unwrap();
    let host = HostService::get(&db, "a").unwrap();
    assert!(!host.maintenance_mode);
    assert_eq!(host.status, "offline");
}

#[test]
fn cpu_heartbeat_distinguishes_idle_missing_and_stale_for_alarms_and_inventory() {
    use crate::services::alarm::AlarmService;
    let db = Connection::open_in_memory().unwrap();
    crate::db::init(&db).unwrap();
    db.execute_batch("INSERT INTO clusters(id,name) VALUES ('c','metrics');
        INSERT INTO hosts(id,hostname,address,cluster_id,agent_token)
        VALUES('a','host','addr','c','t');
        INSERT INTO alarms(name,target_type,target_id,condition_type,threshold)
        VALUES('load','host','a','cpu_usage',80);").unwrap();
    let mut status: vmm_core::cluster::HostStatus = serde_json::from_value(serde_json::json!({
        "node_id":"a", "hostname":"host", "version":"test", "uptime_secs":10,
        "hardware":{"cpu_model":"test","cpu_cores":2,"cpu_threads":2,
                    "total_ram_mb":1024,"hw_virtualization":false},
        "free_ram_mb":256,"cpu_usage_pct":0,"vms":[],"datastores":[]
    })).unwrap();
    let check = |valid: bool, triggered: bool| {
        assert_eq!(HostService::get(&db, "a").unwrap().cpu_usage_valid, valid);
        assert_eq!(HostService::list(&db).unwrap()[0].cpu_usage_valid, valid);
        AlarmService::evaluate(&db);
        assert_eq!(AlarmService::list(&db).unwrap()[0].triggered, triggered);
    };
    HostService::update_heartbeat(&db, "a", &status).unwrap();
    check(false, false);
    status.cpu_usage_valid = true;
    status.cpu_usage_pct = 82.;
    HostService::update_heartbeat(&db, "a", &status).unwrap();
    check(true, true);
    for value in [f32::NAN, -1., 101.] {
        status.cpu_usage_pct = value;
        HostService::update_heartbeat(&db, "a", &status).unwrap();
        check(false, true);
    }
    status.cpu_usage_pct = 0.;
    HostService::update_heartbeat(&db, "a", &status).unwrap();
    db.execute("UPDATE hosts SET last_heartbeat=datetime('now','-31 seconds')", []).unwrap();
    check(false, true);
    HostService::update_heartbeat(&db, "a", &status).unwrap();
    check(true, false);
    HostService::mark_offline(&db, "a").unwrap();
    check(false, false);
}
