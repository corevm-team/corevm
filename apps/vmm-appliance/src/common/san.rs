//! Read-only checks before launching CoreSAN and in F12. Never open SQLite for writing.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::fs;
use std::io::Read;
use std::os::unix::fs::FileTypeExt;
use std::path::{Component, Path, PathBuf};

#[derive(Deserialize)]
struct Config {
    data: Data,
}
#[derive(Deserialize)]
struct Data {
    data_dir: PathBuf,
}

const SOCKET: &str = "/run/vmm-san/mgmt.sock";

fn data_status(root: &Path, running: bool) -> Result<String> {
    let source = fs::read_to_string(root.join("etc/vmm/vmm-san.toml"))
        .context("Missing or unreadable /etc/vmm/vmm-san.toml")?;
    // Avoid rendering TOML parse context, which may contain a peer secret.
    let config: Config = toml::from_str(&source)
        .map_err(|_| anyhow::anyhow!("Check [data].data_dir in /etc/vmm/vmm-san.toml"))?;
    let dir = config.data.data_dir;
    ensure!(
        dir.is_absolute()
            && dir
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
            && dir.parent().is_some(),
        "Invalid CoreSAN data directory"
    );
    super::storage::check_path(root, &dir)
        .context("Verify local CoreSAN data mount. No fallback.")?;
    let path = root.join(dir.strip_prefix("/")?);
    ensure!(
        path.is_dir(),
        "Missing CoreSAN data directory: {}. Check mount and config.",
        dir.display()
    );
    let db = path.join("vmm-san.db");
    if !db.try_exists()? {
        ensure!(
            fs::read_dir(&path)?.next().is_none(),
            "CoreSAN database missing in non-empty {}. Check backup and mount.",
            dir.display()
        );
        // The daemon may otherwise restore an arbitrary disk mirror into a
        // new database before the administrator has checked the mount.
        let disks = root.join("vmm/san-disks");
        ensure!(
            !disks.try_exists()? || fs::read_dir(disks)?.next().is_none(),
            "CoreSAN disks found without primary DB. Verify mount and backups."
        );
        return Ok(format!(
            "Empty {}. Verify first boot and mount.",
            dir.display()
        ));
    }
    let metadata = fs::symlink_metadata(&db)?;
    ensure!(
        metadata.is_file() && metadata.len() >= 512,
        "Incomplete CoreSAN database in {}. Preserve files.",
        dir.display()
    );
    let mut magic = [0; 16];
    fs::File::open(&db)?.read_exact(&mut magic)?;
    ensure!(
        &magic == b"SQLite format 3\0",
        "Invalid CoreSAN database header. Preserve files."
    );
    if running {
        return Ok(format!("Live DB header present in {}", dir.display()));
    }
    let valid = std::process::Command::new("/usr/bin/python3")
        .args(["-IB", "-c", include_str!("san_identity.py")])
        .arg(&db)
        .stderr(std::process::Stdio::null())
        .status()
        .context("CoreSAN identity check requires Python 3 and SQLite")?;
    ensure!(
        valid.success(),
        "Cannot verify CoreSAN node ID. Preserve DB and WAL. Check backup."
    );
    Ok(format!("CoreSAN node ID present in {}", dir.display()))
}

fn listener(list: &str) -> bool {
    list.lines().any(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.get(3..6) == Some(&["00010000", "0001", "01"][..]) && fields.get(7) == Some(&SOCKET)
    })
}

pub fn check_start(root: &Path) -> Result<()> {
    let socket = root.join(&SOCKET[1..]);
    if socket.is_symlink() || socket.try_exists()? {
        ensure!(
            fs::symlink_metadata(socket)?.file_type().is_socket(),
            "Unexpected file at {SOCKET}. Preserve it and inspect."
        );
    }
    let table = root.join("proc/net/unix");
    if root == Path::new("/") || table.try_exists()? {
        ensure!(
            !listener(&fs::read_to_string(table)?),
            "Management UDS already in use. Check for an existing CoreSAN service."
        );
    }
    data_status(root, false)?;
    Ok(())
}

