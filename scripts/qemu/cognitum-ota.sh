#!/usr/bin/env bash
# Cognitum OTA Update -- Write Slot Image to Inactive Partition
#
# Reference: ADR-045 (Two-Slot Squashfs with RVF OTA)
#
# This script writes a new squashfs slot image to the currently INACTIVE
# partition, verifies the write by comparing hashes, and updates the
# boot config to point to the new slot. It does NOT reboot -- the caller
# (API endpoint or operator) decides when to reboot.
#
# Arguments:
#   $1 -- Path to the squashfs slot image file
#   $2 -- Firmware version string (e.g., "1.2.0")
#   $3 -- Expected SHA-256 hash of the slot image (hex, lowercase)
#
# Usage:
#   sudo bash cognitum-ota.sh /tmp/slot-image.sqsh 1.2.0 abcdef1234...
#
# Exit codes:
#   0 -- Success. Boot config updated. Reboot to activate.
#   1 -- Argument error or missing prerequisites.
#   2 -- Hash verification failed for input image.
#   3 -- Write failed.
#   4 -- Post-write hash verification failed (written data does not match).

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

BOOT_CFG="/boot/firmware/cognitum-boot.cfg"
SLOT_A_DEV="/dev/mmcblk0p2"
SLOT_B_DEV="/dev/mmcblk0p3"

# Block size for dd operations (4 MiB for efficient sequential I/O)
DD_BS="4M"

# ---------------------------------------------------------------------------
# Logging
# ---------------------------------------------------------------------------

log() {
    echo "[cognitum-ota] $*"
}

err() {
    echo "[cognitum-ota] ERROR: $*" >&2
}

# ---------------------------------------------------------------------------
# Parse a key=value from the boot config
# ---------------------------------------------------------------------------

parse_cfg_value() {
    local key="$1"
    local file="$2"
    grep "^${key}=" "$file" 2>/dev/null | head -1 | cut -d'=' -f2 | tr -d ' \r\n'
}

# ---------------------------------------------------------------------------
# Validate arguments
# ---------------------------------------------------------------------------

if [ $# -ne 3 ]; then
    err "Usage: $0 <slot_image_path> <version> <sha256_hash>"
    err "  slot_image_path: Path to squashfs image file"
    err "  version:         Firmware version (e.g., 1.2.0)"
    err "  sha256_hash:     Expected SHA-256 hash (hex, lowercase)"
    exit 1
fi

SLOT_IMAGE="$1"
FW_VERSION="$2"
EXPECTED_HASH="$3"

# Normalize hash to lowercase
EXPECTED_HASH=$(echo "$EXPECTED_HASH" | tr '[:upper:]' '[:lower:]')

# Validate inputs
if [ ! -f "$SLOT_IMAGE" ]; then
    err "Slot image not found: $SLOT_IMAGE"
    exit 1
fi

if [ -z "$FW_VERSION" ]; then
    err "Firmware version must not be empty"
    exit 1
fi

if [ ${#EXPECTED_HASH} -ne 64 ]; then
    err "Invalid SHA-256 hash length (expected 64 hex chars, got ${#EXPECTED_HASH})"
    exit 1
fi

if [ "$(id -u)" -ne 0 ]; then
    err "Must run as root (need raw block device access)"
    exit 1
fi

# ---------------------------------------------------------------------------
# Step 1: Verify hash of the input slot image
# ---------------------------------------------------------------------------

log "Step 1: Verifying hash of slot image"
log "  Image: $SLOT_IMAGE"
log "  Expected hash: $EXPECTED_HASH"

ACTUAL_HASH=$(sha256sum "$SLOT_IMAGE" | awk '{print $1}')

if [ "$ACTUAL_HASH" != "$EXPECTED_HASH" ]; then
    err "Hash mismatch for input image!"
    err "  Expected: $EXPECTED_HASH"
    err "  Actual:   $ACTUAL_HASH"
    exit 2
fi

log "  Input image hash verified"

IMAGE_SIZE=$(stat -c%s "$SLOT_IMAGE" 2>/dev/null || stat -f%z "$SLOT_IMAGE")
IMAGE_SIZE_MB=$((IMAGE_SIZE / 1048576))
log "  Image size: ${IMAGE_SIZE_MB} MB"

# ---------------------------------------------------------------------------
# Step 2: Determine active and inactive slots
# ---------------------------------------------------------------------------

log "Step 2: Determining active and inactive slots"

if [ ! -f "$BOOT_CFG" ]; then
    err "Boot config not found at $BOOT_CFG"
    exit 1
fi

ACTIVE_SLOT=$(parse_cfg_value "active_slot" "$BOOT_CFG")
MAX_ATTEMPTS=$(parse_cfg_value "max_boot_attempts" "$BOOT_CFG")
: "${ACTIVE_SLOT:=a}"
: "${MAX_ATTEMPTS:=3}"

case "$ACTIVE_SLOT" in
    a)
        INACTIVE_SLOT="b"
        TARGET_DEV="$SLOT_B_DEV"
        ;;
    b)
        INACTIVE_SLOT="a"
        TARGET_DEV="$SLOT_A_DEV"
        ;;
    *)
        err "Invalid active_slot='$ACTIVE_SLOT' in boot config"
        exit 1
        ;;
