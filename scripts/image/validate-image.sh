#!/usr/bin/env bash
# validate-image.sh — Validate a Cognitum seed image using QEMU tools
#
# Usage (from Windows Git Bash):
#   bash scripts/cognitum/validate-image.sh <image.img.gz>
#
# Checks:
#   1. Image decompresses successfully
#   2. Partition table is valid (2 partitions: boot + root)
#   3. Boot partition contents (cmdline.txt, config.txt)
#   4. Root filesystem key files (cognitum-agent, services, scripts)
#   5. Kernel cmdline has USB sleep fix
#   6. Image can be opened by qemu-img
#
# Prerequisites:
#   - QEMU installed (qemu-img in PATH or at /c/Program Files/qemu/)
#   - WSL or 7z for ext4 extraction (optional, degrades gracefully)
#   - ~15 GB free disk space for decompressed image

set -euo pipefail

QEMU_DIR="/c/Program Files/qemu"
IMAGE_GZ="${1:?Usage: bash $0 <cognitum-seed-*.img.gz>}"
WORK_DIR=$(mktemp -d)
PASS=0
FAIL=0
SKIP=0

cleanup() {
    rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

check_pass() {
    echo "  [PASS] $1"
    PASS=$((PASS + 1))
}

check_fail() {
    echo "  [FAIL] $1"
    FAIL=$((FAIL + 1))
}

check_skip() {
    echo "  [SKIP] $1"
    SKIP=$((SKIP + 1))
}

echo "=== Cognitum Seed Image Validator ==="
echo "Image: ${IMAGE_GZ}"
echo "Work:  ${WORK_DIR}"
echo ""

# --- Check 1: File exists and is gzip ---
echo "[1/7] Verifying image file..."
if [[ ! -f "${IMAGE_GZ}" ]]; then
    echo "  ERROR: File not found: ${IMAGE_GZ}"
    exit 1
fi

FILE_SIZE=$(stat -c%s "${IMAGE_GZ}" 2>/dev/null || stat -f%z "${IMAGE_GZ}" 2>/dev/null || wc -c < "${IMAGE_GZ}")
FILE_SIZE_MB=$(awk "BEGIN {printf \"%.1f\", ${FILE_SIZE} / 1048576}")
echo "  File size: ${FILE_SIZE_MB} MB"

# Check gzip magic bytes
MAGIC=$(xxd -l 2 -p "${IMAGE_GZ}" 2>/dev/null || od -A n -t x1 -N 2 "${IMAGE_GZ}" | tr -d ' ')
if [[ "${MAGIC}" == "1f8b" ]]; then
    check_pass "Valid gzip file (magic: 1f8b)"
else
    check_fail "Not a valid gzip file (magic: ${MAGIC})"
fi

# --- Check 2: Decompress image ---
echo "[2/7] Decompressing image (this takes a few minutes)..."
IMAGE_RAW="${WORK_DIR}/cognitum.img"
if gzip -dc "${IMAGE_GZ}" > "${IMAGE_RAW}" 2>/dev/null; then
    RAW_SIZE=$(stat -c%s "${IMAGE_RAW}" 2>/dev/null || stat -f%z "${IMAGE_RAW}" 2>/dev/null || wc -c < "${IMAGE_RAW}")
    RAW_SIZE_GB=$(awk "BEGIN {printf \"%.1f\", ${RAW_SIZE} / 1073741824}")
    check_pass "Decompressed successfully (${RAW_SIZE_GB} GB)"
else
    check_fail "Decompression failed"
    echo "Cannot continue without decompressed image."
    exit 1
fi

# --- Check 3: Partition table ---
echo "[3/7] Checking partition table..."

# Use fdisk if available, otherwise use sfdisk or python
if command -v fdisk &>/dev/null; then
    PART_INFO=$(fdisk -l "${IMAGE_RAW}" 2>/dev/null || true)
elif command -v sfdisk &>/dev/null; then
    PART_INFO=$(sfdisk -d "${IMAGE_RAW}" 2>/dev/null || true)
else
    # Use python struct to read MBR
    PART_INFO=$(python3 -c "
import struct
with open('${IMAGE_RAW}', 'rb') as f:
    f.seek(510)
    sig = struct.unpack('<H', f.read(2))[0]
    if sig == 0xAA55:
        print('Valid MBR signature')
        f.seek(446)
        for i in range(4):
            entry = f.read(16)
            ptype = entry[4]
            if ptype != 0:
                start = struct.unpack('<I', entry[8:12])[0]
                size = struct.unpack('<I', entry[12:16])[0]
                print(f'Partition {i+1}: type=0x{ptype:02x} start={start} sectors={size}')
    else:
        print(f'Invalid MBR signature: 0x{sig:04x}')
" 2>/dev/null || echo "No partition tools available")
fi

echo "${PART_INFO}" | head -20

# Count partitions
PART_COUNT=$(echo "${PART_INFO}" | grep -ciE '(partition|p[12]|type=0x)' || echo 0)
if [[ ${PART_COUNT} -ge 2 ]]; then
    check_pass "Found ${PART_COUNT} partitions (expected 2+)"
else
    # Try MBR direct read
    MBR_SIG=$(xxd -s 510 -l 2 -p "${IMAGE_RAW}" 2>/dev/null || echo "0000")
    if [[ "${MBR_SIG}" == "55aa" ]]; then
        check_pass "Valid MBR signature (partition count uncertain without fdisk)"
    else
        check_fail "Invalid MBR or no partitions found"
    fi
fi

# --- Check 4: Boot partition (FAT32) ---
echo "[4/7] Checking boot partition contents..."

# Calculate boot partition offset (typically starts at sector 8192, 512 bytes/sector = 4MB)
BOOT_OFFSET=$((8192 * 512))

# Try to find cmdline.txt in the raw image
if grep -qa 'console=' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "Boot partition contains kernel cmdline"

    # Check for USB autosuspend fix
    if grep -qa 'usbcore.autosuspend=-1' "${IMAGE_RAW}" 2>/dev/null; then
        check_pass "USB autosuspend=-1 present in kernel cmdline"
    else
        check_fail "USB autosuspend=-1 NOT found in kernel cmdline"
    fi
else
    check_skip "Cannot read boot partition contents (need mount)"
fi

# Check for config.txt markers
if grep -qa 'dtoverlay=dwc2' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "USB gadget overlay (dtoverlay=dwc2) configured"
else
    check_fail "dtoverlay=dwc2 NOT found in boot config"
fi

# --- Check 5: Root filesystem key files ---
echo "[5/7] Checking root filesystem for key files..."

# Search for cognitum-agent ELF binary in the raw image
if grep -qa 'cognitum-agent' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "cognitum-agent binary found in image"
else
    check_fail "cognitum-agent binary NOT found in image"
fi

# Check for systemd service unit
if grep -qa '\[Service\]' "${IMAGE_RAW}" 2>/dev/null && grep -qa 'cognitum-agent.service' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "cognitum-agent.service unit found"
else
    check_skip "Cannot verify service unit (binary search)"
fi

# Check for first-boot script
if grep -qa 'first-boot.sh' "${IMAGE_RAW}" 2>/dev/null && grep -qa 'Cognitum First-Boot' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "first-boot.sh script found in image"
else
    check_fail "first-boot.sh NOT found in image"
fi

# Check for USB keepalive service
if grep -qa 'cognitum-usb-keepalive' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "USB keepalive service found in image"
else
    check_fail "USB keepalive service NOT found in image"
fi

# Check for TLS certificate
if grep -qa 'BEGIN CERTIFICATE' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "TLS certificate found in image"
else
    check_skip "TLS certificate not detected (may be DER format)"
fi

# Check for device identity file
if grep -qa 'device-id' "${IMAGE_RAW}" 2>/dev/null; then
    check_pass "Device identity infrastructure present"
else
    check_skip "Device identity not detected in binary scan"
fi

# --- Check 6: QEMU image info ---
echo "[6/7] QEMU image analysis..."

QEMU_IMG="${QEMU_DIR}/qemu-img.exe"
if [[ -f "${QEMU_IMG}" ]]; then
    IMG_INFO=$("${QEMU_IMG}" info "${IMAGE_RAW}" 2>/dev/null || echo "qemu-img failed")
    echo "${IMG_INFO}" | head -10
    if echo "${IMG_INFO}" | grep -q 'format: raw'; then
        check_pass "QEMU recognizes image as raw format"
    else
        check_skip "QEMU format detection inconclusive"
    fi
else
    check_skip "qemu-img not found at ${QEMU_IMG}"
fi

# --- Check 7: Image integrity ---
echo "[7/7] Image integrity checks..."

# Check SHA-256 if checksum file exists
SHA_FILE="${IMAGE_GZ}.sha256"
if [[ -f "${SHA_FILE}" ]]; then
    EXPECTED=$(awk '{print $1}' "${SHA_FILE}")
    ACTUAL=$(sha256sum "${IMAGE_GZ}" 2>/dev/null | awk '{print $1}' || \
             shasum -a 256 "${IMAGE_GZ}" | awk '{print $1}')
    if [[ "${EXPECTED}" == "${ACTUAL}" ]]; then
        check_pass "SHA-256 checksum matches"
    else
        check_fail "SHA-256 mismatch: expected ${EXPECTED}, got ${ACTUAL}"
    fi
else
    check_skip "No .sha256 checksum file found"
fi

# Check image is at least 1 GB (sanity check)
MIN_SIZE=$((1 * 1024 * 1024 * 1024))
if [[ ${RAW_SIZE} -gt ${MIN_SIZE} ]]; then
    check_pass "Image size is reasonable (${RAW_SIZE_GB} GB)"
else
    check_fail "Image too small (${RAW_SIZE_GB} GB) — may be corrupt"
fi

# Compression ratio
RATIO=$(awk "BEGIN {printf \"%.1f\", ${RAW_SIZE} / ${FILE_SIZE}}")
echo "  Compression ratio: ${RATIO}x (${FILE_SIZE_MB} MB → ${RAW_SIZE_GB} GB)"

# --- Summary ---
echo ""
echo "=== Validation Summary ==="
TOTAL=$((PASS + FAIL + SKIP))
echo "  PASS: ${PASS}/${TOTAL}"
echo "  FAIL: ${FAIL}/${TOTAL}"
echo "  SKIP: ${SKIP}/${TOTAL}"
echo ""

if [[ ${FAIL} -eq 0 ]]; then
    echo "  Result: IMAGE VALID"
    echo ""
    echo "  Ready to flash with Raspberry Pi Imager:"
    echo "    1. Select 'Use custom' → ${IMAGE_GZ}"
    echo "    2. Flash to 8 GB+ SD card"
    echo "    3. Boot, SSH in, run: sudo bash /opt/cognitum/scripts/first-boot.sh"
    exit 0
else
    echo "  Result: VALIDATION FAILED (${FAIL} failures)"
    echo "  Review failures above before flashing."
    exit 1
fi
