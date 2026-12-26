//! F12 checks the same local status endpoint as the passive host agent.
//! Only the controller observes and timestamps successful heartbeat polls.
use crate::common::{
    config::{service_port, ApplianceConfig, ApplianceRole},
    storage,
};
use crate::dcui::status::{get_service_status, http_get_json};
use serde_json::Value;
use std::{fs, path::Path};

#[derive(Debug, PartialEq)]
enum Registration {
    Absent,
    Managed,
    Unknown,
}

fn registration(root: &Path) -> Registration {
    let read = || -> Option<Registration> {
        let config: toml::Value = fs::read_to_string(root.join("etc/vmm/vmm-server.toml"))
            .ok()?
            .parse()
            .ok()?;
        let dir = match config.get("vms").and_then(|v| v.get("config_dir")) {
            Some(path) => path.as_str()?,
            None => "/var/lib/vmm/vms",
        };
        let path = Path::new(dir).join("cluster.json");
        storage::check_path(root, &path).ok()?;
        let file = root.join(path.strip_prefix("/").ok()?);
        if !file.try_exists().ok()? {
            return Some(Registration::Absent);
        }
        let meta = fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > 65536 {
            return None;
        }
        // Never render config values, addresses, tokens or parse errors.
        let data: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        if data.get("managed")?.as_bool()?
            && ["node_id", "cluster_id", "cluster_url", "agent_token"]
                .iter()
                .all(|key| data[*key].as_str().is_some_and(|s| !s.trim().is_empty()))
        {
            Some(Registration::Managed)
        } else {
            None
        }
    };
    read().unwrap_or(Registration::Unknown)
}

fn local_status(
    root: &Path,
    san: &str,
    port: u16,
    status: Option<&Value>,
) -> anyhow::Result<String> {
    crate::common::san::compare_status(root, reported_id(san, port, status)?)
}

fn reported_id<'a>(san: &str, port: u16, status: Option<&'a Value>) -> anyhow::Result<&'a str> {
    match san {
        "inactive" | "failed" => {
            anyhow::bail!("CoreSAN stopped or failed. Check F5 and journalctl -b -u vmm-san.")
        }
        "activating" => anyhow::bail!("CoreSAN starting. Wait, then press Esc and reopen F12."),
        "active" => (),
        _ => anyhow::bail!("CoreSAN state unknown. Check F5 and refresh F12."),
    }
    anyhow::ensure!(
        port == 7443,
        "CoreSAN port mismatch. Agent expects 127.0.0.1:7443/api/status."
    );
    let json = status.ok_or_else(|| {
        anyhow::anyhow!("Local status unavailable. Retry with Esc then F12. Check 7443 and F7.")
    })?;
    anyhow::ensure!(
        json["running"] == true,
        "CoreSAN not reporting ready. Wait, then press Esc and reopen F12."
    );
    json["node_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("CoreSAN identity missing from status. Preserve DB and WAL. Check F7.")
        })
}

fn hints(
    service: anyhow::Result<String>,
    server: &str,
    mapping: Registration,
    controller: bool,
) -> Vec<String> {
    let mut lines = vec!["=== CoreSAN discovery and controller heartbeat ===".into()];
    let san_unverified = service.is_err();
    lines.push(service.unwrap_or_else(|e| e.to_string()));
    if server == "active" && san_unverified {
        lines.push("vmm-server active. Local management can run without CoreSAN.".into());
    }
    lines.push("Keep cluster.json. Do not reset or re-register the host.".into());
    if server != "active" {
        lines.push("Check vmm-server in F5. A stopped agent cannot answer polls.".into());
    }
    lines.push(
        match mapping {
            Registration::Absent if controller => {
                "Controller role. Local host enrollment is optional."
            }
            Registration::Absent => {
                "No local host mapping. Check standalone role and controller inventory."
            }
            Registration::Unknown => {
                "Host mapping unverified. Check VM config path and cluster.json."
            }
            Registration::Managed => {
                "Host mapping saved. Heartbeat must be verified on the controller."
            }
        }
        .into(),
    );
    lines.push("Controller terminal: host-info <host-id> -> Last Heartbeat (UTC).".into());
    lines.push("If never or stale, check vmm-cluster logs, agent URL, TLS and firewall.".into());
    lines.push("If advancing but SAN absent, check the host's local 7443 status.".into());
    lines
}

