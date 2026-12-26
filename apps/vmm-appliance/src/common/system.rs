use std::path::{Path, PathBuf};
use std::process::Command;
use std::fs;
use std::io::Write;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use sysinfo::System;

#[derive(Debug, Clone, PartialEq)]
pub struct DiskInfo {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub model: String,
    pub serial: Option<String>,
    pub sequence: u64,
    pub blank: bool,
}

fn run_cmd(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .with_context(|| format!("Failed to execute: {} {}", program, args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Command failed: {} {}\nstderr: {}", program, args.join(" "), stderr);
    }
    Ok(())
}

fn run_cmd_output(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("Failed to execute: {} {}", program, args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Command failed: {} {}\nstderr: {}", program, args.join(" "), stderr);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Deserialize)]
struct LsblkOutput {
    blockdevices: Vec<LsblkDevice>,
}

#[derive(Deserialize)]
struct LsblkDevice {
    name: String,
    size: u64,
    model: Option<String>,
    #[serde(rename = "type")]
    dev_type: String,
    serial: Option<String>,
    ro: bool,
    fstype: Option<String>,
    pttype: Option<String>,
    mountpoints: Vec<Option<String>>,
    #[serde(default)]
    children: Vec<LsblkDevice>,
}

impl LsblkDevice {
    fn idle(&self) -> bool {
        !self.ro && self.mountpoints.iter().all(Option::is_none)
            && self.children.iter().all(|d| d.dev_type == "part" && d.idle())
    }
}

// Reserve 1 MiB at both ends for alignment and GPT metadata.
pub fn swap_gib(bytes: u64, efi: bool, ram_gib: u64) -> Option<u64> {
    let fixed = 2 + if efi { 256 } else { 1 } + 512 + 8192 + 1024;
    let available = (bytes / (1024 * 1024)).checked_sub(fixed)? / 1024;
    (available > 0).then(|| ram_gib.clamp(1, 8).min(available))
}

pub fn detect_disks() -> Result<Vec<DiskInfo>> {
    let output = run_cmd_output("lsblk", &["-Jb", "-o", "NAME,SIZE,MODEL,TYPE,SERIAL,RO,MOUNTPOINTS,FSTYPE,PTTYPE"])?;
    let parsed: LsblkOutput = serde_json::from_str(&output).context("Invalid lsblk output")?;
    let efi = is_efi_booted();
    parsed.blockdevices.into_iter()
        .filter(|d| d.dev_type == "disk" && !d.name.starts_with("fd") && d.idle()
            && swap_gib(d.size, efi, 1).is_some())
        .map(|d| {
            // Linux diskseq changes when the kernel reuses a device name.
            let sequence = fs::read_to_string(format!("/sys/class/block/{}/diskseq", d.name))?
                .trim().parse()?;
            Ok(DiskInfo {
                path: PathBuf::from(format!("/dev/{}", d.name)),
                size_bytes: d.size,
                model: d.model.unwrap_or_default().trim().to_string(),
                blank: d.children.is_empty() && d.fstype.is_none() && d.pttype.is_none(),
                serial: d.serial.or_else(|| {
                    fs::read_to_string(format!("/sys/class/block/{}/serial", d.name))
                        .ok().map(|s| s.trim().to_owned())
                }),
                sequence,
            })
        }).collect()
}

fn part_path(disk: &Path, num: u32) -> String {
    let disk_str = disk.to_str().unwrap_or("");
    if disk_str.contains("nvme") || disk_str.contains("mmcblk") {
        format!("{}p{}", disk_str, num)
    } else {
        format!("{}{}", disk_str, num)
    }
}

pub fn partition_disk(selected: &DiskInfo, efi: bool) -> Result<()> {
    let disk_str = selected.path.to_str().context("Invalid disk path")?;
    let ram_gib = get_ram_bytes() / (1024 * 1024 * 1024);
    let swap_gib = swap_gib(selected.size_bytes, efi, ram_gib).context("Disk too small")?;
    if !detect_disks()?.contains(selected) {
        bail!("Selected disk changed or is in use");
    }

    write_gpt(disk_str, efi, swap_gib)?;
    run_cmd("partprobe", &[disk_str])?;
    run_cmd("udevadm", &["settle"])?;
    Ok(())
}

fn write_gpt(disk_str: &str, efi: bool, swap_gib: u64) -> Result<()> {
    run_cmd("parted", &["-s", disk_str, "mklabel", "gpt"])
        .context("Failed to create GPT label")?;

    let mut offset_mib: u64 = 1;

    if efi {
        // EFI System Partition (256 MiB)
        let end = offset_mib + 256;
        run_cmd("parted", &[
            "-s", disk_str,
            "mkpart", "EFI", "fat32",
            &format!("{}MiB", offset_mib),
            &format!("{}MiB", end),
        ])
        .context("Failed to create EFI partition")?;
        run_cmd("parted", &["-s", disk_str, "set", "1", "esp", "on"])
            .context("Failed to set ESP flag")?;
        offset_mib = end;
    } else {
        // BIOS Boot Partition (1 MiB, required for GPT + BIOS GRUB)
        let end = offset_mib + 1;
        run_cmd("parted", &[
            "-s", disk_str,
            "mkpart", "bios_boot",
            &format!("{}MiB", offset_mib),
            &format!("{}MiB", end),
        ])
        .context("Failed to create BIOS boot partition")?;
        run_cmd("parted", &["-s", disk_str, "set", "1", "bios_grub", "on"])
            .context("Failed to set bios_grub flag")?;
        offset_mib = end;
    }

    // boot (512 MiB)
    let boot_end = offset_mib + 512;
    run_cmd("parted", &[
        "-s", disk_str,
        "mkpart", "boot", "ext4",
        &format!("{}MiB", offset_mib),
        &format!("{}MiB", boot_end),
    ])
    .context("Failed to create boot partition")?;
    offset_mib = boot_end;

    // swap
    let swap_end = offset_mib + swap_gib * 1024;
    run_cmd("parted", &[
        "-s", disk_str,
        "mkpart", "swap", "linux-swap",
        &format!("{}MiB", offset_mib),
        &format!("{}MiB", swap_end),
    ])
    .context("Failed to create swap partition")?;
    offset_mib = swap_end;

    // root (8 GiB)
    let root_end = offset_mib + 8 * 1024;
    run_cmd("parted", &[
        "-s", disk_str,
        "mkpart", "root", "ext4",
        &format!("{}MiB", offset_mib),
        &format!("{}MiB", root_end),
    ])
    .context("Failed to create root partition")?;
    offset_mib = root_end;

    // data (rest)
    run_cmd("parted", &[
        "-s", disk_str,
        "mkpart", "data", "ext4",
        &format!("{}MiB", offset_mib),
        "100%",
    ])
    .context("Failed to create data partition")?;

    Ok(())
}

pub fn format_partitions(disk: &Path, efi: bool) -> Result<()> {
    // Layout: 1=EFI/bios_boot, 2=boot, 3=swap, 4=root, 5=data
    if efi {
        run_cmd("mkfs.vfat", &["-F32", &part_path(disk, 1)])
            .context("Failed to format EFI partition")?;
    }
    // Partition 1 (bios_boot) is not formatted when BIOS — it's raw
    run_cmd("mkfs.ext4", &["-F", &part_path(disk, 2)])
        .context("Failed to format boot partition")?;
    run_cmd("mkswap", &[&part_path(disk, 3)]).context("Failed to create swap")?;
    run_cmd("mkfs.ext4", &["-F", &part_path(disk, 4)])
        .context("Failed to format root partition")?;
    run_cmd("mkfs.ext4", &["-F", &part_path(disk, 5)])
        .context("Failed to format data partition")?;
    Ok(())
}

#[derive(Default)]
pub struct Mounts(Vec<PathBuf>);

impl Mounts {
    fn mount(&mut self, args: &[&str], path: PathBuf) -> Result<()> {
        fs::create_dir_all(&path)?;
        let mut args = args.to_vec();
        args.push(path.to_str().context("Invalid mount path")?);
        run_cmd("mount", &args)?;
        self.0.push(path);
        Ok(())
    }

    pub fn unmount(&mut self) -> Result<()> {
        while let Some(path) = self.0.last() {
            run_cmd("umount", &[path.to_str().context("Invalid mount path")?])?;
            self.0.pop();
        }
        Ok(())
    }
}

impl Drop for Mounts {
    fn drop(&mut self) {
        if let Err(err) = self.unmount() {
            eprintln!("Installer cleanup failed: {err:#}");
        }
    }
}

pub fn mount_target(disk: &Path, target: &Path, efi: bool) -> Result<Mounts> {
    let mut mounts = Mounts::default();
    mounts.mount(&[&part_path(disk, 4)], target.to_owned())?;
    mounts.mount(&[&part_path(disk, 2)], target.join("boot"))?;
    if efi {
        mounts.mount(&[&part_path(disk, 1)], target.join("boot/efi"))?;
    }
    mounts.mount(&[&part_path(disk, 5)], target.join("var/lib/vmm"))?;
    Ok(mounts)
}

pub fn extract_rootfs(tarball: &Path, target: &Path) -> Result<()> {
    run_cmd(
        "tar",
        &[
            "xzf",
            tarball.to_str().context("Invalid tarball path")?,
            "-C",
            target.to_str().context("Invalid target path")?,
        ],
    )
    .context("Failed to extract rootfs tarball")
}

pub fn install_grub(target: &Path, disk: &Path, efi: bool) -> Result<()> {
    let target_str = target.to_str().context("Invalid target path")?;
    let disk_str = disk.to_str().context("Invalid disk path")?;

    let mut mounts = Mounts::default();
    for src in ["/dev", "/proc", "/sys"] {
        mounts.mount(&["--bind", src], target.join(&src[1..]))?;
    }
    run_cmd("chroot", &[target_str, "ssh-keygen", "-A"])?;

    // Ensure /boot/grub exists (grub-install needs it to find the device)
    let grub_dir = target.join("boot/grub");
    fs::create_dir_all(&grub_dir)?;

    let grub_result = if efi {
        run_cmd("chroot", &[
            target_str,
            "grub-install",
            "--target=x86_64-efi",
            "--efi-directory=/boot/efi",
            "--bootloader-id=CoreVM",
            "--removable", "--no-nvram",
            disk_str,
        ])
        .context("Failed to install GRUB (EFI)")
    } else {
        run_cmd("chroot", &[target_str, "grub-install", "--target=i386-pc", disk_str])
            .context("Failed to install GRUB (BIOS)")
    };

    grub_result?;
    run_cmd("chroot", &[target_str, "grub-mkconfig", "-o", "/boot/grub/grub.cfg"])
        .context("Failed to generate GRUB config")?;
    mounts.unmount()
}

pub fn configure_fstab(target: &Path, disk: &Path, efi: bool) -> Result<()> {
    let get_uuid = |part: &str| -> Result<String> {
        let out = run_cmd_output("blkid", &["-s", "UUID", "-o", "value", part])
            .with_context(|| format!("Failed to get UUID for {}", part))?;
        Ok(out.trim().to_string())
    };

    // Layout: 1=EFI/bios_boot, 2=boot, 3=swap, 4=root, 5=data
    let root_part = part_path(disk, 4);
    let boot_part = part_path(disk, 2);
    let efi_opt = if efi { Some(part_path(disk, 1)) } else { None };
    let swap_part = part_path(disk, 3);
    let data_part = part_path(disk, 5);

    let root_uuid = get_uuid(&root_part)?;
    let boot_uuid = get_uuid(&boot_part)?;
    let swap_uuid = get_uuid(&swap_part)?;
    let data_uuid = get_uuid(&data_part)?;

    let mut fstab = String::from(
        "# /etc/fstab: static file system information.\n\
         # <file system>  <mount point>  <type>  <options>  <dump>  <pass>\n\n",
    );
    fstab.push_str(&format!(
        "UUID={}  /            ext4  defaults,errors=remount-ro  0  1\n",
        root_uuid
    ));
    fstab.push_str(&format!(
        "UUID={}  /boot        ext4  defaults                   0  2\n",
        boot_uuid
    ));

    if let Some(efi_p) = efi_opt {
        let efi_uuid = get_uuid(&efi_p)?;
        fstab.push_str(&format!(
            "UUID={}  /boot/efi    vfat  umask=0077                 0  1\n",
            efi_uuid
        ));
    }

    fstab.push_str(&format!(
        "UUID={}  none         swap  sw                         0  0\n",
        swap_uuid
    ));
    fstab.push_str(&format!(
        "UUID={}  /var/lib/vmm ext4  defaults                   0  2\n",
        data_uuid
    ));

    let fstab_path = target.join("etc/fstab");
    fs::create_dir_all(fstab_path.parent().unwrap()).ok();
    fs::write(&fstab_path, fstab).context("Failed to write /etc/fstab")
}

fn chpasswd(target: &Path, user: &str, password: &str) -> Result<()> {
    let target_str = target.to_str().context("Invalid target path")?;
    if user.contains([':', '\n', '\r']) || password.contains(['\n', '\r']) {
        bail!("Invalid chpasswd record");
    }
    let input = format!("{}:{}\n", user, password);
    let mut child = Command::new("chroot")
        .args([target_str, "chpasswd"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .context("Failed to spawn chpasswd")?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(input.as_bytes())
            .context("Failed to write to chpasswd stdin")?;
    }
    let status = child.wait().context("Failed to wait for chpasswd")?;
    if !status.success() {
        bail!("chpasswd failed for user {}", user);
    }
    Ok(())
}

pub fn create_user(target: &Path, username: &str, password: &str, sudo: bool) -> Result<()> {
    let target_str = target.to_str().context("Invalid target path")?;
    run_cmd("chroot", &[target_str, "useradd", "-m", "-s", "/bin/bash", username])
        .with_context(|| format!("Failed to create user {}", username))?;
    chpasswd(target, username, password)?;
    if sudo {
        run_cmd("chroot", &[target_str, "usermod", "-aG", "sudo", username])
            .with_context(|| format!("Failed to add {} to sudo group", username))?;
    }
    Ok(())
}

pub fn set_root_password(target: &Path, password: &str) -> Result<()> {
    chpasswd(target, "root", password)
}

pub fn set_hostname(target: &Path, hostname: &str) -> Result<()> {
    let path = target.join("etc/hostname");
    fs::create_dir_all(path.parent().unwrap()).ok();
    fs::write(&path, format!("{}\n", hostname)).context("Failed to write /etc/hostname")?;
    let hosts = target.join("etc/hosts");
    let content = fs::read_to_string(&hosts)?;
    let updated = content.lines().map(|line| {
        if line.split_whitespace().next() == Some("127.0.1.1") {
            format!("127.0.1.1\t{hostname}")
        } else {
            line.to_owned()
        }
    }).collect::<Vec<_>>().join("\n");
    fs::write(hosts, format!("{updated}\n")).context("Failed to write /etc/hosts")
}

pub fn set_locale(target: &Path, locale: &str) -> Result<()> {
    let target_str = target.to_str().context("Invalid target path")?;

    let locale_default = target.join("etc/default/locale");
    fs::create_dir_all(locale_default.parent().unwrap()).ok();
    fs::write(&locale_default, format!("LANG={}\n", locale))
        .context("Failed to write /etc/default/locale")?;

    let locale_gen = target.join("etc/locale.gen");
    if locale_gen.exists() {
        let content = fs::read_to_string(&locale_gen).context("Failed to read locale.gen")?;
        let updated: String = content
            .lines()
            .map(|line| {
                let stripped = line.trim_start_matches("# ");
                if stripped.starts_with(locale) {
                    stripped.to_string()
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&locale_gen, format!("{}\n", updated)).context("Failed to write locale.gen")?;
    }

    run_cmd("chroot", &[target_str, "locale-gen"]).context("Failed to run locale-gen")
}

pub fn configure_chrony(target: &Path, ntp_enabled: bool, ntp_server: &str) -> Result<()> {
    let chrony_dir = target.join("etc/chrony");
    fs::create_dir_all(&chrony_dir).context("Failed to create chrony config dir")?;

    let config = if ntp_enabled {
        format!(
            "# CoreVM chrony configuration\n\
             server {} iburst\n\n\
             driftfile /var/lib/chrony/drift\n\
             makestep 1.0 3\n\
             rtcsync\n\
             logdir /var/log/chrony\n",
            ntp_server
        )
    } else {
        "# CoreVM chrony configuration\n\
         # NTP disabled\n\n\
         driftfile /var/lib/chrony/drift\n\
         makestep 1.0 3\n\
         rtcsync\n\
         logdir /var/log/chrony\n"
            .to_string()
    };

    fs::write(chrony_dir.join("chrony.conf"), config).context("Failed to write chrony.conf")
}

pub fn set_timezone(target: &Path, timezone: &str) -> Result<()> {
    let target_str = target.to_str().context("Invalid target path")?;
    let tz_link = format!("/usr/share/zoneinfo/{}", timezone);
    run_cmd("chroot", &[target_str, "ln", "-sf", &tz_link, "/etc/localtime"])
        .context("Failed to set timezone symlink")?;
    let tz_path = target.join("etc/timezone");
    fs::write(&tz_path, format!("{}\n", timezone)).context("Failed to write /etc/timezone")
}

pub fn is_efi_booted() -> bool {
    Path::new("/sys/firmware/efi").exists()
}

pub fn enable_service(target: &Path, service: &str) -> Result<()> {
    let target_str = target.to_str().context("Invalid target path")?;
    run_cmd("systemctl", &["--root", target_str, "enable", service])
        .with_context(|| format!("Failed to enable {}", service))
}

pub fn reboot() -> Result<()> {
    let status = Command::new("reboot")
        .status()
        .context("Failed to execute reboot")?;
    if !status.success() { bail!("reboot exited with {status}"); }
    Ok(())
}

pub fn get_ram_bytes() -> u64 {
    let mut sys = System::new_all();
    sys.refresh_memory();
    sys.total_memory()
}

pub fn verify_media(archive: &Path, target: &Path) -> Result<()> {
    if target.try_exists()? {
        bail!("Target directory already exists: {}", target.display());
    }
    run_cmd("tar", &[
        "tzf", archive.to_str().context("Invalid archive path")?,
        "./opt/vmm/vmm-appliance", "./opt/vmm/vmm-server", "./opt/vmm/vmm-cluster",
        "./opt/vmm/vmm-san", "./opt/vmm/vmm-s3gw", "./opt/vmm/ui/index.html",
        "./usr/sbin/grub-install",
    ])
}

#[cfg(test)]
mod disk_tests {
    use super::*;

    #[test]
    fn layout_always_leaves_space_for_swap_and_data() {
        for (efi, minimum) in [(true, 11010), (false, 10755)] {
            let bytes = minimum * 1024 * 1024;
            assert_eq!(swap_gib(bytes - 1, efi, 8), None);
            assert_eq!(swap_gib(bytes, efi, 8), Some(1));
            assert_eq!(swap_gib(32 << 30, efi, 0), Some(1));
            assert_eq!(swap_gib(32 << 30, efi, 64), Some(8));
        }
    }

    #[test]
    #[ignore = "requires GNU parted and sparse file support"]
    fn partition_sparse_files() -> Result<()> {
        for efi in [false, true] {
            let dir = crate::common::fixtures::TestDir::new();
            let path = dir.join("disk.img");
            let file = fs::File::create_new(&path)?;
            file.set_len(16 << 30)?;
            let name = path.to_str().unwrap();
            let result = write_gpt(name, efi, 2)
                .and_then(|_| run_cmd_output("parted", &["-ms", name, "unit", "MiB", "print"]));
            fs::remove_file(&path)?;
            let layout = result?;
            assert!(layout.contains(if efi { "esp" } else { "bios_grub" }));
            assert!(layout.lines().any(|l| l.starts_with("5:") && l.contains("data")));
        }
        Ok(())
    }

    #[test]
    fn preflight_checks_archive_before_partitioning() -> Result<()> {
        let dir = crate::common::fixtures::TestDir::new();
        let root = dir.join("root");
        let archive = dir.join("rootfs.tar.gz");
        let target = dir.join("target");
        fs::create_dir_all(root.join("opt/vmm/ui"))?;
        fs::create_dir_all(root.join("usr/sbin"))?;
        for bin in ["vmm-appliance", "vmm-server", "vmm-cluster", "vmm-san", "vmm-s3gw", "ui/index.html"] {
            fs::write(root.join("opt/vmm").join(bin), b"fixture")?;
        }
        let pack = || run_cmd("tar", &["czf", archive.to_str().unwrap(), "-C", root.to_str().unwrap(), "."]);
        pack()?;
        assert!(verify_media(&archive, &target).is_err());
        fs::write(root.join("usr/sbin/grub-install"), b"fixture")?;
        pack()?;
        verify_media(&archive, &target)?;
        fs::create_dir(&target)?;
        assert!(verify_media(&archive, &target).is_err());
        Ok(())
    }

    #[test]
    fn refuse_busy_disks_and_stacked_devices() {
        let mut d: LsblkDevice = serde_json::from_str(r#"{"name":"vda","type":"disk",
            "size":17179869184,"ro":false,"mountpoints":[null],"children":[
            {"name":"vda1","type":"part","size":1000,"ro":false,"mountpoints":[null]}]}"#).unwrap();
        assert!(d.idle());
        d.children[0].mountpoints.push(Some("[SWAP]".into()));
        assert!(!d.idle());
        d.children[0].mountpoints.clear();
        d.children[0].dev_type = "lvm".into();
        assert!(!d.idle());
        d.children.clear();
        d.ro = true;
        assert!(!d.idle());
    }
}
