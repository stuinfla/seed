#!/usr/bin/env bash
# build-image.sh -- Build a 4-partition Cognitum sealed appliance image for QEMU.
#
# Runs in WSL Ubuntu. Produces a 2 GB raw disk image with:
#   p1: boot   (FAT32,    128 MB) -- kernel, DTB, config.txt, cmdline.txt, cognitum-boot.cfg
#   p2: slot-a (squashfs,  300 MB) -- minimal armhf rootfs with cognitum-agent
#   p3: slot-b (squashfs,  300 MB) -- empty placeholder
#   p4: data   (ext4,      rest)   -- /var/lib/cognitum/
#
# Requirements (apt): debootstrap qemu-user-static squashfs-tools dosfstools parted e2fsprogs
#
# Usage:
#   sudo bash scripts/qemu/build-image.sh [OPTIONS]
#
# Options:
#   --output PATH       Output image path (default: build/qemu/cognitum.img)
#   --agent PATH        Path to cognitum-agent armhf binary (default: auto-detect)
#   --cache DIR         Cache directory for debootstrap/firmware (default: build/qemu/cache)
#   --clean             Remove build artifacts before starting
#   --help              Show this help
#
# The script is idempotent: re-running will rebuild the image from scratch using
# cached debootstrap and firmware downloads.

set -euo pipefail

# ── Defaults ──────────────────────────────────────────────────────────

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

OUTPUT="${PROJECT_ROOT}/build/qemu/cognitum.img"
AGENT_BIN=""
CACHE_DIR="${PROJECT_ROOT}/build/qemu/cache"
CLEAN=false
IMAGE_SIZE_MB=2048
BOOT_SIZE_MB=128
SLOTA_SIZE_MB=300
SLOTB_SIZE_MB=300
# Data partition gets the remainder

# Raspberry Pi firmware URLs (kernel + DTB for aarch64 in 32-bit mode)
FIRMWARE_BASE="https://github.com/raspberrypi/firmware/raw/master/boot"
KERNEL_FILE="kernel8.img"
DTB_FILE="bcm2710-rpi-3-b.dtb"

# ── Usage ─────────────────────────────────────────────────────────────

usage() {
    sed -n '2,/^$/{ s/^# //; s/^#//; p; }' "$0"
    exit 0
}

# ── Argument parsing ──────────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
    case "$1" in
        --output)   OUTPUT="$2";    shift 2 ;;
        --agent)    AGENT_BIN="$2"; shift 2 ;;
        --cache)    CACHE_DIR="$2"; shift 2 ;;
        --clean)    CLEAN=true;     shift   ;;
        --help|-h)  usage ;;
        *)
            echo "ERROR: Unknown option: $1"
            usage
            ;;
    esac
done

# ── Preflight ─────────────────────────────────────────────────────────

if [[ $(id -u) -ne 0 ]]; then
    echo "ERROR: Must run as root (sudo). debootstrap and losetup require root."
    exit 1
fi

# Check required tools
for tool in debootstrap mksquashfs mkfs.vfat mkfs.ext4 parted losetup; do
    if ! command -v "$tool" &>/dev/null; then
        echo "ERROR: Required tool '$tool' not found."
        echo "Install with: apt-get install debootstrap squashfs-tools dosfstools parted e2fsprogs"
        exit 1
    fi
done

if ! command -v qemu-debootstrap &>/dev/null && ! [[ -f /usr/bin/qemu-arm-static ]]; then
    echo "ERROR: qemu-user-static not found. Install with: apt-get install qemu-user-static"
    exit 1
fi

# ── Auto-detect agent binary ─────────────────────────────────────────

if [[ -z "${AGENT_BIN}" ]] && [[ -n "${COGNITUM_AGENT_PATH:-}" ]] && [[ -f "${COGNITUM_AGENT_PATH}" ]]; then
    AGENT_BIN="${COGNITUM_AGENT_PATH}"
    echo "  Using agent binary from COGNITUM_AGENT_PATH: ${AGENT_BIN}"
fi

