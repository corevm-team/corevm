//! Startup sanitize engine — verifies all local chunk data before the node becomes available.
//!
//! When CoreSAN starts, it enters a "Sanitizing" state. During this phase:
//! 1. Every local chunk replica is verified (file exists, SHA-256 matches)
//! 2. Missing or corrupt chunks are marked as 'error'
//! 3. Chunks are re-fetched from peers if possible
//! 4. Only after sanitize completes does the node become available for reads/writes
//!
//! This prevents serving stale or corrupt data after a crash or disk issue.

use crate::state::CoreSanState;
use std::sync::Arc;

/// Run the startup sanitize check. Blocks until complete.
/// Returns (passed, failed, repaired) counts.
pub async fn run_startup_sanitize(state: &Arc<CoreSanState>) -> (u64, u64, u64) {
    tracing::info!("Sanitize: starting startup integrity check...");

    // Phase 0: Clean up orphaned .tmp files from previous crashed writes
    cleanup_orphaned_tmp_files(state);

    let (resumed, pending) = super::verified::resume_repairs(state)
        .await
        .unwrap_or_else(|e| {
            tracing::error!("Startup repair replay aborted, pending count unknown (database read failed: {e})");
            (0, 1)
        });
    let (passed, failed, repaired) =
        super::integrity::scan(state, true)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Startup integrity scan failed: {e}");
                (0, 1, 0)
            });
    (
        passed.saturating_sub(resumed),
        failed + pending,
        repaired + resumed,
    )
}

fn cleanup_orphaned_tmp_files(state: &CoreSanState) {
    let backend_paths: Vec<String> = {
        let db = state.db.read();
        let mut stmt = db
            .prepare("SELECT path FROM backends WHERE node_id = ?1 AND status='online'")
            .unwrap();
        stmt.query_map(rusqlite::params![&state.node_id], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    };

    let mut cleaned = 0u64;
    for bp in &backend_paths {
        let coresan_dir = std::path::Path::new(bp).join(".coresan");
        if coresan_dir.is_symlink() || !coresan_dir.exists() {
            continue;
        }
        if let Ok(entries) = walkdir(coresan_dir) {
            for path in entries {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if name.rsplit_once(".tmp.").is_some_and(|(stem, id)| {
                    (stem.starts_with("chunk_")
                        || (stem.len() == 64 && stem.bytes().all(|c| c.is_ascii_hexdigit())))
                        && uuid::Uuid::parse_str(id).is_ok()
                }) {
                    if std::fs::remove_file(&path).is_ok() {
                        cleaned += 1;
                    }
                }
            }
        }
    }

    if cleaned > 0 {
        tracing::info!("Sanitize: cleaned up {} orphaned .tmp files", cleaned);
    }
}

/// Simple recursive directory walker — returns all file paths.
fn walkdir(dir: std::path::PathBuf) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&d) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_symlink() {
                    continue;
                }
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.push(path);
                }
            }
        }
    }
    Ok(files)
}
