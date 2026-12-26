//! Refuse a local fallback below a missing or foreign storage mount.
use anyhow::{ensure, Context, Result};
use std::fs;
use std::path::{Component, Path};

fn read_table(root: &Path, file: &str) -> Result<String> {
    let path = root.join(file);
    if root != Path::new("/") && !path.try_exists()? {
        return Ok(String::new());
    }
    fs::read_to_string(path).context("Cannot verify storage mount table")
}

pub fn check_path(root: &Path, path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && !path.starts_with("/mnt")
            && !path.starts_with("/media")
            && !path.as_os_str().as_encoded_bytes().starts_with(b"//")
            && !path.components().any(|c| matches!(c, Component::ParentDir)),
        "External or invalid storage path"
    );
    let active = read_table(root, "proc/self/mounts")?;
    let planned = read_table(root, "etc/fstab")?;
    let mut mounted = Vec::new();
    for (table, live) in [(&active, true), (&planned, false)] {
        for line in table.lines() {
            let mut fields = line.split('#').next().unwrap_or("").split_whitespace();
            let (Some(source), Some(target), Some(kind)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let target = target
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\134", "\\");
            if !path.starts_with(&target) {
                continue;
            }
            let options = fields.next().unwrap_or("");
            ensure!(
                !source.contains(':')
                    && !source.starts_with("//")
                    && !options
                        .split(',')
                        .any(|o| matches!(o, "_netdev" | "bind" | "rbind"))
                    && !matches!(
                        kind,
                        "cifs" | "smb3" | "ceph" | "glusterfs" | "9p" | "virtiofs" | "autofs"
                    )
                    && !kind.starts_with("nfs")
                    && !kind.starts_with("fuse."),
                "External storage mount"
            );
            if live {
                mounted.push(target);
            } else {
                ensure!(
                    mounted.contains(&target),
                    "Configured storage mount is absent"
                );
            }
        }
    }
    let parents: Vec<_> = path.ancestors().collect();
    for parent in parents.into_iter().rev() {
        ensure!(
            !root.join(parent.strip_prefix("/")?).is_symlink(),
            "Storage path uses a symlink"
        );
    }
    Ok(())
}

pub fn check_server(root: &Path) -> Result<()> {
    let source = fs::read_to_string(root.join("etc/vmm/vmm-server.toml"))
        .context("Cannot read vmm-server.toml")?;
    let config: toml::Value =
        toml::from_str(&source).map_err(|_| anyhow::anyhow!("Check vmm-server.toml"))?;
    for (key, default) in [
        ("default_pool", "/var/lib/vmm/images"),
        ("iso_pool", "/var/lib/vmm/isos"),
    ] {
        let path = config
            .get("storage")
            .and_then(|s| s.get(key))
            .map_or(Some(default), |v| v.as_str())
            .context("Invalid storage path in vmm-server.toml")?;
        let check = || -> Result<()> {
            let path = Path::new(path);
            check_path(root, path)?;
            if path != Path::new(default) {
                ensure!(
                    root.join(path.strip_prefix("/")?).is_dir(),
                    "Custom pool is missing"
                );
            }
            Ok(())
        };
        check().with_context(|| format!("Check vmm-server.toml [storage].{key}. No fallback."))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fixtures::TestDir;

    #[test]
    fn old_pool_is_preserved_and_local_fallback_is_blocked() -> Result<()> {
        let root = TestDir::new();
        fs::create_dir_all(root.join("etc/vmm"))?;
        fs::create_dir_all(root.join("proc/self"))?;
        let config = root.join("etc/vmm/vmm-server.toml");
        let mounts = root.join("proc/self/mounts");
        let fstab = root.join("etc/fstab");
        let old = "[storage]\ndefault_pool='/srv/old pool/images'\niso_pool='/var/lib/vmm/isos'";
        fs::write(&config, old)?;
        fs::write(&fstab, "host:/old /srv/old\\040pool remote defaults 0 0\n")?;
        assert!(check_server(&root).is_err());
        assert!(super::super::san::diagnostics(&root)
            .join(" ")
            .contains("CoreSAN volume"));
        assert_eq!(fs::read_to_string(&config)?, old);
        assert!(!root.join("srv").exists());
        fs::write(&fstab, "UUID=local /var/lib/vmm ext4 defaults 0 2")?;
        assert!(check_server(&root).is_err());
        fs::write(
            &mounts,
            "/dev/vda5 /var/lib/vmm ext4 rw 0 0\nserver:/pool /srv/old\\040pool remote rw 0 0",
        )?;
        assert!(check_server(&root).is_err());
        fs::write(&config, "[storage]\niso_pool='/mnt/old'")?;
        assert!(check_server(&root).is_err());
        fs::write(&config, "[storage]\ndefault_pool='/var/lib/vmm/images'")?;
        check_server(&root)?;
        check_path(&root, Path::new("/var/lib/vmm-san"))?;
        Ok(())
    }
}