if [[ -z "${AGENT_BIN}" ]]; then
    # Try common paths
    candidates=(
        "${PROJECT_ROOT}/target/arm-unknown-linux-gnueabihf/release/cognitum-agent"
        "${PROJECT_ROOT}/target/armv7-unknown-linux-gnueabihf/release/cognitum-agent"
        "${PROJECT_ROOT}/dist/cognitum-arm/cognitum-agent"
    )
    for c in "${candidates[@]}"; do
        if [[ -f "$c" ]]; then
            AGENT_BIN="$c"
            break
        fi
    done
    if [[ -z "${AGENT_BIN}" ]]; then
        echo "WARNING: No armhf cognitum-agent binary found."
        echo "  The image will be built with a placeholder (will not run the agent)."
        echo "  Build with: cross build --release -p cognitum-agent --target arm-unknown-linux-gnueabihf"
        echo "  Or pass --agent /path/to/cognitum-agent"
        echo ""
    fi
fi

# ── Setup directories ─────────────────────────────────────────────────

if $CLEAN; then
    echo "==> Cleaning build artifacts..."
    rm -rf "$(dirname "${OUTPUT}")"
fi

mkdir -p "$(dirname "${OUTPUT}")"
mkdir -p "${CACHE_DIR}"

WORK_DIR="$(mktemp -d /tmp/cognitum-build.XXXXXX)"
trap 'cleanup' EXIT

cleanup() {
    echo "==> Cleaning up..."
    # Unmount any loop mounts
    for mp in "${WORK_DIR}"/mnt_*; do
        if mountpoint -q "$mp" 2>/dev/null; then
            umount -l "$mp" 2>/dev/null || true
        fi
    done
    # Detach loop devices
    if [[ -n "${LOOP_DEV:-}" ]] && [[ -b "${LOOP_DEV}" ]]; then
        losetup -d "${LOOP_DEV}" 2>/dev/null || true
    fi
    rm -rf "${WORK_DIR}"
}

echo "============================================================"
echo " Cognitum Sealed Appliance Image Builder"
echo "============================================================"
echo "  Output:  ${OUTPUT}"
echo "  Agent:   ${AGENT_BIN:-<placeholder>}"
echo "  Cache:   ${CACHE_DIR}"
echo "  Size:    ${IMAGE_SIZE_MB} MB"
echo ""

# ── Step 1: Download firmware (kernel + DTB) ──────────────────────────

echo "==> [1/9] Downloading Raspberry Pi firmware..."
for file in "${KERNEL_FILE}" "${DTB_FILE}"; do
    if [[ -f "${CACHE_DIR}/${file}" ]]; then
        echo "  Cached: ${file}"
    else
        echo "  Downloading: ${file}..."
        wget -q -O "${CACHE_DIR}/${file}" "${FIRMWARE_BASE}/${file}"
    fi
done

# ── Step 2: Create rootfs via debootstrap ─────────────────────────────

ROOTFS="${WORK_DIR}/rootfs"
DEBOOTSTRAP_CACHE="${CACHE_DIR}/debootstrap-trixie-armhf"

echo "==> [2/9] Creating minimal armhf rootfs (debootstrap trixie)..."
if [[ -d "${DEBOOTSTRAP_CACHE}/bin" ]]; then
    echo "  Using cached rootfs from ${DEBOOTSTRAP_CACHE}"
    cp -a "${DEBOOTSTRAP_CACHE}" "${ROOTFS}"
else
    echo "  Running debootstrap (this may take several minutes)..."
    # Stage 1: minimal base without avahi (avahi needs dbus running to configure)
    # cryptsetup-bin provides veritysetup for dm-verity integrity verification (ADR-045/ADR-050)
    qemu-debootstrap \
        --arch=armhf \
        --variant=minbase \
        --include=busybox-static,systemd-sysv,dbus,openssl,ca-certificates,cryptsetup-bin \
        trixie \
        "${ROOTFS}" \
        http://deb.debian.org/debian

    # Stage 2: install avahi inside chroot where dbus can run
    echo "  Installing avahi-daemon in chroot..."
    mount -t proc proc "${ROOTFS}/proc" 2>/dev/null || true
    mount -t sysfs sysfs "${ROOTFS}/sys" 2>/dev/null || true
    mount --bind /dev "${ROOTFS}/dev" 2>/dev/null || true
    chroot "${ROOTFS}" /bin/sh -c "
        dbus-uuidgen > /var/lib/dbus/machine-id 2>/dev/null || true
        DEBIAN_FRONTEND=noninteractive apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq avahi-daemon 2>&1 | tail -5
    " || echo "  WARNING: avahi-daemon install failed (non-fatal, mDNS optional)"
    umount "${ROOTFS}/dev" 2>/dev/null || true
    umount "${ROOTFS}/sys" 2>/dev/null || true
    umount "${ROOTFS}/proc" 2>/dev/null || true

    echo "  Caching rootfs..."
    cp -a "${ROOTFS}" "${DEBOOTSTRAP_CACHE}"
