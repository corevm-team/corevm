use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::process::Command;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkInterface {
    pub name: String,
    pub mac: String,
    pub has_link: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    pub interface: String,
    pub dhcp: bool,
    pub address: Option<String>, // e.g. "192.168.1.50/24"
    pub gateway: Option<String>,
    pub dns: Vec<String>,
    pub hostname: String,
}

pub fn detect_interfaces() -> Result<Vec<NetworkInterface>> {
    let net_dir = Path::new("/sys/class/net");
    let mut interfaces = Vec::new();

    let entries = fs::read_dir(net_dir).context("Failed to read /sys/class/net")?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "lo" {
            continue;
        }

        let mac_path = entry.path().join("address");
        let mac = fs::read_to_string(&mac_path)
            .unwrap_or_default()
            .trim()
            .to_string();

        let carrier_path = entry.path().join("carrier");
        let has_link = fs::read_to_string(&carrier_path)
            .unwrap_or_default()
            .trim()
            == "1";

        interfaces.push(NetworkInterface { name, mac, has_link });
    }

    Ok(interfaces)
}

/// Generate a unique default hostname based on the MAC address of the first
/// network interface. Format: `COREVM-XXXX` where XXXX are the last 4 hex
/// digits of the MAC (e.g. `COREVM-A3F1`). Falls back to a random suffix
/// derived from `/etc/machine-id` or `getrandom` if no interface is available.
pub fn generate_default_hostname() -> String {
    // Try to derive from the first network interface MAC
    if let Ok(interfaces) = detect_interfaces() {
        if let Some(iface) = interfaces.first() {
            let hex: String = iface.mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
            if hex.len() >= 4 {
                let suffix = &hex[hex.len() - 4..];
                return format!("COREVM-{}", suffix.to_ascii_uppercase());
            }
        }
    }

    // Fallback: use machine-id
    if let Ok(mid) = fs::read_to_string("/etc/machine-id") {
        let trimmed = mid.trim();
        if trimmed.len() >= 4 {
            let suffix = &trimmed[trimmed.len() - 4..];
            return format!("COREVM-{}", suffix.to_ascii_uppercase());
        }
    }

    // Last resort: random 4 hex chars
    let mut buf = [0u8; 2];
    if let Ok(()) = getrandom(&mut buf) {
        return format!("COREVM-{:02X}{:02X}", buf[0], buf[1]);
    }

    "COREVM-0000".to_string()
}

fn getrandom(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(buf)?;
    Ok(())
}

pub const MANAGEMENT_FILE: &str = "/etc/systemd/network/10-management.network";

pub fn validate_cidr(address: &str) -> Result<Ipv4Addr> {
    let (ip, bits) = address.split_once('/').context("Expected IPv4/CIDR")?;
    let ip: Ipv4Addr = ip.parse().context("Invalid IPv4 address")?;
    let bits: u8 = bits.parse().context("Invalid IPv4 prefix")?;
    if !(1..=32).contains(&bits) || ip.is_unspecified() || ip.is_loopback()
        || ip.is_multicast() || ip.is_broadcast() {
        bail!("Invalid management address or prefix");
    }
    if bits < 31 {
        let mask = u32::MAX >> bits;
        let host = u32::from(ip) & mask;
        if host == 0 || host == mask {
            bail!("Use a host address, not the subnet or broadcast address");
        }
    }
    Ok(ip)
}

