#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd -P)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BUILD_DIR="$ROOT/dist/iso-build"

# ============================================================
# SAFETY: Verify paths are absolute and point inside the repo
# ============================================================
if [[ "$ROOT" != /* ]]; then
    echo "FATAL: ROOT is not an absolute path: $ROOT"
    exit 1
fi
if [[ "$BUILD_DIR" != "$ROOT/dist/"* ]]; then
    echo "FATAL: BUILD_DIR is not inside ROOT/dist: $BUILD_DIR"
    exit 1
fi
# Verify this is actually our repo
if [ ! -f "$ROOT/Cargo.toml" ] || [ ! -d "$ROOT/tools" ]; then
    echo "FATAL: ROOT does not look like the corevm repo: $ROOT"
    exit 1
fi

# Must run as root (debootstrap, chroot, mount all require it)
# Use: sudo -E env "PATH=$PATH" ./tools/build-iso.sh
# Add --reset for a full rebuild (otherwise reuses cached rootfs + live-root)
if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: This script must be run as root."
    echo "Usage: sudo -E env \"PATH=\$PATH\" ./tools/build-iso.sh"
    exit 1
fi

# Ensure cargo/node are in PATH (may come from user's home dir)
for p in "$HOME/.cargo/bin" "/usr/local/bin"; do
    [ -d "$p" ] && export PATH="$p:$PATH"
done
# Also check SUDO_USER's home for cargo and node
if [ -n "${SUDO_USER:-}" ]; then
    SUDO_HOME=$(getent passwd "$SUDO_USER" | cut -d: -f6)
    [ -d "$SUDO_HOME/.cargo/bin" ] && export PATH="$SUDO_HOME/.cargo/bin:$PATH"
    [ -d "$SUDO_HOME/.nvm/versions" ] && {
        NODE_DIR=$(ls -d "$SUDO_HOME/.nvm/versions/node/"*/bin 2>/dev/null | tail -1)
        [ -n "$NODE_DIR" ] && export PATH="$NODE_DIR:$PATH"
    }
fi

# Check prerequisites
for cmd in debootstrap xorriso mksquashfs grub-mkimage mkfs.vfat mmd mcopy node npm flock findmnt; do
    command -v "$cmd" >/dev/null 2>&1 || { echo "ERROR: Missing required command: $cmd"; exit 1; }
done

echo "=== Building CoreVM Appliance ISO ==="
echo "ROOT:      $ROOT"
echo "BUILD_DIR: $BUILD_DIR"

# Refuse inherited mounts and symlinked work directories before touching caches.
for path in "$ROOT/dist" "$BUILD_DIR" "$BUILD_DIR"/{rootfs,rootfs-coresan,live-root,iso-staging}; do
    [[ ! -L "$path" ]] || { echo "Refusing symlink: $path"; exit 1; }
done
mkdir -p "$ROOT/dist"
exec 9<"$ROOT/dist"
flock -n 9 || { echo "Another ISO build is running"; exit 1; }
mounts=$(findmnt -ln -o TARGET --notruncate)
while IFS= read -r path; do
    if [[ "$path" == "$BUILD_DIR" || "$path" == "$BUILD_DIR/"* ]]; then
        echo "Refusing existing mount: $path"
        exit 1
    fi
done <<< "$mounts"

