//! Database schema, migrations, helpers, and seed data for CoreSAN.

pub mod helpers;

pub use helpers::{DbResult, DbError, DbContext, db_transaction, db_exec};

use rusqlite::Connection;

/// Full database schema for CoreSAN metadata.
const SCHEMA: &str = r#"
-- ═══════════════════════════════════════════════════════════════
-- VOLUMES: logical storage pools with per-volume resilience policy
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS volumes (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE,
    -- Legacy fields (kept for migration compatibility)
    resilience_mode TEXT NOT NULL DEFAULT 'mirror',
    replica_count   INTEGER NOT NULL DEFAULT 2,
    stripe_width    INTEGER NOT NULL DEFAULT 0,
    sync_mode       TEXT NOT NULL DEFAULT 'async',
    -- FTT-based resilience (new model)
    ftt             INTEGER NOT NULL DEFAULT 1,       -- Failures To Tolerate: 0, 1, 2
    chunk_size_bytes INTEGER NOT NULL DEFAULT 4194304, -- 4MB default
    local_raid      TEXT NOT NULL DEFAULT 'stripe',   -- stripe, mirror, stripe_mirror
    max_size_bytes  INTEGER NOT NULL DEFAULT 0,       -- 0 = unlimited (legacy)
    -- Status
    status          TEXT NOT NULL DEFAULT 'creating',
    -- Access protocols: JSON array of enabled protocols ("fuse", "s3", future: "nfs", "iscsi")
    access_protocols TEXT NOT NULL DEFAULT '["fuse"]',
    created_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ═══════════════════════════════════════════════════════════════
-- BACKENDS: local mountpoints contributing storage to a volume
-- Multiple backends on the same node can belong to the same volume
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS backends (
    id              TEXT PRIMARY KEY,
    node_id         TEXT NOT NULL,
    path            TEXT NOT NULL,              -- mount point of a claimed disk
    total_bytes     INTEGER NOT NULL DEFAULT 0,
    free_bytes      INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'online',  -- online, degraded, offline, draining
    last_check      TEXT,
    claimed_disk_id TEXT NOT NULL DEFAULT '',    -- link to claimed_disks table
    UNIQUE(node_id, path)
);

-- ═══════════════════════════════════════════════════════════════
-- PEERS: other CoreSAN nodes in this storage cluster
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS peers (
    node_id         TEXT PRIMARY KEY,
    address         TEXT NOT NULL,              -- e.g. "http://192.168.1.10:7443"
    peer_port       INTEGER NOT NULL DEFAULT 7444,
    hostname        TEXT NOT NULL DEFAULT '',
    status          TEXT NOT NULL DEFAULT 'connecting',  -- connecting, online, offline
    last_heartbeat  TEXT,
    joined_at       TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ═══════════════════════════════════════════════════════════════
-- Fence in-flight transfers across membership and endpoint changes.
CREATE TABLE IF NOT EXISTS peer_bindings_v1 (
    node_id TEXT PRIMARY KEY REFERENCES peers(node_id) ON DELETE CASCADE,
    token BLOB NOT NULL CHECK(length(token)=16)
);
INSERT INTO peer_bindings_v1(node_id,token)
    SELECT node_id,randomblob(16) FROM peers p
    WHERE NOT EXISTS(SELECT 1 FROM peer_bindings_v1 b WHERE b.node_id=p.node_id);
CREATE TRIGGER IF NOT EXISTS peer_binding_join_v1 AFTER INSERT ON peers BEGIN
    INSERT OR REPLACE INTO peer_bindings_v1 VALUES(NEW.node_id,randomblob(16));
END;
CREATE TRIGGER IF NOT EXISTS peer_binding_move_v1 AFTER UPDATE OF address ON peers
WHEN OLD.address<>NEW.address BEGIN
    UPDATE peer_bindings_v1 SET token=randomblob(16) WHERE node_id=NEW.node_id;
END;

-- FILE_MAP: metadata index of every file in the SAN
-- Tracks path, size, checksum, write ownership, and version
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS file_map (
    id              INTEGER PRIMARY KEY,  -- deterministic hash of (volume_id, rel_path)
    volume_id       TEXT NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
    rel_path        TEXT NOT NULL,
    size_bytes      INTEGER NOT NULL DEFAULT 0,
    sha256          TEXT NOT NULL DEFAULT '',
    -- Write ownership
    write_owner     TEXT NOT NULL DEFAULT '',
    write_lease_until TEXT NOT NULL DEFAULT '',
    -- Version tracking
    version         INTEGER NOT NULL DEFAULT 0,
    -- Chunk tracking
    chunk_count     INTEGER NOT NULL DEFAULT 0,
    protection_status TEXT NOT NULL DEFAULT 'unprotected', -- protected, degraded, unprotected
    -- Split-brain conflict resolution
    ownership_epoch INTEGER NOT NULL DEFAULT 0,
    ownership_tick  INTEGER NOT NULL DEFAULT 0,
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at      TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(volume_id, rel_path)
);

-- ═══════════════════════════════════════════════════════════════
-- FILE_CHUNKS: individual chunks of a file, distributed across backends
-- Each file is split into fixed-size chunks (default 64MB)
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS file_chunks (
    id              INTEGER PRIMARY KEY,  -- deterministic hash of (file_id, chunk_index)
    file_id         INTEGER NOT NULL REFERENCES file_map(id) ON DELETE CASCADE,
    chunk_index     INTEGER NOT NULL,           -- 0, 1, 2, ...
    offset_bytes    INTEGER NOT NULL,           -- byte offset in the file
    size_bytes      INTEGER NOT NULL,           -- actual size (last chunk may be smaller)
    sha256          TEXT NOT NULL DEFAULT '',    -- per-chunk checksum
    UNIQUE(file_id, chunk_index)
);

-- ═══════════════════════════════════════════════════════════════
-- CHUNK_REPLICAS: where each chunk physically lives
-- Tracks both local disk placement and cross-node replication
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS chunk_replicas (
    chunk_id        INTEGER NOT NULL REFERENCES file_chunks(id) ON DELETE CASCADE,
    backend_id      TEXT NOT NULL DEFAULT '',   -- local backend id (empty for remote-tracked replicas)
    node_id         TEXT NOT NULL,              -- which host holds this replica
    state           TEXT NOT NULL DEFAULT 'syncing', -- syncing, synced, stale, error
    synced_at       TEXT,
    PRIMARY KEY (chunk_id, backend_id, node_id)
);

-- ═══════════════════════════════════════════════════════════════
-- FILE_REPLICAS: which backend holds which copy of each file
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS file_replicas (
    file_id         INTEGER NOT NULL REFERENCES file_map(id) ON DELETE CASCADE,
    backend_id      TEXT NOT NULL REFERENCES backends(id) ON DELETE CASCADE,
    state           TEXT NOT NULL DEFAULT 'syncing',  -- syncing, synced, stale, error
    -- Version of the data this replica holds (matches file_map.version when synced)
    replica_version INTEGER NOT NULL DEFAULT 0,
    synced_at       TEXT,
    PRIMARY KEY (file_id, backend_id)
);

-- ═══════════════════════════════════════════════════════════════
-- WRITE_LOG: ordered log of write events for fast push replication
-- Peers poll this log to catch up on missed writes
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS write_log (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id         INTEGER NOT NULL REFERENCES file_map(id) ON DELETE CASCADE,
    volume_id       TEXT NOT NULL,
    rel_path        TEXT NOT NULL,
    version         INTEGER NOT NULL,
    writer_node_id  TEXT NOT NULL,
    size_bytes      INTEGER NOT NULL DEFAULT 0,
    sha256          TEXT NOT NULL DEFAULT '',
    ownership_epoch INTEGER NOT NULL DEFAULT 0,
    ownership_tick  INTEGER NOT NULL DEFAULT 0,
    written_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ═══════════════════════════════════════════════════════════════
-- BENCHMARK_RESULTS: network performance data between peers
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS benchmark_results (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    from_node_id    TEXT NOT NULL,
    to_node_id      TEXT NOT NULL,
    bandwidth_mbps  REAL NOT NULL DEFAULT 0,    -- throughput in Mbit/s
    latency_us      REAL NOT NULL DEFAULT 0,    -- latency in microseconds
    jitter_us       REAL NOT NULL DEFAULT 0,    -- jitter in microseconds
    packet_loss_pct REAL NOT NULL DEFAULT 0,    -- packet loss percentage
    test_size_bytes INTEGER NOT NULL DEFAULT 0,
    measured_at     TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ═══════════════════════════════════════════════════════════════
-- INTEGRITY_LOG: checksum verification audit trail
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS integrity_log (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id         INTEGER NOT NULL REFERENCES file_map(id),
    backend_id      TEXT NOT NULL,
    expected_sha256 TEXT NOT NULL,
    actual_sha256   TEXT NOT NULL,
    passed          INTEGER NOT NULL,           -- 1=OK, 0=corrupt
    checked_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ═══════════════════════════════════════════════════════════════
-- CLAIMED_DISKS: physical disks managed by CoreSAN
-- CoreSAN claims whole disks, formats them, and uses them as backends
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS claimed_disks (
    id              TEXT PRIMARY KEY,
    device_path     TEXT NOT NULL UNIQUE,    -- /dev/sdb, /dev/nvme1n1
    device_uuid     TEXT NOT NULL DEFAULT '',-- filesystem UUID after formatting
    mount_path      TEXT NOT NULL UNIQUE,    -- /vmm/san-disks/<uuid>
    fs_type         TEXT NOT NULL DEFAULT 'ext4',
    model           TEXT NOT NULL DEFAULT '',
    serial          TEXT NOT NULL DEFAULT '',
    size_bytes      INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'formatting', -- formatting, mounted, error, released
    backend_id      TEXT NOT NULL DEFAULT '', -- linked backend in backends table
    -- Disks belong to the NODE POOL, not to a specific volume.
    -- All volumes share all disks on a node.
    claimed_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ═══════════════════════════════════════════════════════════════
-- INDEXES
-- ═══════════════════════════════════════════════════════════════

CREATE INDEX IF NOT EXISTS idx_file_map_vol_path ON file_map(volume_id, rel_path);
CREATE INDEX IF NOT EXISTS idx_file_map_write_owner ON file_map(write_owner);
CREATE INDEX IF NOT EXISTS idx_file_replicas_state ON file_replicas(state);
CREATE INDEX IF NOT EXISTS idx_file_replicas_backend ON file_replicas(backend_id);
CREATE INDEX IF NOT EXISTS idx_backends_node ON backends(node_id);
CREATE INDEX IF NOT EXISTS idx_benchmark_nodes ON benchmark_results(from_node_id, to_node_id);
CREATE INDEX IF NOT EXISTS idx_write_log_seq ON write_log(seq);
CREATE INDEX IF NOT EXISTS idx_write_log_volume ON write_log(volume_id);
CREATE INDEX IF NOT EXISTS idx_claimed_disks_status ON claimed_disks(status);
CREATE INDEX IF NOT EXISTS idx_file_chunks_file ON file_chunks(file_id);
CREATE INDEX IF NOT EXISTS idx_chunk_replicas_chunk ON chunk_replicas(chunk_id);
CREATE INDEX IF NOT EXISTS idx_chunk_replicas_backend ON chunk_replicas(backend_id);
CREATE INDEX IF NOT EXISTS idx_chunk_replicas_node ON chunk_replicas(node_id);

-- ═══════════════════════════════════════════════════════════════
-- S3_CREDENTIALS: access keys for S3-compatible API access
-- Secret keys are AES-256-GCM encrypted (SigV4 needs plaintext)
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS s3_credentials (
    id              TEXT PRIMARY KEY,
    access_key      TEXT NOT NULL UNIQUE,
    secret_key_enc  TEXT NOT NULL,          -- AES-256-GCM encrypted
    user_id         TEXT NOT NULL,
    display_name    TEXT NOT NULL DEFAULT '',
    status          TEXT NOT NULL DEFAULT 'active',  -- active, disabled
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at      TEXT                    -- NULL = no expiry
);

-- ═══════════════════════════════════════════════════════════════
-- MULTIPART_UPLOADS: in-progress S3 multipart uploads
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS multipart_uploads (
    upload_id       TEXT PRIMARY KEY,
    volume_id       TEXT NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
    object_key      TEXT NOT NULL,
    created_by      TEXT NOT NULL,          -- access_key
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    status          TEXT NOT NULL DEFAULT 'active'  -- active, completed, aborted
);

CREATE TABLE IF NOT EXISTS multipart_parts (
    upload_id       TEXT NOT NULL REFERENCES multipart_uploads(upload_id) ON DELETE CASCADE,
    part_number     INTEGER NOT NULL,
    size_bytes      INTEGER NOT NULL,
    etag            TEXT NOT NULL,
    backend_path    TEXT NOT NULL,          -- temp chunk path on disk
    PRIMARY KEY (upload_id, part_number)
);

CREATE INDEX IF NOT EXISTS idx_s3_credentials_access_key ON s3_credentials(access_key);
CREATE INDEX IF NOT EXISTS idx_s3_credentials_user ON s3_credentials(user_id);
CREATE INDEX IF NOT EXISTS idx_multipart_uploads_volume ON multipart_uploads(volume_id);
CREATE INDEX IF NOT EXISTS idx_multipart_uploads_status ON multipart_uploads(status);

-- ═══════════════════════════════════════════════════════════════
-- ISCSI_ACLS: initiator IQN access control per volume
-- Only initiators with a matching ACL entry can log in to a target
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS iscsi_acls (
    id              TEXT PRIMARY KEY,
    volume_id       TEXT NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
    initiator_iqn   TEXT NOT NULL,
    comment         TEXT NOT NULL DEFAULT '',
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(volume_id, initiator_iqn)
);

CREATE INDEX IF NOT EXISTS idx_iscsi_acls_volume ON iscsi_acls(volume_id);
CREATE INDEX IF NOT EXISTS idx_iscsi_acls_iqn ON iscsi_acls(initiator_iqn);

-- ═══════════════════════════════════════════════════════════════
-- SMART_DATA: S.M.A.R.T. disk health metrics per physical device
-- Collected every 5 minutes by the smart_monitor engine
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS smart_data (
    device_path         TEXT PRIMARY KEY,
    supported           INTEGER NOT NULL DEFAULT 0,
    health_passed       INTEGER,            -- 1=PASSED, 0=FAILED, NULL=unknown
    transport           TEXT NOT NULL DEFAULT 'unknown',
    power_on_hours      INTEGER,
    temperature_c       INTEGER,
    reallocated_sectors INTEGER,
    pending_sectors     INTEGER,
    uncorrectable_sectors INTEGER,
    wear_leveling_pct   INTEGER,
    media_errors        INTEGER,
    percentage_used     INTEGER,
    model               TEXT NOT NULL DEFAULT '',
    serial              TEXT NOT NULL DEFAULT '',
    firmware            TEXT NOT NULL DEFAULT '',
    raw_json            TEXT,
    collected_at        TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ═══════════════════════════════════════════════════════════════
-- DEDUP_STORE: content-addressed chunks for volume deduplication
-- Each row is a unique physical chunk in .dedup/<sha256> on a backend
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS dedup_store (
    sha256       TEXT NOT NULL,
    volume_id    TEXT NOT NULL,
    backend_id   TEXT NOT NULL,
    size_bytes   INTEGER NOT NULL,
    ref_count    INTEGER NOT NULL DEFAULT 1,
    created_at   TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (sha256, volume_id, backend_id)
);

-- Durable repair intent. Never replay a destructive evacuation on restart.
CREATE TABLE IF NOT EXISTS repair_intents_v1 (
    chunk_id INTEGER NOT NULL REFERENCES file_chunks(id) ON DELETE CASCADE,
    backend_id TEXT NOT NULL REFERENCES backends(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    file_id INTEGER NOT NULL REFERENCES file_map(id) ON DELETE CASCADE,
    content_tag BLOB NOT NULL,
    version INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    root TEXT NOT NULL,
    PRIMARY KEY (chunk_id,backend_id,node_id)
);
CREATE INDEX IF NOT EXISTS idx_repair_intent_file ON repair_intents_v1(file_id);
CREATE INDEX IF NOT EXISTS idx_repair_target_chunk ON repair_intents_v1(node_id,backend_id,chunk_id);
CREATE INDEX IF NOT EXISTS idx_repair_online ON backends(node_id,id) WHERE status='online';

-- One current disk receipt per target file. This is not a VM checkpoint.
CREATE TABLE IF NOT EXISTS replication_receipts_v1 (
    file_id INTEGER PRIMARY KEY REFERENCES file_map(id) ON DELETE CASCADE,
    source_node TEXT NOT NULL REFERENCES peers(node_id) ON DELETE CASCADE,
    receipt TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_dedup_store_volume ON dedup_store(volume_id);
CREATE INDEX IF NOT EXISTS idx_dedup_store_ref ON dedup_store(volume_id, ref_count);
"#;

/// Initialize the database: create tables and indexes.
pub fn init(db: &Connection) -> Result<(), String> {
    // Enable WAL mode for better concurrent read/write performance
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
        .map_err(|e| format!("Failed to set PRAGMA: {}", e))?;

    // One durable schema commit. In particular, never expose a half-replaced
    // chunk_replicas table to a restart after a failed migration.
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    // Create schema first (CREATE TABLE IF NOT EXISTS), then migrate existing DBs
    tx.execute_batch(SCHEMA)
        .map_err(|e| format!("Failed to create schema: {}", e))?;

    // Migrate existing databases (adds columns that may not exist in older schemas)
    migrate(&tx).map_err(|e| format!("Failed to migrate replicas: {e}"))?;
    install_content_fences(&tx).map_err(|e| format!("Failed to install content fences: {e}"))?;

    tx.commit().map_err(|e| format!("Failed to commit schema: {e}"))
}

// The wire version is not advanced by every local writer. Track logical edits
// in the same transaction, including shrink/grow and delete/recreate cycles.
// Placement, identical repairs and deduplication do not change logical data.
fn install_content_fences(db: &Connection) -> rusqlite::Result<()> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('file_map') WHERE name='content_tag')",
        [], |row| row.get::<_, bool>(0),
    )? {
        db.execute_batch("ALTER TABLE file_map ADD COLUMN content_tag BLOB NOT NULL
            DEFAULT X'00000000000000000000000000000000';")?;
    }
    db.execute_batch("
        CREATE TABLE IF NOT EXISTS file_instances_v1 (
            file_id INTEGER PRIMARY KEY REFERENCES file_map(id) ON DELETE CASCADE,
            instance_id BLOB NOT NULL UNIQUE CHECK(length(instance_id)=16)
        );
        -- Allocation identity travels with the thin disk. UDS instance IDs
        -- stay local. A delete/recreate cascades away the old delivery state.
        CREATE TABLE IF NOT EXISTS thin_allocations_v1 (
            file_id INTEGER PRIMARY KEY REFERENCES file_instances_v1(file_id) ON DELETE CASCADE,
            allocation_id TEXT NOT NULL UNIQUE,
            origin INTEGER NOT NULL CHECK(origin IN (0,1))
        );
        -- Local scheduling hint only. The referenced position may disappear.
        CREATE TABLE IF NOT EXISTS thin_cursor_v1 (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            file_id INTEGER NOT NULL,
            peer TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS thin_delivered_v1 (
            file_id INTEGER NOT NULL REFERENCES thin_allocations_v1(file_id) ON DELETE CASCADE,
            peer TEXT NOT NULL REFERENCES peers(node_id) ON DELETE CASCADE,
            PRIMARY KEY(file_id,peer)
        );
        -- A lost written row must never turn into an implicit zero range.
        CREATE TABLE IF NOT EXISTS thin_missing_v1 (
            file_id INTEGER NOT NULL REFERENCES thin_allocations_v1(file_id) ON DELETE CASCADE,
            chunk_index INTEGER NOT NULL,
            PRIMARY KEY(file_id,chunk_index)
        );
        CREATE TRIGGER IF NOT EXISTS thin_forget_v1 AFTER DELETE ON file_chunks
        WHEN OLD.sha256<>'' AND EXISTS(SELECT 1 FROM thin_allocations_v1 WHERE file_id=OLD.file_id)
        BEGIN
            INSERT OR IGNORE INTO thin_missing_v1 VALUES(OLD.file_id,OLD.chunk_index);
        END;
        CREATE TRIGGER IF NOT EXISTS thin_restore_v1 AFTER UPDATE OF sha256 ON file_chunks
        WHEN OLD.sha256='' AND NEW.sha256<>''
        BEGIN
            DELETE FROM thin_missing_v1 WHERE file_id=NEW.file_id AND chunk_index=NEW.chunk_index;
        END;
        -- A decided local UDS fence outlives sessions and file_map deletion.
        -- No FK cascade and no automatic release on path reuse.
        CREATE TABLE IF NOT EXISTS uds_fences_v1 (
            file_id INTEGER PRIMARY KEY,
            decision_id TEXT NOT NULL UNIQUE,
            node_id TEXT NOT NULL,
            instance_id BLOB NOT NULL CHECK(length(instance_id)=16),
            session_id TEXT NOT NULL,
            version INTEGER NOT NULL,
            content_tag BLOB NOT NULL CHECK(length(content_tag)=16),
            previous_epoch INTEGER NOT NULL,
            fence_epoch INTEGER NOT NULL CHECK(fence_epoch>previous_epoch)
        );
        CREATE TABLE IF NOT EXISTS uds_sessions_v1 (
            file_id INTEGER PRIMARY KEY REFERENCES file_map(id) ON DELETE CASCADE,
            instance_id BLOB NOT NULL,
            node_id TEXT NOT NULL,
            epoch INTEGER NOT NULL,
            session_id TEXT NOT NULL,
            active INTEGER NOT NULL DEFAULT 1,
            revoked INTEGER NOT NULL DEFAULT 0
        );
        CREATE TRIGGER IF NOT EXISTS san_uds_revoke AFTER UPDATE OF ownership_epoch,write_owner ON file_map
        WHEN NEW.ownership_epoch<>OLD.ownership_epoch OR NEW.write_owner<>OLD.write_owner
        BEGIN
            UPDATE uds_sessions_v1 SET revoked=1 WHERE file_id=NEW.id AND
              (epoch<>NEW.ownership_epoch OR
               (node_id<>NEW.write_owner AND (active=1 OR NEW.write_owner<>'')));
        END;
        CREATE TRIGGER IF NOT EXISTS san_new_instance AFTER INSERT ON file_map BEGIN
            INSERT OR REPLACE INTO file_instances_v1 VALUES (NEW.id,randomblob(16));
        END;
        INSERT INTO file_instances_v1(file_id,instance_id)
            SELECT f.id,randomblob(16) FROM file_map f
            WHERE NOT EXISTS (SELECT 1 FROM file_instances_v1 i WHERE i.file_id=f.id);
        CREATE TRIGGER IF NOT EXISTS san_file_created AFTER INSERT ON file_map BEGIN
            UPDATE file_map SET content_tag=randomblob(16) WHERE id=NEW.id;
        END;
        CREATE TRIGGER IF NOT EXISTS san_file_changed AFTER UPDATE OF
            volume_id,rel_path,size_bytes,version,chunk_count,ownership_epoch,ownership_tick ON file_map
        WHEN (OLD.volume_id,OLD.rel_path,OLD.size_bytes,OLD.version,OLD.chunk_count,OLD.ownership_epoch,OLD.ownership_tick)
          IS NOT (NEW.volume_id,NEW.rel_path,NEW.size_bytes,NEW.version,NEW.chunk_count,NEW.ownership_epoch,NEW.ownership_tick)
        BEGIN
            UPDATE file_map SET content_tag=randomblob(16) WHERE id=NEW.id;
        END;
        CREATE TRIGGER IF NOT EXISTS san_chunk_added AFTER INSERT ON file_chunks BEGIN
            UPDATE file_map SET content_tag=randomblob(16) WHERE id=NEW.file_id;
        END;
        CREATE TRIGGER IF NOT EXISTS san_chunk_removed AFTER DELETE ON file_chunks BEGIN
            UPDATE file_map SET content_tag=randomblob(16) WHERE id=OLD.file_id;
        END;
        CREATE TRIGGER IF NOT EXISTS san_chunk_changed AFTER UPDATE OF
            file_id,chunk_index,offset_bytes,size_bytes,sha256 ON file_chunks
        WHEN (OLD.file_id,OLD.chunk_index,OLD.offset_bytes,OLD.size_bytes,OLD.sha256)
          IS NOT (NEW.file_id,NEW.chunk_index,NEW.offset_bytes,NEW.size_bytes,NEW.sha256)
        BEGIN
            UPDATE file_map SET content_tag=randomblob(16) WHERE id IN (OLD.file_id,NEW.file_id);
        END;
        CREATE TRIGGER IF NOT EXISTS san_layout_changed AFTER UPDATE OF chunk_size_bytes ON volumes
        WHEN OLD.chunk_size_bytes IS NOT NEW.chunk_size_bytes BEGIN
            UPDATE file_map SET content_tag=randomblob(16) WHERE volume_id=NEW.id;
        END;
        CREATE TRIGGER IF NOT EXISTS san_cancel_repair AFTER UPDATE OF content_tag ON file_map BEGIN
            DELETE FROM repair_intents_v1 WHERE file_id=NEW.id;
        END;
        CREATE TRIGGER IF NOT EXISTS san_revoke_receipt AFTER UPDATE OF content_tag ON file_map BEGIN
            DELETE FROM replication_receipts_v1 WHERE file_id=NEW.id;
        END;")
}

pub(crate) fn content_tag(db: &Connection, file: i64) -> rusqlite::Result<[u8; 16]> {
    db.query_row("SELECT content_tag FROM file_map WHERE id=?1", [file], |row| row.get(0))
}

/// Apply schema migrations for existing databases.
fn migrate(db: &Connection) -> rusqlite::Result<()> {
    // Add write_owner column if missing
    db.execute_batch(
        "ALTER TABLE file_map ADD COLUMN write_owner TEXT NOT NULL DEFAULT '';"
    ).ok();
    db.execute_batch(
        "ALTER TABLE file_map ADD COLUMN write_lease_until TEXT NOT NULL DEFAULT '';"
    ).ok();
    db.execute_batch(
        "ALTER TABLE file_map ADD COLUMN version INTEGER NOT NULL DEFAULT 0;"
    ).ok();
    db.execute_batch(
        "ALTER TABLE file_replicas ADD COLUMN replica_version INTEGER NOT NULL DEFAULT 0;"
    ).ok();
    // Claimed disk reference on backends
    db.execute_batch(
        "ALTER TABLE backends ADD COLUMN claimed_disk_id TEXT NOT NULL DEFAULT '';"
    ).ok();
    // FTT + chunk fields on volumes
    db.execute_batch("ALTER TABLE volumes ADD COLUMN ftt INTEGER NOT NULL DEFAULT 1;").ok();
    db.execute_batch("ALTER TABLE volumes ADD COLUMN chunk_size_bytes INTEGER NOT NULL DEFAULT 4194304;").ok();
    db.execute_batch("ALTER TABLE volumes ADD COLUMN local_raid TEXT NOT NULL DEFAULT 'stripe';").ok();
    // Chunk tracking on file_map
    db.execute_batch("ALTER TABLE file_map ADD COLUMN chunk_count INTEGER NOT NULL DEFAULT 0;").ok();
    db.execute_batch("ALTER TABLE file_map ADD COLUMN protection_status TEXT NOT NULL DEFAULT 'unprotected';").ok();

    // Ownership ticks for split-brain conflict resolution
    db.execute_batch("ALTER TABLE file_map ADD COLUMN ownership_epoch INTEGER NOT NULL DEFAULT 0;").ok();
    db.execute_batch("ALTER TABLE file_map ADD COLUMN ownership_tick INTEGER NOT NULL DEFAULT 0;").ok();
    db.execute_batch("ALTER TABLE write_log ADD COLUMN ownership_epoch INTEGER NOT NULL DEFAULT 0;").ok();
    db.execute_batch("ALTER TABLE write_log ADD COLUMN ownership_tick INTEGER NOT NULL DEFAULT 0;").ok();

    // Volume sync mode policy
    db.execute_batch("ALTER TABLE volumes ADD COLUMN sync_mode TEXT NOT NULL DEFAULT 'async';").ok();
    // Volume size limit
    db.execute_batch("ALTER TABLE volumes ADD COLUMN max_size_bytes INTEGER NOT NULL DEFAULT 0;").ok();

    // Dedup opt-in per volume
    db.execute_batch("ALTER TABLE volumes ADD COLUMN dedup INTEGER NOT NULL DEFAULT 0;").ok();
    // Dedup: tracks whether a chunk has been moved to the content-addressed store
    db.execute_batch("ALTER TABLE file_chunks ADD COLUMN dedup_sha256 TEXT DEFAULT NULL;").ok();

    // Migrate chunk_replicas: remove FK on backend_id, change PK to (chunk_id, node_id)
    // SQLite can't ALTER constraints, so we recreate the table if the old schema has
    // backend_id as part of the PK. We detect this by trying to insert a test row
    // with empty backend_id — if it fails with FK error, we need to migrate.
    migrate_chunk_replicas(db)
}

/// Recreate chunk_replicas: remove FK on backend_id, use PK (chunk_id, backend_id, node_id).
/// This allows: multiple local backends per node (mirror) AND remote-tracking with empty backend_id.
fn migrate_chunk_replicas(db: &Connection) -> rusqlite::Result<()> {
    let needs_migrate = db.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='chunk_replicas'",
        [], |row| row.get::<_, String>(0),
    ).map(|sql| {
        // Migrate if old schema has FK on backend_id or wrong PK
        sql.contains("REFERENCES backends(id)") ||
        sql.contains("PRIMARY KEY (chunk_id, backend_id)") && !sql.contains("PRIMARY KEY (chunk_id, backend_id, node_id)") ||
        sql.contains("PRIMARY KEY (chunk_id, node_id)")
    })?;

    if !needs_migrate {
        return Ok(());
    }

    tracing::info!("Migrating chunk_replicas → PK (chunk_id, backend_id, node_id), no FK on backend_id");

    db.execute_batch("
        CREATE TABLE chunk_replicas_new (
            chunk_id        INTEGER NOT NULL REFERENCES file_chunks(id) ON DELETE CASCADE,
            backend_id      TEXT NOT NULL DEFAULT '',
            node_id         TEXT NOT NULL,
            state           TEXT NOT NULL DEFAULT 'syncing',
            synced_at       TEXT,
            PRIMARY KEY (chunk_id, backend_id, node_id)
        );
        INSERT INTO chunk_replicas_new (chunk_id, backend_id, node_id, state, synced_at)
            SELECT chunk_id, backend_id, node_id, state, synced_at FROM chunk_replicas;
        DROP TABLE chunk_replicas;
        ALTER TABLE chunk_replicas_new RENAME TO chunk_replicas;
    ")?;

    db.execute_batch("
        CREATE INDEX IF NOT EXISTS idx_chunk_replicas_chunk ON chunk_replicas(chunk_id);
        CREATE INDEX IF NOT EXISTS idx_chunk_replicas_backend ON chunk_replicas(backend_id);
        CREATE INDEX IF NOT EXISTS idx_chunk_replicas_node ON chunk_replicas(node_id);
    ")
}
