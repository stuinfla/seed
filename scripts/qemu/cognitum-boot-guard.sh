#!/usr/bin/env bash
# Cognitum Boot Guard -- Mark Current Slot as Good After Successful Boot
#
# Reference: ADR-045 (Two-Slot Squashfs with RVF OTA)
#
# This script runs as ExecStartPost in the cognitum-agent.service unit.
# It waits for the API to become healthy, then clears the boot counter
# and marks the current slot as last_good_slot. This prevents the
# initramfs rollback logic from flipping to the old slot on next reboot.
#
# If the API does not respond within 30 seconds, the script exits with
# an error. The systemd WatchdogSec (300s) on the main service will
# eventually trigger a restart, and after max_boot_attempts (3) failed
# boots the initramfs will roll back to last_good_slot.
#
# Usage:
#   ExecStartPost=/opt/cognitum/scripts/cognitum-boot-guard.sh
#
# Environment (inherited from service unit):
#   BIND_ADDR / BIND_PORT (optional, defaults to 127.0.0.1:8443)

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

BOOT_CFG="/boot/firmware/cognitum-boot.cfg"
API_HOST="${BIND_ADDR:-127.0.0.1}"
API_PORT="${BIND_PORT:-8443}"
API_URL="https://${API_HOST}:${API_PORT}/api/v1/status"

# How long to wait for the API to respond (seconds)
MAX_WAIT=30
# Interval between health check attempts (seconds)
POLL_INTERVAL=2

# ---------------------------------------------------------------------------
# Logging
# ---------------------------------------------------------------------------

log() {
    echo "[cognitum-boot-guard] $*"
}

err() {
    echo "[cognitum-boot-guard] ERROR: $*" >&2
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
# Wait for API health check
# ---------------------------------------------------------------------------

wait_for_api() {
    local elapsed=0
    local attempt=0

    log "Waiting up to ${MAX_WAIT}s for API at ${API_URL}"

    while [ "$elapsed" -lt "$MAX_WAIT" ]; do
        attempt=$((attempt + 1))

        # Use curl with:
        #   -s: silent
        #   -k: allow self-signed certs
        #   -o /dev/null: discard body
        #   -w '%{http_code}': print HTTP status code
        #   --max-time 5: per-request timeout
        #   --connect-timeout 3: connection timeout
        local http_code
        http_code=$(curl -s -k -o /dev/null -w '%{http_code}' \
            --max-time 5 --connect-timeout 3 \
            "$API_URL" 2>/dev/null || echo "000")

        if [ "$http_code" = "200" ]; then
            log "API responded 200 OK (attempt $attempt, ${elapsed}s elapsed)"
            return 0
        fi

        log "Attempt $attempt: HTTP $http_code (${elapsed}s elapsed)"
        sleep "$POLL_INTERVAL"
        elapsed=$((elapsed + POLL_INTERVAL))
    done

    return 1
}

# ---------------------------------------------------------------------------
# Update boot config to mark current slot as good
# ---------------------------------------------------------------------------

mark_slot_good() {
    if [ ! -f "$BOOT_CFG" ]; then
        err "Boot config not found at $BOOT_CFG"
        return 1
    fi

    # Read current values
    local active_slot
    local max_attempts
    local fw_version
    local fw_hash

    active_slot=$(parse_cfg_value "active_slot" "$BOOT_CFG")
    max_attempts=$(parse_cfg_value "max_boot_attempts" "$BOOT_CFG")
    fw_version=$(parse_cfg_value "firmware_version" "$BOOT_CFG")
    fw_hash=$(parse_cfg_value "firmware_hash" "$BOOT_CFG")

    # Defaults for missing values
    : "${active_slot:=a}"
    : "${max_attempts:=3}"
    : "${fw_version:=0.0.0}"
    : "${fw_hash:=sha256:none}"

    # Remount boot partition read-write so we can update the config
    mount -o remount,rw /boot/firmware 2>/dev/null || true

    # Write the updated config: boot_count=0, last_good_slot=current
    cat > "$BOOT_CFG" <<EOF
# Cognitum boot configuration
# Written by cognitum-boot-guard after successful API health check.
active_slot=${active_slot}
boot_count=0
max_boot_attempts=${max_attempts}
last_good_slot=${active_slot}
firmware_version=${fw_version}
firmware_hash=${fw_hash}
EOF
    sync

    # Remount boot partition read-only for safety
    mount -o remount,ro /boot/firmware 2>/dev/null || true

    log "Slot '${active_slot}' marked as good (boot_count=0, last_good_slot=${active_slot})"
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    log "Boot guard starting"

    if wait_for_api; then
        mark_slot_good
        log "Boot confirmed successful. Slot is permanent."
        exit 0
    else
        err "API did not respond within ${MAX_WAIT}s"
        err "Boot NOT confirmed. Watchdog will handle restart."
        err "After ${MAX_WAIT}s x max_boot_attempts, initramfs will roll back."
        exit 1
    fi
}

main "$@"