pub fn diagnostics(root: &Path) -> Vec<String> {
    let mut lines = vec!["=== CoreSAN (read only) ===".to_owned()];
    let socket = root.join(&SOCKET[1..]);
    let listening = fs::symlink_metadata(socket).is_ok_and(|m| m.file_type().is_socket())
        && fs::read_to_string(root.join("proc/net/unix")).is_ok_and(|s| listener(&s));
    if let Err(error) = super::storage::check_server(root) {
        lines.push(format!("STOP: {error}"));
        lines.push("Keep old files. Check local mounts. No replacement storage.".into());
        lines.push("For shared data, manually verify and select an online CoreSAN volume.".into());
    }
    match data_status(root, listening) {
        Ok(status) => lines.push(status),
        Err(error) => {
            lines.push(format!("STOP: {error}"));
            lines.push("Check mount and vmm-san.toml. Do not initialize a new DB.".into());
        }
    }
    if listening {
        lines.push(format!("Listening: {SOCKET}"));
        lines.push("Disk access also needs an online volume and its own UDS.".into());
    } else {
        lines.push(format!("No management UDS listener: {SOCKET}"));
        lines.push("Check F5 and F7 or journalctl -b -u vmm-san. Keep all files.".into());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fixtures::TestDir;

    #[test]
    fn missing_partial_and_existing_state_are_only_inspected() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        let conf = root.join("etc/vmm/vmm-san.toml");
        fs::write(&conf, "[data]\ndata_dir='/var/lib/vmm-san'")?;
        let dir = root.join("var/lib/vmm-san");
        let db = dir.join("vmm-san.db");
        assert!(check_start(&root).is_err());
        assert!(!dir.exists());
        fs::create_dir_all(&dir)?;
        check_start(&root)?;
        assert!(!db.exists());
        fs::write(dir.join("vmm-san.db-wal"), b"previous")?;
        assert!(check_start(&root).is_err());
        assert!(!db.exists());
        fs::write(&db, b"partial")?;
        assert!(check_start(&root).is_err());
        assert_eq!(fs::read(&db)?, b"partial");
        assert_eq!(fs::read(dir.join("vmm-san.db-wal"))?, b"previous");
        let mut bytes = [0; 512];
        bytes[..16].copy_from_slice(b"SQLite format 3\0");
        fs::write(&db, bytes)?;
        assert!(check_start(&root).is_err());
        assert_eq!(fs::read(db)?, bytes);
        fs::write(conf, "[data]\ndata_dir=invalid-secret")?;
        assert!(!diagnostics(&root).join(" ").contains("invalid-secret"));
        Ok(())
    }

    #[test]
    fn identity_check_does_not_change_partial_db_or_recover_in_place() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/custom'",
        )?;
        let dir = root.join("custom");
        fs::create_dir_all(&dir)?;
        let db = dir.join("vmm-san.db");
        let wal = dir.join("vmm-san.db-wal");
        let make = |sql: &str| -> Result<()> {
            ensure!(std::process::Command::new("/usr/bin/python3")
                .args(["-IB", "-c", "import sqlite3,sys,os; db=sqlite3.connect(sys.argv[1]); db.executescript(sys.argv[2]); db.commit(); os._exit(0)"])
                .arg(&db).arg(sql).status()?.success(), "fixture");
            Ok(())
        };
        make("CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
        let partial = fs::read(&db)?;
        assert!(check_start(&root)
            .unwrap_err()
            .to_string()
            .contains("node ID"));
        assert_eq!(fs::read(&db)?, partial);
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        make("PRAGMA journal_mode=WAL; INSERT INTO node_settings VALUES('node_id','ad7bf220-93dd-4e8f-823a-d0335fda2892');")?;
        let before = (fs::read(&db)?, fs::read(&wal)?);
        assert!(!before.1.is_empty());
        check_start(&root)?;
        assert_eq!((fs::read(&db)?, fs::read(&wal)?), before);
        Ok(())
    }

    #[test]
    fn disk_state_prevents_implicit_restore_to_an_empty_directory() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/custom'",
        )?;
        fs::create_dir_all(root.join("custom"))?;
        fs::create_dir_all(root.join("vmm/san-disks/previous"))?;
        assert!(check_start(&root)
            .unwrap_err()
            .to_string()
            .contains("primary DB"));
        assert!(!root.join("custom/vmm-san.db").exists());
        assert!(root.join("vmm/san-disks/previous").is_dir());
        Ok(())
    }

    #[test]
    fn absent_blocked_or_live_management_socket() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::create_dir_all(root.join("var/lib/vmm-san"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/var/lib/vmm-san'",
        )?;
        let path = root.join(&SOCKET[1..]);
        assert!(diagnostics(&root).join(" ").contains("No management UDS"));
        assert!(!path.exists());
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"preserve")?;
        assert!(check_start(&root).is_err());
        assert_eq!(fs::read(&path)?, b"preserve");
        // A live management socket is exercised by coresan-guest.sh.
        let row = format!("0: 2 0 00010000 0001 01 10 {SOCKET}\n");
        assert!(listener(&row));
        fs::remove_file(&path)?;
        fs::create_dir_all(root.join("proc/net"))?;
        fs::write(root.join("proc/net/unix"), &row)?;
        assert!(check_start(&root)
            .unwrap_err()
            .to_string()
            .contains("already in use"));
        assert!(diagnostics(&root).join(" ").contains("No management UDS"));
        assert!(!listener(&row.replace("00010000", "00000000")));
        assert!(!listener(&row.replace("mgmt.sock", "mgmt.sock.old")));
        assert!(!listener(&row.replace("0001 01", "0001 03")));
        Ok(())
    }
}
