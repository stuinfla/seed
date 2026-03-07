#!/usr/bin/env bash
# Cognitum First Boot -- Initialize Device Identity on Sealed Appliance
#
# Reference: ADR-045 (Two-Slot Squashfs with RVF OTA)
#
# This script runs once on the very first boot of a new Cognitum device.
# It generates all device-specific identity and crypto material on the
# data partition (p4), and creates the initial cognitum-boot.cfg if one
# does not already exist.
#
# Designed for the sealed appliance (squashfs root, ext4 data partition).
# All mutable state lives on /var/lib/cognitum (data partition).
#
# The script is idempotent: if the marker file exists, it exits cleanly.
# This allows it to be called from a systemd oneshot unit on every boot
# without repeating work.
#
# Usage:
#   sudo bash /opt/cognitum/scripts/first-boot.sh [--force]
#
# Flags:
#   --force  -- Re-run even if first-boot was already completed.
#               Does NOT regenerate existing keys/certs (use --wipe for that).
#   --wipe   -- Wipe all identity and regenerate from scratch (factory reset).

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

DATA_DIR="/var/lib/cognitum"
MARKER_FILE="${DATA_DIR}/.first-boot-complete"
BOOT_CFG="/boot/firmware/cognitum-boot.cfg"

DEVICE_ID_FILE="${DATA_DIR}/device-id"
DEVICE_KEY_FILE="${DATA_DIR}/device-key"
DEVICE_PUBKEY_FILE="${DATA_DIR}/device-key.pub"
TLS_DIR="${DATA_DIR}/tls"
TLS_CERT="${TLS_DIR}/cert.pem"
TLS_KEY="${TLS_DIR}/key.pem"
RVF_STORE_DIR="${DATA_DIR}/rvf-store"
LOG_DIR="/var/log/cognitum"
SSH_DIR="${DATA_DIR}/ssh"

# ---------------------------------------------------------------------------
# Logging
# ---------------------------------------------------------------------------

log() {
    echo "[cognitum-first-boot] $*"
}

err() {
    echo "[cognitum-first-boot] ERROR: $*" >&2
}

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------

FORCE=false
WIPE=false

while [ $# -gt 0 ]; do
    case "$1" in
        --force) FORCE=true; shift ;;
        --wipe)  WIPE=true; FORCE=true; shift ;;
        *)
            err "Unknown option: $1"
            err "Usage: sudo $0 [--force] [--wipe]"
            exit 1
            ;;
    esac
done

# ---------------------------------------------------------------------------
# Root check
# ---------------------------------------------------------------------------

if [ "$(id -u)" -ne 0 ]; then
    err "Must run as root"
    exit 1
fi

# ---------------------------------------------------------------------------
# Idempotency: skip if already completed (unless --force)
# ---------------------------------------------------------------------------

if [ -f "$MARKER_FILE" ] && [ "$FORCE" = false ]; then
    log "First boot already completed (marker: $MARKER_FILE)"
    log "Use --force to re-run, --wipe to factory reset"
    exit 0
fi

log "=== Cognitum First Boot ==="

# ---------------------------------------------------------------------------
# Step 1: Create directory structure on data partition
# ---------------------------------------------------------------------------

log "[1/7] Creating directory structure"

mkdir -p "$DATA_DIR"
mkdir -p "$RVF_STORE_DIR"
mkdir -p "$TLS_DIR"
mkdir -p "$LOG_DIR"
mkdir -p "$SSH_DIR"

# Set permissions
chmod 0750 "$DATA_DIR"
chmod 0755 "$RVF_STORE_DIR"
chmod 0700 "$TLS_DIR"
chmod 0755 "$LOG_DIR"
chmod 0700 "$SSH_DIR"

log "  Directories created"

# ---------------------------------------------------------------------------
# Step 2: Factory reset wipe (if --wipe)
# ---------------------------------------------------------------------------