pub fn valid_dns_name(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(|label|
        (1..=63).contains(&label.len()) && !label.starts_with('-') && !label.ends_with('-')
            && label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        && !name.bytes().all(|c| c.is_ascii_digit() || c == b'.')
}

pub fn validate_hostname(name: &str) -> Result<()> {
    if name.len() > 63 || !valid_dns_name(name) {
        bail!("Invalid hostname or FQDN (max 63 ASCII characters)");
    }
    Ok(())
}

pub fn resolved_link(path: &Path) -> bool {
    fs::read_link(path).is_ok_and(|link| {
        link == Path::new("/run/systemd/resolve/stub-resolv.conf")
            || link == Path::new("/run/systemd/resolve/resolv.conf")
    })
}

impl NetworkConfig {
    pub fn validate(&self) -> Result<()> {
        if self.interface.is_empty() || self.interface == "lo"
            || self.interface.chars().any(|c| c.is_whitespace() || "/=*?[]".contains(c)) {
            bail!("Invalid management interface");
        }
        validate_hostname(&self.hostname)?;
        if !self.dhcp {
            let cidr = self.address.as_deref().context("Missing static IPv4 address")?;
            let ip = validate_cidr(cidr)?;
            if let Some(gw) = &self.gateway {
                let gateway = gw.parse::<Ipv4Addr>().context("Invalid gateway")?;
                let prefix = cidr.split_once('/').unwrap().1.parse::<u8>()?;
                validate_cidr(&format!("{gateway}/{prefix}")).context("Invalid gateway address")?;
                if gateway == ip || (u32::from(ip) ^ u32::from(gateway)) & (u32::MAX << (32 - prefix)) != 0 {
                    bail!("Gateway must be another host in the management subnet");
                }
            }
            for dns in &self.dns {
                let ip = dns.parse::<IpAddr>().context("Invalid DNS server")?;
                if ip.is_unspecified() || ip.is_multicast() || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast()) {
                    bail!("Invalid DNS server");
                }
            }
        }
        Ok(())
    }
}

pub fn management_interface(content: &str, interfaces: &[NetworkInterface]) -> Option<String> {
    let mac = content.lines().find_map(|s| s.strip_prefix("MACAddress="));
    let name = content.lines().find_map(|s| s.strip_prefix("Name="));
    let mut matches = interfaces.iter().filter(|nic| match mac {
        Some(addr) => !addr.is_empty() && nic.mac.eq_ignore_ascii_case(addr),
        None => Some(nic.name.as_str()) == name,
    });
    let selected = matches.next()?;
    matches.next().is_none().then(|| selected.name.clone())
}

pub(crate) fn management_mac<'a>(config: &NetworkConfig, interfaces: &'a [NetworkInterface]) -> Result<&'a str> {
    config.validate()?;
    let nic = interfaces.iter().find(|nic| nic.name == config.interface)
        .context("Selected management interface is missing")?;
    let mac = nic.mac.as_str();
    if mac.len() != 17 || mac.split(':').count() != 6
        || mac.split(':').any(|part| part.len() != 2 || !part.bytes().all(|c| c.is_ascii_hexdigit()))
        || mac == "00:00:00:00:00:00" || u8::from_str_radix(&mac[..2], 16)? & 1 != 0 {
        bail!("Invalid management MAC address");
    }
    if interfaces.iter().filter(|other| other.mac.eq_ignore_ascii_case(mac)).count() != 1 {
        bail!("Management MAC address {mac} is ambiguous");
    }
    Ok(mac)
}

pub fn write_networkd_config(target: &Path, config: &NetworkConfig) -> Result<()> {
    write_management(target, config, management_mac(config, &detect_interfaces()?)?)
}

