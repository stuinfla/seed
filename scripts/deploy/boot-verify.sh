#!/usr/bin/env bash
# boot-verify.sh — Early boot verification and automatic rollback.
#
# ADR-045: Cognitum Sealed Appliance — A/B OTA with automatic rollback.
#
# This script runs at early boot (before cognitum-agent starts) as part
# of the systemd boot sequence. It:
#
#   1. Reads the boot config (JSON or legacy INI format)
#   2. Increments boot_count
#   3. If rollback_pending AND boot_count > max_boot_attempts:
#      → Switches back to last_good_slot (rollback)
#   4. Mounts the active slot with dm-verity if available
#   5. Writes the updated config back
#
# After cognitum-agent starts and passes health checks for 60s, it calls
# the confirm_boot_success() function which clears rollback_pending and
# resets boot_count.
#
# Usage:
#   sudo bash boot-verify.sh [boot-cfg-path]
#
# Designed to be called from a systemd unit that runs before cognitum-agent:
#
#   [Unit]
#   Description=Cognitum Boot Verification
#   Before=cognitum-agent.service
#   After=local-fs.target
#   DefaultDependencies=no
#
#   [Service]
#   Type=oneshot
#   ExecStart=/opt/cognitum/scripts/boot-verify.sh
#   RemainAfterExit=yes
#
#   [Install]
#   WantedBy=multi-user.target
#
# Exit codes:
#   0 — boot verified successfully
#   1 — rollback was performed (rebooting)
#   2 — config error (continuing with defaults)

set -euo pipefail

BOOT_CFG="${1:-/boot/firmware/cognitum-boot.cfg}"
SLOT_A_DEV="/dev/mmcblk0p2"
SLOT_B_DEV="/dev/mmcblk0p3"

echo "[boot-verify] Starting boot verification..."
echo "[boot-verify] Config: $BOOT_CFG"

# ── Parse boot config ─────────────────────────────────────────────────

ACTIVE_SLOT="a"
BOOT_COUNT=0
MAX_ATTEMPTS=3
ROLLBACK_PENDING=false
LAST_GOOD_SLOT="a"
IS_JSON=false

