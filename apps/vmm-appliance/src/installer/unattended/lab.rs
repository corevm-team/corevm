//! Exercise the installer writers in private directories, without touching live devices.
use super::{DiskInfo, Request};
use crate::common::{
    config::{controller_config, service_port},
    firewall::{write_nftables_config, FirewallConfig},
    fixtures::TestDir,
    network::{management_interface, management_mac, write_management, NetworkInterface},
};
use crate::installer::progress::write_service_configs;
use anyhow::Result;
use std::fs;

fn request(name: &str, address: &str) -> Request {
    serde_json::from_value(serde_json::json!({
        "role": if name == "controller" { "Cluster" } else { "Server" },
        "hostname": name, "disk_serial":"mock", "confirm_erase":"/dev/vda",
        "root_password":"fixture-only-login", "address": address
    }))
    .unwrap()
}

fn disk() -> DiskInfo {
    DiskInfo {
        path: "/dev/vda".into(),
        serial: Some("mock".into()),
        size_bytes: 16 << 30,
        blank: true,
        sequence: 1,
        model: "test".into(),
    }
}

fn nic(name: &str, mac: &str) -> NetworkInterface {
    NetworkInterface {
        name: name.into(),
        mac: mac.into(),
        has_link: true,
    }
}

#[test]
fn three_lab_addresses_and_rules() -> Result<()> {
    for (name, n) in [("node1", 11), ("node2", 12), ("controller", 13)] {
        let ip = format!("10.77.0.{n}");
        let mac = format!("52:54:00:77:00:{n}");
        let cfg = request(name, &format!("{ip}/24")).config(&[disk()], "ens3".into())?;
        let net = cfg.network.as_ref().unwrap();
        let target = TestDir::new();
        let interfaces = [nic("ens3", &mac)];
        write_management(&target, net, management_mac(net, &interfaces)?)?;
        let text = fs::read_to_string(target.join("etc/systemd/network/10-management.network"))?;
        assert_eq!(
            text,
            format!("[Match]\nMACAddress={mac}\n\n[Network]\nAddress={ip}/24\n")
        );
        // Live ens3 may belong to a different NIC after removing installation media.
        let installed = [nic("ens3", "52:54:00:77:00:99"), nic("ens4", &mac)];
        assert_eq!(
            management_interface(&text, &installed).as_deref(),
            Some("ens4")
        );
        assert_eq!(cfg.server_port, 8443);
        assert_eq!(cfg.controller_port(), (n == 13).then_some(9443));

        // F2 may override either port independently of unattended defaults.
        for (server, controller) in [(8443, 9443), (19443, 18443)] {
            let mut cfg = cfg.clone();
            cfg.server_port = server;
            cfg.cluster_port = controller;
            let ctl = cfg.controller_port();
            let fw = FirewallConfig::appliance(server, ctl)?;
            write_service_configs(&target, server, ctl, cfg.cli_access_enabled)?;
            write_nftables_config(&target, &fw)?;
            let server_path = target.join("etc/vmm/vmm-server.toml");
            let parsed: toml::Value = toml::from_str(&fs::read_to_string(&server_path)?)?;
            assert_eq!(service_port(server_path.to_str().unwrap()), Some(server));
            assert_eq!(parsed["vms"]["bios_search_paths"][0].as_str(), Some("/opt/vmm/bios"));
            assert_eq!(parsed["server"]["bind"].as_str(), Some("0.0.0.0"));
            assert!(parsed["server"].get("tls_cert").is_none());
            assert_eq!(parsed["api"]["cli_access_enabled"].as_bool(), Some(true));
            let cluster_path = target.join("etc/vmm/vmm-cluster.toml");
            if n == 13 {
                let src = fs::read_to_string(cluster_path)?;
                let live: toml::Value = toml::from_str(&controller_config(&src, &ip)?)?;
                assert_eq!(live["server"]["bind"].as_str(), Some("10.77.0.13"));
                assert_eq!(
                    live["server"]["port"].as_integer(),
                    Some(i64::from(controller))
                );
            } else {
                assert!(!cluster_path.exists());
            }
            let rules = fs::read_to_string(target.join("etc/nftables.conf"))?;
            let mut actual: Vec<u16> = rules
                .lines()
                .filter_map(|line| {
                    line.trim()
                        .strip_prefix("tcp dport ")?
                        .strip_suffix(" accept")
                })
                .map(|s| s.parse().unwrap())
                .collect();
            let mut expected = vec![22, server, 7443, 7444, 9000];
            if n == 13 {
                expected.push(controller);
            }
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, expected);
            assert!(rules.contains("udp dport 7445 accept"));
            assert!(rules.contains("hook output priority 0; policy accept"));
            assert!(rules.contains("ct state established,related accept"));
        }
    }
    Ok(())
}

