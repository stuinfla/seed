#!/usr/bin/env bash
# boot.sh -- Launch the Cognitum sealed appliance image in QEMU.
#
# Runs on Windows (Git Bash) or Linux. Provides two machine modes:
#
#   raspi3b  -- Accurate BCM2837 hardware emulation (serial console only,
#               no user-mode networking). Same Cortex-A53 as Pi Zero 2 W.
#
#   virt     -- ARM virt machine with full networking. Port forwards
#               18443->8443 (API) and 12222->22 (SSH). Less hardware-accurate
#               but supports end-to-end API testing from the host.
#
# Usage:
#   bash scripts/qemu/boot.sh [MODE] [OPTIONS]
#
# Modes:
#   raspi3b            Raspberry Pi 3B emulation (default)
#   virt               ARM virt machine with networking
#
# Options:
#   --image PATH       Path to disk image (default: build/qemu/cognitum.img)
#   --ram MB           RAM in MB (default: 512)
#   --api-port PORT    Host port for API forwarding (default: 18443, virt only)
#   --ssh-port PORT    Host port for SSH forwarding (default: 12222, virt only)
#   --no-serial        Don't attach serial to stdio (virt only)
#   --gdb              Enable GDB server on port 1234
#   --help             Show this help
#
# Examples:
#   bash scripts/qemu/boot.sh raspi3b
#   bash scripts/qemu/boot.sh virt --api-port 28443
#   bash scripts/qemu/boot.sh virt --image /path/to/custom.img

set -euo pipefail

# ── Defaults ──────────────────────────────────────────────────────────

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

MODE="raspi3b"
IMAGE="${PROJECT_ROOT}/build/qemu/cognitum.img"
RAM_MB=512
API_PORT=18443
SSH_PORT=12222
SERIAL=true
GDB=false

# QEMU binary detection
if [[ -f "/c/Program Files/qemu/qemu-system-aarch64.exe" ]]; then
    QEMU="/c/Program Files/qemu/qemu-system-aarch64.exe"
elif [[ -f "C:/Program Files/qemu/qemu-system-aarch64.exe" ]]; then
    QEMU="C:/Program Files/qemu/qemu-system-aarch64.exe"
elif command -v qemu-system-aarch64 &>/dev/null; then
    QEMU="qemu-system-aarch64"
else
    echo "ERROR: qemu-system-aarch64 not found."
    echo "  Windows: Install from https://www.qemu.org/download/#windows"
    echo "  Linux:   apt-get install qemu-system-arm"
    exit 1
fi

# ── Usage ─────────────────────────────────────────────────────────────

usage() {
    sed -n '2,/^$/{ s/^# //; s/^#//; p; }' "$0"
    exit 0
}

# ── Argument parsing ──────────────────────────────────────────────────

# First positional arg is mode
if [[ $# -gt 0 ]] && [[ "$1" != --* ]]; then
    MODE="$1"
    shift
fi

while [[ $# -gt 0 ]]; do
    case "$1" in
        --image)      IMAGE="$2";     shift 2 ;;
        --ram)        RAM_MB="$2";    shift 2 ;;
        --api-port)   API_PORT="$2";  shift 2 ;;
        --ssh-port)   SSH_PORT="$2";  shift 2 ;;
        --no-serial)  SERIAL=false;   shift   ;;
        --gdb)        GDB=true;       shift   ;;
        --help|-h)    usage ;;
        *)
            echo "ERROR: Unknown option: $1"
            usage
            ;;
    esac
done

# Validate mode
case "${MODE}" in
    raspi3b|virt) ;;
    *)
        echo "ERROR: Unknown mode '${MODE}'. Use 'raspi3b' or 'virt'."
        exit 1
        ;;
esac

# ── Validate image ────────────────────────────────────────────────────

if [[ ! -f "${IMAGE}" ]]; then
    echo "ERROR: Disk image not found: ${IMAGE}"
    echo "  Build it first: sudo bash scripts/qemu/build-image.sh"
    exit 1
fi

# ── Extract kernel + DTB from image (for -kernel/-dtb args) ──────────
#
# QEMU raspi3b requires external kernel/DTB (cannot boot from SD).
# QEMU virt also benefits from direct kernel loading.
# We extract them from the boot partition of the image.

BOOT_DIR="${PROJECT_ROOT}/build/qemu/boot"
mkdir -p "${BOOT_DIR}"

KERNEL="${BOOT_DIR}/kernel8.img"
DTB_RASPI="${BOOT_DIR}/bcm2710-rpi-3-b.dtb"

# Extract from image if not already cached or if image is newer
extract_needed=false
if [[ ! -f "${KERNEL}" ]] || [[ "${IMAGE}" -nt "${KERNEL}" ]]; then
    extract_needed=true
fi

