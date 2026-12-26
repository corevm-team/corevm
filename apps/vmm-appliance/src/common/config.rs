use std::fs;
use std::path::Path;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ApplianceRole {
    Server,
    Cluster,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplianceConfig {
    pub role: ApplianceRole,
    pub language: String,
    pub version: String,
}

impl ApplianceConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config from {:?}", path))?;
        toml::from_str(&content).context("Failed to parse appliance config TOML")
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("Failed to create config directory")?;
        }
        let content = toml::to_string_pretty(self).context("Failed to serialize appliance config")?;
        fs::write(path, content)
            .with_context(|| format!("Failed to write config to {:?}", path))
    }
}

pub fn service_port(path: &str) -> Option<u16> {
    let cfg = fs::read_to_string(path).ok()?.parse::<toml::Value>().ok()?;
    let port = cfg.get("server")?.get("port")?.as_integer()?;
    u16::try_from(port).ok().filter(|p| *p != 0)
}

pub fn write_vmm_server_config(
    target: &Path,
    port: u16,
    data_dir: &str,
    log_file: &str,
) -> Result<()> {
    write_vmm_server_config_full(target, port, data_dir, log_file, true)
}

pub fn write_vmm_server_config_full(
    target: &Path,
    port: u16,
    data_dir: &str,
    log_file: &str,
    cli_access_enabled: bool,
) -> Result<()> {
    let vmm_dir = target.join("etc/vmm");
    fs::create_dir_all(&vmm_dir).context("Failed to create /etc/vmm directory")?;

    let jwt_secret = generate_jwt_secret()?;

    let config = format!(
        "# CoreVM Server Configuration\n\n\
         [server]\n\
         bind = \"0.0.0.0\"\n\
         port = {port}\n\n\
         [auth]\n\
         jwt_secret = \"{jwt_secret}\"\n\n\
         [api]\n\
         cli_access_enabled = {cli_access}\n\n\
         [storage]\n\
         default_pool = \"{data_dir}/images\"\n\
         iso_pool = \"{data_dir}/isos\"\n\n\
         [vms]\n\
         bios_search_paths = [\"/opt/vmm/bios\"]\n\
         config_dir = \"{data_dir}/vms\"\n\n\
         [logging]\n\
         log_file = \"{log_file}\"\n\
         level = \"info\"\n",
        port = port,
        jwt_secret = jwt_secret,
        cli_access = cli_access_enabled,
        data_dir = data_dir,
        log_file = log_file,
    );

    write_private_config(&vmm_dir.join("vmm-server.toml"), &config)
        .context("Failed to write vmm-server.toml")
}

pub fn write_vmm_cluster_config(
    target: &Path,
    port: u16,
    data_dir: &str,
    log_file: &str,
) -> Result<()> {
    let vmm_dir = target.join("etc/vmm");
    fs::create_dir_all(&vmm_dir).context("Failed to create /etc/vmm directory")?;

    let jwt_secret = generate_jwt_secret()?;

    let config = format!(
        "# CoreVM Cluster Configuration\n\n\
         [server]\n\
         bind = \"0.0.0.0\"\n\
         port = {port}\n\n\
         [auth]\n\
         jwt_secret = \"{jwt_secret}\"\n\n\
         [data]\n\
         data_dir = \"{data_dir}\"\n\n\
         [logging]\n\
         log_file = \"{log_file}\"\n\
         level = \"info\"\n",
        port = port,
        jwt_secret = jwt_secret,
        data_dir = data_dir,
        log_file = log_file,
    );

    write_private_config(&vmm_dir.join("vmm-cluster.toml"), &config)
        .context("Failed to write vmm-cluster.toml")
}

