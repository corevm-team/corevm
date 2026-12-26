use anyhow::{ensure, Result};
use std::io::Read;
use std::path::Path;

pub const CONTINENTS: &[&str] = &[
    "Africa",
    "America",
    "Antarctica",
    "Asia",
    "Atlantic",
    "Australia",
    "Europe",
    "Indian",
    "Pacific",
    "UTC",
];

pub fn cities_for(region: &str) -> Vec<String> {
    if region == "UTC" {
        return vec!["UTC".into()];
    }
    let table = std::fs::read_to_string("/usr/share/zoneinfo/zone.tab").unwrap_or_default();
    let mut cities: Vec<String> = table
        .lines()
        .filter(|s| !s.starts_with('#'))
        .filter_map(|line| line.split('\t').nth(2)?.split_once('/'))
        .filter(|(area, _)| *area == region)
        .map(|(_, city)| city.to_owned())
        .collect();
    cities.sort();
    cities.dedup();
    cities
}

pub fn check_zone(target: &Path, zone: &str) -> Result<()> {
    ensure!(
        zone.split('/').all(|part| !part.is_empty()
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_+-".contains(&c))),
        "Invalid timezone"
    );
    let mut magic = [0; 4];
    std::fs::File::open(target.join("usr/share/zoneinfo").join(zone))?.read_exact(&mut magic)?;
    ensure!(&magic == b"TZif", "Invalid timezone data");
    Ok(())
}

pub fn valid_ntp_server(value: &str) -> bool {
    if let Ok(ip) = value.parse::<std::net::IpAddr>() {
        return !ip.is_unspecified()
            && !ip.is_multicast()
            && !matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast());
    }
    super::network::valid_dns_name(value.strip_suffix('.').unwrap_or(value))
}