if [ -f "$BOOT_CFG" ]; then
    # Try JSON parse first
    if command -v jq &>/dev/null && jq . "$BOOT_CFG" >/dev/null 2>&1; then
        IS_JSON=true
        ACTIVE_SLOT=$(jq -r '.active_slot // "a"' "$BOOT_CFG")
        BOOT_COUNT=$(jq -r '.boot_count // 0' "$BOOT_CFG")
        MAX_ATTEMPTS=$(jq -r '.max_boot_attempts // 3' "$BOOT_CFG")
        ROLLBACK_PENDING=$(jq -r '.rollback_pending // false' "$BOOT_CFG")
        LAST_GOOD_SLOT=$(jq -r '.last_good_slot // "a"' "$BOOT_CFG")
    else
        # Legacy INI parse
        ACTIVE_SLOT=$(grep "^slot=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "a")
        ACTIVE_SLOT=$(grep "^active_slot=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "$ACTIVE_SLOT")
        BOOT_COUNT=$(grep "^boot_count=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "0")
        MAX_ATTEMPTS=$(grep "^max_boot_attempts=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "3")
        RP_VAL=$(grep "^rollback_pending=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "0")
        if [ "$RP_VAL" = "1" ] || [ "$RP_VAL" = "true" ]; then
            ROLLBACK_PENDING=true
        fi
        LAST_GOOD_SLOT=$(grep "^last_good_slot=" "$BOOT_CFG" 2>/dev/null | cut -d= -f2 || echo "a")
    fi
else
    echo "[boot-verify] WARNING: No boot config found at $BOOT_CFG"
    echo "[boot-verify] Using defaults: slot=a, no rollback"
fi

echo "[boot-verify] Active slot: $ACTIVE_SLOT"
echo "[boot-verify] Boot count: $BOOT_COUNT"
echo "[boot-verify] Max attempts: $MAX_ATTEMPTS"
echo "[boot-verify] Rollback pending: $ROLLBACK_PENDING"
echo "[boot-verify] Last good slot: $LAST_GOOD_SLOT"

# ── Increment boot count ──────────────────────────────────────────────

BOOT_COUNT=$((BOOT_COUNT + 1))
echo "[boot-verify] Incremented boot count to: $BOOT_COUNT"

# ── Check for rollback ────────────────────────────────────────────────

if [ "$ROLLBACK_PENDING" = "true" ] && [ "$BOOT_COUNT" -gt "$MAX_ATTEMPTS" ]; then
    echo "[boot-verify] ROLLBACK: Boot count ($BOOT_COUNT) exceeds max attempts ($MAX_ATTEMPTS)"
    echo "[boot-verify] Rolling back from slot $ACTIVE_SLOT to last good slot $LAST_GOOD_SLOT"

    # Switch to last good slot
    ACTIVE_SLOT="$LAST_GOOD_SLOT"
    BOOT_COUNT=0
    ROLLBACK_PENDING=false

    # Write updated config
    if [ "$IS_JSON" = true ] && command -v jq &>/dev/null; then
        jq \
            --arg slot "$ACTIVE_SLOT" \
            --argjson count 0 \
            --argjson pending false \
            '.active_slot = $slot | .boot_count = $count | .rollback_pending = $pending' \
            "$BOOT_CFG" > "${BOOT_CFG}.tmp" && mv "${BOOT_CFG}.tmp" "$BOOT_CFG"
    else
        # Rewrite legacy format
        cat > "$BOOT_CFG" <<EOF
active_slot=${ACTIVE_SLOT}
boot_count=0
rollback_pending=0
max_boot_attempts=${MAX_ATTEMPTS}
last_good_slot=${LAST_GOOD_SLOT}
EOF
    fi

    echo "[boot-verify] Config updated. Rebooting into slot $ACTIVE_SLOT..."

    # Update kernel cmdline to point to correct slot
    CMDLINE="/boot/firmware/cmdline.txt"
    if [ -f "$CMDLINE" ]; then
        if [ "$ACTIVE_SLOT" = "b" ]; then
            sed -i 's|root=/dev/mmcblk0p[23]|root=/dev/mmcblk0p3|' "$CMDLINE"
        else
            sed -i 's|root=/dev/mmcblk0p[23]|root=/dev/mmcblk0p2|' "$CMDLINE"
        fi
        echo "[boot-verify] Updated cmdline.txt to point to slot $ACTIVE_SLOT"
    fi

    # Sync and reboot
    sync
    reboot
    exit 1
fi

# ── Update boot count in config ───────────────────────────────────────

if [ "$IS_JSON" = true ] && command -v jq &>/dev/null; then
    jq --argjson count "$BOOT_COUNT" '.boot_count = $count' "$BOOT_CFG" > "${BOOT_CFG}.tmp" && \
        mv "${BOOT_CFG}.tmp" "$BOOT_CFG"
else
    if [ -f "$BOOT_CFG" ]; then
        if grep -q "^boot_count=" "$BOOT_CFG" 2>/dev/null; then
            sed -i "s|^boot_count=.*|boot_count=${BOOT_COUNT}|" "$BOOT_CFG"
        else
            echo "boot_count=${BOOT_COUNT}" >> "$BOOT_CFG"
        fi
    fi
fi

# ── Mount active slot with dm-verity ──────────────────────────────────

# Only attempt if we're in an initramfs or early boot context
# where the root is not yet mounted. In systemd context, the root
# is already mounted, so we just verify.
if mountpoint -q / 2>/dev/null; then
    echo "[boot-verify] Root already mounted, skipping slot mount"
    echo "[boot-verify] Will verify dm-verity status if available"

    # Check if dm-verity is active
    if [ -e "/dev/mapper/verity-slot-${ACTIVE_SLOT}" ]; then
        echo "[boot-verify] dm-verity device active: /dev/mapper/verity-slot-${ACTIVE_SLOT}"
        if command -v veritysetup &>/dev/null; then
            veritysetup status "verity-slot-${ACTIVE_SLOT}" 2>/dev/null || true
        fi
    else
        echo "[boot-verify] dm-verity not active (unverified boot)"
    fi
else
    # Not yet mounted — mount the slot
    echo "[boot-verify] Root not mounted, mounting active slot..."
    SCRIPT_DIR="$(dirname "$(readlink -f "$0")")"
    if [ -x "${SCRIPT_DIR}/mount-verified-slot.sh" ]; then
        bash "${SCRIPT_DIR}/mount-verified-slot.sh" "$BOOT_CFG" "/"
    else
        # Inline fallback mount
        if [ "$ACTIVE_SLOT" = "b" ]; then
            SLOT_DEV="$SLOT_B_DEV"
        else
            SLOT_DEV="$SLOT_A_DEV"
        fi
        mount -t squashfs -o ro "$SLOT_DEV" / 2>/dev/null || \
            echo "[boot-verify] WARNING: Failed to mount $SLOT_DEV"
    fi
fi

echo "[boot-verify] Boot verification complete (slot=$ACTIVE_SLOT, count=$BOOT_COUNT)"
exit 0
