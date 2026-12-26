//! A durable undo record survives DCUI restart and reboot. Only F1 owns this record.
use crate::common::{
    network::{self, NetworkConfig, NetworkInterface},
    system::set_hostname,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const RECORD: &str = "etc/vmm/f1-rollback.json";
const FILES: [&str; 4] = [
    "etc/systemd/network/10-management.network",
    "etc/resolv.conf",
    "etc/hostname",
    "etc/hosts",
];
const WINDOW: Duration = Duration::from_secs(60);

pub(super) struct Backend {
    pub root: PathBuf,
    pub interfaces: fn() -> Result<Vec<NetworkInterface>>,
    pub reload: fn() -> Result<()>,
    pub probe: fn(&NetworkConfig) -> Result<Option<String>>,
    pub check_dns: fn(&Path, &NetworkConfig) -> Result<()>,
}

pub(super) fn verify_dns(root: &Path, cfg: &NetworkConfig) -> Result<()> {
    if cfg.dhcp || cfg.dns.is_empty() {
        return Ok(());
    }
    let path = root.join("etc/resolv.conf");
    let active = if network::resolved_link(&path) {
        let out = std::process::Command::new("timeout")
            .args(["-k", "1s", "4s", "resolvectl", "dns", &cfg.interface])
            .output()?;
        ensure!(
            out.status.success(),
            "Cannot read DNS from systemd-resolved"
        );
        String::from_utf8(out.stdout)?
    } else {
        ensure!(!path.is_symlink(), "Resolver link changed");
        fs::read_to_string(path)?
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                if fields.next()? == "nameserver" {
                    fields.next()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let servers: Vec<std::net::IpAddr> = active
        .split_whitespace()
        .filter_map(|v| v.parse().ok())
        .collect();
    for dns in &cfg.dns {
        ensure!(servers.contains(&dns.parse()?), "DNS server {dns} missing");
    }
    Ok(())
}

impl Backend {
    pub fn live() -> Self {
        Self {
            root: "/".into(),
            interfaces: network::detect_interfaces,
            reload: || {
                let status = std::process::Command::new("timeout")
                    .args([
                        "-k",
                        "2s",
                        "10s",
                        "systemctl",
                        "restart",
                        "systemd-networkd",
                    ])
                    .status()?;
                ensure!(status.success(), "networkd restart failed ({status})");
                Ok(())
            },
            probe: network::trial_ipv4,
            check_dns: verify_dns,
        }
    }

    pub fn recover(&self) -> Result<bool> {
        let path = self.root.join(RECORD);
        ensure!(!path.is_symlink(), "Invalid rollback file");
        if !path.try_exists()? {
            return Ok(false);
        }
        let backup: [Original; 4] = serde_json::from_slice(&fs::read(path)?)?;
        let mut errors = Vec::new();
        for (file, original) in FILES.iter().zip(backup) {
            if let Err(err) = original.restore(&self.root.join(file)) {
                errors.push(format!("{file}: {err}"));
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join(", "));
        (self.reload)().context("networkd could not reload the old settings")?;
        self.clear()?;
        Ok(true)
    }

    fn clear(&self) -> Result<()> {
        fs::remove_file(self.root.join(RECORD))?;
        File::open(self.root.join("etc/vmm"))?.sync_all()?;
        Ok(())
    }

    fn backup(&self, cfg: &NetworkConfig) -> Result<()> {
        let mut files = Vec::new();
        for name in FILES {
            let path = self.root.join(name);
            if name == "etc/resolv.conf" && (path.is_symlink() || cfg.dhcp) {
                files.push(Original::Unmanaged);
            } else {
                files.push(Original::read(&path)?);
            }
        }
        let path = self.root.join(RECORD);
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let tmp = path.with_extension("tmp");
        if tmp.try_exists()? {
            fs::remove_file(&tmp)?;
        }
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        out.write_all(&serde_json::to_vec(&files)?)?;
        out.sync_all()?;
        // Never replace an undo record after an interrupted or failed recovery.
        fs::hard_link(&tmp, &path).context("Existing F1 backup. Reopen F1 for recovery")?;
        fs::remove_file(tmp)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn undo(&self, reason: &str) -> String {
        match self.recover() {
            Ok(true) => {
                let found = fs::read_to_string(self.root.join(FILES[0])).ok()
                    .and_then(|text| network::management_interface(&text, &(self.interfaces)().ok()?)).is_some();
                let next = if found { "Check IP and access." } else { "Old NIC not found. Use F1 to select a replacement." };
                format!("{reason}. Previous files restored and networkd restarted. {next}")
            },
            Ok(false) => format!("{reason}. Backup missing! Check network in F10."),
            Err(err) => format!("ROLLBACK FAILED: {err:#}. Reopen F1 to retry. Check /etc/vmm/f1-rollback.json in F10. Cause: {reason}"),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Original {
    Unmanaged,
    Missing,
    File { bytes: Vec<u8>, mode: u32 },
}

impl Original {
    fn read(path: &Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.nlink() == 1,
                    "Unsafe file: {}",
                    path.display()
                );
                Ok(Self::File {
                    bytes: fs::read(path)?,
                    mode: meta.mode() & 0o777,
                })
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::Missing),
            Err(err) => Err(err.into()),
        }
    }

    fn restore(self, path: &Path) -> Result<()> {
        match self {
            Self::Unmanaged => return Ok(()),
            Self::Missing => match fs::remove_file(path) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            },
            Self::File { bytes, mode } => {
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .custom_flags(nix::libc::O_NOFOLLOW)
                    .mode(mode)
                    .open(path)?;
                ensure!(file.metadata()?.nlink() == 1, "unexpected link");
                file.set_len(0)?;
                file.write_all(&bytes)?;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
                file.sync_all()?;
            }
        }
        if let Some(dir) = path.parent().filter(|dir| dir.exists()) {
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
}

pub(super) struct Trial {
    cfg: NetworkConfig,
    mac: String,
    deadline: Instant,
    ip: Option<String>,
}

impl Trial {
    pub fn start(io: &Backend, cfg: NetworkConfig) -> Result<Self> {
        cfg.validate()?;
        let mac = network::management_mac(&cfg, &(io.interfaces)()?)?.to_owned();
        ensure!(
            cfg.dns.is_empty()
                || !io.root.join("etc/resolv.conf").is_symlink()
                || network::resolved_link(&io.root.join("etc/resolv.conf")),
            "DNS is managed by a resolver symlink. Clear DNS to leave it untouched."
        );
        io.backup(&cfg)?;
        if let Err(err) =
            network::write_management(&io.root, &cfg, &mac).and_then(|_| (io.reload)())
        {
            bail!("{}", io.undo(&format!("Apply failed: {err:#}")));
        }
        Ok(Self {
            cfg,
            mac,
            deadline: Instant::now() + WINDOW,
            ip: None,
        })
    }

    pub fn prompt(&self) -> String {
        let cfg = &self.cfg;
        let secs = self
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs();
        let state = match &self.ip {
            Some(ip) => format!(
                "Assigned {ip}. Check access from another machine.\n[K] Keep these settings"
            ),
            None => "Waiting for link and IPv4. Cannot confirm yet.".into(),
        };
        format!("Temporary network change ({} s until rollback)\n{}  {}  {}\nAddress: {}\nGateway: {}   DNS: {}\n\n{state}\n[Esc] Restore previous settings",
            secs, cfg.interface, self.mac, cfg.hostname, cfg.address.as_deref().unwrap_or("DHCP"),
            cfg.gateway.as_deref().unwrap_or("-"), cfg.dns.join(", "))
    }

    pub fn update(
        &mut self,
        io: &Backend,
        now: Instant,
        key: Option<crossterm::event::KeyCode>,
    ) -> Option<(bool, String)> {
        use crossterm::event::KeyCode;
        if now >= self.deadline || key == Some(KeyCode::Esc) {
            let why = if now >= self.deadline {
                "Confirmation timed out"
            } else {
                "Cancelled"
            };
            return Some((true, io.undo(why)));
        }
        let result = (|| -> Result<bool> {
            let interfaces = (io.interfaces)()?;
            ensure!(
                network::management_mac(&self.cfg, &interfaces)? == self.mac,
                "Management NIC changed"
            );
            let link = interfaces
                .iter()
                .any(|nic| nic.name == self.cfg.interface && nic.has_link);
            let ip = if link { (io.probe)(&self.cfg)? } else { None };
            let keep =
                matches!(key, Some(KeyCode::Char('k' | 'K'))) && ip.is_some() && ip == self.ip;
            self.ip = ip;
            if !keep {
                return Ok(false);
            }
            ensure!(Instant::now() < self.deadline, "Confirmation timed out");
            (io.check_dns)(&io.root, &self.cfg)?;
            ensure!(Instant::now() < self.deadline, "Confirmation timed out");
            set_hostname(&io.root, &self.cfg.hostname)?;
            // Make the committed files durable before retiring the undo record.
            for name in FILES {
                let path = io.root.join(name);
                if !path.is_symlink() && path.try_exists()? {
                    File::open(&path)?.sync_all()?;
                    File::open(path.parent().unwrap())?.sync_all()?;
                }
            }
            io.clear()?;
            Ok(true)
        })();
        match result {
            Ok(false) => None,
            Ok(true) => Some((
                false,
                "Network confirmed. Restart controller via F5 if its IP changed.".into(),
            )),
            Err(err) => Some((true, io.undo(&format!("Network change failed: {err:#}")))),
        }
    }
}