pub fn write_default_config(target: &Path, role: &ApplianceRole) -> Result<()> {
    let vmm_dir = target.join("etc/vmm");
    fs::create_dir_all(&vmm_dir).context("Failed to create /etc/vmm directory")?;

    let config_path = vmm_dir.join("appliance.toml");
    let appliance_config = ApplianceConfig {
        role: role.clone(),
        language: "en_US".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    appliance_config.save(&config_path)?;

    match role {
        ApplianceRole::Server => {
            write_vmm_server_config(target, 8443, "/var/lib/vmm", "/var/log/vmm/vmm-server.log")?;
        }
        ApplianceRole::Cluster => {
            write_vmm_cluster_config(target, 9443, "/var/lib/vmm-cluster", "/var/log/vmm/vmm-cluster.log")?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fixtures::TestDir;
    use std::fs;

    #[test]
    fn test_appliance_config_roundtrip() {
        let dir = TestDir::new();
        let path = dir.join("appliance.toml");

        let config = ApplianceConfig {
            role: ApplianceRole::Cluster,
            language: "de_DE".to_string(),
            version: "1.2.3".to_string(),
        };
        config.save(&path).unwrap();

        let loaded = ApplianceConfig::load(&path).unwrap();
        assert_eq!(loaded.role, ApplianceRole::Cluster);
        assert_eq!(loaded.language, "de_DE");
        assert_eq!(loaded.version, "1.2.3");
    }

    #[test]
    fn test_write_vmm_server_config_keys() {
        let dir = TestDir::new();
        write_vmm_server_config(&dir, 9000, "/data", "/log/vmm.log").unwrap();

        let content = fs::read_to_string(dir.join("etc/vmm/vmm-server.toml")).unwrap();
        assert!(content.contains("[server]"), "missing [server] section");
        assert!(content.contains("port = 9000"), "missing port");
        assert!(content.contains("[auth]"), "missing [auth] section");
        assert!(content.contains("jwt_secret"), "missing jwt_secret");
        assert!(content.contains("[storage]"), "missing [storage] section");
        let parsed: toml::Value = toml::from_str(&content).unwrap();
        assert_eq!(parsed["storage"]["default_pool"].as_str(), Some("/data/images"));
        assert_eq!(parsed["storage"]["iso_pool"].as_str(), Some("/data/isos"));
        assert_eq!(parsed["vms"]["config_dir"].as_str(), Some("/data/vms"));
        assert!(content.contains("[logging]"), "missing [logging] section");
    }

    #[test]
    fn test_write_vmm_cluster_config_keys() {
        let dir = TestDir::new();
        write_vmm_cluster_config(&dir, 9001, "/data", "/log/vmm.log").unwrap();

        let content = fs::read_to_string(dir.join("etc/vmm/vmm-cluster.toml")).unwrap();
        let parsed: toml::Value = toml::from_str(&content).unwrap();
        assert_eq!(parsed["server"]["port"].as_integer(), Some(9001));
        assert_eq!(parsed["data"]["data_dir"].as_str(), Some("/data"));
        assert_eq!(parsed["auth"]["jwt_secret"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn test_write_default_config_server() {
        let dir = TestDir::new();
        write_default_config(&dir, &ApplianceRole::Server).unwrap();

        let appliance = fs::read_to_string(dir.join("etc/vmm/appliance.toml")).unwrap();
        assert!(appliance.contains("Server"), "appliance.toml missing Server role");
        assert!(dir.join("etc/vmm/vmm-server.toml").exists(), "vmm-server.toml not created");
    }

    #[test]
    fn test_write_default_config_cluster() {
        let dir = TestDir::new();
        write_default_config(&dir, &ApplianceRole::Cluster).unwrap();

        let appliance = fs::read_to_string(dir.join("etc/vmm/appliance.toml")).unwrap();
        assert!(appliance.contains("Cluster"), "appliance.toml missing Cluster role");
        assert!(dir.join("etc/vmm/vmm-cluster.toml").exists(), "vmm-cluster.toml not created");
    }
}

fn generate_jwt_secret() -> Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn write_private_config(path: &Path, config: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = fs::OpenOptions::new().create(true).write(true).truncate(true)
        .mode(0o600).open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(config.as_bytes())?;
    Ok(())
}

/// The controller currently advertises server.bind verbatim in AgentRegisterRequest.
/// Resolve a wildcard at service start, keeping the persistent configuration intact.
pub fn prepare_controller() -> Result<()> {
    use super::network::{assigned_ipv4, current_management};
    let (interface, address) = current_management()?;
    let ip = assigned_ipv4(&interface, address.as_deref())?
        .with_context(|| format!("Waiting for management IPv4 on {interface}"))?;
    let source = fs::read_to_string("/etc/vmm/vmm-cluster.toml")?;
    let rendered = controller_config(&source, &ip)?;
    write_private_config(Path::new("/run/vmm-cluster/controller.toml"), &rendered)
}

pub(crate) fn controller_config(source: &str, ip: &str) -> Result<String> {
    let mut config: toml::Value = toml::from_str(source).map_err(|_| anyhow::anyhow!("Invalid controller TOML"))?;
    let server = config.get_mut("server").and_then(toml::Value::as_table_mut)
        .context("Missing [server] section")?;
    if server.get("bind").and_then(toml::Value::as_str).unwrap_or("0.0.0.0") == "0.0.0.0" {
        super::network::validate_cidr(&format!("{ip}/32"))?;
        server.insert("bind".into(), toml::Value::String(ip.into()));
    }
    Ok(toml::to_string(&config)?)
}

#[cfg(test)]
mod controller_tests {
    use super::*;

    #[test]
    fn advertise_management_ip_preserve_port_and_operator_override() {
        let template = "[server]\nbind = '0.0.0.0'\nport = 9443\n[data]\ndata_dir = '/var/lib/vmm-cluster'";
        let rendered = controller_config(template, "10.77.0.13").unwrap();
        let parsed: toml::Value = toml::from_str(&rendered).unwrap();
        assert_eq!(parsed["server"]["bind"].as_str(), Some("10.77.0.13"));
        assert_eq!(parsed["server"]["port"].as_integer(), Some(9443));
        assert_eq!(parsed["data"]["data_dir"].as_str(), Some("/var/lib/vmm-cluster"));
        assert_eq!(controller_config(&rendered, "10.77.0.14").unwrap(), rendered);
        assert!(controller_config(template, "0.0.0.0").is_err());
        assert!(controller_config(template, "127.0.0.1").is_err());
    }
}