esac

log "  Active slot:   $ACTIVE_SLOT"
log "  Inactive slot: $INACTIVE_SLOT (target: $TARGET_DEV)"

if [ ! -b "$TARGET_DEV" ]; then
    err "Target block device $TARGET_DEV does not exist"
    exit 1
fi

# ---------------------------------------------------------------------------
# Step 3: Write slot image to inactive partition
# ---------------------------------------------------------------------------

log "Step 3: Writing slot image to $TARGET_DEV"
log "  This may take a moment..."

# Use dd with conv=fsync to ensure data is flushed to storage before returning
dd if="$SLOT_IMAGE" of="$TARGET_DEV" bs="$DD_BS" conv=fsync status=progress 2>&1 | \
    while IFS= read -r line; do
        log "  dd: $line"
    done

# Explicit sync for belt-and-suspenders
sync

log "  Write complete"

# ---------------------------------------------------------------------------
# Step 4: Verify hash of the written partition
# ---------------------------------------------------------------------------

log "Step 4: Verifying hash of written data on $TARGET_DEV"

# Read back exactly IMAGE_SIZE bytes from the partition and hash them.
# The partition may be larger than the image, so we must not hash padding.
# iflag=count_bytes makes count= operate in bytes instead of blocks.
WRITTEN_HASH=$(dd if="$TARGET_DEV" bs=1M iflag=count_bytes count="$IMAGE_SIZE" 2>/dev/null | sha256sum | awk '{print $1}')

if [ "$WRITTEN_HASH" != "$EXPECTED_HASH" ]; then
    err "Post-write verification FAILED!"
    err "  Expected: $EXPECTED_HASH"
    err "  Written:  $WRITTEN_HASH"
    err "  The inactive partition may be corrupted."
    err "  Active slot ($ACTIVE_SLOT) is UNTOUCHED -- device is still bootable."
    exit 4
fi

log "  Post-write hash verified"

# ---------------------------------------------------------------------------
# Step 5: Update boot config to point to the new slot
# ---------------------------------------------------------------------------

log "Step 5: Updating boot config"

# Remount boot partition read-write
mount -o remount,rw /boot/firmware 2>/dev/null || true

# Write the new config:
#   active_slot = newly written (inactive) slot
#   boot_count = 0 (fresh boot attempt counter)
#   last_good_slot = the OLD active slot (known working, rollback target)
cat > "$BOOT_CFG" <<EOF
# Cognitum boot configuration
# Written by cognitum-ota after slot write to $INACTIVE_SLOT.
# Previous good slot: $ACTIVE_SLOT
active_slot=${INACTIVE_SLOT}
boot_count=0
max_boot_attempts=${MAX_ATTEMPTS}
last_good_slot=${ACTIVE_SLOT}
firmware_version=${FW_VERSION}
firmware_hash=sha256:${EXPECTED_HASH}
EOF
sync

# Remount boot partition read-only
mount -o remount,ro /boot/firmware 2>/dev/null || true

log "  Boot config updated:"
log "    active_slot=${INACTIVE_SLOT} (new firmware v${FW_VERSION})"
log "    last_good_slot=${ACTIVE_SLOT} (rollback target)"

# ---------------------------------------------------------------------------
# Done
# ---------------------------------------------------------------------------

log ""
log "OTA update complete."
log "  New firmware v${FW_VERSION} written to slot $INACTIVE_SLOT ($TARGET_DEV)"
log "  Previous slot $ACTIVE_SLOT preserved as rollback target"
log "  Hash verified: $EXPECTED_HASH"
log ""
log "  Reboot to activate: sudo reboot"
log "  After reboot, the boot guard will confirm the new slot."
log "  If the API fails to start, initramfs will roll back after $MAX_ATTEMPTS attempts."

exit 0