fn probe() -> (String, u16, Option<Value>) {
    let san = get_service_status("vmm-san");
    let port = service_port("/etc/vmm/vmm-san.toml").unwrap_or(7443);
    let status = if san == "active" && port == 7443 {
        http_get_json("127.0.0.1:7443", "/api/status")
    } else {
        None
    };
    (san, port, status)
}

pub(crate) fn check_local() -> anyhow::Result<String> {
    let (san, port, status) = probe();
    local_status(Path::new("/"), &san, port, status.as_ref())
}

fn report(
    root: &Path,
    san: &str,
    port: u16,
    status: Option<&Value>,
    server: &str,
    controller: bool,
    listening: bool,
) -> Vec<String> {
    // When the API is silent the UDS alone does not establish a saved ID.
    let id = reported_id(san, port, status);
    let mut lines =
        crate::common::san::service_diagnostics(root, san == "activating", id.is_ok(), listening);
    let service = id.and_then(|value| crate::common::san::compare_status(root, value));
    lines.extend(hints(service, server, registration(root), controller));
    lines
}

pub(super) fn collect() -> Vec<String> {
    let controller = ApplianceConfig::load(Path::new("/etc/vmm/appliance.toml"))
        .is_ok_and(|config| matches!(config.role, ApplianceRole::Cluster));
    let (san, port, status) = probe();
    report(
        Path::new("/"),
        &san,
        port,
        status.as_ref(),
        &get_service_status("vmm-server"),
        controller,
        crate::common::san::management_listening(Path::new("/")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{fixtures::TestDir, terminal_text};
    use serde_json::json;

    #[test]
    fn management_can_remain_active_after_failed_san_confirmation() -> anyhow::Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/var/lib/vmm-san'",
        )?;
        fs::write(root.join("etc/vmm/vmm-server.toml"), "[storage]")?;
        let dir = root.join("var/lib/vmm-san");
        fs::create_dir_all(&dir)?;
        crate::common::san::mark_fresh_target(&root)?;
        assert!(crate::common::san::confirm_start(&root).is_err());
        for server in ["active", "failed"] {
            let lines = report(&root, "failed", 7443, None, server, false, false);
            let dialog = super::super::Dialog { lines, scroll: 0 };
            let text = terminal_text(|frame| dialog.render(frame));
            for msg in [
                "CoreSAN stopped or failed",
                "confirm-san",
                "Do not reset or re-register",
            ] {
                assert!(text.contains(msg), "{text}");
            }
            assert_eq!(text.contains("vmm-server active"), server == "active");
            assert_eq!(
                text.contains("management can run without CoreSAN"),
                server == "active"
            );
            assert_eq!(text.contains("Check vmm-server in F5"), server == "failed");
        }
        // Reproduce the F12 prefix without querying host services. At 80x24
        // there are 17 content rows, followed by the fixed navigation line.
        use super::super::{guest_uefi, Dialog, DialogResult};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let bios = root.join("opt/vmm/bios");
        fs::create_dir_all(&bios)?;
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/iso/guest-ovmf.py"),
            root.join("opt/vmm/check-guest-ovmf"),
        )?;
        fs::write(bios.join("OVMF_CODE_4M.fd"), b"bad code")?;
        let vars = bios.join("OVMF_VARS_4M.fd");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let screen = |dialog: &Dialog| {
            let text = terminal_text(|frame| dialog.render(frame));
            assert_eq!(text.lines().count(), 24);
            assert!(text.lines().all(|row| row.chars().count() == 80));
            assert!(
                text.lines()
                    .nth(20)
                    .unwrap()
                    .contains("[↑↓ PgUp/PgDn] Scroll  [Esc] Close"),
                "{text}"
            );
            text
        };
        for error in ["missing CODE/VARS pair", "checksum mismatch"] {
            if error == "checksum mismatch" {
                fs::write(&vars, b"preserve")?;
            }
            let firmware = guest_uefi(&root);
            assert!(firmware[0].contains(error));
            assert!(firmware
                .last()
                .unwrap()
                .ends_with("Never overwrite guest VARS."));
            for (state, crowded, partial, guidance) in [
                ("activating", false, false, "Esc and reopen F12."),
                ("failed", false, false, "then retry F5."),
                ("activating", true, false, "Esc and reopen F12."),
                ("failed", true, false, "then retry F5."),
                (
                    "failed",
                    true,
                    true,
                    "Never recreate the first-boot marker.",
                ),
            ] {
                // With both storage and partial-DB warnings, the last two
                // firmware lines require scrolling.
                let db = dir.join("vmm-san.db");
                if partial {
                    fs::write(&db, b"partial")?;
                }
                fs::write(
                    root.join("etc/vmm/vmm-server.toml"),
                    if crowded {
                        "[storage]\niso_pool='/mnt/legacy'"
                    } else {
                        "[storage]"
                    },
                )?;
                let mut lines = report(&root, state, 7443, None, "active", false, false);
                lines.extend(firmware.iter().cloned());
                let prefix = lines.clone();
                // Include the following sections so PgDn can advance all
                // ten rows just as in the actual diagnostics dialog.
                lines.extend(
                    [
                        "",
                        "=== System Information ===",
                        "Hostname: node1",
                        "Kernel: fixture",
                        "CPU: fixture",
                        "RAM: fixture",
                        "",
                        "=== Disk Usage ===",
                        "Filesystem Size Used Avail Use% Mounted on",
                        "fixture /",
                        "",
                        "=== Network Interfaces ===",
                    ]
                    .map(String::from),
                );
                let mut dialog = Dialog { lines, scroll: 0 };
                let first = screen(&dialog);
                for msg in [
                    if partial {
                        "Incomplete CoreSAN database"
                    } else {
                        "First boot pending"
                    },
                    guidance,
                    "Do not reset or re-register",
                ] {
                    assert!(first.contains(msg), "{first}");
                }
                assert_eq!(
                    first.contains(firmware.last().unwrap()),
                    !partial,
                    "{first}"
                );
                for code in [KeyCode::Down, KeyCode::Up, KeyCode::PageDown] {
                    assert!(matches!(
                        dialog.handle_key(key(code)),
                        DialogResult::Continue
                    ));
                    let visible = screen(&dialog);
                    if code == KeyCode::Up {
                        assert_eq!(visible, first);
                    } else {
                        assert!(!visible.contains("=== CoreSAN (read only) ==="));
                        assert!(visible.contains(&firmware[0]), "{visible}");
                        if code == KeyCode::PageDown || !partial {
                            assert!(visible.contains(&firmware[1]), "{visible}");
                        } else {
                            assert!(matches!(
                                dialog.handle_key(key(KeyCode::Down)),
                                DialogResult::Continue
                            ));
                            assert!(screen(&dialog).contains(&firmware[1]));
                            assert!(matches!(
                                dialog.handle_key(key(KeyCode::Up)),
                                DialogResult::Continue
                            ));
                        }
                    }
                }
                let next = screen(&dialog);
                for line in prefix {
                    assert!(
                        first.contains(&line) || next.contains(&line),
                        "clipped: {line}"
                    );
                }
                assert!(matches!(
                    dialog.handle_key(key(KeyCode::PageUp)),
                    DialogResult::Continue
                ));
                assert_eq!(screen(&dialog), first);
                assert!(matches!(
                    dialog.handle_key(key(KeyCode::Esc)),
                    DialogResult::Close
                ));
                if partial {
                    assert_eq!(fs::read(&db)?, b"partial");
                    fs::remove_file(db)?;
                }
            }
        }
        assert_eq!(fs::read(vars)?, b"preserve");
        assert!(dir.join(".corevm-first-boot").exists());
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        assert!(!root.join("var/lib/vmm/vms/cluster.json").exists());
        Ok(())
    }

    #[test]
    fn first_boot_waiting_is_distinct_from_missing_persistent_id() -> anyhow::Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/var/lib/vmm-san'",
        )?;
        fs::write(root.join("etc/vmm/vmm-server.toml"), "[storage]")?;
        let dir = root.join("var/lib/vmm-san");
        fs::create_dir_all(&dir)?;
        crate::common::san::mark_fresh_target(&root)?;
        let screen = |state, listening| {
            let lines = report(&root, state, 7443, None, "active", false, listening);
            let dialog = super::super::Dialog { lines, scroll: 0 };
            terminal_text(|frame| dialog.render(frame))
        };
        let db = dir.join("vmm-san.db");
        let text = screen("activating", false);
        assert!(text.contains("First boot pending") && text.contains("Esc and reopen F12"));
        assert!(!text.contains("retry F5") && !db.exists());
        // Inject UDS readiness separately from the unavailable HTTP endpoint.
        let write = |sql: &str| -> anyhow::Result<()> {
            let created = std::process::Command::new("/usr/bin/python3")
                .args(["-IB","-c","import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.executescript(sys.argv[2]); c.close()"])
                .arg(&db).arg(sql).status()?;
            anyhow::ensure!(created.success(), "fixture");
            Ok(())
        };
        write("CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
        let empty = fs::read(&db)?;
        let text = screen("activating", true);
        assert!(text.contains("CoreSAN starting") && !text.contains("node ID missing"));
        let text = screen("active", true);
        for msg in [
            "Listening:",
            "node ID missing in DB",
            "Do not initialize a new DB",
            "Local status unavailable",
            "Do not reset or re-register",
        ] {
            assert!(text.contains(msg), "{text}");
        }
        assert_eq!(fs::read(&db)?, empty);
        assert!(dir.join(".corevm-first-boot").exists());
        write(
            "INSERT INTO node_settings VALUES('node_id','ad7bf220-93dd-4e8f-823a-d0335fda2892');",
        )?;
        fs::remove_file(dir.join(".corevm-first-boot"))?;
        let before = fs::read(&db)?;
        let text = screen("active", true);
        assert!(text.contains("node ID present") && text.contains("Local status unavailable"));
        assert!(!text.contains("node ID missing") && !text.contains("ad7bf220"));
        assert_eq!(fs::read(&db)?, before);
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }

    #[test]
    fn live_identity_is_checked_only_when_ready_without_exposing_values() -> anyhow::Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::write(
            root.join("etc/vmm/vmm-san.toml"),
            "[data]\ndata_dir='/var/lib/vmm-san'",
        )?;
        let dir = root.join("var/lib/vmm-san");
        fs::create_dir_all(&dir)?;
        crate::common::san::mark_fresh_target(&root)?;
        let db = dir.join("vmm-san.db");
        let saved = "ad7bf220-93dd-4e8f-823a-d0335fda2892";
        let other = "bb7bf220-93dd-4e8f-823a-d0335fda2892";
        assert!(std::process::Command::new("/usr/bin/python3")
            .args(["-IB","-c","import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute('CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT)'); c.execute('INSERT INTO node_settings VALUES(?,?)',('node_id',sys.argv[2])); c.commit(); c.close()"])
            .arg(&db).arg(saved).status()?.success());
        let before = fs::read(&db)?;
        for (service, running, id, expected) in [
            ("activating", true, other, "CoreSAN starting"),
            ("active", false, other, "not reporting ready"),
            ("active", true, other, "ID mismatch (DB/API)"),
            (
                "active",
                true,
                "00000000-0000-0000-0000-000000000000",
                "Invalid CoreSAN status ID",
            ),
            ("active", true, "bad", "Invalid CoreSAN status ID"),
            ("active", true, saved, "ID matches database"),
        ] {
            let response = json!({"running":running,"node_id":id,"detail":"private-value"});
            let result = local_status(&root, service, 7443, Some(&response));
            assert_eq!(result.is_ok(), id == saved);
            let cli = match &result {
                Ok(s) => s.clone(),
                Err(e) => format!("{e:#}"),
            };
            let lines = hints(result, "active", Registration::Absent, false);
            let dialog = super::super::Dialog { lines, scroll: 0 };
            let text = terminal_text(|frame| dialog.render(frame));
            for output in [cli, text] {
                assert!(output.contains(expected), "{output}");
                for secret in [saved, id, "private-value"] {
                    assert!(!output.contains(secret));
                }
            }
        }
        // Normal restart after completed first boot, with the full F12 prefix.
        assert!(dir.join(".corevm-first-boot").exists());
        fs::remove_file(dir.join(".corevm-first-boot"))?;
        let response = json!({"running":true,"node_id":other,"detail":"private-value"});
        let mut lines = crate::common::san::diagnostics(&root);
        let result = local_status(&root, "active", 7443, Some(&response));
        let cli = format!("{:?}", result.as_ref().unwrap_err());
        lines.extend(hints(result, "active", Registration::Managed, false));
        let dialog = super::super::Dialog { lines, scroll: 0 };
        let screen = terminal_text(|frame| dialog.render(frame));
        for output in [cli, screen] {
            for msg in [
                "ID mismatch (DB/API)",
                "Keep DB and WAL",
                "Check mount",
                "Do not reset",
            ] {
                assert!(output.contains(msg));
            }
            for hidden in [
                saved,
                other,
                "private-value",
                "CoreSAN starting",
                "ID matches database",
            ] {
                assert!(!output.contains(hidden));
            }
        }
        assert_eq!(before, fs::read(db)?);
        assert!(!dir.join(".corevm-first-boot").exists());
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }

    #[test]
    fn stopped_service_missing_identity_and_unknown_heartbeat_are_distinct() {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm")).unwrap();
        fs::write(
            root.join("etc/vmm/vmm-server.toml"),
            "[vms]\nconfig_dir='/custom'",
        )
        .unwrap();
        assert_eq!(registration(&root), Registration::Absent);
        fs::create_dir_all(root.join("custom")).unwrap();
        let file = root.join("custom/cluster.json");
        fs::write(&file, "{invalid").unwrap();
        assert_eq!(registration(&root), Registration::Unknown);
        let fixture = json!({"managed":true,"node_id":"agent1","cluster_id":"cluster1",
            "cluster_url":"https://controller.invalid","agent_token":"private-value"})
        .to_string();
        fs::write(&file, &fixture).unwrap();
        assert_eq!(registration(&root), Registration::Managed);
        for (service, port, status, expected) in [
            ("activating", 7443, None, "CoreSAN starting"),
            ("inactive", 7443, None, "CoreSAN stopped"),
            ("failed", 7443, None, "CoreSAN stopped"),
            ("active", 7443, None, "Local status unavailable"),
            (
                "active",
                7443,
                Some(json!({"running":true,"node_id":""})),
                "identity missing",
            ),
            (
                "active",
                7443,
                Some(json!({"running":true,"node_id":"san1","claimed_disks":0})),
                "Missing or unreadable /etc/vmm/vmm-san.toml",
            ),
            ("active", 7543, None, "port mismatch"),
        ] {
            let mut lines = crate::common::san::diagnostics(&root);
            lines.extend(hints(
                local_status(&root, service, port, status.as_ref()),
                "active",
                registration(&root),
                false,
            ));
            let dialog = super::super::Dialog { lines, scroll: 0 };
            let text = terminal_text(|frame| dialog.render(frame));
            for msg in [
                expected,
                "mapping saved",
                "Last Heartbeat",
                "never or stale",
                "Do not reset or re-register",
            ] {
                assert!(text.contains(msg), "{text}");
            }
            assert!(!text.contains("private-value") && !text.contains("controller.invalid"));
        }
        assert_eq!(fs::read_to_string(file).unwrap(), fixture);
        let controller = hints(
            local_status(&root, "active", 7443, None),
            "failed",
            Registration::Absent,
            true,
        )
        .join(" ");
        assert!(controller.contains("optional") && controller.contains("stopped agent"));
    }
}
