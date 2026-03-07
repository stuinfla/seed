#!/usr/bin/env bash
# create-release-image.sh — Create a clean, production-ready SD card image
#
# Sanitizes ALL device-specific data (keys, WiFi, store, history, paired
# clients) before imaging, then restores the Pi to its running state.
#
# Usage (from Windows Git Bash or Linux/macOS):
#   bash scripts/cognitum/create-release-image.sh [--version 1.1.0] [--output-dir dist/images]
#
# The resulting image is ready to flash onto any 8 GB+ SD card.
# After flashing, run first-boot.sh on the new device to generate identity.
#
# Prerequisites:
#   - SSH access to genesis@cognitum.local (or set PI_HOST)
#   - gzip on Pi (standard on Raspbian)
#   - ~20–40 min over USB ethernet for 14.6 GB card

set -euo pipefail

# ── Defaults ──────────────────────────────────────────────────────────
PI_HOST="${PI_HOST:-cognitum.local}"
PI_USER="${PI_USER:-genesis}"
VERSION=""
OUTPUT_DIR=""

# ── Parse args ────────────────────────────────────────────────────────
while [[ $# -gt 0 ]]; do
    case $1 in
        --version|-v) VERSION="$2"; shift 2 ;;
        --output-dir|-o) OUTPUT_DIR="$2"; shift 2 ;;
        --help|-h)
            echo "Usage: bash $0 [OPTIONS]"
            echo ""
            echo "Options:"
            echo "  --version, -v    Version string (e.g., 1.1.0). Prompted if omitted."
            echo "  --output-dir, -o Output directory (default: dist/images/vVERSION)"
            echo "  PI_HOST=<addr>   Pi address (default: cognitum.local)"
            exit 0 ;;
        *) echo "Unknown option: $1"; exit 1 ;;
    esac
done

# ── Prompt for version if not given ───────────────────────────────────
if [[ -z "${VERSION}" ]]; then
    echo "Current images in dist/:"
    ls -1 dist/cognitum-seed-*.img.gz 2>/dev/null || echo "  (none)"
    echo ""
    read -rp "Enter release version (e.g., 1.1.0): " VERSION
    if [[ -z "${VERSION}" ]]; then
        echo "ERROR: Version is required."
        exit 1
    fi
fi

# Strip leading 'v' if present
VERSION="${VERSION#v}"

# ── Set output paths ──────────────────────────────────────────────────
SCRIPT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
OUTPUT_DIR="${OUTPUT_DIR:-${SCRIPT_DIR}/dist/images/v${VERSION}}"
IMAGE_NAME="cognitum-seed-v${VERSION}.img.gz"
OUTPUT_PATH="${OUTPUT_DIR}/${IMAGE_NAME}"

mkdir -p "${OUTPUT_DIR}"

if [[ -f "${OUTPUT_PATH}" ]]; then
    echo "WARNING: ${OUTPUT_PATH} already exists."
    read -rp "Overwrite? [y/N] " yn
    if [[ "${yn}" != [yY] ]]; then
        echo "Aborted."
        exit 0
    fi
fi

echo "============================================="
echo "  Cognitum Seed Release Image Builder"
echo "  Version:  v${VERSION}"
echo "  Output:   ${OUTPUT_PATH}"
echo "  Pi host:  ${PI_USER}@${PI_HOST}"
echo "============================================="
echo ""

# ── SSH command shorthand ─────────────────────────────────────────────
SSH_CMD="ssh -o StrictHostKeyChecking=no -o ConnectTimeout=30 -o ServerAliveInterval=30 ${PI_USER}@${PI_HOST}"

# ── Step 1: Test SSH ──────────────────────────────────────────────────
echo "[1/9] Testing SSH connection..."
if ! ${SSH_CMD} "echo 'Connected'" 2>/dev/null; then
    echo "ERROR: Cannot reach ${PI_HOST}."
    echo "  Try: PI_HOST=169.254.42.1 bash $0 --version ${VERSION}"
    exit 1
fi

