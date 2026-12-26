use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use anyhow::{bail, Context, Result};

pub fn generate_management_cert(target: &Path, cn: &str, ip: Option<std::net::Ipv4Addr>) -> Result<(PathBuf, PathBuf)> {
    let tls_dir = target.join("etc/vmm/tls");
    fs::create_dir_all(&tls_dir).context("Failed to create TLS directory")?;

    let cert_path = tls_dir.join("server.crt");
    let key_path = tls_dir.join("server.key");

    if cn.is_empty() || !cn.bytes().all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c)) {
        bail!("Invalid certificate hostname");
    }
    let mut san = format!("subjectAltName=DNS:{cn}");
    if let Some(ip) = ip {
        san.push_str(&format!(",IP:{ip}"));
    }
    let subject = format!("/CN={}", cn);
    let output = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:4096",
            "-sha256",
            "-days",
            "3650",
            "-nodes",
            "-keyout",
            key_path.to_str().context("Invalid key path")?,
            "-out",
            cert_path.to_str().context("Invalid cert path")?,
            "-addext", &san,
            "-subj",
            &subject,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .context("Failed to execute openssl")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("openssl failed for CN={}: {}", cn, stderr);
    }

    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;
    Ok((cert_path, key_path))
}

pub fn validate_pair(cert: &Path, key: &Path) -> Result<()> {
    if !cert.is_file() || !key.is_file() {
        bail!("Select existing certificate and key files");
    }
    let cert_pub = Command::new("openssl").args(["x509", "-noout", "-pubkey", "-in"])
        .arg(cert).output()?;
    let key_pub = Command::new("openssl").args(["pkey", "-pubout", "-passin", "pass:", "-in"])
        .arg(key).output()?;
    if !cert_pub.status.success() || !key_pub.status.success()
        || cert_pub.stdout.is_empty() || cert_pub.stdout != key_pub.stdout {
        bail!("Expected a PEM certificate and matching unencrypted private key");
    }
    Ok(())
}

pub fn import_certificates(target: &Path, cert_src: &Path, key_src: &Path) -> Result<()> {
    let tls_dir = target.join("etc/vmm/tls");
    fs::create_dir_all(&tls_dir).context("Failed to create TLS directory")?;

    let cert_dst = tls_dir.join("server.crt");
    let key_dst = tls_dir.join("server.key");

    validate_pair(cert_src, key_src)?;
    let cert = fs::read(cert_src)?;
    let key = fs::read(key_src)?;
    use std::io::Write;
    let mut file = fs::OpenOptions::new().create(true).truncate(true).write(true)
        .mode(0o600).open(&key_dst)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(&key)?;
    fs::write(cert_dst, cert)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_certificate_has_dns_and_static_ip() -> Result<()> {
        let dir = crate::common::fixtures::TestDir::new();
        let (cert, key) = generate_management_cert(&dir, "node1", Some("10.77.0.11".parse()?))?;
        validate_pair(&cert, &key)?;
        assert!(validate_pair(&cert, &cert).is_err());
        let san = Command::new("openssl").args(["x509", "-noout", "-ext", "subjectAltName", "-in"])
            .arg(&cert).output()?;
        let text = String::from_utf8(san.stdout)?;
        assert!(text.contains("DNS:node1") && text.contains("IP Address:10.77.0.11"));
        assert_eq!(fs::metadata(key)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}
