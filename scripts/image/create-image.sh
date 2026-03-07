#!/usr/bin/env bash
# create-image.sh — Create a compressed SD card image from a running Cognitum Pi
#
# Usage (from Windows Git Bash or Linux/macOS):
#   bash scripts/cognitum/create-image.sh [output-dir]
#
# The image is streamed over SSH from the Pi, compressed with gzip.
# Resulting image can be flashed with Raspberry Pi Imager, balenaEtcher,
# or dd to any 8GB+ SD card.
#
# Prerequisites:
#   - SSH access to genesis@cognitum.local (or set PI_HOST env var)
#   - Pi must have gzip installed (standard on Raspbian)
#   - ~15-30 min over USB ethernet for 14.6 GB card

set -euo pipefail

PI_HOST="${PI_HOST:-cognitum.local}"
PI_USER="${PI_USER:-genesis}"
OUTPUT_DIR="${1:-$(pwd)}"
TIMESTAMP=$(date +%Y%m%d-%H%M%S)
IMAGE_NAME="cognitum-seed-${TIMESTAMP}.img.gz"
OUTPUT_PATH="${OUTPUT_DIR}/${IMAGE_NAME}"

echo "=== Cognitum Seed Image Creator ==="
echo "Pi host:  ${PI_USER}@${PI_HOST}"
echo "Output:   ${OUTPUT_PATH}"
echo ""

# 1. Test SSH connectivity
echo "[1/6] Testing SSH connection..."
if ! ssh -o StrictHostKeyChecking=no -o ConnectTimeout=10 "${PI_USER}@${PI_HOST}" "echo 'Connected'" 2>/dev/null; then
    echo "ERROR: Cannot reach ${PI_HOST}. Check USB cable and try again."
    echo "  Alternatives: PI_HOST=169.254.42.1 bash $0"
    exit 1
fi

# 2. Get SD card info
echo "[2/6] Reading SD card info..."
CARD_INFO=$(ssh -o StrictHostKeyChecking=no "${PI_USER}@${PI_HOST}" "
    lsblk -b -o NAME,SIZE,TYPE /dev/mmcblk0 | grep disk | awk '{print \$2}'
")
CARD_SIZE_GB=$(awk "BEGIN {printf \"%.1f\", ${CARD_INFO} / 1073741824}")
echo "  SD card: ${CARD_SIZE_GB} GB (/dev/mmcblk0)"

USED_INFO=$(ssh -o StrictHostKeyChecking=no "${PI_USER}@${PI_HOST}" "
    df --output=used -B1 / | tail -1 | tr -d ' '
")
USED_GB=$(awk "BEGIN {printf \"%.1f\", ${USED_INFO} / 1073741824}")
echo "  Used space: ${USED_GB} GB (compressed image will be ~${USED_GB} GB)"

# 3. Stop services to ensure clean image
echo "[3/6] Stopping services for clean snapshot..."
ssh -o StrictHostKeyChecking=no "${PI_USER}@${PI_HOST}" "
    sudo systemctl stop cognitum-agent 2>/dev/null || true
    sudo sync
    echo '  cognitum-agent stopped, filesystem synced'
"

# 4. Zero-fill free space for better compression
echo "[4/6] Zero-filling free space (improves compression)..."
ssh -o StrictHostKeyChecking=no "${PI_USER}@${PI_HOST}" "
    # Fill free space with zeros for better gzip compression
    sudo dd if=/dev/zero of=/tmp/zero.fill bs=1M 2>/dev/null || true
    sudo rm -f /tmp/zero.fill
    sudo sync
    echo '  Free space zeroed'
" 2>/dev/null

# 5. Stream the image over SSH with gzip compression
echo "[5/6] Streaming compressed image (this takes 15-30 min)..."
echo "  Started at $(date '+%H:%M:%S')"

ssh -o StrictHostKeyChecking=no "${PI_USER}@${PI_HOST}" "
    sudo dd if=/dev/mmcblk0 bs=4M status=none | gzip -1
" > "${OUTPUT_PATH}"

IMAGE_SIZE=$(stat -c%s "${OUTPUT_PATH}" 2>/dev/null || stat -f%z "${OUTPUT_PATH}" 2>/dev/null || wc -c < "${OUTPUT_PATH}")
IMAGE_SIZE_MB=$(awk "BEGIN {printf \"%.1f\", ${IMAGE_SIZE} / 1048576}")
echo "  Finished at $(date '+%H:%M:%S')"
echo "  Image size: ${IMAGE_SIZE_MB} MB"

# 6. Restart services
echo "[6/6] Restarting services..."
ssh -o StrictHostKeyChecking=no "${PI_USER}@${PI_HOST}" "
    sudo systemctl start cognitum-agent
    echo '  cognitum-agent restarted'
"

# Generate SHA-256 checksum
echo ""
echo "Generating checksum..."
sha256sum "${OUTPUT_PATH}" > "${OUTPUT_PATH}.sha256" 2>/dev/null || \
    shasum -a 256 "${OUTPUT_PATH}" > "${OUTPUT_PATH}.sha256"

echo ""
echo "=== Image created successfully ==="
echo "  File:     ${OUTPUT_PATH}"
echo "  Checksum: ${OUTPUT_PATH}.sha256"
echo "  Size:     ${IMAGE_SIZE_MB} MB compressed"
echo ""
echo "To flash to a new SD card:"
echo "  Option A (Raspberry Pi Imager): Select 'Use custom' and pick ${IMAGE_NAME}"
echo "  Option B (Linux):   gunzip -c ${IMAGE_NAME} | sudo dd of=/dev/sdX bs=4M status=progress"
echo "  Option C (macOS):   gunzip -c ${IMAGE_NAME} | sudo dd of=/dev/rdiskN bs=4m"
echo ""
echo "After flashing, run the first-boot script on the new device:"
echo "  ssh genesis@<new-pi> 'sudo bash /opt/cognitum/scripts/first-boot.sh'"