fi

# ── Step 3: Configure rootfs ──────────────────────────────────────────

echo "==> [3/9] Configuring rootfs..."

# Set hostname
echo "cognitum" > "${ROOTFS}/etc/hostname"
cat > "${ROOTFS}/etc/hosts" <<'HOSTS'
127.0.0.1   localhost
127.0.1.1   cognitum
::1         localhost ip6-localhost ip6-loopback
HOSTS

# Minimal fstab for read-only root
cat > "${ROOTFS}/etc/fstab" <<'FSTAB'
# Cognitum sealed appliance -- read-only root
/dev/mmcblk0p2  /               squashfs  ro                     0  0
/dev/mmcblk0p1  /boot           vfat      ro,noatime             0  2
/dev/mmcblk0p4  /var/lib/cognitum ext4    rw,noatime,nosuid      0  2
tmpfs           /tmp            tmpfs     rw,nosuid,nodev,size=64m  0  0
tmpfs           /var/log        tmpfs     rw,nosuid,nodev,size=16m  0  0
tmpfs           /run            tmpfs     rw,nosuid,nodev          0  0
FSTAB

# Create directories
mkdir -p "${ROOTFS}/opt/cognitum/scripts"
mkdir -p "${ROOTFS}/var/lib/cognitum/rvf-store"
mkdir -p "${ROOTFS}/var/lib/cognitum/tls"
mkdir -p "${ROOTFS}/var/log/cognitum"

# Install cognitum-agent binary
if [[ -n "${AGENT_BIN}" ]] && [[ -f "${AGENT_BIN}" ]]; then
    cp "${AGENT_BIN}" "${ROOTFS}/opt/cognitum/cognitum-agent"
    chmod 755 "${ROOTFS}/opt/cognitum/cognitum-agent"
    echo "  Installed cognitum-agent binary"
else
    # Placeholder shell script
    cat > "${ROOTFS}/opt/cognitum/cognitum-agent" <<'PLACEHOLDER'
#!/bin/sh
echo "ERROR: cognitum-agent binary not installed. This is a placeholder."
echo "Cross-compile the real binary and replace /opt/cognitum/cognitum-agent"
exit 1
PLACEHOLDER
    chmod 755 "${ROOTFS}/opt/cognitum/cognitum-agent"
    echo "  Installed placeholder cognitum-agent"
fi

# Copy helper scripts from the project
for script in setup-gadget.sh setup-network.sh first-boot.sh; do
    src="${PROJECT_ROOT}/scripts/cognitum/${script}"
    if [[ -f "$src" ]]; then
        cp "$src" "${ROOTFS}/opt/cognitum/scripts/${script}"
        chmod 755 "${ROOTFS}/opt/cognitum/scripts/${script}"
    fi
done

# Install cognitum-agent.service
cat > "${ROOTFS}/etc/systemd/system/cognitum-agent.service" <<'SERVICE'
[Unit]
Description=Cognitum Seed Agent
Documentation=https://github.com/ruvnet/ruvector-memopt
After=network.target local-fs.target systemd-modules-load.service
Wants=avahi-daemon.service
ConditionPathExists=/opt/cognitum/cognitum-agent

