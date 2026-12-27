//! Local backend abstraction — manages files on a local mountpoint.

use std::path::{Path, PathBuf};

/// Refresh filesystem stats for a backend path.
pub fn refresh_stats(path: &str) -> (u64, u64) {
    use std::ffi::CString;
    let c_path = match CString::new(path) {
        Ok(p) => p,
        Err(_) => return (0, 0),
    };

    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stat) == 0 {
            let total = stat.f_blocks as u64 * stat.f_frsize as u64;
            let free = stat.f_bavail as u64 * stat.f_frsize as u64;
            (total, free)
        } else {
            (0, 0)
        }
    }
}

/// Check if a backend path is accessible and writable.
pub fn is_healthy(path: &str) -> bool {
    use std::io::Write;
    // The old fixed probe name can belong to the user. Only remove a file
    // created exclusively by this probe.
    let probe = Path::new(path).join(format!(".coresan_health_{}", uuid::Uuid::new_v4()));
    let Ok(mut file) = std::fs::File::create_new(&probe) else {
        return false;
    };
    let written = file.write_all(b"ok").is_ok();
    drop(file);
    std::fs::remove_file(probe).is_ok() && written
}

/// Build the full filesystem path for a file on a backend.
pub fn file_path(backend_path: &str, rel_path: &str) -> PathBuf {
    Path::new(backend_path).join(rel_path)
}

/// List all files recursively under a backend path, returning relative paths.
pub fn list_files(backend_path: &str) -> Vec<String> {
    let base = Path::new(backend_path);
    let mut files = Vec::new();
    collect_files(base, base, &mut files);
    files
}

fn collect_files(base: &Path, current: &Path, out: &mut Vec<String>) {
    let entries = match std::fs::read_dir(current) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Skip hidden files and health check files
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with('.') {
                continue;
            }
        }
        if path.is_dir() {
            collect_files(base, &path, out);
        } else if let Ok(rel) = path.strip_prefix(base) {
            if let Some(s) = rel.to_str() {
                out.push(s.to_string());
            }
        }
    }
}
