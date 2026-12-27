#!/bin/bash
set -euo pipefail

# Validate before touching the build tree. Only an unset option gets the default.
iso_jobs=${COREVM_ISO_JOBS-3}
case "$iso_jobs" in
    [12345678]) ;;
    *) echo "COREVM_ISO_JOBS must be a single integer from 1 to 8 (default 3)." >&2; exit 1 ;;
esac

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

# Resolve relative overrides before changing directory to the UI or repository.
boot_deps=${COREVM_DEPS:-$ROOT/dist/deps}
if [[ "$boot_deps" != /* ]]; then boot_deps="$PWD/$boot_deps"; fi
boot_system_roots=(/usr/lib /usr/share)
boot_names=(isolinux.bin ldlinux.c32 menu.c32 libcom32.c32 libutil.c32 isohdpfx.bin)
declare -A boot_sources=()

find_boot_file() {
    local name="$1" dir found
    for dir in "$boot_deps/usr/lib/ISOLINUX" "$boot_deps/usr/lib/syslinux/modules/bios" \
               "${boot_system_roots[0]}/ISOLINUX" "${boot_system_roots[0]}/syslinux/modules/bios" \
               "${boot_system_roots[1]}/syslinux"; do
        if [[ -f "$dir/$name" && -r "$dir/$name" && -s "$dir/$name" ]]; then
            printf '%s\n' "$dir/$name"
            return 0
        fi
    done
    # Retain the distro fallback without selecting EFI or VMware modules.
    found=$(find "${boot_system_roots[@]}" -name "$name" -type f -readable -size +0c \
        -not -path '*/efi*' -not -path '*/vmware/*' -print -quit 2>/dev/null) || :
    [[ -n "$found" ]] || return 1
    printf '%s\n' "$found"
}

bios_boot_files() {
    local dest="${1:-}" name source
    local -a missing=()
    for name in "${boot_names[@]}"; do
        source=${boot_sources[$name]:-}
        if [[ -z "$source" ]]; then source=$(find_boot_file "$name") || source=""; fi
        if [[ ! -f "$source" || ! -r "$source" || ! -s "$source" ]]; then
            missing+=("$name")
            continue
        fi
        boot_sources[$name]=$source
    done
    if (( ${#missing[@]} )); then
        echo "ERROR: Missing, unreadable or empty BIOS boot files: ${missing[*]}" >&2
        echo "Checked COREVM_DEPS=$boot_deps and system isolinux/syslinux-common paths." >&2
        echo "For an isolated build set COREVM_DEPS=/absolute/path/to/corevm/dist/deps (parent of usr)." >&2
        echo "Expected usr/lib/ISOLINUX and usr/lib/syslinux/modules/bios below COREVM_DEPS." >&2
        return 1
    fi
    for name in "${boot_names[@]}"; do
        if [[ -n "$dest" ]]; then
            cp -T --remove-destination -- "${boot_sources[$name]}" "$dest/$name"
        else
            echo "  $name: ${boot_sources[$name]}"
        fi
    done
}

# No build, lock, cache mutation or version bump in standalone check mode.
bios_boot_files
if [[ " $* " == *" --check-boot-files "* ]]; then exit 0; fi

resume_iso=0
if [[ " $* " == *" --resume-iso "* ]]; then
    for option in "$@"; do
        case "$option" in
            --resume-iso|--no-bump) ;;
            *) echo "Cannot combine --resume-iso with $option" >&2; exit 1 ;;
        esac
    done
    resume_iso=1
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
commands=(xorriso grub-mkimage mkfs.vfat mmd mcopy flock findmnt sha256sum cmp)
if (( ! resume_iso )); then commands+=(debootstrap mksquashfs node npm); fi
for cmd in "${commands[@]}"; do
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
# Decide before bump-version.sh touches manifests. Never silently recreate
# a supplied lock that disappears before the chroot build.
lock_action=keep
vgpu_action=keep
if (( ! resume_iso )); then
    for file in Cargo.toml Cargo.lock; do
        worker_file="$ROOT/apps/vmm-vgpu/$file"
        if [[ ! -f "$worker_file" || -L "$worker_file" || ! -s "$worker_file" ]]; then
            echo "Missing or invalid apps/vmm-vgpu/$file. Supply the pinned worker workspace in the build copy." >&2
            exit 1
        fi
    done
    if [[ -L "$ROOT/Cargo.lock" || ( -e "$ROOT/Cargo.lock" && ! -f "$ROOT/Cargo.lock" ) ]]; then
        echo "Expected a regular workspace Cargo.lock in the build copy." >&2
        exit 1
    elif [[ ! -e "$ROOT/Cargo.lock" ]]; then
        lock_action=generate
    fi
fi
if (( ! resume_iso )) && [[ " $* " != *" --no-bump "* ]]; then
    OLD_VERSION=$(cat "$ROOT/VERSION" | tr -d '[:space:]')
    MAJOR=$(echo "$OLD_VERSION" | cut -d. -f1)
    MINOR=$(echo "$OLD_VERSION" | cut -d. -f2)
    PATCH=$(echo "$OLD_VERSION" | cut -d. -f3)
    NEW_PATCH=$((PATCH + 1))
    NEW_VERSION="${MAJOR}.${MINOR}.${NEW_PATCH}"
    echo "Auto-bumping version: $OLD_VERSION → $NEW_VERSION (use --no-bump to skip)"
    "$SCRIPT_DIR/bump-version.sh" "$NEW_VERSION"
    vgpu_action=workspace
    if [[ "$lock_action" == keep ]]; then lock_action=workspace; fi
fi

# Read version from VERSION file (single source of truth, now bumped)
COREVM_VERSION=$(cat "$ROOT/VERSION" | tr -d '[:space:]')
ISO_STAGING="$BUILD_DIR/iso-staging"
stage_record="$BUILD_DIR/iso-staging.sha256"

# The resume record is generated by this build, never reconstructed from
# arbitrary leftovers. Only these five staged files may supply the next ISO.
stage_files=(live/vmlinuz live/initrd.img live/filesystem.squashfs boot/grub/grub.cfg isolinux/isolinux.cfg)
stage_manifest() (
    set -e
    cd "$ISO_STAGING" || exit 1
    for file in "${stage_files[@]}"; do
        [[ -f "$file" && -s "$file" && ! -L "$file" ]] ||
            { echo "Invalid staged input: $file" >&2; exit 1; }
    done
    local naming=0 file_list digest
    if [[ "${COREVM_ISO_TIMESTAMP:-0}" == 1 ]]; then naming=1; fi
    local header="# CoreVM-live-v2 $COREVM_VERSION $BUILD_TIMESTAMP $kernel $naming"
    # Bind the original version and build time to this exact ordered set.
    # Hash only the short list here, never read the large SquashFS twice.
    file_list=$(sha256sum -- "${stage_files[@]}") || exit 1
    digest=$(printf '%s\n' "$header" "$file_list" | sha256sum) || exit 1
    printf '%s\n%s\n# stage-sha256=%s\n' "$header" "$file_list" "${digest%% *}"
)

resume_stage() {
    local mark format version stamp release naming extra entry
    [[ -f "$stage_record" && ! -L "$stage_record" && -d "$ISO_STAGING" && ! -L "$ISO_STAGING" ]] ||
        { echo "Missing completed ISO stage. Cannot resume unmarked builds." >&2; return 1; }
    read -r mark format version stamp release naming extra < "$stage_record" || return 1
    [[ "$mark" == '#' && "$format" == CoreVM-live-v2 && "$version" == "$COREVM_VERSION" &&
       "$stamp" =~ ^[0-9]{8}T[0-9]{6}Z$ && "$release" =~ ^[a-zA-Z0-9._+-]+$ &&
       "$naming" =~ ^[01]$ && -z "$extra" ]] ||
        { echo "Invalid ISO stage metadata or VERSION mismatch." >&2; return 1; }
    BUILD_TIMESTAMP=$stamp
    kernel=$release
    COREVM_ISO_TIMESTAMP=$naming
    # Compare a complete fixed manifest, never trust paths from the saved file.
    for entry in live boot boot/grub isolinux; do
        [[ -d "$ISO_STAGING/$entry" && ! -L "$ISO_STAGING/$entry" ]] ||
            { echo "Invalid staged directory: $entry" >&2; return 1; }
    done
    # No extra EFI payload, old boot catalog, symlinks or special files.
    # A previous copy may have left some regular BIOS files to replace.
    local -a allowed=(-path ./live -o -path ./boot -o -path ./boot/grub -o -path ./isolinux)
    for entry in "${stage_files[@]}" "${boot_names[@]/#/isolinux/}"; do
        allowed+=(-o -path "./$entry")
    done
    for entry in "${boot_names[@]}"; do
        [[ ! -d "$ISO_STAGING/isolinux/$entry" ]] ||
            { echo "Invalid BIOS staging path: $entry" >&2; return 1; }
    done
    local unexpected
    unexpected=$(cd "$ISO_STAGING" && find . -mindepth 1 \
        \( ! \( "${allowed[@]}" \) -o ! \( -type f -o -type d \) \) -print -quit) || return 1
    [[ -z "$unexpected" ]] || { echo "Unexpected ISO staging entry: $unexpected" >&2; return 1; }
    if ! stage_manifest | cmp -s - "$stage_record"; then
        echo "ISO stage mismatch. Refusing mixed kernel, initrd, SquashFS or boot configs." >&2
        return 1
    fi
    echo "Verified ISO stage: $version $stamp kernel $kernel"
}

if (( resume_iso )); then
    resume_stage
else
    BUILD_TIMESTAMP=$(date -u +%Y%m%dT%H%M%SZ)
    # A new attempt supersedes any previous checkpoint, even if it later fails.
    rm -f -- "$stage_record"
fi

# ISO output filename: include version, optionally append timestamp
# Override with COREVM_ISO_TIMESTAMP=1 to append build timestamp
if [ "${COREVM_ISO_TIMESTAMP:-0}" = "1" ]; then
    ISO_OUTPUT="$ROOT/dist/corevm-appliance-${COREVM_VERSION}-${BUILD_TIMESTAMP}.iso"
else
    ISO_OUTPUT="$ROOT/dist/corevm-appliance-${COREVM_VERSION}.iso"
fi
echo "Building CoreVM Appliance v${COREVM_VERSION} (${BUILD_TIMESTAMP})"

if (( ! resume_iso )); then
# Refuse a populated builder cache before --reset, package scripts or unit
# refresh can overwrite configuration belonging to a previously started node.
check_cached_san() {
    local san_data="$1/var/lib/vmm-san" first_entry
    if [[ ! -e "$san_data" && ! -L "$san_data" ]]; then
        return 0
    fi
    if [[ -L "$san_data" || ! -d "$san_data" ]] ||
        ! first_entry=$(find "$san_data" -mindepth 1 -print -quit) ||
        [[ -n "$first_entry" ]]; then
        echo "Expected an empty CoreSAN data directory. Preserve the cache and build in a fresh copy." >&2
        exit 1
    fi
}
check_cached_san "$BUILD_DIR/rootfs-coresan"

if [[ " $* " == *" --reset "* || " $* " == *" --clean "* ]]; then
    # Only reset this builder's generated trees. Never delete older rootfs caches.
    rm -rf --one-file-system "$BUILD_DIR"/{rootfs-coresan,live-root,iso-staging}
    rm -f "$BUILD_DIR/.live-bootstrap-pending"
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
# A kernel pair can exist while dpkg still has unpacked or unconfigured
# packages. Check legacy caches too, before spending time building the UI.
LIVE_DIR="$BUILD_DIR/live-root"
LIVE_PENDING="$BUILD_DIR/.live-bootstrap-pending"
live_packages=linux-image-amd64,live-boot,live-boot-initramfs-tools,initramfs-tools,systemd,systemd-sysv,udev,parted,e2fsprogs,dosfstools,tar,openssl,ncurses-base,iproute2,grub-pc,grub-efi-amd64-bin,kmod,util-linux,ca-certificates
validate_live_tree() {
    local tree="$1" file
    cached_tree "$tree" || { echo "Missing live-root after bootstrap" >&2; exit 1; }
    for file in usr/lib/systemd/systemd usr/sbin/update-initramfs usr/bin/udevadm \
                usr/sbin/parted usr/share/initramfs-tools/{hooks,scripts}/live; do
        [[ -f "$tree/$file" && -x "$tree/$file" && -s "$tree/$file" && ! -L "$tree/$file" ]] ||
            { echo "Incomplete live-root: check $file" >&2; exit 1; }
    done
    if ! awk -v required="$live_packages" '
        /^Package: / { package = $2 }
        /^Status: / { installed[package] = ($0 == "Status: install ok installed") }
        END {
            n = split(required, packages, ",")
            for (i=1; i<=n; ++i) if (!installed[packages[i]]) {
                print "Incomplete live-root package: " packages[i]
                failed = 1
            }
            exit failed
        }
    ' "$tree/var/lib/dpkg/status"; then
        exit 1
    fi
}
if [[ -e "$LIVE_PENDING" || -L "$LIVE_PENDING" ]]; then
    echo "Interrupted live-root bootstrap. Preserve this cache and use a fresh build copy or --reset." >&2
    exit 1
fi
if [[ -e "$LIVE_DIR" ]]; then validate_live_tree "$LIVE_DIR"; fi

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
    apt-get -o APT::Update::Error-Mode=any update -qq
    apt-get install -y --no-install-recommends \
        gcc libc6-dev pkg-config libssl-dev make libfuse3-dev cmake g++ python3

    # Verify the pinned archive before any Rust build, including on cache reuse.
    python3 -IB /build/tools/iso/guest-ovmf.py --stage

    # Install Rust if not already present
    if [ ! -f /root/.cargo/env ]; then
        curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable 2>&1
    fi
    source /root/.cargo/env

    cd /build
    if [[ -L Cargo.lock || ( -e Cargo.lock && ! -f Cargo.lock ) ]]; then
        echo "Refusing unexpected Cargo.lock in /build." >&2
        exit 1
    fi
    case "$1" in
        generate)
            if [[ ! -e Cargo.lock ]]; then
                echo "First build: generating workspace Cargo.lock in the isolated copy."
                cargo generate-lockfile
            fi
            ;;
        workspace)
            [[ -s Cargo.lock ]] || { echo "Missing prior Cargo.lock after version bump." >&2; exit 1; }
            # Refresh workspace versions without an unrestricted dependency update.
            cargo update --workspace
            ;;
        keep) ;; # A supplied lock with --no-bump must pass unchanged.
        *) echo "Invalid lockfile action." >&2; exit 1 ;;
    esac
    echo "Building Rust packages with $2 Cargo job(s)."
    cargo build --locked -j "$2" --release -p vmm-appliance -p vmm-server -p vmm-cluster -p vmm-san -p vmm-s3gw
    # This independent workspace shares only the Debian target directory.
    cd apps/vmm-vgpu
    if [[ ! -s Cargo.lock || -L Cargo.lock || ! -f Cargo.lock ||
          $(cargo locate-project --workspace --message-format plain) != "$PWD/Cargo.toml" ]]; then
        echo "Expected a standalone vmm-vgpu workspace with its own Cargo.lock." >&2
        exit 1
    fi
    if [[ "$3" == workspace ]]; then
        # Only the local libcorevm version may follow bump-version.sh.
        python3 -IB ../../tools/iso/bump-worker-lock.py
    fi
    cargo build --locked -j "$2" --release --bin vmm-vgpu
' corevm-cargo "$lock_action" "$iso_jobs" "$vgpu_action"

# Copy chroot-built binaries to where the rest of the script expects them
appliance_bins=(vmm-appliance vmm-server vmm-cluster vmm-san vmm-s3gw vmm-vgpu)
mkdir -p "$ROOT/target/release"
for bin in "${appliance_bins[@]}"; do
    cp "$CHROOT_TARGET_DIR/release/$bin" "$ROOT/target/release/"
done

# Unmount source and cleanup Rust toolchain + chroot build cache from rootfs
cleanup_mounts
rmdir "$ROOTFS_DIR/build"
rm -rf "$CHROOT_TARGET_DIR"
chroot "$ROOTFS_DIR" bash -c 'rm -rf /root/.cargo /root/.rustup'

# Copy CoreVM binaries (now built for Debian 12 glibc)
mkdir -p "$ROOTFS_DIR/opt/vmm"
for bin in "${appliance_bins[@]}"; do
    install -m 0755 "$ROOT/target/release/$bin" "$ROOTFS_DIR/opt/vmm/$bin"
done
# Clean old UI build and copy fresh (hashed filenames change between builds)
rm -rf "$ROOTFS_DIR/opt/vmm/ui"
cp -r "$ROOT/apps/vmm-ui/dist" "$ROOTFS_DIR/opt/vmm/ui"
# Restrict legacy assets to their own names. OVMF comes only from Debian.
for rom in bios.bin vgabios.bin; do
    install -m 0644 "$ROOT/apps/vmm-server/assets/bios/$rom" "$ROOTFS_DIR/opt/vmm/bios/$rom"
done
install -m 0755 "$SCRIPT_DIR/iso/guest-ovmf.py" "$ROOTFS_DIR/opt/vmm/check-guest-ovmf"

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
After=network.target systemd-networkd.service systemd-resolved.service nftables.service vmm-san.service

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
bios_search_paths = ["/opt/vmm/bios"]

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
runtime_packages=(systemd-resolved tzdata chrony python3 fuse3 libfuse3-3 iproute2 curl libgcc-s1 libvulkan1)
chroot "$ROOTFS_DIR" apt-get --download-only install -y --no-install-recommends "${runtime_packages[@]}"
# Keep the host resolver out of any package-generated backup.
rm -f "$ROOTFS_DIR/etc/resolv.conf"
chroot "$ROOTFS_DIR" env DEBIAN_FRONTEND=noninteractive apt-get --no-download install -y --no-install-recommends "${runtime_packages[@]}"
chroot "$ROOTFS_DIR" apt-mark manual "${runtime_packages[@]}"
chroot "$ROOTFS_DIR" apt-get purge -y gcc libc6-dev pkg-config libssl-dev libfuse3-dev make cpp cmake g++
chroot "$ROOTFS_DIR" apt-get autoremove -y
chroot "$ROOTFS_DIR" apt-get clean
chroot "$ROOTFS_DIR" python3 -IB -c 'import sqlite3, uuid'
chroot "$ROOTFS_DIR" sh -ec 'command -v ss && command -v fusermount3 && command -v resolvectl && command -v curl'
# ash opens the Vulkan loader dynamically. ldd alone cannot detect its absence.
# Resolve the loader without creating a Vulkan instance or probing any adapter.
chroot "$ROOTFS_DIR" python3 -IB -c 'import ctypes; ctypes.CDLL("libvulkan.so.1").vkGetInstanceProcAddr'
for bin in "${appliance_bins[@]}"; do
    chroot "$ROOTFS_DIR" ldd "/opt/vmm/$bin" > "$BUILD_DIR/$bin.ldd"
    if grep -F 'not found' "$BUILD_DIR/$bin.ldd"; then
        echo "Missing runtime library for $bin"
        exit 1
    fi
done
cleanup_mounts

# Use the management link's static or DHCP DNS, without public fallback servers.
# Cached enablement may still refer to former targets. Regenerate links
# from the installed packages and leave role selection to the installer.
systemctl --root="$ROOTFS_DIR" disable vmm-server.service vmm-san.service vmm-cluster.service vmm-s3gw.service
systemctl --root="$ROOTFS_DIR" --force reenable systemd-resolved.service chrony.service
for unit in systemd-resolved.service chrony.service; do
    systemctl --root="$ROOTFS_DIR" is-enabled --quiet "$unit"
done
mkdir -p "$ROOTFS_DIR/etc/systemd/resolved.conf.d"
printf '[Resolve]\nFallbackDNS=\n' > "$ROOTFS_DIR/etc/systemd/resolved.conf.d/10-corevm.conf"
rm -f "$ROOTFS_DIR/etc/resolv.conf" "$ROOTFS_DIR/etc/resolv.conf.bak"
ln -s /run/systemd/resolve/stub-resolv.conf "$ROOTFS_DIR/etc/resolv.conf"
test -x "$ROOTFS_DIR/usr/lib/systemd/systemd-resolved"
test -s "$ROOTFS_DIR/usr/share/zoneinfo/zone.tab"

# Per-install identities: ssh-keygen -A in the installer, systemd on first boot.
rm -f "$ROOTFS_DIR"/etc/ssh/ssh_host_* "$ROOTFS_DIR/var/lib/dbus/machine-id"
: > "$ROOTFS_DIR/etc/machine-id"

# Check again after package scripts have run.
chroot "$ROOTFS_DIR" /opt/vmm/check-guest-ovmf
for unit in vmm-server.service vmm-san.service; do
    installed_unit="$ROOTFS_DIR/etc/systemd/system/$unit"
    if [[ ! -f "$installed_unit" || -L "$installed_unit" ]] ||
        ! cmp -s -- "$SCRIPT_DIR/iso/$unit" "$installed_unit"; then
        echo "Missing or changed $unit before packing. Inspect $installed_unit and the build cache." >&2
        exit 1
    fi
done
check_cached_san "$ROOTFS_DIR"
test -d "$ROOTFS_DIR/var/lib/vmm-san"

# Pack rootfs tarball
echo "[4/9] Packing rootfs tarball..."
tar czf "$BUILD_DIR/rootfs.tar.gz" -C "$ROOTFS_DIR" .

# Step 4: Build live environment
if cached_tree "$LIVE_DIR"; then
    echo "[5/9] Reusing existing live environment (use --reset to rebuild)"
else
    echo "[5/9] Building live environment..."
    # Outside the chroot so the marker never enters the live filesystem.
    (set -C; : > "$LIVE_PENDING")
    debootstrap "${bootstrap_args[@]}" --include="$live_packages" \
        bookworm "$LIVE_DIR" https://deb.debian.org/debian
    validate_live_tree "$LIVE_DIR"
    rm -f "$LIVE_PENDING"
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
rm -rf "$ISO_STAGING"
mkdir -p "$ISO_STAGING/live" "$ISO_STAGING/boot/grub" "$ISO_STAGING/isolinux"

# Copy kernel + initramfs from live env
kernel=$(kernel_version "$LIVE_DIR")
cp "$LIVE_DIR/boot/vmlinuz-$kernel" "$ISO_STAGING/live/vmlinuz"
cp "$LIVE_DIR/boot/initrd.img-$kernel" "$ISO_STAGING/live/initrd.img"

# Create squashfs
mksquashfs "$LIVE_DIR" "$ISO_STAGING/live/filesystem.squashfs" -comp xz -noappend -processors 3

# Copy boot configs and patch version placeholder
sed "s/__VERSION__/${COREVM_VERSION}/g" "$SCRIPT_DIR/iso/grub.cfg" > "$ISO_STAGING/boot/grub/grub.cfg"
sed "s/__VERSION__/${COREVM_VERSION}/g" "$SCRIPT_DIR/iso/isolinux.cfg" > "$ISO_STAGING/isolinux/isolinux.cfg"

record_tmp=$(mktemp "$BUILD_DIR/.iso-record.XXXXXXXX")
stage_manifest > "$record_tmp"
mv -fT "$record_tmp" "$stage_record"
echo "Recorded ISO stage $stage_record (kernel $kernel)"
fi

# Revalidate the exact files selected before the build.
echo "If the BIOS copy fails, correct COREVM_DEPS and retry with --resume-iso --no-bump."
bios_boot_files "$ISO_STAGING/isolinux"
# Only the pre-EFI BIOS copy failure is resumable.
rm -f -- "$stage_record"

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

# Publish only complete output. Keep the old image until the final rename.
(
set -euo pipefail
name=${ISO_OUTPUT##*/}
checksum="$ISO_OUTPUT.sha256"
for output in "$ISO_OUTPUT" "$checksum"; do
    if [[ -L "$output" || ( -e "$output" && ! -f "$output" ) ]]; then
        echo "Refusing unexpected output path: $output" >&2
        exit 1
    fi
done
pending=$(mktemp -d "$BUILD_DIR/.publish.XXXXXXXX")
publishing=0
finish_publication() {
    local rc=$?
    trap - EXIT
    # If the image rename failed, restore the matching previous checksum.
    if [[ "$publishing" == 1 && -f "$pending/$name" && ! -e "$pending/$name.sha256" ]]; then
        if [[ -f "$pending/previous" ]]; then
            mv -fT "$pending/previous" "$checksum" || { echo "Recover checksum from $pending/previous" >&2; exit 1; }
        else
            rm -f "$checksum" || exit 1
        fi
    fi
    rm -rf -- "$pending"
    exit "$rc"
}
trap finish_publication EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

echo "[8/9] Building ISO image..."
xorriso -as mkisofs \
    -o "$pending/$name" \
    -isohybrid-mbr "$ISO_STAGING/isolinux/isohdpfx.bin" \
    -c isolinux/boot.cat \
    -b isolinux/isolinux.bin \
    -no-emul-boot -boot-load-size 4 -boot-info-table \
    -eltorito-alt-boot \
    -e boot/grub/efi.img \
    -no-emul-boot -isohybrid-gpt-basdat \
    "$ISO_STAGING"

[[ -s "$pending/$name" ]] || { echo "Missing or empty ISO output" >&2; exit 1; }
# Both the image mtime and the checksum carry the UTC time embedded in os-release.
TZ=UTC touch -t "${BUILD_TIMESTAMP:0:8}${BUILD_TIMESTAMP:9:4}.${BUILD_TIMESTAMP:13:2}" "$pending/$name"
digest=$(cd "$pending" && sha256sum -- "$name")
[[ "${digest%% *}" =~ ^[0-9a-f]{64}$ ]] || { echo "Invalid SHA256 result" >&2; exit 1; }
printf '%s\n# BUILD_TIMESTAMP=%s\n' "$digest" "$BUILD_TIMESTAMP" > "$pending/$name.sha256"
touch -r "$pending/$name" "$pending/$name.sha256"

# Finish all fallible staging work before publishing either file.
rm -rf "$ISO_STAGING"
rm -f "$BUILD_DIR/rootfs.tar.gz"
if [[ -f "$checksum" ]]; then ln "$checksum" "$pending/previous"; fi
publishing=1
mv -fT "$pending/$name.sha256" "$checksum"
mv -fT "$pending/$name" "$ISO_OUTPUT"
)
echo "[9/9] Done!"
echo "ISO: $ISO_OUTPUT"
echo "SHA256: $ISO_OUTPUT.sha256 ($BUILD_TIMESTAMP)"
echo "Cached rootfs-coresan and live-root kept in $BUILD_DIR (use --reset to purge)"
