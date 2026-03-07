#!/usr/bin/env bash
# mount-verified-slot.sh — Mount the active squashfs slot with dm-verity.
#
# ADR-045: Cognitum Sealed Appliance — verified slot mounting.
#
# Usage:
#   sudo bash mount-verified-slot.sh [boot-cfg-path] [mount-point]
#
# Arguments:
#   boot-cfg-path  Path to cognitum-boot.cfg (default: /boot/firmware/cognitum-boot.cfg)
#   mount-point    Where to mount (default: /mnt/rootfs or / during boot)
#
# The script:
#   1. Reads active slot and verity root hash from boot config
#   2. Uses veritysetup open to create a verified device mapper target
#   3. Mounts the verified squashfs at the mount point
#   4. Falls back to unverified mount if veritysetup is not available
#
# Designed to be called from an initramfs init script or boot-verify.sh.
#
# Exit codes:
#   0 — mount succeeded (verified or fallback)
#   1 — mount failed entirely
#   2 — config error

set -euo pipefail

# ── Arguments ──────────────────────────────────────────────────────────

BOOT_CFG="${1:-/boot/firmware/cognitum-boot.cfg}"
MOUNT_POINT="${2:-/mnt/rootfs}"

SLOT_A_DEV="/dev/mmcblk0p2"
SLOT_B_DEV="/dev/mmcblk0p3"

# ── Parse boot config ─────────────────────────────────────────────────

if [ ! -f "$BOOT_CFG" ]; then
    echo "[mount] WARNING: Boot config not found: $BOOT_CFG"
    echo "[mount] Defaulting to slot A without verification"
    ACTIVE_SLOT="a"
    VERITY_ROOT=""
else
    # Try JSON parse (preferred)
    if command -v jq &>/dev/null && jq . "$BOOT_CFG" >/dev/null 2>&1; then
        ACTIVE_SLOT=$(jq -r '.active_slot // "a"' "$BOOT_CFG")
        if [ "$ACTIVE_SLOT" = "b" ]; then
            VERITY_ROOT=$(jq -r '.slot_b_verity_root // ""' "$BOOT_CFG")
        else
            VERITY_ROOT=$(jq -r '.slot_a_verity_root // ""' "$BOOT_CFG")
        fi
    else
        # Legacy INI parse
        ACTIVE_SLOT=$(grep "^slot=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "a")
        ACTIVE_SLOT=$(grep "^active_slot=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "$ACTIVE_SLOT")
        VERITY_ROOT=$(grep "^verity_root_${ACTIVE_SLOT}=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "")
    fi
fi

# Determine device
if [ "$ACTIVE_SLOT" = "b" ]; then
    SLOT_DEV="$SLOT_B_DEV"
else
    SLOT_DEV="$SLOT_A_DEV"
fi

VERITY_NAME="verity-slot-${ACTIVE_SLOT}"
HASH_DEV="${SLOT_DEV}.verity"

echo "[mount] Active slot: $ACTIVE_SLOT ($SLOT_DEV)"
echo "[mount] Verity root: ${VERITY_ROOT:-none}"
echo "[mount] Mount point: $MOUNT_POINT"

# ── Create mount point ─────────────────────────────────────────────────

mkdir -p "$MOUNT_POINT"

# ── Attempt dm-verity mount ────────────────────────────────────────────

if [ -n "$VERITY_ROOT" ] && command -v veritysetup &>/dev/null; then
    echo "[mount] Opening dm-verity device..."

    # Check if hash device exists (could be appended to slot or separate file)
    if [ ! -e "$HASH_DEV" ]; then
        # Try using the slot device itself as the hash device (hash tree appended)
        HASH_DEV="$SLOT_DEV"
        echo "[mount] Using slot device as hash device (appended hash tree)"
    fi

    # Close existing mapping if any
    veritysetup close "$VERITY_NAME" 2>/dev/null || true

    if veritysetup open "$SLOT_DEV" "$VERITY_NAME" "$HASH_DEV" "$VERITY_ROOT" 2>&1; then
        echo "[mount] dm-verity device opened: /dev/mapper/$VERITY_NAME"

        if mount -t squashfs -o ro "/dev/mapper/$VERITY_NAME" "$MOUNT_POINT" 2>&1; then
            echo "[mount] Verified squashfs mounted at $MOUNT_POINT"
            exit 0
        else
            echo "[mount] WARNING: Failed to mount verified device, falling back to unverified"
            veritysetup close "$VERITY_NAME" 2>/dev/null || true
        fi
    else
        echo "[mount] WARNING: veritysetup open failed, falling back to unverified mount"
    fi
elif [ -n "$VERITY_ROOT" ]; then
    echo "[mount] WARNING: veritysetup not available — skipping dm-verity verification"
    echo "[mount]   Install cryptsetup-bin for integrity verification"
fi

# ── Fallback: unverified squashfs mount ────────────────────────────────

echo "[mount] Mounting squashfs without dm-verity verification..."

if mount -t squashfs -o ro "$SLOT_DEV" "$MOUNT_POINT" 2>&1; then
    echo "[mount] Squashfs mounted at $MOUNT_POINT (UNVERIFIED)"
    exit 0
fi

echo "[mount] ERROR: Failed to mount $SLOT_DEV at $MOUNT_POINT"
exit 1