if [ "$WIPE" = true ]; then
    log "[2/7] Factory reset: wiping identity and store"
    rm -f "$DEVICE_ID_FILE"
    rm -f "$DEVICE_KEY_FILE" "$DEVICE_PUBKEY_FILE"
    rm -f "$TLS_CERT" "$TLS_KEY"
    rm -rf "${RVF_STORE_DIR:?}"/*
    rm -f "${DATA_DIR}/dvfs-profile.json"
    rm -f "${DATA_DIR}/silicon-profile.json"
    rm -f "${DATA_DIR}/pairing-tokens.json"
    rm -f "$MARKER_FILE"
    log "  All identity and state wiped"
else
    log "[2/7] Not a wipe -- preserving existing identity where present"
fi

# ---------------------------------------------------------------------------
# Step 3: Generate device UUID
# ---------------------------------------------------------------------------

log "[3/7] Device UUID"

if [ -f "$DEVICE_ID_FILE" ]; then
    log "  Existing device ID: $(cat "$DEVICE_ID_FILE")"
else
    # /proc/sys/kernel/random/uuid provides a kernel-generated v4 UUID
    NEW_UUID=$(cat /proc/sys/kernel/random/uuid)
    printf '%s' "$NEW_UUID" > "$DEVICE_ID_FILE"
    chmod 0444 "$DEVICE_ID_FILE"
    log "  Generated device ID: $NEW_UUID"
fi

# ---------------------------------------------------------------------------
# Step 4: Generate Ed25519 keypair
# ---------------------------------------------------------------------------

log "[4/7] Ed25519 keypair"

if [ -f "$DEVICE_KEY_FILE" ]; then
    log "  Existing keypair found, skipping generation"
else
    if command -v openssl >/dev/null 2>&1; then
        openssl genpkey -algorithm Ed25519 -out "$DEVICE_KEY_FILE" 2>/dev/null
        openssl pkey -in "$DEVICE_KEY_FILE" -pubout -out "$DEVICE_PUBKEY_FILE" 2>/dev/null
        log "  Keypair generated (openssl)"
    elif command -v ssh-keygen >/dev/null 2>&1; then
        ssh-keygen -t ed25519 -f "$DEVICE_KEY_FILE" -N "" -C "cognitum-seed" -q
        mv "${DEVICE_KEY_FILE}.pub" "$DEVICE_PUBKEY_FILE"
        log "  Keypair generated (ssh-keygen)"
    else
        err "Neither openssl nor ssh-keygen available. Cannot generate keypair."
        err "Device will not be able to sign witness chains or OTA bundles."
        # Not fatal: the agent can still start without device keys
    fi

    if [ -f "$DEVICE_KEY_FILE" ]; then
        chmod 0400 "$DEVICE_KEY_FILE"
    fi
    if [ -f "$DEVICE_PUBKEY_FILE" ]; then
        chmod 0444 "$DEVICE_PUBKEY_FILE"
    fi
fi

# ---------------------------------------------------------------------------
# Step 5: Generate self-signed TLS certificate
# ---------------------------------------------------------------------------

log "[5/7] TLS certificate"

if [ -f "$TLS_CERT" ] && [ -f "$TLS_KEY" ]; then
    log "  Existing TLS certificate found, skipping generation"
else
    if command -v openssl >/dev/null 2>&1; then
        CERT_HOSTNAME="cognitum"
        DEVICE_ID=$(cat "$DEVICE_ID_FILE" 2>/dev/null || echo "unknown")

        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
            -keyout "$TLS_KEY" \
            -out "$TLS_CERT" \
            -days 3650 \
            -nodes \
            -subj "/CN=cognitum.local/O=Cognitum Seed/OU=${DEVICE_ID}" \
            -addext "subjectAltName=DNS:cognitum.local,DNS:${CERT_HOSTNAME}.local,IP:169.254.42.1,IP:127.0.0.1" \
            2>/dev/null

        chmod 0400 "$TLS_KEY"
        chmod 0444 "$TLS_CERT"
        log "  TLS cert generated (valid 10 years, SAN: cognitum.local, 169.254.42.1)"
    else
        err "openssl not available. Cannot generate TLS certificate."
        err "The agent will not start without TLS. Provide cert/key manually."
    fi
fi

# ---------------------------------------------------------------------------
# Step 6: Create cognitum-boot.cfg if missing
# ---------------------------------------------------------------------------

log "[6/7] Boot configuration"

if [ -f "$BOOT_CFG" ]; then
    log "  Boot config already exists at $BOOT_CFG"
else
    # Remount boot partition read-write
    mount -o remount,rw /boot/firmware 2>/dev/null || true

    cat > "$BOOT_CFG" <<'EOF'
# Cognitum boot configuration
# Created by first-boot.sh. Managed by initramfs and boot guard.
active_slot=a
boot_count=0
max_boot_attempts=3
last_good_slot=a
firmware_version=1.0.0
firmware_hash=sha256:none
EOF
    sync

    # Remount boot partition read-only
    mount -o remount,ro /boot/firmware 2>/dev/null || true

    log "  Boot config created at $BOOT_CFG (slot-a active)"
fi

# ---------------------------------------------------------------------------
# Step 7: Write completion marker
# ---------------------------------------------------------------------------

log "[7/7] Marking first boot complete"

# Record completion timestamp and device info
cat > "$MARKER_FILE" <<EOF
# Cognitum first-boot completion marker
# Do not delete unless you want first-boot to re-run.
completed_at=$(date -u '+%Y-%m-%dT%H:%M:%SZ')
device_id=$(cat "$DEVICE_ID_FILE" 2>/dev/null || echo "unknown")
has_tls=$([ -f "$TLS_CERT" ] && echo "yes" || echo "no")
has_keys=$([ -f "$DEVICE_KEY_FILE" ] && echo "yes" || echo "no")
EOF
chmod 0444 "$MARKER_FILE"

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------

log ""
log "=== First boot complete ==="
log "  Device ID:  $(cat "$DEVICE_ID_FILE" 2>/dev/null || echo "not generated")"
log "  TLS cert:   $([ -f "$TLS_CERT" ] && echo "$TLS_CERT" || echo "not generated")"
log "  Ed25519:    $([ -f "$DEVICE_KEY_FILE" ] && echo "$DEVICE_KEY_FILE" || echo "not generated")"
log "  RVF store:  $RVF_STORE_DIR"
log "  Boot cfg:   $BOOT_CFG"
log "  Marker:     $MARKER_FILE"
log ""
log "The device is ready. cognitum-agent can now start."