[Service]
Type=simple
ExecStartPre=-/opt/cognitum/scripts/setup-gadget.sh
ExecStartPre=-/opt/cognitum/scripts/setup-network.sh
ExecStart=/opt/cognitum/cognitum-agent
Environment=RVF_STORE=/var/lib/cognitum/rvf-store
Environment=BIND_ADDR=0.0.0.0
Environment=BIND_PORT=8443
Environment=LOG_LEVEL=info
Environment=DEVICE_ID_FILE=/var/lib/cognitum/device-id
Environment=DEVICE_KEY_FILE=/var/lib/cognitum/device-key
Environment=TLS_CERT_FILE=/var/lib/cognitum/tls/cert.pem
Environment=TLS_KEY_FILE=/var/lib/cognitum/tls/key.pem
Restart=always
RestartSec=5
WatchdogSec=300
LimitNOFILE=4096
MemoryMax=128M
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
NoNewPrivileges=yes
ProtectKernelTunables=no
ProtectKernelModules=no
ProtectControlGroups=yes
RestrictSUIDSGID=yes
RestrictNamespaces=yes
ReadWritePaths=/var/lib/cognitum
ReadWritePaths=/var/log/cognitum
ReadWritePaths=/sys/kernel/config/usb_gadget
LogsDirectory=cognitum
StandardOutput=journal
StandardError=journal
SyslogIdentifier=cognitum-agent

[Install]
WantedBy=multi-user.target
SERVICE

# Install USB keepalive service
cat > "${ROOTFS}/etc/systemd/system/cognitum-usb-keepalive.service" <<'KEEPALIVE'
[Unit]
Description=Cognitum USB Gadget Keepalive
After=cognitum-agent.service
PartOf=cognitum-agent.service

[Service]
Type=oneshot
RemainAfterExit=yes
# Touch the gadget image every 30s to prevent the host from unmounting
ExecStart=/bin/sh -c 'while true; do test -f /opt/cognitum/gadget.img && touch /opt/cognitum/gadget.img; sleep 30; done'

[Install]
WantedBy=multi-user.target
KEEPALIVE

# Enable services (create symlinks; systemctl won't work in chroot without binfmt)
mkdir -p "${ROOTFS}/etc/systemd/system/multi-user.target.wants"
ln -sf /etc/systemd/system/cognitum-agent.service \
    "${ROOTFS}/etc/systemd/system/multi-user.target.wants/cognitum-agent.service"
ln -sf /etc/systemd/system/cognitum-usb-keepalive.service \
    "${ROOTFS}/etc/systemd/system/multi-user.target.wants/cognitum-usb-keepalive.service"

# Enable serial console (ttyAMA0) for QEMU
mkdir -p "${ROOTFS}/etc/systemd/system/getty.target.wants"
ln -sf /lib/systemd/system/serial-getty@.service \
    "${ROOTFS}/etc/systemd/system/getty.target.wants/serial-getty@ttyAMA0.service"

# Set root password to 'cognitum' (for QEMU testing only)
echo 'root:cognitum' | chroot "${ROOTFS}" chpasswd 2>/dev/null || \
    echo 'root:$6$qemutest$yBkCwUY...' > "${ROOTFS}/etc/shadow.qemu"

# Create genesis user
chroot "${ROOTFS}" useradd -m -s /bin/bash genesis 2>/dev/null || true
echo 'genesis:cognitum' | chroot "${ROOTFS}" chpasswd 2>/dev/null || true

# Allow genesis sudo (passwordless for dev)
mkdir -p "${ROOTFS}/etc/sudoers.d"
echo 'genesis ALL=(ALL) NOPASSWD:ALL' > "${ROOTFS}/etc/sudoers.d/genesis"
chmod 440 "${ROOTFS}/etc/sudoers.d/genesis"

# Configure networking for QEMU (DHCP on eth0)
cat > "${ROOTFS}/etc/systemd/network/10-eth0.network" <<'NETWORK'
[Match]
Name=eth0

[Network]
DHCP=yes
NETWORK
mkdir -p "${ROOTFS}/etc/systemd/system/multi-user.target.wants"
ln -sf /lib/systemd/system/systemd-networkd.service \
    "${ROOTFS}/etc/systemd/system/multi-user.target.wants/systemd-networkd.service"

# Strip apt/dpkg to reduce image size (sealed appliance, no package management)
echo "  Stripping apt/dpkg (sealed appliance)..."
rm -rf "${ROOTFS}/var/cache/apt"
rm -rf "${ROOTFS}/var/lib/apt/lists"
rm -rf "${ROOTFS}/var/lib/dpkg/info"
rm -rf "${ROOTFS}/usr/share/doc"
rm -rf "${ROOTFS}/usr/share/man"
rm -rf "${ROOTFS}/usr/share/locale"

