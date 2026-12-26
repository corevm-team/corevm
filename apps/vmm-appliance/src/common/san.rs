//! Only the installer and the service change the first-boot marker. SQLite stays read-only.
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

const DATA: &str = "var/lib/vmm-san";
const FIRST: &str = ".corevm-first-boot";

// Only the installer can authorize a blank database on the new target.
pub fn mark_fresh_target(root: &Path) -> Result<()> {
    let dir = root.join(DATA);
    ensure!(
        !dir.is_symlink() && fs::read_dir(&dir)?.next().is_none(),
        "Expected an empty CoreSAN directory on the installation target"
    );
    fs::File::create_new(dir.join(FIRST))?.sync_all()?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

const SOCKET: &str = "/run/vmm-san/mgmt.sock";

#[derive(Clone, Copy, PartialEq)]
enum Phase<'a> {
    Compare(&'a str),
    Inspect,
    Running,
    Starting,
    Prepare,
    Confirm,
}

fn finish_marker(dir: &Path) -> Result<()> {
    fs::remove_file(dir.join(FIRST))
        .context("Cannot clear first-boot marker. Check disk and permissions.")?;
    fs::File::open(dir)?
        .sync_all()
        .context("Cannot sync CoreSAN directory. Check disk and retry.")?;
    Ok(())
}

fn data_status(root: &Path, phase: Phase<'_>) -> Result<String> {
    inspect_data(root, phase, finish_marker)
}

fn inspect_data(
    root: &Path,
    phase: Phase<'_>,
    finish: impl FnOnce(&Path) -> Result<()>,
) -> Result<String> {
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
    let marker_path = path.join(FIRST);
    let pending = marker_path.is_symlink() || marker_path.try_exists()?;
    if pending {
        let marker = fs::symlink_metadata(&marker_path)?;
        ensure!(
            path == root.join(DATA) && marker.is_file() && marker.len() == 0,
            "Invalid installer marker. Verify data mount."
        );
    }
    // During ExecStartPost the daemon can still be creating SQLite and
    // committing the first ID. Do not prescribe recovery for that interval.
    if pending && phase == Phase::Starting {
        return Ok("First boot pending. Wait for CoreSAN. Do not create a new node.".into());
    }
    if !db.try_exists()? {
        let mut entries = fs::read_dir(&path)?;
        let first = entries.next().transpose()?;
        let fresh =
            first.as_ref().is_some_and(|e| e.file_name() == FIRST) && entries.next().is_none();
        ensure!(
            fresh || first.is_none(),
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
        ensure!(
            fresh && path == root.join(DATA),
            "Empty CoreSAN directory. Check mount and restore original DB."
        );
        ensure!(
            phase != Phase::Confirm,
            "First boot incomplete. No database yet. Check disk and retry."
        );
        ensure!(
            !matches!(phase, Phase::Compare(_)),
            "CoreSAN DB missing. Check data mount. Keep DB and WAL."
        );
        return Ok(
            "First boot pending. Check confirm-san in F7 and disk space, then retry F5.".into(),
        );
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
    if phase == Phase::Running || (phase == Phase::Confirm && !pending) {
        return Ok(format!("Live DB header present in {}", dir.display()));
    }
    use std::process::{Command, Stdio};
    let mut check = Command::new("/usr/bin/python3");
    check
        .args(["-IB", "-c", include_str!("san_identity.py")])
        .arg(&db)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let valid = if let Phase::Compare(id) = phase {
        // Keep the API value out of argv, logs and terminal output.
        use std::io::Write;
        ensure!(
            id.len() == 36 && id.is_ascii(),
            "Invalid CoreSAN status ID. Check F7."
        );
        let mut child = check.arg("compare").stdin(Stdio::piped()).spawn()?;
        let sent = child.stdin.take().unwrap().write_all(id.as_bytes());
        let result = child.wait()?;
        sent?;
        ensure!(
            result.code() != Some(6),
            "CoreSAN DB changed during check. Retry when stable."
        );
        ensure!(
            result.code() != Some(4),
            "Invalid CoreSAN status ID. Check F7."
        );
        ensure!(
            result.code() != Some(5),
            "CoreSAN ID mismatch (DB/API). Keep DB and WAL. Check mount. Do not reset."
        );
        result
    } else {
        check
            .status()
            .context("CoreSAN identity check requires Python 3 and SQLite")?
    };
    ensure!(
        valid.code() != Some(3),
        "CoreSAN node ID missing in DB. Keep DB and WAL. Check mount/backup."
    );
    ensure!(
        valid.code() != Some(7),
        "Invalid CoreSAN node ID (nil). Keep DB and WAL. Verify mount and backup."
    );
    ensure!(
        valid.success(),
        "Cannot verify CoreSAN node ID. Preserve DB and WAL. Check backup."
    );
    if matches!(phase, Phase::Compare(_)) {
        return Ok("CoreSAN active. Local status ID matches database.".into());
    }
    if pending {
        if matches!(phase, Phase::Prepare | Phase::Confirm) {
            finish(&path)?;
        } else {
            return Ok("Node ID saved. First boot not confirmed. Check confirm-san in F7.".into());
        }
    }
    Ok(format!("CoreSAN node ID present in {}", dir.display()))
}

pub fn compare_status(root: &Path, id: &str) -> Result<String> {
    data_status(root, Phase::Compare(id))
}

fn listener(list: &str) -> bool {
    list.lines().any(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.get(3..6) == Some(&["00010000", "0001", "01"][..]) && fields.get(7) == Some(&SOCKET)
    })
}

fn validate_start(root: &Path, phase: Phase<'_>) -> Result<()> {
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
    data_status(root, phase)?;
    Ok(())
}

// A crash before any DB write leaves the sole marker retryable. Once a DB
// exists, never authorize initialization again, even if clearing the marker failed.
pub fn prepare_start(root: &Path) -> Result<()> {
    validate_start(root, Phase::Prepare)
}

pub fn confirm_start(root: &Path) -> Result<()> {
    data_status(root, Phase::Confirm)?;
    Ok(())
}

pub fn check_start(root: &Path) -> Result<()> {
    validate_start(root, Phase::Inspect)
}

#[cfg(test)]
pub fn diagnostics(root: &Path) -> Vec<String> {
    service_diagnostics(root, false, false, management_listening(root))
}

pub fn management_listening(root: &Path) -> bool {
    let socket = root.join(&SOCKET[1..]);
    fs::symlink_metadata(socket).is_ok_and(|m| m.file_type().is_socket())
        && fs::read_to_string(root.join("proc/net/unix")).is_ok_and(|s| listener(&s))
}

pub fn service_diagnostics(
    root: &Path,
    starting: bool,
    comparing: bool,
    listening: bool,
) -> Vec<String> {
    let mut lines = vec!["=== CoreSAN (read only) ===".to_owned()];
    if let Err(error) = super::storage::check_server(root) {
        lines.push(format!("STOP: {error}"));
        lines.push("Keep old files. Check local mounts. No replacement storage.".into());
        lines.push("For shared data, manually verify and select an online CoreSAN volume.".into());
    }
    let phase = if starting {
        Phase::Starting
    } else if comparing {
        Phase::Running
    } else {
        Phase::Inspect
    };
    match data_status(root, phase) {
        Ok(status) => lines.push(status),
        Err(error) => {
            lines.push(format!("STOP: {error}"));
            lines.push("Check mount and vmm-san.toml. Do not initialize a new DB.".into());
            lines.push("Keep DB and WAL together. Never recreate the first-boot marker.".into());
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
        assert!(check_start(&root).is_err());
        mark_fresh_target(&root)?;
        check_start(&root)?;
        assert!(dir.join(FIRST).exists());
        prepare_start(&root)?;
        assert!(dir.join(FIRST).exists());
        assert!(confirm_start(&root).is_err());
        prepare_start(&root)?;
        assert!(dir.join(FIRST).exists());
        assert!(!db.exists());
        fs::write(dir.join("vmm-san.db-wal"), b"previous")?;
        assert!(mark_fresh_target(&root).is_err());
        assert!(prepare_start(&root).is_err());
        assert!(dir.join(FIRST).exists());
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
    fn failed_marker_write_preserves_committed_identity_and_retries() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/var/lib/vmm-san'",
        )?;
        let dir = root.join(DATA);
        fs::create_dir_all(&dir)?;
        mark_fresh_target(&root)?;
        let db = dir.join("vmm-san.db");
        prepare_start(&root)?;
        ensure!(std::process::Command::new("/usr/bin/python3")
            .args(["-IB", "-c", r#"import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.executescript("CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL); INSERT INTO node_settings VALUES('node_id','ad7bf220-93dd-4e8f-823a-d0335fda2892');")"#])
            .arg(&db).status()?.success(), "fixture");
        let saved = fs::read(&db)?;
        for code in [nix::libc::ENOSPC, nix::libc::EROFS] {
            let error = inspect_data(&root, Phase::Confirm, |_| {
                Err(std::io::Error::from_raw_os_error(code).into())
            })
            .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(code)
            );
            assert!(dir.join(FIRST).exists());
            assert!(diagnostics(&root).join(" ").contains("Node ID saved"));
            assert_eq!(fs::read(&db)?, saved);
        }
        prepare_start(&root)?;
        assert!(!dir.join(FIRST).exists());
        confirm_start(&root)?;
        prepare_start(&root)?;
        assert_eq!(fs::read(&db)?, saved);
        fs::rename(&db, root.join("saved.db"))?;
        assert!(prepare_start(&root).is_err());
        assert!(!db.exists());
        Ok(())
    }

    #[test]
    fn interrupted_first_boot_only_accepts_a_committed_wal_identity() -> Result<()> {
        for committed in [false, true] {
            let root = TestDir::new();
            fs::create_dir_all(root.join("etc/vmm"))?;
            fs::write(
                root.join("etc/vmm/vmm-san.toml"),
                "[data]\ndata_dir='/var/lib/vmm-san'",
            )?;
            let dir = root.join(DATA);
            fs::create_dir_all(&dir)?;
            mark_fresh_target(&root)?;
            prepare_start(&root)?;
            let db = dir.join("vmm-san.db");
            let wal = dir.join("vmm-san.db-wal");
            // Exit without closing SQLite or running the unit's confirmation.
            let writer = std::process::Command::new("/usr/bin/python3")
                .args([
                    "-IB",
                    "-c",
                    r#"
import os, sqlite3, sys
c = sqlite3.connect(sys.argv[1])
c.execute("CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL)")
c.execute("PRAGMA journal_mode=WAL")
c.execute("INSERT INTO node_settings VALUES('node_id','ad7bf220-93dd-4e8f-823a-d0335fda2892')")
if sys.argv[2] == "true":
    c.commit()
os._exit(0)
"#,
                ])
                .arg(&db)
                .arg(committed.to_string())
                .status()?;
            ensure!(writer.success(), "fixture");
            let saved = (fs::read(&db)?, fs::read(&wal)?);
            assert_eq!(check_start(&root).is_ok(), committed);
            assert!(dir.join(FIRST).is_file());
            if committed {
                assert!(!saved.1.is_empty());
                prepare_start(&root)?;
                assert!(!dir.join(FIRST).exists());
                confirm_start(&root)?;
                prepare_start(&root)?;
                compare_status(&root, "ad7bf220-93dd-4e8f-823a-d0335fda2892")?;
            } else {
                for check in [prepare_start, confirm_start, prepare_start] {
                    assert!(check(&root)
                        .unwrap_err()
                        .to_string()
                        .contains("node ID missing"));
                    assert!(dir.join(FIRST).is_file());
                }
            }
            assert_eq!((fs::read(&db)?, fs::read(&wal)?), saved);
        }
        Ok(())
    }

    #[test]
    fn nil_uuid_cannot_confirm_first_boot() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/var/lib/vmm-san'",
        )?;
        let dir = root.join(DATA);
        fs::create_dir_all(&dir)?;
        mark_fresh_target(&root)?;
        let db = dir.join("vmm-san.db");
        let nil = "00000000-0000-0000-0000-000000000000";
        let created = std::process::Command::new("/usr/bin/python3")
            .args(["-IB", "-c", "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute('CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT)'); c.execute('INSERT INTO node_settings VALUES(?,?)',('node_id',sys.argv[2])); c.commit(); c.close()"])
            .arg(&db).arg(nil).status()?;
        ensure!(created.success(), "fixture");
        let before = fs::read(&db)?;
        for check in [check_start, prepare_start, confirm_start] {
            let error = check(&root)
                .expect_err("nil UUID passed validation")
                .to_string();
            assert!(error.contains("Invalid CoreSAN node ID") && !error.contains(nil));
            assert_eq!(fs::read(&db)?, before);
            assert!(dir.join(FIRST).is_file());
            assert_eq!(fs::read_dir(&dir)?.count(), 2);
        }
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
            .contains("node ID missing"));
        assert!(diagnostics(&root).join(" ").contains("node ID missing"));
        assert_eq!(fs::read(&db)?, partial);
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        make("PRAGMA journal_mode=WAL; INSERT INTO node_settings VALUES('node_id','ad7bf220-93dd-4e8f-823a-d0335fda2892');")?;
        let before = (fs::read(&db)?, fs::read(&wal)?);
        assert!(!before.1.is_empty());
        check_start(&root)?;
        compare_status(&root, "ad7bf220-93dd-4e8f-823a-d0335fda2892")?;
        assert!(
            compare_status(&root, "bd7bf220-93dd-4e8f-823a-d0335fda2892")
                .unwrap_err()
                .to_string()
                .contains("ID mismatch")
        );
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
    fn delayed_san_mount_blocks_first_boot_even_with_root_marker() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::create_dir_all(root.join("proc/self"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/var/lib/vmm-san'",
        )?;
        let dir = root.join(DATA);
        fs::create_dir_all(&dir)?;
        mark_fresh_target(&root)?;
        let mounts = root.join("proc/self/mounts");
        let base = "/dev/vda4 / ext4 rw 0 0\n/dev/vda5 /var/lib/vmm ext4 rw 0 0\n";
        fs::write(&mounts, base)?;
        fs::write(root.join("etc/fstab"), "UUID=data /var/lib/vmm ext4 defaults 0 2\nUUID=san /var/lib/vmm-san ext4 defaults 0 2\n")?;
        for _ in 0..2 {
            assert!(format!("{:#}", prepare_start(&root).unwrap_err())
                .contains("Configured storage mount is absent"));
            assert!(dir.join(FIRST).exists());
            assert!(!dir.join("vmm-san.db").exists());
        }
        fs::write(
            mounts,
            format!("{base}/dev/vdb1 /var/lib/vmm-san ext4 rw 0 0\n"),
        )?;
        prepare_start(&root)?;
        assert!(!dir.join("vmm-san.db").exists());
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