if $extract_needed; then
    echo "==> Extracting kernel and DTB from image boot partition..."

    # The boot partition starts at 1 MiB (sector 2048 with 512-byte sectors)
    # We use a platform-appropriate method to extract files.
    if command -v mcopy &>/dev/null; then
        # mtools can read FAT partitions from disk images with offset
        # Boot partition at offset 1MiB = 1048576 bytes
        MTOOLSRC="${BOOT_DIR}/.mtoolsrc"
        echo "drive c: file=\"${IMAGE}\" offset=1048576" > "${MTOOLSRC}"
        MTOOLSRC="${MTOOLSRC}" mcopy -i "${IMAGE}@@1048576" ::kernel8.img "${KERNEL}" 2>/dev/null || true
        MTOOLSRC="${MTOOLSRC}" mcopy -i "${IMAGE}@@1048576" ::bcm2710-rpi-3-b.dtb "${DTB_RASPI}" 2>/dev/null || true
        rm -f "${MTOOLSRC}"
    fi

    # Fallback: try cache directory from build
    CACHE_DIR="${PROJECT_ROOT}/build/qemu/cache"
    if [[ ! -f "${KERNEL}" ]] && [[ -f "${CACHE_DIR}/kernel8.img" ]]; then
        cp "${CACHE_DIR}/kernel8.img" "${KERNEL}"
    fi
    if [[ ! -f "${DTB_RASPI}" ]] && [[ -f "${CACHE_DIR}/bcm2710-rpi-3-b.dtb" ]]; then
        cp "${CACHE_DIR}/bcm2710-rpi-3-b.dtb" "${DTB_RASPI}"
    fi

    # Final fallback: download directly
    FIRMWARE_BASE="https://github.com/raspberrypi/firmware/raw/master/boot"
    if [[ ! -f "${KERNEL}" ]]; then
        echo "  Downloading kernel8.img..."
        curl -sL -o "${KERNEL}" "${FIRMWARE_BASE}/kernel8.img"
    fi
    if [[ ! -f "${DTB_RASPI}" ]]; then
        echo "  Downloading DTB..."
        curl -sL -o "${DTB_RASPI}" "${FIRMWARE_BASE}/bcm2710-rpi-3-b.dtb"
    fi
fi

if [[ ! -f "${KERNEL}" ]]; then
    echo "ERROR: Could not obtain kernel8.img"
    exit 1
fi

# ── Launch QEMU ───────────────────────────────────────────────────────

echo "============================================================"
echo " Cognitum QEMU Launcher"
echo "============================================================"
echo "  Mode:    ${MODE}"
echo "  Image:   ${IMAGE}"
echo "  RAM:     ${RAM_MB} MB"
echo "  QEMU:    ${QEMU}"

QEMU_ARGS=()

case "${MODE}" in
    raspi3b)
        # Raspberry Pi 3B emulation (BCM2837 / Cortex-A53)
        # No user-mode networking -- serial console only.
        echo "  Serial:  stdio (console access)"
        echo ""
        echo "NOTE: raspi3b mode has no network access from host."
        echo "  Use the serial console to interact with the system."
        echo "  To test the API, use 'virt' mode instead."
        echo ""
        echo "  Login: root/cognitum or genesis/cognitum"
        echo "  Ctrl-A X to quit QEMU."
        echo "============================================================"

        QEMU_ARGS+=(
            -machine raspi3b
            -m "${RAM_MB}"
            -kernel "${KERNEL}"
            -dtb "${DTB_RASPI}"
            -sd "${IMAGE}"
            -append "console=ttyAMA0,115200 root=/dev/mmcblk0p2 rootfstype=squashfs ro rootwait usbcore.autosuspend=-1"
            -serial stdio
            -display none
            -no-reboot
        )
        ;;

    virt)
        # ARM virt machine -- full networking with port forwards.
        echo "  API:     localhost:${API_PORT} -> guest:8443"
        echo "  SSH:     localhost:${SSH_PORT} -> guest:22"
        echo ""
        echo "  After boot:"
        echo "    ssh -p ${SSH_PORT} genesis@localhost"
        echo "    curl -sk https://localhost:${API_PORT}/api/v1/status"
        echo "    bash scripts/qemu/test-endpoints.sh https://localhost:${API_PORT}"
        echo ""
        echo "  Login: root/cognitum or genesis/cognitum"
        echo "  Ctrl-A X to quit QEMU."
        echo "============================================================"

        QEMU_ARGS+=(
            -machine virt
            -cpu cortex-a53
            -m "${RAM_MB}"
            -kernel "${KERNEL}"
            -drive "file=${IMAGE},format=raw,if=virtio"
            -append "console=ttyAMA0,115200 root=/dev/vda2 rootfstype=squashfs ro rootwait"
            -netdev "user,id=net0,hostfwd=tcp::${API_PORT}-:8443,hostfwd=tcp::${SSH_PORT}-:22"
            -device "virtio-net-device,netdev=net0"
            -display none
            -no-reboot
        )

        if $SERIAL; then
            QEMU_ARGS+=(-serial stdio)
        else
            QEMU_ARGS+=(-serial null)
        fi
        ;;
esac

# GDB server
if $GDB; then
    QEMU_ARGS+=(-gdb tcp::1234 -S)
    echo "  GDB:     Waiting for debugger on port 1234"
fi

# Launch
echo ""
echo "Starting QEMU..."
exec "${QEMU}" "${QEMU_ARGS[@]}"