echo "  Rootfs configured"

# ── Step 4: Build squashfs for slot-a ─────────────────────────────────

SQUASHFS_A="${WORK_DIR}/slot-a.squashfs"

echo "==> [4/9] Building squashfs for slot-a (zstd compression)..."
mksquashfs "${ROOTFS}" "${SQUASHFS_A}" \
    -comp zstd \
    -Xcompression-level 19 \
    -b 256K \
    -no-xattrs \
    -all-root \
    -noappend \
    -quiet

SQUASH_SIZE=$(stat -c%s "${SQUASHFS_A}")
echo "  squashfs size: $(( SQUASH_SIZE / 1024 / 1024 )) MB"

if [[ $(( SQUASH_SIZE / 1024 / 1024 )) -gt ${SLOTA_SIZE_MB} ]]; then
    echo "ERROR: squashfs ($(( SQUASH_SIZE / 1024 / 1024 )) MB) exceeds slot size (${SLOTA_SIZE_MB} MB)"
    exit 1
fi

# Generate dm-verity hash tree for slot-a (ADR-050).
# veritysetup writes the Merkle hash tree to a companion .verity file and
# outputs the root hash that must be passed to the kernel at mount time.
VERITY_A="${WORK_DIR}/slot-a.squashfs.verity"
VERITY_ROOT_A=""

echo "  Generating dm-verity hash tree for slot-a..."
if command -v veritysetup &>/dev/null; then
    VERITY_OUT_A=$(veritysetup format "${SQUASHFS_A}" "${VERITY_A}" 2>&1) || {
        echo "  WARNING: veritysetup format failed for slot-a (non-fatal):"
        echo "${VERITY_OUT_A}"
    }
    if [[ -f "${VERITY_A}" ]]; then
        VERITY_ROOT_A=$(echo "${VERITY_OUT_A}" | grep "Root hash:" | awk '{print $3}' || true)
        if [[ -n "${VERITY_ROOT_A}" ]]; then
            echo "  slot-a verity root hash: ${VERITY_ROOT_A}"
        else
            echo "  WARNING: could not parse root hash from veritysetup output"
        fi
    fi
else
    echo "  WARNING: veritysetup not found — skipping dm-verity for slot-a"
    echo "           Install cryptsetup-bin on the build host to enable verity"
fi

# ── Step 5: Build empty squashfs for slot-b ───────────────────────────

SQUASHFS_B="${WORK_DIR}/slot-b.squashfs"

echo "==> [5/9] Building empty squashfs for slot-b..."
EMPTY_DIR="${WORK_DIR}/empty"
mkdir -p "${EMPTY_DIR}"
mksquashfs "${EMPTY_DIR}" "${SQUASHFS_B}" \
    -comp zstd \
    -no-xattrs \
    -all-root \
    -noappend \
    -quiet

echo "  slot-b placeholder: $(stat -c%s "${SQUASHFS_B}") bytes"

# Generate dm-verity hash tree for slot-b placeholder.
# The slot-b placeholder is tiny; having a verity root now means the firmware
# update path can verify it was not corrupted in storage before overwriting.
VERITY_B="${WORK_DIR}/slot-b.squashfs.verity"
VERITY_ROOT_B=""

echo "  Generating dm-verity hash tree for slot-b placeholder..."
if command -v veritysetup &>/dev/null; then
    VERITY_OUT_B=$(veritysetup format "${SQUASHFS_B}" "${VERITY_B}" 2>&1) || {
        echo "  WARNING: veritysetup format failed for slot-b (non-fatal):"
        echo "${VERITY_OUT_B}"
    }
    if [[ -f "${VERITY_B}" ]]; then
        VERITY_ROOT_B=$(echo "${VERITY_OUT_B}" | grep "Root hash:" | awk '{print $3}' || true)
        if [[ -n "${VERITY_ROOT_B}" ]]; then
            echo "  slot-b verity root hash: ${VERITY_ROOT_B}"
        fi
    fi
else
    echo "  WARNING: veritysetup not found — skipping dm-verity for slot-b"
fi

# ── Step 6: Create the raw disk image ─────────────────────────────────

