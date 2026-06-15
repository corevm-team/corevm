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

/// Returns true if `path` is a real mount point — its filesystem device differs from
/// its parent directory's. Used to detect a FAILED disk mount: when a claimed disk's
/// systemd `.mount` unit didn't activate (wrong UUID, fsck pause, disk gone), the
/// backend directory is just an empty dir on the OS root filesystem. Writing chunks
/// there silently puts data on the wrong disk and loses it the moment the real mount
/// succeeds — with no error. Returns true for `/` (no parent) so the root itself passes.
pub fn is_mountpoint(path: &str) -> bool {
    use std::ffi::CString;
    let p = Path::new(path);
    let parent = match p.parent() {
        Some(par) if !par.as_os_str().is_empty() => par,
        _ => return true, // root or relative single component — treat as mounted
    };
    let (c_path, c_parent) = match (
        CString::new(path),
        CString::new(parent.to_string_lossy().as_bytes()),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => return false,
    };
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        let mut st_parent: libc::stat = std::mem::zeroed();
        if libc::stat(c_path.as_ptr(), &mut st) != 0 {
            return false;
        }
        if libc::stat(c_parent.as_ptr(), &mut st_parent) != 0 {
            return false;
        }
        st.st_dev != st_parent.st_dev
    }
}

/// Check if a backend path is accessible and writable.
pub fn is_healthy(path: &str) -> bool {
    let p = Path::new(path);
    if !p.exists() || !p.is_dir() {
        return false;
    }
    // Try to create and remove a test file
    let test_file = p.join(".coresan_health_check");
    match std::fs::write(&test_file, b"ok") {
        Ok(_) => {
            std::fs::remove_file(&test_file).ok();
            true
        }
        Err(_) => false,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_treated_as_mountpoint() {
        assert!(is_mountpoint("/"));
    }

    #[test]
    fn fresh_subdir_is_not_a_mountpoint() {
        // A freshly created directory shares the device of its parent, so it must NOT
        // be reported as a mountpoint — this is exactly the "claimed disk failed to
        // mount, dir is on the root fs" case the check must catch.
        let p = std::env::temp_dir().join(format!("coresan-mnt-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        let is_mp = is_mountpoint(p.to_str().unwrap());
        std::fs::remove_dir_all(&p).ok();
        assert!(!is_mp, "a fresh subdir must not be detected as a mountpoint");
    }
}
