//! Verify the complete compressed member list and budget both fixed partitions.
use anyhow::{ensure, Context, Result};
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

const MIB: u64 = 1 << 20;
pub const BOOT_MIB: u64 = 512;
pub const ROOT_MIB: u64 = 8192;
const REQUIRED: &[&str] = &[
    "opt/vmm/vmm-appliance",
    "opt/vmm/vmm-server",
    "opt/vmm/vmm-cluster",
    "opt/vmm/vmm-san",
    "opt/vmm/vmm-s3gw",
    "opt/vmm/ui/index.html",
    "usr/sbin/grub-install",
    "usr/sbin/grub-mkconfig",
    "usr/lib/systemd/systemd",
    "etc/hosts",
    "etc/systemd/system/vmm-server.service",
    "etc/systemd/system/vmm-san.service",
    "etc/vmm/vmm-san.toml",
    "etc/systemd/system/vmm-cluster.service",
    "etc/systemd/system/vmm-dcui.service",
];

#[derive(Default)]
pub struct Space {
    boot: u64,
    root: u64,
}

impl Space {
    fn check(&self, boot: u64, root: u64) -> Result<()> {
        // Leave space for GRUB and the first boot's logs and state.
        for (name, payload, reserve, available) in [
            ("/boot", self.boot, 32 * MIB, boot),
            ("/", self.root, 256 * MIB, root),
        ] {
            let needed = payload.checked_add(reserve).context("Archive too large")?;
            ensure!(
                needed <= available,
                "Insufficient space on {name}: need {} MiB including reserve, have {} MiB",
                needed.div_ceil(MIB),
                available / MIB
            );
        }
        Ok(())
    }

    pub fn check_mounted(&self, target: &Path) -> Result<()> {
        fn free(path: &Path) -> Result<u64> {
            let fs = nix::sys::statvfs::statvfs(path)?;
            fs.blocks_available()
                .checked_mul(fs.fragment_size())
                .context("Invalid filesystem size")
        }
        self.check(free(&target.join("boot"))?, free(target)?)
    }
}

pub fn verify_media(archive: &Path, target: &Path) -> Result<Space> {
    ensure!(
        !target.try_exists()? && !target.is_symlink(),
        "Target directory already exists: {}",
        target.display()
    );
    let listing = Command::new("tar")
        .env("LC_ALL", "C")
        .env_remove("TAR_OPTIONS")
        .args(["--numeric-owner", "--quoting-style=escape", "-tvzf"])
        .arg(archive)
        .output()
        .context("Cannot inspect rootfs archive")?;
    ensure!(
        listing.status.success(),
        "Unreadable or truncated rootfs: {}",
        String::from_utf8_lossy(&listing.stderr)
    );
    inspect(&String::from_utf8_lossy(&listing.stdout))
}