echo "==> [6/9] Creating ${IMAGE_SIZE_MB} MB raw disk image..."
dd if=/dev/zero of="${OUTPUT}" bs=1M count="${IMAGE_SIZE_MB}" status=none

# Partition table: MBR (required for Pi boot)
# p1: boot    FAT32  128 MB
# p2: slot-a  Linux  300 MB
# p3: slot-b  Linux  300 MB
# p4: data    Linux  remainder
BOOT_END_MB=$(( BOOT_SIZE_MB + 1 ))
SLOTA_END_MB=$(( BOOT_END_MB + SLOTA_SIZE_MB ))
SLOTB_END_MB=$(( SLOTA_END_MB + SLOTB_SIZE_MB ))

parted -s "${OUTPUT}" \
    mklabel msdos \
    mkpart primary fat32  1MiB  "${BOOT_END_MB}MiB" \
    mkpart primary ext2   "${BOOT_END_MB}MiB"  "${SLOTA_END_MB}MiB" \
    mkpart primary ext2   "${SLOTA_END_MB}MiB"  "${SLOTB_END_MB}MiB" \
    mkpart primary ext4   "${SLOTB_END_MB}MiB"  100%

# Set boot flag on p1
parted -s "${OUTPUT}" set 1 boot on

echo "  Partition table created"

# ── Step 7: Attach loop device and format partitions ──────────────────

echo "==> [7/9] Formatting partitions..."

LOOP_DEV=$(losetup --find --show --partscan "${OUTPUT}")
echo "  Loop device: ${LOOP_DEV}"

# Wait for partition devices to appear
sleep 1
partprobe "${LOOP_DEV}" 2>/dev/null || true
sleep 1

P1="${LOOP_DEV}p1"
P2="${LOOP_DEV}p2"
P3="${LOOP_DEV}p3"
P4="${LOOP_DEV}p4"

# Verify partition devices exist
for part in "$P1" "$P2" "$P3" "$P4"; do
    if [[ ! -b "$part" ]]; then
        echo "ERROR: Partition device $part not found. Retrying..."
        sleep 2
        partprobe "${LOOP_DEV}" 2>/dev/null || true
        sleep 1
        if [[ ! -b "$part" ]]; then
            echo "ERROR: Partition device $part still not found. Aborting."
            exit 1
        fi
    fi
done

# Format boot partition (FAT32)
mkfs.vfat -F 32 -n COGBOOT "${P1}"

# Partitions 2+3 will be written raw (squashfs)
# Format data partition (ext4)
mkfs.ext4 -L cogdata -q "${P4}"

echo "  Partitions formatted"

# ── Step 8: Populate partitions ───────────────────────────────────────

echo "==> [8/9] Populating partitions..."

# Mount boot partition
MNT_BOOT="${WORK_DIR}/mnt_boot"
mkdir -p "${MNT_BOOT}"
mount "${P1}" "${MNT_BOOT}"

# Copy kernel + DTB
cp "${CACHE_DIR}/${KERNEL_FILE}" "${MNT_BOOT}/"
cp "${CACHE_DIR}/${DTB_FILE}" "${MNT_BOOT}/"

# config.txt
cat > "${MNT_BOOT}/config.txt" <<'CONFIG'
# Cognitum Sealed Appliance -- boot configuration
# BCM2710A1 (Pi Zero 2 W / Pi 3B) -- Cortex-A53

# Use 32-bit mode (armhf, not aarch64)
arm_64bit=0

# Kernel filename
kernel=kernel8.img

# Device tree
dtparam=audio=off

# USB OTG gadget mode
dtoverlay=dwc2

# UART console
enable_uart=1

# GPU memory (minimal -- headless appliance)
gpu_mem=16

# Overclock (ADR-043) -- set conservatively until silicon characterized
arm_freq=1300
over_voltage=4
CONFIG

# cmdline.txt
cat > "${MNT_BOOT}/cmdline.txt" <<'CMDLINE'
console=ttyAMA0,115200 root=/dev/mmcblk0p2 rootfstype=squashfs ro rootwait usbcore.autosuspend=-1 modules-load=dwc2,libcomposite quiet
CMDLINE