pub(crate) fn write_management(target: &Path, config: &NetworkConfig, mac: &str) -> Result<()> {
    config.validate()?;
    let network_dir = target.join("etc/systemd/network");
    fs::create_dir_all(&network_dir).context("Failed to create systemd/network dir")?;
    // PCI enumeration and predictable names can change when installation media is removed.
    let mut content = format!("[Match]\nMACAddress={mac}\n\n[Network]\n");
    if config.dhcp {
        content.push_str("DHCP=ipv4\n\n[DHCPv4]\nUseHostname=no\n");
    } else {
        content.push_str(&format!("Address={}\n", config.address.as_deref().unwrap()));
        if let Some(gw) = &config.gateway {
            content.push_str(&format!("Gateway={gw}\n"));
        }
        let mut resolv = String::new();
        for dns in &config.dns {
            content.push_str(&format!("DNS={dns}\n"));
            resolv.push_str(&format!("nameserver {dns}\n"));
        }
        // New appliances use resolved via networkd. Legacy installs use a regular file.
        let path = target.join("etc/resolv.conf");
        if !path.is_symlink() && (target != Path::new("/") || !resolv.is_empty() || target.join("etc/vmm/appliance.toml").exists()) {
            // Keep site search domains and options on legacy appliances.
            if path.try_exists()? {
                for line in fs::read_to_string(&path)?.lines() {
                    if line.split_whitespace().next() != Some("nameserver") {
                        resolv.push_str(line);
                        resolv.push('\n');
                    }
                }
            }
            fs::write(path, resolv).context("Cannot write static DNS configuration")?;
        }
    }
    fs::write(network_dir.join("10-management.network"), content)
        .context("Failed to write systemd network config")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fixtures::TestDir;
    use std::fs;

    #[test]
    fn test_networkd_config_dhcp() {
        let dir = TestDir::new();
        let config = NetworkConfig {
            interface: "eth0".to_string(),
            dhcp: true,
            address: None,
            gateway: None,
            dns: vec![],
            hostname: "corevm-node".to_string(),
        };
        write_management(&dir, &config, "52:54:00:77:00:11").unwrap();

        let content = fs::read_to_string(
            dir.join("etc/systemd/network/10-management.network"),
        ).unwrap();
        assert!(content.contains("MACAddress=52:54:00:77:00:11"), "missing management MAC");
        assert!(!content.contains("\nHostname="), "invalid networkd hostname");
        assert!(content.contains("DHCP=ipv4"), "missing DHCP=ipv4");
        assert!(
            !content.lines().any(|line| line.trim_start().starts_with("Address=")),
            "unexpected Address line"
        );
    }

    #[test]
    fn parallel_network_writes_are_isolated() {
        let write = |dhcp: bool| {
            let dir = TestDir::new();
            let config = NetworkConfig {
                interface: "ens3".into(),
                hostname: "node1".into(),
                dhcp,
                address: (!dhcp).then(|| "10.77.0.11/24".into()),
                gateway: None,
                dns: vec![],
            };
            write_management(&dir, &config, "52:54:00:77:00:11").unwrap();
            dir
        };
        let (dhcp, fixed) = std::thread::scope(|scope| {
            let a = scope.spawn(|| write(true));
            let b = scope.spawn(|| write(false));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(dhcp.as_os_str(), fixed.as_os_str());
        let file = "etc/systemd/network/10-management.network";
        let dhcp_text = fs::read_to_string(dhcp.join(file)).unwrap();
        let static_text = fs::read_to_string(fixed.join(file)).unwrap();
        assert!(dhcp_text.lines().any(|line| line == "DHCP=ipv4"));
        assert!(static_text.lines().any(|line| line == "Address=10.77.0.11/24"));
        let old_path = dhcp.to_path_buf();
        drop(dhcp);
        assert!(!old_path.exists());
        assert!(fixed.join(file).exists());
    }

    #[test]
    fn test_networkd_config_static() {
        let dir = TestDir::new();
        let config = NetworkConfig {
            interface: "ens3".to_string(),
            dhcp: false,
            address: Some("10.0.0.5/24".to_string()),
            gateway: Some("10.0.0.1".to_string()),
            dns: vec!["8.8.8.8".to_string(), "1.1.1.1".to_string()],
            hostname: "corevm-static".to_string(),
        };
        write_management(&dir, &config, "52:54:00:77:00:11").unwrap();

        let content = fs::read_to_string(
            dir.join("etc/systemd/network/10-management.network"),
        ).unwrap();
        assert!(content.contains("MACAddress=52:54:00:77:00:11"), "missing management MAC");
        assert!(fs::read_to_string(dir.join("etc/resolv.conf")).unwrap().contains("nameserver 8.8.8.8"), "missing DNS");
        assert!(!content.contains("DHCP=ipv4"), "unexpected DHCP=ipv4");
        assert!(content.contains("Address=10.0.0.5/24"), "missing Address");
        assert!(content.contains("Gateway=10.0.0.1"), "missing Gateway");
        assert!(content.contains("DNS=8.8.8.8"), "missing first DNS");
        assert!(content.contains("DNS=1.1.1.1"), "missing second DNS");
    }
}

pub fn apply_networkd_config() -> Result<()> {
    // Restart systemd-networkd to pick up new config
    let output = Command::new("systemctl")
        .args(["restart", "systemd-networkd"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .context("Failed to restart systemd-networkd")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("systemctl restart systemd-networkd failed: {}", stderr);
    }
    Ok(())
}

/// Apply network config to the live system and optionally wait for a DHCP lease.
/// Writes config to /, restarts networkd, waits up to `timeout_secs` for an IP.
/// Returns the acquired IP or an error message.
pub fn apply_and_verify(config: &NetworkConfig, timeout_secs: u64) -> Result<String> {
    use std::path::PathBuf;

    // Write config to live system root
    write_networkd_config(&PathBuf::from("/"), config)?;

    // Restart networkd
    apply_networkd_config()?;

    let expected = config.address.as_deref();
    let start = std::time::Instant::now();
    loop {
        if let Some(ip) = assigned_ipv4(&config.interface, expected)? {
            return Ok(ip);
        }
        if start.elapsed().as_secs() >= timeout_secs {
            bail!("{} not assigned on {}", expected.unwrap_or("DHCP lease"), config.interface);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

#[derive(Deserialize)]
struct IpAddrEntry {
    addr_info: Vec<IpAddrInfo>,
}

#[derive(Deserialize)]
struct IpAddrInfo {
    family: String,
    local: String,
    prefixlen: u8,
}

pub fn assigned_ipv4(interface: &str, expected: Option<&str>) -> Result<Option<String>> {
    query_ipv4(interface, expected, false)
}

pub fn trial_ipv4(cfg: &NetworkConfig) -> Result<Option<String>> {
    query_ipv4(&cfg.interface, cfg.address.as_deref(), cfg.dhcp)
}

fn query_ipv4(interface: &str, expected: Option<&str>, dynamic: bool) -> Result<Option<String>> {
    let mut command = Command::new("ip");
    command.args(["-j", "-4", "addr", "show", "dev", interface, "scope", "global"]);
    // When switching to DHCP, a previous static address may still be visible.
    if dynamic {
        command.arg("dynamic");
    }
    let output = command.output()
        .context("Failed to execute ip addr")?;

    if !output.status.success() {
        return Ok(None);
    }

    matching_ipv4(&output.stdout, expected)
}

fn matching_ipv4(json: &[u8], expected: Option<&str>) -> Result<Option<String>> {
    let entries: Vec<IpAddrEntry> =
        serde_json::from_slice(json).context("Failed to parse ip addr JSON")?;

    for entry in entries {
        for info in entry.addr_info {
            if info.family == "inet" && expected.is_none_or(|cidr|
                cidr == format!("{}/{}", info.local, info.prefixlen)) {
                return Ok(Some(info.local));
            }
        }
    }

    Ok(None)
}

/// Resolve the management device again after the live-to-installed boot.
pub fn current_management() -> Result<(String, Option<String>)> {
    let settings = fs::read_to_string(MANAGEMENT_FILE)?;
    let interface = management_interface(&settings, &detect_interfaces()?)
        .context("Management NIC missing or ambiguous. Check its MAC or reselect it in DCUI F1")?;
    let expected = settings.lines().find_map(|s| s.strip_prefix("Address=")).map(str::to_owned);
    if expected.is_none() && !settings.lines().any(|s| matches!(s, "DHCP=yes" | "DHCP=ipv4")) {
        bail!("Missing management address or DHCP setting");
    }
    Ok((interface, expected))
}

#[cfg(test)]
mod first_boot_tests {
    use super::*;

    #[test]
    fn management_follows_mac_across_pci_renumbering() {
        let nic = NetworkInterface {
            name: "ens6".into(), mac: "52:54:00:77:00:13".into(), has_link: true,
        };
        let settings = "[Match]\nMACAddress=52:54:00:77:00:13\n[Network]\nAddress=10.77.0.13/24";
        assert_eq!(management_interface(settings, &[nic.clone()]).as_deref(), Some("ens6"));
        assert!(management_interface(settings, &[]).is_none());
        assert_eq!(management_interface("Name=ens6", &[nic]).as_deref(), Some("ens6"));
    }

    #[test]
    fn static_verification_requires_exact_ip_and_prefix() {
        let json = br#"[{"addr_info":[
            {"family":"inet","local":"192.168.10.8","prefixlen":24},
            {"family":"inet","local":"10.77.0.11","prefixlen":24}
        ]}]"#;
        assert!(matching_ipv4(json, Some("10.77.0.12/24")).unwrap().is_none());
        assert!(matching_ipv4(json, Some("10.77.0.11/16")).unwrap().is_none());
        assert_eq!(matching_ipv4(json, Some("10.77.0.11/24")).unwrap().as_deref(), Some("10.77.0.11"));
        for bad in ["10.77.0.0/24", "10.77.0.255/24", "127.0.0.1/8", "10.77.0.1/33"] {
            assert!(validate_cidr(bad).is_err());
        }
    }
}