fn inspect(listing: &str) -> Result<Space> {
    let mut required: HashSet<_> = REQUIRED.iter().copied().collect();
    let mut san_dir = false;
    let mut kernels = HashSet::new();
    let mut initrds = HashSet::new();
    let mut space = Space::default();
    for line in listing.lines() {
        // GNU tar with --numeric-owner prints mode, uid/gid, size, date, time and path.
        let mut fields = line.split_whitespace();
        let length = fields.nth(2).context("Missing archive member size")?;
        let path = fields.nth(2).context("Missing archive member path")?;
        let path = path.strip_prefix("./").unwrap_or(path);
        if path.trim_end_matches('/') == "var/lib/vmm-san" {
            ensure!(line.starts_with('d'), "Invalid CoreSAN data directory");
            san_dir = true;
        } else {
            ensure!(
                !path.starts_with("var/lib/vmm-san/"),
                "Unexpected CoreSAN state on installation media"
            );
        }
        if !line.starts_with('-') && !line.starts_with('d') {
            continue;
        }
        let size = length.parse::<u64>()?;
        if line.starts_with('-') && size > 0 {
            required.remove(path);
            if let Some(version) = path.strip_prefix("boot/vmlinuz-") {
                kernels.insert(version);
            }
            if let Some(version) = path.strip_prefix("boot/initrd.img-") {
                initrds.insert(version);
            }
        }
        let counter = if path.starts_with("boot/") {
            &mut space.boot
        } else {
            &mut space.root
        };
        let bytes = size
            .max(1)
            .checked_next_multiple_of(4096)
            .context("Invalid file length")?;
        *counter = counter
            .checked_add(bytes)
            .context("Archive size overflow")?;
    }
    ensure!(san_dir, "Missing CoreSAN data directory in rootfs");
    ensure!(
        required.is_empty(),
        "Missing or empty file in rootfs: {}",
        required.iter().min().unwrap()
    );
    ensure!(
        !kernels.is_disjoint(&initrds),
        "Missing matching kernel and initrd in /boot"
    );
    // Reserve filesystem overhead before partitioning. Recheck real free space after mkfs.
    space.check((BOOT_MIB - 48) * MIB, (ROOT_MIB - 768) * MIB)?;
    Ok(space)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fixtures::TestDir;
    use std::fs;

    #[test]
    fn preflight_reads_complete_media_without_writing_target() -> Result<()> {
        let dir = TestDir::new();
        let root = dir.join("root");
        let archive = dir.join("rootfs.tar.gz");
        let target = dir.join("target");
        for name in REQUIRED
            .iter()
            .copied()
            .chain(["boot/vmlinuz-one", "boot/initrd.img-two"])
        {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, b"fixture")?;
        }
        let pack = || -> Result<()> {
            ensure!(
                Command::new("tar")
                    .arg("czf")
                    .arg(&archive)
                    .arg("-C")
                    .arg(&root)
                    .arg(".")
                    .status()?
                    .success(),
                "test archive"
            );
            Ok(())
        };
        pack()?;
        assert!(verify_media(&archive, &target).is_err());
        fs::rename(
            root.join("boot/initrd.img-two"),
            root.join("boot/initrd.img-one"),
        )?;
        pack()?;
        assert!(verify_media(&archive, &target).is_err());
        let san = root.join("var/lib/vmm-san");
        fs::create_dir_all(&san)?;
        fs::write(san.join("vmm-san.db"), b"foreign state")?;
        pack()?;
        assert!(verify_media(&archive, &target).is_err());
        fs::remove_file(san.join("vmm-san.db"))?;
        pack()?;
        verify_media(&archive, &target)?;
        fs::write(root.join(REQUIRED[0]), b"")?;
        pack()?;
        assert!(verify_media(&archive, &target).is_err());
        fs::remove_file(root.join(REQUIRED[0]))?;
        pack()?;
        assert!(verify_media(&archive, &target).is_err());
        fs::OpenOptions::new()
            .write(true)
            .open(&archive)?
            .set_len(64)?;
        assert!(verify_media(&archive, &target).is_err());
        assert!(!target.exists());
        fs::create_dir(&target)?;
        assert!(verify_media(&archive, &target)
            .err()
            .unwrap()
            .to_string()
            .contains("already exists"));
        Ok(())
    }

    #[test]
    fn boot_and_root_have_independent_space_limits() {
        let size = Space {
            boot: 80 * MIB,
            root: 500 * MIB,
        };
        assert!(size.check(112 * MIB, 756 * MIB).is_ok());
        assert!(size
            .check(112 * MIB - 1, 756 * MIB)
            .unwrap_err()
            .to_string()
            .contains("/boot"));
        assert!(size.check(112 * MIB, 756 * MIB - 1).is_err());
        let mut listing = String::from("drwx 0/0 0 date time ./var/lib/vmm-san/\n");
        for path in REQUIRED
            .iter()
            .copied()
            .chain(["boot/vmlinuz-a", "boot/initrd.img-a"])
        {
            listing.push_str(&format!("-rwx 0/0 1 date time ./{path}\n"));
        }
        assert!(inspect(&listing).is_ok());
        for (name, mib) in [("boot/old-initrd", BOOT_MIB), ("usr/payload", ROOT_MIB)] {
            let extra = format!("-rw- 0/0 {} date time ./{name}\n", mib * MIB);
            assert!(inspect(&(listing.clone() + &extra)).is_err());
        }
    }
}