# cognitum-boot.cfg (A/B slot config) — JSON format for ADR-045/ADR-050.
# Includes verity root hashes for dm-verity integrity verification.
cat > "${MNT_BOOT}/cognitum-boot.cfg" <<BOOTCFG
{
  "active_slot": "a",
  "boot_count": 0,
  "max_boot_attempts": 3,
  "last_good_slot": "a",
  "slot_a_hash": "",
  "slot_b_hash": "",
  "slot_a_verity_root": "${VERITY_ROOT_A}",
  "slot_b_verity_root": "${VERITY_ROOT_B}",
  "rollback_pending": false,
  "firmware_version": ""
}
BOOTCFG
echo "  Boot config written (JSON, verity roots embedded)"

umount "${MNT_BOOT}"
echo "  Boot partition populated"

# Write squashfs images to slot partitions (raw dd)
echo "  Writing slot-a squashfs..."
dd if="${SQUASHFS_A}" of="${P2}" bs=1M status=none

# Store verity hash trees alongside the squashfs images on the data partition.
# They are written after the data partition is mounted below (see Step 8 data section).

echo "  Writing slot-b squashfs..."
dd if="${SQUASHFS_B}" of="${P3}" bs=1M status=none

# Populate data partition
MNT_DATA="${WORK_DIR}/mnt_data"
mkdir -p "${MNT_DATA}"
mount "${P4}" "${MNT_DATA}"

mkdir -p "${MNT_DATA}/rvf-store"
mkdir -p "${MNT_DATA}/tls"
mkdir -p "${MNT_DATA}/verity"

# Copy dm-verity hash tree files to the data partition (ADR-050).
# At runtime, veritysetup open reads the hash device from here.
if [[ -f "${VERITY_A}" ]]; then
    cp "${VERITY_A}" "${MNT_DATA}/verity/slot-a.squashfs.verity"
    echo "  Copied slot-a verity hash tree to data partition"
fi
if [[ -f "${VERITY_B}" ]]; then
    cp "${VERITY_B}" "${MNT_DATA}/verity/slot-b.squashfs.verity"
    echo "  Copied slot-b verity hash tree to data partition"
fi

# Create a marker file
cat > "${MNT_DATA}/README" <<'README'
Cognitum Seed Data Partition
============================
This partition holds mutable state for the sealed appliance:
  - rvf-store/   RVF vector store (binary files)
  - tls/         TLS certificates and private key
  - device-id    Device UUID
  - device-key   Ed25519 private key
  - device-key.pub  Ed25519 public key
  - dvfs-profile.json  Silicon characterization data
  - silicon-profile.json  Thermal characterization data

First-boot will populate identity files.
README

umount "${MNT_DATA}"
echo "  Data partition populated"

# ── Step 9: Detach and verify ─────────────────────────────────────────

echo "==> [9/9] Finalizing image..."
losetup -d "${LOOP_DEV}"
unset LOOP_DEV

# Print image info
IMAGE_BYTES=$(stat -c%s "${OUTPUT}")
echo ""
echo "============================================================"
echo " Image built successfully"
echo "============================================================"
echo "  Path:     ${OUTPUT}"
echo "  Size:     $(( IMAGE_BYTES / 1024 / 1024 )) MB"
echo "  Format:   Raw disk image (MBR, 4 partitions)"
echo ""
echo "  p1 (boot):    FAT32, ${BOOT_SIZE_MB} MB -- kernel, DTB, config"
echo "  p2 (slot-a):  squashfs, ${SLOTA_SIZE_MB} MB -- rootfs"
echo "  p3 (slot-b):  squashfs, ${SLOTB_SIZE_MB} MB -- empty placeholder"
echo "  p4 (data):    ext4, remainder -- /var/lib/cognitum/"
echo ""
echo "  squashfs rootfs: $(( SQUASH_SIZE / 1024 / 1024 )) MB (zstd compressed)"
echo "  Agent binary:    ${AGENT_BIN:-<not installed>}"
echo "  dm-verity:"
echo "    slot-a root:   ${VERITY_ROOT_A:-<not generated>}"
echo "    slot-b root:   ${VERITY_ROOT_B:-<not generated>}"
echo ""
echo "Next steps:"
echo "  Boot in QEMU:   bash scripts/qemu/boot.sh virt"
echo "  Boot raspi3b:   bash scripts/qemu/boot.sh raspi3b"
echo ""