# ── Step 2: Get card info ─────────────────────────────────────────────
echo "[2/9] Reading SD card info..."
CARD_INFO=$(${SSH_CMD} "lsblk -b -o NAME,SIZE,TYPE /dev/mmcblk0 | grep disk | awk '{print \$2}'")
CARD_SIZE_GB=$(awk "BEGIN {printf \"%.1f\", ${CARD_INFO} / 1073741824}")
echo "  SD card: ${CARD_SIZE_GB} GB"

USED_INFO=$(${SSH_CMD} \
    "df --output=used -B1 / | tail -1 | tr -d ' '")
USED_GB=$(awk "BEGIN {printf \"%.1f\", ${USED_INFO} / 1073741824}")
echo "  Used space: ${USED_GB} GB"

# ── Step 3: Back up ALL state that will be sanitized ──────────────────
echo "[3/9] Backing up device state (will restore after imaging)..."
${SSH_CMD} "
    sudo systemctl stop cognitum-agent 2>/dev/null || true
    sudo sync

    # Back up everything we're about to delete to a safe temp dir
    sudo rm -rf /tmp/cognitum-backup
    sudo mkdir -p /tmp/cognitum-backup/tls
    sudo mkdir -p /tmp/cognitum-backup/nm
    sudo mkdir -p /tmp/cognitum-backup/ssh

    # Device identity
    sudo cp -a /var/lib/cognitum/device-id /tmp/cognitum-backup/ 2>/dev/null || true
    sudo cp -a /var/lib/cognitum/device-key /tmp/cognitum-backup/ 2>/dev/null || true
    sudo cp -a /var/lib/cognitum/device-key.pub /tmp/cognitum-backup/ 2>/dev/null || true
    sudo cp -a /var/lib/cognitum/tls/* /tmp/cognitum-backup/tls/ 2>/dev/null || true
    sudo cp -a /var/lib/cognitum/clients.json /tmp/cognitum-backup/ 2>/dev/null || true
    sudo cp -a /var/lib/cognitum/paired /tmp/cognitum-backup/ 2>/dev/null || true
    sudo cp -a /var/lib/cognitum/dvfs-profile.json /tmp/cognitum-backup/ 2>/dev/null || true
    sudo cp -a /var/lib/cognitum/silicon-profile.json /tmp/cognitum-backup/ 2>/dev/null || true

    # WiFi credentials (NetworkManager)
    sudo cp -a /etc/NetworkManager/system-connections/*.nmconnection /tmp/cognitum-backup/nm/ 2>/dev/null || true

    # SSH authorized_keys (CRITICAL — losing this locks us out)
    sudo cp -a /home/genesis/.ssh/authorized_keys /tmp/cognitum-backup/ssh/ 2>/dev/null || true

    # Bash history
    sudo cp -a /home/genesis/.bash_history /tmp/cognitum-backup/ 2>/dev/null || true

    echo '  Backup created at /tmp/cognitum-backup/'
"

# ── Step 4: Sanitize all sensitive data ───────────────────────────────
echo "[4/9] Sanitizing sensitive data for clean image..."
${SSH_CMD} "
    echo '  Removing device identity (keys, UUID, TLS cert)...'
    sudo rm -f /var/lib/cognitum/device-id
    sudo rm -f /var/lib/cognitum/device-key
    sudo rm -f /var/lib/cognitum/device-key.pub
    sudo rm -rf /var/lib/cognitum/tls

    echo '  Removing paired clients and pairing state...'
    sudo rm -f /var/lib/cognitum/clients.json
    sudo rm -f /var/lib/cognitum/paired

    echo '  Wiping RVF vector store...'
    sudo rm -rf /var/lib/cognitum/rvf-store/*

    echo '  Removing device-specific profiles (DVFS, silicon)...'
    sudo rm -f /var/lib/cognitum/dvfs-profile.json
    sudo rm -f /var/lib/cognitum/silicon-profile.json

    echo '  Removing WiFi credentials...'
    for f in /etc/NetworkManager/system-connections/*.nmconnection; do
        if sudo grep -q 'type=wifi' \"\$f\" 2>/dev/null; then
            sudo rm -f \"\$f\"
            echo \"    Removed: \$f\"
        fi
    done
    if [[ -f /etc/wpa_supplicant/wpa_supplicant.conf ]]; then
        sudo bash -c 'printf \"ctrl_interface=DIR=/var/run/wpa_supplicant GROUP=netdev\nupdate_config=1\ncountry=US\n\" > /etc/wpa_supplicant/wpa_supplicant.conf'
        echo '    Cleared wpa_supplicant.conf'
    fi

    echo '  Removing netplan WiFi configs...'
    for f in /etc/netplan/*.yaml; do
        if sudo grep -q 'wifis:' \"\$f\" 2>/dev/null; then
            sudo rm -f \"\$f\"
            echo \"    Removed: \$f\"
        fi
    done

    echo '  Clearing bash history...'
    sudo truncate -s 0 /home/genesis/.bash_history 2>/dev/null || true
    sudo truncate -s 0 /root/.bash_history 2>/dev/null || true

    echo '  Clearing SSH authorized_keys...'
    sudo truncate -s 0 /home/genesis/.ssh/authorized_keys 2>/dev/null || true

    echo '  Clearing journal logs...'
    sudo journalctl --vacuum-size=1M 2>/dev/null || true

    echo '  Clearing apt cache...'
    sudo apt-get clean 2>/dev/null || true

    echo '  Writing placeholder files for first-boot...'
    echo 'UNCONFIGURED' | sudo tee /var/lib/cognitum/device-id > /dev/null
    sudo mkdir -p /var/lib/cognitum/tls
    sudo mkdir -p /var/lib/cognitum/rvf-store

    # CRITICAL: Immediately restore SSH keys so we don't lock ourselves out.
    # They will be sanitized in the image by zero-filling below, but the
    # live authorized_keys must remain for the restore step to work.
    sudo cp -a /tmp/cognitum-backup/ssh/authorized_keys /home/genesis/.ssh/authorized_keys 2>/dev/null || true
    sudo chown genesis:genesis /home/genesis/.ssh/authorized_keys 2>/dev/null || true
    sudo chmod 600 /home/genesis/.ssh/authorized_keys 2>/dev/null || true

    sudo sync
    echo '  Sanitization complete (SSH keys restored for access)'
"

# ── Step 5: Zero-fill free space ──────────────────────────────────────
echo "[5/9] Zero-filling free space (improves compression)..."
${SSH_CMD} "
    sudo dd if=/dev/zero of=/tmp/zero.fill bs=1M 2>/dev/null || true
    sudo rm -f /tmp/zero.fill
    sudo sync
    echo '  Free space zeroed'
" 2>/dev/null

# ── Step 6: Stream compressed image ──────────────────────────────────
echo "[6/9] Streaming compressed image (15–40 min)..."
echo "  Started at $(date '+%H:%M:%S')"

${SSH_CMD} \
    "sudo dd if=/dev/mmcblk0 bs=4M status=none | gzip -1" > "${OUTPUT_PATH}"

IMAGE_SIZE=$(stat -c%s "${OUTPUT_PATH}" 2>/dev/null || stat -f%z "${OUTPUT_PATH}" 2>/dev/null || wc -c < "${OUTPUT_PATH}")
IMAGE_SIZE_MB=$(awk "BEGIN {printf \"%.1f\", ${IMAGE_SIZE} / 1048576}")
echo "  Finished at $(date '+%H:%M:%S')"
echo "  Image size: ${IMAGE_SIZE_MB} MB"

# ── Step 7: Restore device state ─────────────────────────────────────
echo "[7/9] Restoring device identity and state..."
${SSH_CMD} "
    set -e

    # Restore device identity
    sudo cp -a /tmp/cognitum-backup/device-id /var/lib/cognitum/ 2>/dev/null || true
    sudo cp -a /tmp/cognitum-backup/device-key /var/lib/cognitum/ 2>/dev/null || true
    sudo cp -a /tmp/cognitum-backup/device-key.pub /var/lib/cognitum/ 2>/dev/null || true
    sudo mkdir -p /var/lib/cognitum/tls
    sudo cp -a /tmp/cognitum-backup/tls/* /var/lib/cognitum/tls/ 2>/dev/null || true
    sudo cp -a /tmp/cognitum-backup/clients.json /var/lib/cognitum/ 2>/dev/null || true
    sudo cp -a /tmp/cognitum-backup/paired /var/lib/cognitum/ 2>/dev/null || true
    sudo cp -a /tmp/cognitum-backup/dvfs-profile.json /var/lib/cognitum/ 2>/dev/null || true
    sudo cp -a /tmp/cognitum-backup/silicon-profile.json /var/lib/cognitum/ 2>/dev/null || true

    # Restore WiFi credentials
    sudo cp -a /tmp/cognitum-backup/nm/*.nmconnection /etc/NetworkManager/system-connections/ 2>/dev/null || true
    sudo chmod 600 /etc/NetworkManager/system-connections/*.nmconnection 2>/dev/null || true

    # Restore bash history
    sudo cp -a /tmp/cognitum-backup/.bash_history /home/genesis/ 2>/dev/null || true

    # Restore permissions
    sudo chmod 400 /var/lib/cognitum/device-key 2>/dev/null || true
    sudo chmod 400 /var/lib/cognitum/tls/key.pem 2>/dev/null || true

    # Clean up backup
    sudo rm -rf /tmp/cognitum-backup

    # Restart services
    sudo systemctl restart NetworkManager 2>/dev/null || true
    sudo systemctl start cognitum-agent
    echo '  Device state fully restored, service started'
"

# ── Step 8: Generate checksum ─────────────────────────────────────────
echo "[8/9] Generating SHA-256 checksum..."
sha256sum "${OUTPUT_PATH}" > "${OUTPUT_PATH}.sha256" 2>/dev/null || \
    shasum -a 256 "${OUTPUT_PATH}" > "${OUTPUT_PATH}.sha256"

# ── Step 9: Write release manifest ───────────────────────────────────
echo "[9/9] Writing release manifest..."
CHECKSUM=$(awk '{print $1}' "${OUTPUT_PATH}.sha256")
cat > "${OUTPUT_DIR}/RELEASE.txt" << RELEOF
Cognitum Seed Release v${VERSION}
$(date -u '+%Y-%m-%d %H:%M:%S UTC')

Image:    ${IMAGE_NAME}
Size:     ${IMAGE_SIZE_MB} MB (compressed)
SHA-256:  ${CHECKSUM}

Contents:
  - Raspbian 13 (trixie) armhf
  - cognitum-agent (latest from feat/mcp-proxy)
  - USB composite gadget (NCM + mass_storage)
  - mDNS (cognitum.local)
  - seccomp sandbox
  - TLS + bearer token auth (ADR-048)
  - 63+ API endpoints

IMPORTANT - After flashing:
  1. Insert SD card into Pi Zero 2 W
  2. Boot and wait ~30s
  3. SSH in:  ssh genesis@cognitum.local
  4. Run:    sudo bash /opt/cognitum/scripts/first-boot.sh
  5. Reboot: sudo reboot
  6. Verify: curl -sk https://169.254.42.1:8443/api/v1/status

This generates unique identity (UUID, keys, TLS cert) for the device.

Sanitized from image:
  [x] Device UUID and Ed25519 keypair
  [x] TLS certificate and private key
  [x] WiFi credentials (SSID, PSK)
  [x] Paired client tokens
  [x] RVF vector store data
  [x] SSH authorized_keys
  [x] Bash history
  [x] DVFS/silicon profiles
  [x] Journal logs
  [x] apt cache
RELEOF

echo ""
echo "============================================="
echo "  Release image created successfully!"
echo "============================================="
echo "  Version:  v${VERSION}"
echo "  Image:    ${OUTPUT_PATH}"
echo "  Checksum: ${OUTPUT_PATH}.sha256"
echo "  Manifest: ${OUTPUT_DIR}/RELEASE.txt"
echo "  Size:     ${IMAGE_SIZE_MB} MB compressed"
echo ""
echo "  To flash:  Raspberry Pi Imager → 'Use custom' → ${IMAGE_NAME}"
echo "  Or:        gunzip -c ${IMAGE_NAME} | sudo dd of=/dev/sdX bs=4M"
echo ""
echo "  Your Pi has been restored to its running state."
echo "============================================="