#[test]
fn reject_invalid_lab_networks_and_ambiguous_management() -> Result<()> {
    for bad in [
        "10.77.0.0/24",
        "10.77.0.255/24",
        "10.77.0.11/31",
        "198.51.100.1/24",
        "10.77.0.11",
    ] {
        assert!(
            request("node1", bad)
                .config(&[disk()], "ens3".into())
                .is_err(),
            "{bad}"
        );
    }
    let net = request("controller", "10.77.0.13/24")
        .config(&[disk()], "ens3".into())?
        .network
        .unwrap();
    let mac = "52:54:00:77:00:13";
    let duplicate = [nic("ens3", mac), nic("ens4", mac)];
    assert!(management_mac(&net, &duplicate).is_err());
    assert!(management_interface(&format!("MACAddress={mac}"), &duplicate).is_none());
    assert!(management_mac(&net, &duplicate[1..]).is_err());
    for bad in [
        "",
        "00:00:00:00:00:00",
        "ff:ff:ff:ff:ff:ff",
        "01:54:00:77:00:13",
        "52:54:00:77:00:zz",
    ] {
        assert!(management_mac(&net, &[nic("ens3", bad)]).is_err(), "{bad}");
    }
    Ok(())
}

#[test]
fn reject_service_collisions_before_installation() {
    for reserved in [0, 22, 7443, 7444, 9000] {
        assert!(FirewallConfig::appliance(reserved, None).is_err());
        assert!(FirewallConfig::appliance(8443, Some(reserved)).is_err());
    }
    assert!(FirewallConfig::appliance(18443, Some(18443)).is_err());
    // Discovery uses UDP, so TCP 7445 remains available.
    assert!(FirewallConfig::appliance(7445, Some(65535)).is_ok());
}

#[test]
fn site_identity_resolver_and_time_survive_installation() -> Result<()> {
    use crate::common::system::{configure_chrony, set_hostname, set_timezone};
    let mut r = request("node1.site.example", "10.77.0.11/24");
    r.gateway = Some("10.77.0.1".into());
    r.dns = vec!["10.77.0.2".into(), "2001:db8::53".into()];
    r.timezone = Some("America/Argentina/Buenos_Aires".into());
    r.ntp_server = Some("time.site.example".into());
    let cfg = r.config(&[disk()], "ens3".into())?;
    let net = cfg.network.as_ref().unwrap();
    let dir = TestDir::new();
    fs::create_dir_all(dir.join("etc"))?;
    fs::write(
        dir.join("etc/hosts"),
        "127.0.0.1 localhost\n::1 localhost\n",
    )?;
    std::os::unix::fs::symlink(
        "/run/systemd/resolve/stub-resolv.conf",
        dir.join("etc/resolv.conf"),
    )?;
    set_hostname(&dir, &net.hostname)?;
    set_hostname(&dir, &net.hostname)?;
    assert_eq!(
        fs::read_to_string(dir.join("etc/hostname"))?,
        "node1.site.example\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("etc/hosts"))?,
        "127.0.0.1 localhost\n::1 localhost\n127.0.1.1\tnode1.site.example node1\n"
    );
    write_management(&dir, net, "52:54:00:77:00:11")?;
    let link = fs::read_to_string(dir.join("etc/systemd/network/10-management.network"))?;
    assert!(link.contains("Gateway=10.77.0.1\nDNS=10.77.0.2\nDNS=2001:db8::53\n"));
    assert!(crate::common::network::resolved_link(
        &dir.join("etc/resolv.conf")
    ));
    let zone = format!("usr/share/zoneinfo/{}", cfg.timezone);
    fs::create_dir_all(dir.join(&zone).parent().unwrap())?;
    fs::copy(format!("/{zone}"), dir.join(&zone))?;
    set_timezone(&dir, &cfg.timezone)?;
    assert_eq!(
        fs::read_link(dir.join("etc/localtime"))?,
        std::path::Path::new(&format!("/{zone}"))
    );
    assert_eq!(
        fs::read_to_string(dir.join("etc/timezone"))?.trim(),
        cfg.timezone
    );
    configure_chrony(&dir, cfg.ntp_enabled, &cfg.ntp_server)?;
    assert!(fs::read_to_string(dir.join("etc/chrony/chrony.conf"))?
        .contains("server time.site.example iburst"));
    assert!(set_timezone(&dir, "../etc/hostname").is_err());
    Ok(())
}

#[test]
fn reject_invalid_site_settings_before_disk_changes() {
    let bad = |r: Request| assert!(r.config(&[disk()], "ens3".into()).is_err());
    for name in [
        "node..site",
        "-node.example",
        "node.site-",
        "node.site.",
        "10.77.0.2",
    ] {
        bad(request(name, "10.77.0.11/24"));
    }
    let base = || request("node1.example", "10.77.0.11/24");
    for gateway in ["10.77.0.11", "10.77.1.1", "10.77.0.255"] {
        let mut r = base();
        r.gateway = Some(gateway.into());
        bad(r);
    }
    for source in [
        "time.site",
        "time\nserver evil",
        "999.999.999.999",
        "::",
        "foo..",
    ] {
        let mut r = base();
        r.ntp_server = Some(source.into());
        bad(r);
    }
    let mut r = base();
    r.address = None;
    r.dns = vec!["10.77.0.2".into()];
    bad(r);
    let mut r = base();
    r.timezone = Some("Europe/Nonexistent".into());
    bad(r);
    let mut r = base();
    r.dns = vec!["0.0.0.0".into()];
    bad(r);
}
