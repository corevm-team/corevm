//! Explicit opt-in for disposable QEMU VirtIO lab disks.
use super::{progress::ProgressState, ApplianceRole, InstallConfig};
use crate::common::{
    network::{detect_interfaces, NetworkConfig},
    system::{detect_disks, DiskInfo},
};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{fs, net::Ipv4Addr, path::Path, process::Command};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    role: ApplianceRole,
    hostname: String,
    disk_serial: String,
    confirm_erase: String,
    root_password: String,
    address: Option<String>,
    gateway: Option<String>,
    #[serde(default)]
    dns: Vec<String>,
    timezone: Option<String>,
    ntp_server: Option<String>,
}

impl Request {
    fn config(self, disks: &[DiskInfo], interface: String) -> Result<InstallConfig> {
        let [disk] = disks else {
            anyhow::bail!("Expected one eligible installation disk");
        };
        ensure!(disk.blank, "Unattended installation requires a blank disk");
        ensure!(
            self.confirm_erase == "/dev/vda"
                && disk.path == Path::new("/dev/vda")
                && !self.disk_serial.trim().is_empty()
                && disk.serial.as_ref() == Some(&self.disk_serial),
            "Disk confirmation or serial mismatch"
        );
        crate::common::network::validate_hostname(&self.hostname)?;
        ensure!(
            self.root_password.len() >= 12 && !self.root_password.chars().any(char::is_control),
            "Invalid root password"
        );
        if let Some(address) = &self.address {
            crate::common::network::validate_cidr(address)?;
            let (ip, bits) = address.split_once('/').context("Expected IPv4/CIDR")?;
            let ip = ip.parse::<Ipv4Addr>()?;
            ensure!(ip.is_private() && (1..=30).contains(&bits.parse::<u8>()?), "Expected private IPv4 subnet");
        }
        ensure!(self.address.is_some() || (self.gateway.is_none() && self.dns.is_empty()),
            "DHCP obtains its own gateway and DNS servers");
        let network = NetworkConfig {
            interface,
            hostname: self.hostname,
            dhcp: self.address.is_none(),
            address: self.address,
            gateway: self.gateway,
            dns: self.dns,
        };
        network.validate()?;
        let timezone = self.timezone.unwrap_or_else(|| "UTC".into());
        crate::common::time::check_zone(Path::new("/"), &timezone)?;
        if let Some(server) = self.ntp_server.as_deref() {
            ensure!(crate::common::time::valid_ntp_server(server), "Invalid NTP source");
            ensure!(network.dhcp || !network.dns.is_empty() || server.parse::<std::net::IpAddr>().is_ok(),
                "Static networking needs DNS for an NTP hostname. Use an IP instead");
        }
        Ok(InstallConfig {
            role: Some(self.role),
            disk: Some(disk.clone()),
            network: Some(network),
            timezone,
            ntp_enabled: self.ntp_server.is_some(),
            ntp_server: self.ntp_server.unwrap_or_default(),
            root_password: self.root_password,
            self_signed_cert: true,
            cli_access_enabled: true,
            server_port: 8443,
            cluster_port: 9443,
            ..Default::default()
        })
    }
}

pub(super) fn run_if_requested() -> Result<bool> {
    let path = Path::new("/sys/firmware/qemu_fw_cfg/by_name/opt/corevm/install/raw");
    if !path.try_exists()? {
        return Ok(false);
    }
    let request: Request = serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| anyhow::anyhow!("Invalid CoreVM installation JSON"))?;
    ensure!(Command::new("udevadm").arg("settle").status()?.success(), "udev failed");
    let interfaces = detect_interfaces()?;
    let [nic] = interfaces.as_slice() else {
        anyhow::bail!("Expected one network interface");
    };
    let config = request.config(&detect_disks()?, nic.name.clone())?;
    ProgressState::unattended(&config)?;
    ensure!(Command::new("systemctl").arg("poweroff").status()?.success(), "Poweroff failed");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        serde_json::from_str(r#"{"role":"Cluster","hostname":"controller",
            "disk_serial":"test1","confirm_erase":"/dev/vda",
            "root_password":"test-only-credential","address":"192.168.76.11/24"}"#).unwrap()
    }

    #[test]
    fn requires_explicit_unique_disk() {
        let disk = DiskInfo {
            path: "/dev/vda".into(),
            serial: Some("test1".into()),
            model: String::new(),
            sequence: 1,
            blank: true,
            size_bytes: 16 << 30,
        };
        let build = |r: Request, disks: &[DiskInfo]| r.config(disks, "ens3".into());
        assert!(build(request(), &[]).is_err());
        assert!(build(request(), &[disk.clone(), disk.clone()]).is_err());
        let mut used = disk.clone();
        used.blank = false;
        assert!(build(request(), &[used]).is_err());
        let disks = &[disk];
        let mut bad = request();
        bad.disk_serial = String::new();
        assert!(build(bad, disks).is_err());
        let mut bad = request();
        bad.confirm_erase = "/dev/vdb".into();
        assert!(build(bad, disks).is_err());
        let mut bad = request();
        bad.root_password.push('\n');
        assert!(build(bad, disks).is_err());
        let mut bad = request();
        bad.address = Some("192.168.1.1/99".into());
        assert!(build(bad, disks).is_err());
        let cfg = build(request(), disks).unwrap();
        assert!(cfg.cli_access_enabled);
        assert_eq!(cfg.role, Some(ApplianceRole::Cluster));
        assert!(!cfg.network.unwrap().dhcp);
        let mut dhcp = request();
        dhcp.address = None;
        assert!(build(dhcp, disks).unwrap().network.unwrap().dhcp);
    }
}

#[cfg(test)]
mod lab;