owned_mounts=()
bind_mount() {
    mount --bind "$1" "$2"
    owned_mounts+=("$2")
}
bind_system() {
    local name
    for name in proc sys dev; do
        bind_mount "/$name" "$1/$name"
    done
}
cleanup_mounts() {
    local i
    for ((i=${#owned_mounts[@]}-1; i>=0; i--)); do
        umount "${owned_mounts[i]}" || return 1
        unset 'owned_mounts[i]'
    done
}
trap cleanup_mounts EXIT

# Auto-bump patch version (X.Y.Z → X.Y.Z+1) unless --no-bump is passed
if [[ " $* " != *" --no-bump "* ]]; then
    OLD_VERSION=$(cat "$ROOT/VERSION" | tr -d '[:space:]')
    MAJOR=$(echo "$OLD_VERSION" | cut -d. -f1)
    MINOR=$(echo "$OLD_VERSION" | cut -d. -f2)
    PATCH=$(echo "$OLD_VERSION" | cut -d. -f3)
    NEW_PATCH=$((PATCH + 1))
    NEW_VERSION="${MAJOR}.${MINOR}.${NEW_PATCH}"
    echo "Auto-bumping version: $OLD_VERSION → $NEW_VERSION (use --no-bump to skip)"
    "$SCRIPT_DIR/bump-version.sh" "$NEW_VERSION"
fi

# Read version from VERSION file (single source of truth, now bumped)
COREVM_VERSION=$(cat "$ROOT/VERSION" | tr -d '[:space:]')
BUILD_TIMESTAMP=$(date -u +%Y%m%dT%H%M%SZ)

# ISO output filename: include version, optionally append timestamp
# Override with COREVM_ISO_TIMESTAMP=1 to append build timestamp
if [ "${COREVM_ISO_TIMESTAMP:-0}" = "1" ]; then
    ISO_OUTPUT="$ROOT/dist/corevm-appliance-${COREVM_VERSION}-${BUILD_TIMESTAMP}.iso"
else
    ISO_OUTPUT="$ROOT/dist/corevm-appliance-${COREVM_VERSION}.iso"
fi
echo "Building CoreVM Appliance v${COREVM_VERSION} (${BUILD_TIMESTAMP})"

if [[ " $* " == *" --reset "* || " $* " == *" --clean "* ]]; then
    # Only reset this builder's generated trees. Never delete older rootfs caches.
    rm -rf --one-file-system "$BUILD_DIR"/{rootfs-coresan,live-root,iso-staging}
fi
mkdir -p "$BUILD_DIR"

# Only read kernel files inside the Debian tree, including on systems
# without the optional /vmlinuz and /initrd.img compatibility symlinks.
kernel_version() {
    local kernel version
    kernel=$(find "$1/boot" -maxdepth 1 -type f -name 'vmlinuz-*' -printf '%f\n' | sort -V | tail -n 1) || return 1
    version=${kernel#vmlinuz-}
    [[ -n "$version" && -s "$1/boot/$kernel" && -s "$1/boot/initrd.img-$version" &&
       ! -L "$1/boot/initrd.img-$version" ]] || return 1
    echo "$version"
}

# A failed debootstrap may already have populated /usr.
cached_tree() {
    [[ -d "$1" ]] || return 1
    if [[ -d "$1/debootstrap" || ! -s "$1/var/lib/dpkg/status" ]] || ! kernel_version "$1" >/dev/null; then
        echo "Incomplete Debian tree: $1. Finish bootstrap or rebuild with --reset."
        exit 1
    fi
}
bootstrap_args=(--variant=minbase)
if [[ -n "${DEBOOTSTRAP_DIR:-}" ]]; then
    keyring="$DEBOOTSTRAP_DIR/../keyrings/debian-archive-keyring.gpg"
    if [[ -f "$keyring" ]]; then bootstrap_args+=("--keyring=$keyring"); fi
fi

# Step 1: Build UI
echo "[1/9] Building UI..."
cd "$ROOT/apps/vmm-ui"
npm ci --no-audit --no-fund
./node_modules/.bin/vite build
cd "$ROOT"

# Step 2: Build installable root-FS
# Do not repack storage servers or exports from pre-CoreSAN caches.
# Leave the previous rootfs intact, including operator configuration.
ROOTFS_DIR="$BUILD_DIR/rootfs-coresan"
if cached_tree "$ROOTFS_DIR"; then
    echo "[2/9] Reusing existing root filesystem (use --clean to rebuild)"
else
    echo "[2/9] Building root filesystem..."
    debootstrap "${bootstrap_args[@]}" --include=\
linux-image-amd64,grub-pc,grub-efi-amd64-bin,systemd,systemd-sysv,dbus,\
openssh-server,openssl,chrony,parted,\
plymouth,plymouth-themes,\
e2fsprogs,dosfstools,iproute2,sudo,ca-certificates,\
util-linux,pciutils,nftables,locales,\
fuse3,\
curl,gcc,libc6-dev,pkg-config,libssl-dev,make \
    bookworm "$ROOTFS_DIR" https://deb.debian.org/debian
fi

# A cached target points to the runtime resolver stub, unavailable inside the chroot.
# Use the builder's resolver only during package installation, never in the image.
rm -f "$ROOTFS_DIR/etc/resolv.conf"
cp -L /etc/resolv.conf "$ROOTFS_DIR/etc/resolv.conf"

# Step 3: Build Rust binaries inside chroot (ensures glibc compatibility)
echo "[3/9] Building Rust binaries in Debian 12 chroot..."
bind_system "$ROOTFS_DIR"

# Bind-mount the source code into the chroot
mkdir -p "$ROOTFS_DIR/build"
bind_mount "$ROOT" "$ROOTFS_DIR/build"

# Install Rust in chroot and build
# Use a separate target dir inside the chroot to avoid glibc mismatch with
# host build artifacts (host glibc may be newer than Debian 12 bookworm's).
CHROOT_TARGET_DIR="$ROOTFS_DIR/tmp/cargo-target"
mkdir -p "$CHROOT_TARGET_DIR"

chroot "$ROOTFS_DIR" bash -eo pipefail -c '
    export DEBIAN_FRONTEND=noninteractive
    export HOME=/root
    unset PKG_CONFIG_PATH CARGO_HOME RUSTUP_HOME
    export CARGO_TARGET_DIR=/tmp/cargo-target

    # Ensure build tools are present (may have been purged by a previous build)
    apt-get update -qq
    apt-get install -y --no-install-recommends \
        gcc libc6-dev pkg-config libssl-dev make libfuse3-dev cmake g++

    # Install Rust if not already present
    if [ ! -f /root/.cargo/env ]; then
        curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable 2>&1
    fi
    source /root/.cargo/env

    cd /build
    cargo build --locked -j 3 --release -p vmm-appliance -p vmm-server -p vmm-cluster -p vmm-san -p vmm-s3gw
'

# Copy chroot-built binaries to where the rest of the script expects them
mkdir -p "$ROOT/target/release"
for bin in vmm-appliance vmm-server vmm-cluster vmm-san vmm-s3gw; do
    cp "$CHROOT_TARGET_DIR/release/$bin" "$ROOT/target/release/"
done

# Unmount source and cleanup Rust toolchain + chroot build cache from rootfs
cleanup_mounts
rmdir "$ROOTFS_DIR/build"
rm -rf "$CHROOT_TARGET_DIR"
chroot "$ROOTFS_DIR" bash -c 'rm -rf /root/.cargo /root/.rustup'

# Copy CoreVM binaries (now built for Debian 12 glibc)
mkdir -p "$ROOTFS_DIR/opt/vmm"
cp "$ROOT/target/release/vmm-appliance" "$ROOTFS_DIR/opt/vmm/"
cp "$ROOT/target/release/vmm-server" "$ROOTFS_DIR/opt/vmm/"
cp "$ROOT/target/release/vmm-cluster" "$ROOTFS_DIR/opt/vmm/"
cp "$ROOT/target/release/vmm-san" "$ROOTFS_DIR/opt/vmm/"
cp "$ROOT/target/release/vmm-s3gw" "$ROOTFS_DIR/opt/vmm/"
# Clean old UI build and copy fresh (hashed filenames change between builds)
rm -rf "$ROOTFS_DIR/opt/vmm/ui"
cp -r "$ROOT/apps/vmm-ui/dist" "$ROOTFS_DIR/opt/vmm/ui"
if [ -d "$ROOT/apps/vmm-server/assets/bios" ]; then
    mkdir -p "$ROOTFS_DIR/opt/vmm/bios"
    cp -r "$ROOT/apps/vmm-server/assets/bios/." "$ROOTFS_DIR/opt/vmm/bios/"
fi

# Install Plymouth theme
PLYMOUTH_DIR="$ROOTFS_DIR/usr/share/plymouth/themes/corevm"
mkdir -p "$PLYMOUTH_DIR"
cp "$SCRIPT_DIR/iso/plymouth-theme/logo.png" "$PLYMOUTH_DIR/"
cp "$SCRIPT_DIR/iso/plymouth-theme/corevm.plymouth" "$PLYMOUTH_DIR/"
cp "$SCRIPT_DIR/iso/plymouth-theme/corevm.script" "$PLYMOUTH_DIR/"
mkdir -p "$ROOTFS_DIR/etc/plymouth"
cat > "$ROOTFS_DIR/etc/plymouth/plymouthd.conf" <<'PLYMOUTHCONF'
[Daemon]
Theme=corevm
ShowDelay=0
PLYMOUTHCONF

# Branding: os-release, issue, motd, hostname
rm -f "$ROOTFS_DIR/etc/os-release"
cat > "$ROOTFS_DIR/etc/os-release" <<OSRELEASE
PRETTY_NAME="CoreVM Appliance ${COREVM_VERSION}"
NAME="CoreVM"
VERSION_ID="${COREVM_VERSION}"
VERSION="${COREVM_VERSION}"
BUILD_TIMESTAMP="${BUILD_TIMESTAMP}"
ID=corevm
ID_LIKE=debian
HOME_URL="https://corevm.io"
OSRELEASE

cat > "$ROOTFS_DIR/etc/issue" <<ISSUE

   ____               __     __ __  __
  / ___|___  _ __ ___ \\ \\   / /|  \\/  |
 | |   / _ \\| '__/ _ \\ \\ \\/ / | |\\/| |
 | |__| (_) | | |  __/  \\ V /  | |  | |
  \\____\\___/|_|  \\___|   \\_/   |_|  |_|

  CoreVM Appliance ${COREVM_VERSION} -- \\n \\l

ISSUE

cp "$ROOTFS_DIR/etc/issue" "$ROOTFS_DIR/etc/issue.net"

cat > "$ROOTFS_DIR/etc/motd" <<MOTD

  Welcome to CoreVM Appliance ${COREVM_VERSION}
  Manage this appliance via the DCUI on tty1 or the web UI.

MOTD

echo "corevm" > "$ROOTFS_DIR/etc/hostname"
cat > "$ROOTFS_DIR/etc/hosts" <<'HOSTS'
127.0.0.1	localhost
127.0.1.1	corevm
::1		localhost ip6-localhost ip6-loopback
HOSTS

# Copy systemd service files
mkdir -p "$ROOTFS_DIR/etc/systemd/system"/{multi-user.target.wants,sockets.target.wants}

tee "$ROOTFS_DIR/etc/systemd/system/vmm-dcui.service" > /dev/null <<'DCUI_SVC'
[Unit]
Description=CoreVM DCUI
After=systemd-user-sessions.service

[Service]
Type=simple
ExecStart=/opt/vmm/vmm-appliance --mode dcui
StandardInput=tty
StandardOutput=tty
TTYPath=/dev/tty1
TTYReset=yes
TTYVHangup=yes
TTYVTDisallocate=yes
Restart=always

[Install]
WantedBy=multi-user.target
DCUI_SVC

# Refresh both units on every build, including cached Debian trees.
for service in vmm-server vmm-san; do
    install -m 0644 "$SCRIPT_DIR/iso/$service.service" "$ROOTFS_DIR/etc/systemd/system/$service.service"
done

tee "$ROOTFS_DIR/etc/systemd/system/vmm-cluster.service" > /dev/null <<'CLUSTER_SVC'
[Unit]
Description=CoreVM Cluster Controller
StartLimitIntervalSec=0
Wants=systemd-networkd.service systemd-resolved.service
After=network.target systemd-networkd.service systemd-resolved.service nftables.service

[Service]
Type=simple
RuntimeDirectory=vmm-cluster
RuntimeDirectoryMode=0700
ExecStartPre=/opt/vmm/vmm-appliance --mode prepare-controller
ExecStart=/opt/vmm/vmm-cluster --config /run/vmm-cluster/controller.toml
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
CLUSTER_SVC

tee "$ROOTFS_DIR/etc/systemd/system/vmm-s3gw.service" > /dev/null <<'S3GW_SVC'
[Unit]
Description=CoreVM S3 Gateway — S3-compatible object storage
After=network.target vmm-san.service
Requires=vmm-san.service

[Service]
Type=simple
ExecStart=/opt/vmm/vmm-s3gw --config /etc/vmm/vmm-s3gw.toml
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
S3GW_SVC

# Configure FUSE for CoreSAN (allow_other needed for VM access to FUSE mounts)
echo "user_allow_other" > "$ROOTFS_DIR/etc/fuse.conf"
chmod 644 "$ROOTFS_DIR/etc/fuse.conf"

# Ensure fuse kernel module loads at boot
echo "fuse" > "$ROOTFS_DIR/etc/modules-load.d/corevm.conf"

# Create default CoreSAN config
mkdir -p "$ROOTFS_DIR/etc/vmm"
install -m 0600 "$SCRIPT_DIR/iso/vmm-san.toml" "$ROOTFS_DIR/etc/vmm/vmm-san.toml"

# Create default vmm-s3gw config
tee "$ROOTFS_DIR/etc/vmm/vmm-s3gw.toml" > /dev/null <<'S3GW_CONF'
[server]
listen = "0.0.0.0:9000"
region = "us-east-1"

[san]
mgmt_socket = "/run/vmm-san/mgmt.sock"
object_socket_dir = "/run/vmm-san"

[logging]
level = "info"
S3GW_CONF

# Create default vmm-server config
tee "$ROOTFS_DIR/etc/vmm/vmm-server.toml" > /dev/null <<'SERVER_CONF'
[server]
bind = "0.0.0.0"
port = 8443

[storage]
default_pool = "/var/lib/vmm/images"
iso_pool = "/var/lib/vmm/isos"

[network]
default_mode = "slirp"

[vms]
config_dir = "/var/lib/vmm/vms"

[logging]
level = "info"
log_file = "/var/log/vmm/vmm-server.log"
SERVER_CONF

# Create default vmm-cluster config
tee "$ROOTFS_DIR/etc/vmm/vmm-cluster.toml" > /dev/null <<'CLUSTER_CONF'
[server]
bind = "0.0.0.0"
port = 9443

[data]
data_dir = "/var/lib/vmm-cluster"

[logging]
level = "info"
log_file = "/var/log/vmm/vmm-cluster.log"
CLUSTER_CONF

# Create data and log directories
mkdir -p "$ROOTFS_DIR/var/lib/vmm-san"
mkdir -p "$ROOTFS_DIR/var/lib/vmm/images"
mkdir -p "$ROOTFS_DIR/var/lib/vmm/isos"
mkdir -p "$ROOTFS_DIR/var/lib/vmm/vms"
mkdir -p "$ROOTFS_DIR/var/lib/vmm-cluster"
mkdir -p "$ROOTFS_DIR/var/log/vmm"
mkdir -p "$ROOTFS_DIR/vmm/san"

# Copy GRUB defaults and nftables config
cp "$SCRIPT_DIR/iso/grub-installed.cfg" "$ROOTFS_DIR/etc/default/grub"
cp "$SCRIPT_DIR/iso/nftables.conf" "$ROOTFS_DIR/etc/nftables.conf"

# Enable services (use --root= since systemd is not PID 1 in the chroot)
# Enable base services — vmm-dcui always runs (TUI management console).
# vmm-server, vmm-cluster, vmm-san are enabled by the installer based on
# the selected role (Standalone Server vs Cluster Controller).
systemctl --root="$ROOTFS_DIR" enable vmm-dcui.service
systemctl --root="$ROOTFS_DIR" enable nftables.service
systemctl --root="$ROOTFS_DIR" enable ssh.service

# systemd-networkd: enable only the core unit, skip wait-online (not in minbase)
ln -sf /usr/lib/systemd/system/systemd-networkd.service \
    "$ROOTFS_DIR/etc/systemd/system/multi-user.target.wants/systemd-networkd.service"
ln -sf /usr/lib/systemd/system/systemd-networkd.socket \
    "$ROOTFS_DIR/etc/systemd/system/sockets.target.wants/systemd-networkd.socket"

# Disable getty on tty1 (DCUI takes over)
systemctl --root="$ROOTFS_DIR" mask getty@tty1.service

# Build initramfs in chroot
bind_system "$ROOTFS_DIR"
chroot "$ROOTFS_DIR" update-initramfs -u
cleanup_mounts

# Remove build tools from rootfs (not needed on the appliance)
bind_system "$ROOTFS_DIR"
# Install after the build so the stub cannot interrupt downloads in the chroot.
# Refresh runtime dependencies even for a reused rootfs. Mark them as
# explicit installs so autoremove cannot drop the FUSE ABI with libfuse3-dev.
runtime_packages=(systemd-resolved tzdata chrony python3 fuse3 libfuse3-3 iproute2)
chroot "$ROOTFS_DIR" apt-get --download-only install -y --no-install-recommends "${runtime_packages[@]}"
# Keep the host resolver out of any package-generated backup.
rm -f "$ROOTFS_DIR/etc/resolv.conf"
chroot "$ROOTFS_DIR" env DEBIAN_FRONTEND=noninteractive apt-get --no-download install -y --no-install-recommends "${runtime_packages[@]}"
chroot "$ROOTFS_DIR" apt-mark manual "${runtime_packages[@]}"
chroot "$ROOTFS_DIR" apt-get purge -y gcc libc6-dev pkg-config libssl-dev libfuse3-dev make cpp cmake g++
chroot "$ROOTFS_DIR" apt-get autoremove -y
chroot "$ROOTFS_DIR" apt-get clean
chroot "$ROOTFS_DIR" python3 -IB -c 'import sqlite3, uuid'
chroot "$ROOTFS_DIR" sh -ec 'command -v ss && command -v fusermount3 && command -v resolvectl'
for bin in vmm-appliance vmm-server vmm-cluster vmm-san vmm-s3gw; do
    chroot "$ROOTFS_DIR" ldd "/opt/vmm/$bin" > "$BUILD_DIR/$bin.ldd"
    if grep -F 'not found' "$BUILD_DIR/$bin.ldd"; then
        echo "Missing runtime library for $bin"
        exit 1
    fi
done
cleanup_mounts

# Use the management link's static or DHCP DNS, without public fallback servers.
systemctl --root="$ROOTFS_DIR" --force enable systemd-resolved.service chrony.service
mkdir -p "$ROOTFS_DIR/etc/systemd/resolved.conf.d"
printf '[Resolve]\nFallbackDNS=\n' > "$ROOTFS_DIR/etc/systemd/resolved.conf.d/10-corevm.conf"
rm -f "$ROOTFS_DIR/etc/resolv.conf" "$ROOTFS_DIR/etc/resolv.conf.bak"
ln -s /run/systemd/resolve/stub-resolv.conf "$ROOTFS_DIR/etc/resolv.conf"
test -x "$ROOTFS_DIR/usr/lib/systemd/systemd-resolved"
test -s "$ROOTFS_DIR/usr/share/zoneinfo/zone.tab"

# Per-install identities: ssh-keygen -A in the installer, systemd on first boot.
rm -f "$ROOTFS_DIR"/etc/ssh/ssh_host_* "$ROOTFS_DIR/var/lib/dbus/machine-id"
: > "$ROOTFS_DIR/etc/machine-id"

# Never publish a cached node identity or a partially initialized database.
san_data="$ROOTFS_DIR/var/lib/vmm-san"
if [[ -L "$san_data" || ! -d "$san_data" ]] || ! first_entry=$(find "$san_data" -mindepth 1 -print -quit) || [[ -n "$first_entry" ]]; then
    echo "Expected an empty CoreSAN data directory. Preserve the cache and build in a fresh copy." >&2
    exit 1
fi

# Pack rootfs tarball
echo "[4/9] Packing rootfs tarball..."
tar czf "$BUILD_DIR/rootfs.tar.gz" -C "$ROOTFS_DIR" .

# Step 4: Build live environment
LIVE_DIR="$BUILD_DIR/live-root"
if cached_tree "$LIVE_DIR"; then
    echo "[5/9] Reusing existing live environment (use --reset to rebuild)"
else
    echo "[5/9] Building live environment..."
    debootstrap "${bootstrap_args[@]}" --include=\
linux-image-amd64,live-boot,live-boot-initramfs-tools,\
initramfs-tools,systemd,systemd-sysv,udev,\
parted,e2fsprogs,dosfstools,tar,openssl,ncurses-base,iproute2,\
grub-pc,grub-efi-amd64-bin,kmod,util-linux,ca-certificates \
    bookworm "$LIVE_DIR" https://deb.debian.org/debian
fi

# Ensure squashfs module is loaded in initramfs
grep -qxF squashfs "$LIVE_DIR/etc/initramfs-tools/modules" || echo "squashfs" >> "$LIVE_DIR/etc/initramfs-tools/modules"

# Branding for live environment
rm -f "$LIVE_DIR/etc/os-release"
cat > "$LIVE_DIR/etc/os-release" <<OSRELEASE
PRETTY_NAME="CoreVM Appliance Installer ${COREVM_VERSION}"
NAME="CoreVM"
VERSION_ID="${COREVM_VERSION}"
VERSION="${COREVM_VERSION}"
BUILD_TIMESTAMP="${BUILD_TIMESTAMP}"
ID=corevm
ID_LIKE=debian
OSRELEASE

cat > "$LIVE_DIR/etc/issue" <<ISSUE

   ____               __     __ __  __
  / ___|___  _ __ ___ \\ \\   / /|  \\/  |
 | |   / _ \\| '__/ _ \\ \\ \\/ / | |\\/| |
 | |__| (_) | | |  __/  \\ V /  | |  | |
  \\____\\___/|_|  \\___|   \\_/   |_|  |_|

  CoreVM Appliance Installer ${COREVM_VERSION} -- \\n \\l

ISSUE

echo "corevm-installer" > "$LIVE_DIR/etc/hostname"

# Remove debug access left by earlier live caches.
rm -f "$LIVE_DIR/etc/systemd/system/getty@tty2.service.d/autologin.conf"
chroot "$LIVE_DIR" passwd -l root

# Rebuild initramfs with live-boot and squashfs support
bind_system "$LIVE_DIR"
chroot "$LIVE_DIR" update-initramfs -u
cleanup_mounts

# Copy installer binary + rootfs tarball + boot splash into live env
mkdir -p "$LIVE_DIR/opt/vmm"
cp "$ROOT/target/release/vmm-appliance" "$LIVE_DIR/opt/vmm/"
cp "$BUILD_DIR/rootfs.tar.gz" "$LIVE_DIR/opt/vmm/"
# Auto-start installer in live env
tee "$LIVE_DIR/etc/systemd/system/vmm-installer.service" > /dev/null <<'INSTALLER_SVC'
[Unit]
Description=CoreVM Installer
After=systemd-udev-trigger.service systemd-user-sessions.service

[Service]
Type=simple
PrivateMounts=yes
ExecStartPre=-/sbin/modprobe qemu_fw_cfg
ExecStartPre=/usr/bin/udevadm settle --timeout=30
ExecStart=/opt/vmm/vmm-appliance --mode installer
StandardInput=tty
StandardOutput=tty
TTYPath=/dev/tty1
TTYReset=yes
TTYVHangup=yes
TTYVTDisallocate=no
StandardError=tty

[Install]
WantedBy=multi-user.target
INSTALLER_SVC

systemctl --root="$LIVE_DIR" enable vmm-installer.service
systemctl --root="$LIVE_DIR" mask getty@tty1.service

# Step 5: Assemble ISO
echo "[6/9] Creating squashfs..."
ISO_STAGING="$BUILD_DIR/iso-staging"
rm -rf "$ISO_STAGING"
mkdir -p "$ISO_STAGING/live" "$ISO_STAGING/boot/grub" "$ISO_STAGING/isolinux"

# Copy kernel + initramfs from live env
kernel=$(kernel_version "$LIVE_DIR")
cp "$LIVE_DIR/boot/vmlinuz-$kernel" "$ISO_STAGING/live/vmlinuz"
cp "$LIVE_DIR/boot/initrd.img-$kernel" "$ISO_STAGING/live/initrd.img"

# Create squashfs
mksquashfs "$LIVE_DIR" "$ISO_STAGING/live/filesystem.squashfs" -comp xz -noappend -processors 3

# Copy boot configs
# Copy boot configs and patch version placeholder
sed "s/__VERSION__/${COREVM_VERSION}/g" "$SCRIPT_DIR/iso/grub.cfg" > "$ISO_STAGING/boot/grub/grub.cfg"
sed "s/__VERSION__/${COREVM_VERSION}/g" "$SCRIPT_DIR/iso/isolinux.cfg" > "$ISO_STAGING/isolinux/isolinux.cfg"

# Copy isolinux/syslinux boot files (search standard package paths first)
find_and_copy() {
    local filename="$1"
    local dest="$2"
    local found=""
    local deps="${COREVM_DEPS:-$ROOT/dist/deps}/usr/lib"
    # Prefer standard isolinux/syslinux package paths to avoid picking up
    # incompatible versions from other software (e.g. VMware)
    for dir in "$deps/ISOLINUX" "$deps/syslinux/modules/bios" /usr/lib/ISOLINUX /usr/lib/syslinux/modules/bios /usr/share/syslinux; do
        if [ -f "$dir/$filename" ]; then
            found="$dir/$filename"
            break
        fi
    done
    # Fallback: search /usr/lib and /usr/share, excluding efi and third-party paths
    if [ -z "$found" ]; then
        found=$(find /usr/lib /usr/share -name "$filename" \
            -not -path "*/efi*" -not -path "*/vmware/*" 2>/dev/null | head -1)
    fi
    if [ -n "$found" ]; then
        cp "$found" "$dest"
        echo "  Found $filename at $found"
    else
        echo "ERROR: Cannot find $filename — install isolinux and syslinux-common packages"
        exit 1
    fi
}

find_and_copy "isolinux.bin" "$ISO_STAGING/isolinux/"
find_and_copy "ldlinux.c32" "$ISO_STAGING/isolinux/"
find_and_copy "menu.c32" "$ISO_STAGING/isolinux/"
find_and_copy "libcom32.c32" "$ISO_STAGING/isolinux/"
find_and_copy "libutil.c32" "$ISO_STAGING/isolinux/"
find_and_copy "isohdpfx.bin" "$ISO_STAGING/isolinux/"

# Build EFI boot image
echo "[7/9] Building EFI boot image..."
mkdir -p "$ISO_STAGING/boot/grub/x86_64-efi"
if [ -d /usr/lib/grub/x86_64-efi ]; then
    cp /usr/lib/grub/x86_64-efi/*.mod "$ISO_STAGING/boot/grub/x86_64-efi/"
fi
# UEFI starts from the FAT image. Locate the ISO before loading grub.cfg.
cat > "$BUILD_DIR/early.cfg" <<'GRUB'
search --no-floppy --file --set=root /live/filesystem.squashfs
set prefix=($root)/boot/grub
GRUB
grub-mkimage -c "$BUILD_DIR/early.cfg" -o "$ISO_STAGING/boot/grub/bootx64.efi" \
    -p /boot/grub -O x86_64-efi \
    part_gpt part_msdos fat iso9660 normal boot linux search search_fs_file search_fs_uuid search_label configfile

# Create FAT image for EFI System Partition + copy into ISO tree
dd if=/dev/zero of="$ISO_STAGING/boot/grub/efi.img" bs=1M count=4 2>/dev/null
mkfs.vfat "$ISO_STAGING/boot/grub/efi.img" >/dev/null
mmd -i "$ISO_STAGING/boot/grub/efi.img" ::/EFI ::/EFI/BOOT
mcopy -i "$ISO_STAGING/boot/grub/efi.img" "$ISO_STAGING/boot/grub/bootx64.efi" ::/EFI/BOOT/BOOTX64.EFI

# Also place EFI directory in ISO filesystem (fixes xorriso warning)
mkdir -p "$ISO_STAGING/EFI/BOOT"
cp "$ISO_STAGING/boot/grub/bootx64.efi" "$ISO_STAGING/EFI/BOOT/BOOTX64.EFI"

echo "[8/9] Building ISO image..."
xorriso -as mkisofs \
    -o "$BUILD_DIR/output.iso" \
    -isohybrid-mbr "$ISO_STAGING/isolinux/isohdpfx.bin" \
    -c isolinux/boot.cat \
    -b isolinux/isolinux.bin \
    -no-emul-boot -boot-load-size 4 -boot-info-table \
    -eltorito-alt-boot \
    -e boot/grub/efi.img \
    -no-emul-boot -isohybrid-gpt-basdat \
    "$ISO_STAGING"

echo ""
mv -f "$BUILD_DIR/output.iso" "$ISO_OUTPUT"
echo "[9/9] Done!"
echo "ISO: $ISO_OUTPUT"
ls -lh "$ISO_OUTPUT"

# Cleanup temporary staging (keep rootfs + live-root cached for next build)
echo "Cleaning up staging directory..."
rm -rf "$ISO_STAGING"
rm -f "$BUILD_DIR/rootfs.tar.gz"
echo "Cached rootfs-coresan and live-root kept in $BUILD_DIR (use --reset to purge)"
