#!/bin/bash
# Cognitum Seed -- Build FAT32 Gadget Image
# Creates the read-only mass storage image that appears on the host computer
#
# Reference: ADR-038 (Cognitum Seed Appliance Architecture)
#
# The Pi appliance is "the seed" -- the canonical source of truth for
# identity, witness chains, root RVF store, and provenance. The local
# computer is a compute node that derives from the seed.
#
# The gadget image is a 16MB FAT32 filesystem containing:
#   - guide.html        — interactive end-user guide (main entry point)
#   - open.html         — lightweight launcher page (fallback)
#   - Launcher scripts  — Windows .bat, Linux .sh, macOS .command
#   - autorun.inf       — Windows AutoPlay
#   - README.txt        — plain-text quick start
#
# Security: ONLY public, read-only data. No private keys, TLS certs,
# pairing tokens, store data, or internal paths are exposed.

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

IMAGE_PATH="/opt/cognitum/gadget.img"
IMAGE_SIZE_MB=16
VOLUME_LABEL="COGNITUM"
MOUNT_POINT="/tmp/cognitum-gadget-mount"

# Source paths
USB_DRIVE_DIR="$(cd "$(dirname "$0")" && pwd)/usb-drive"
IDENTITY_DIR="/var/lib/cognitum"

# ---------------------------------------------------------------------------
# Helper functions
# ---------------------------------------------------------------------------

log() {
    printf '[cognitum-image] %s\n' "$*"
}

die() {
    printf '[cognitum-image] ERROR: %s\n' "$*" >&2
    exit 1
}

ensure_root() {
    if [[ $EUID -ne 0 ]]; then
        die "This script must be run as root (required for mount)"
    fi
}

# ---------------------------------------------------------------------------
# Check required tools
# ---------------------------------------------------------------------------

check_tools() {
    log "Checking required tools"

    local missing=()

    if ! command -v mkfs.vfat &>/dev/null; then
        missing+=("mkfs.vfat (dosfstools)")
    fi

    if ! command -v mount &>/dev/null; then
        missing+=("mount")
    fi

    if [[ ${#missing[@]} -gt 0 ]]; then
        die "Missing required tools: ${missing[*]}. Install with: apt install dosfstools"
    fi

    log "All required tools available"
}

# ---------------------------------------------------------------------------
# Create the FAT32 image file
# ---------------------------------------------------------------------------

create_image() {
    log "Creating ${IMAGE_SIZE_MB}MB FAT32 image at ${IMAGE_PATH}"

    mkdir -p "$(dirname "${IMAGE_PATH}")"

    # Create empty image file
    dd if=/dev/zero of="${IMAGE_PATH}" bs=1M count="${IMAGE_SIZE_MB}" status=progress 2>&1 | \
        while read -r line; do log "  dd: ${line}"; done

    # Format as FAT32 with volume label
    mkfs.vfat \
        -F 32 \
        -n "${VOLUME_LABEL}" \
        -S 512 \
        "${IMAGE_PATH}"

    log "FAT32 image created with label: ${VOLUME_LABEL}"
}

# ---------------------------------------------------------------------------
# Mount the image and populate it
# ---------------------------------------------------------------------------

mount_image() {
    log "Mounting image at ${MOUNT_POINT}"

    mkdir -p "${MOUNT_POINT}"

    # Unmount if already mounted (idempotent)
    if mountpoint -q "${MOUNT_POINT}"; then
        umount "${MOUNT_POINT}" 2>/dev/null || true
    fi

    mount -o loop "${IMAGE_PATH}" "${MOUNT_POINT}"
}

unmount_image() {
    log "Unmounting image"

    sync
    if mountpoint -q "${MOUNT_POINT}"; then
        umount "${MOUNT_POINT}"
    fi
    rmdir "${MOUNT_POINT}" 2>/dev/null || true
}

# ---------------------------------------------------------------------------
# Populate the image with content
# ---------------------------------------------------------------------------

populate_image() {
    log "Populating gadget image"

    # -----------------------------------------------------------------------
    # Security gate: verify no secrets leak onto the USB drive
    # -----------------------------------------------------------------------
    local forbidden_files=(
        "${IDENTITY_DIR}/device-key"
        "${IDENTITY_DIR}/tls/cert.pem"
        "${IDENTITY_DIR}/tls/key.pem"
        "${IDENTITY_DIR}/pairing-token"
    )
    # (We don't copy these — this check is defense-in-depth)

    # -----------------------------------------------------------------------
    # Detect WiFi IPs for auto-discovery injection
    # -----------------------------------------------------------------------
    local wifi_addrs_js=""
    local addrs
    addrs=$(hostname -I 2>/dev/null | tr ' ' '\n' | grep -v '^$' | grep -v '^fe80' | grep -v '^169\.254\.' || true)
    if [[ -n "$addrs" ]]; then
        local first=1
        while IFS= read -r ip; do
            [[ -z "$ip" ]] && continue
            if [[ $first -eq 1 ]]; then
                wifi_addrs_js="'${ip}'"
                first=0
            else
                wifi_addrs_js="${wifi_addrs_js},'${ip}'"
            fi
        done <<< "$addrs"
        log "  Detected WiFi IPs for injection: ${wifi_addrs_js}"
    else
        log "  No WiFi IPs detected (USB-only mode)"
    fi

    # -- HTML guide (main entry point) --------------------------------------

    log "  Copying HTML guide and launcher page (with IP injection)"
    if [[ -f "${USB_DRIVE_DIR}/guide.html" ]]; then
        sed "s|/\*__WIFI_ADDRS__\*/|${wifi_addrs_js}|g" \
            "${USB_DRIVE_DIR}/guide.html" > "${MOUNT_POINT}/guide.html"
    else
        log "  WARNING: guide.html not found at ${USB_DRIVE_DIR}"
    fi

    if [[ -f "${USB_DRIVE_DIR}/open.html" ]]; then
        sed "s|/\*__WIFI_ADDRS__\*/|${wifi_addrs_js}|g" \
            "${USB_DRIVE_DIR}/open.html" > "${MOUNT_POINT}/open.html"
    else
        log "  WARNING: open.html not found at ${USB_DRIVE_DIR}"
    fi

    # -- Launcher scripts ---------------------------------------------------

    log "  Creating launcher scripts"
    create_placeholder_launchers

    # -- AutoPlay / autorun files -------------------------------------------

    log "  Creating autorun files"
    create_default_autorun_inf
    create_default_autorun_desktop

    # -- README -------------------------------------------------------------

    log "  Creating README.txt"
    create_readme

    # -----------------------------------------------------------------------
    # Security audit: ensure nothing sensitive ended up on the image
    # -----------------------------------------------------------------------
    log "  Security audit: scanning for sensitive files"
    local found_secrets=0
    for f in "${forbidden_files[@]}"; do
        local basename
        basename="$(basename "$f")"
        if find "${MOUNT_POINT}" -name "${basename}" -type f 2>/dev/null | grep -q .; then
            log "  SECURITY ERROR: found ${basename} on USB image — REMOVING"
            find "${MOUNT_POINT}" -name "${basename}" -type f -delete
            found_secrets=1
        fi
    done
    if [[ ${found_secrets} -eq 0 ]]; then
        log "  Security audit: PASS — no secrets on USB image"
    fi

    log "Image populated successfully"
}

# ---------------------------------------------------------------------------
# Create placeholder launchers when real binaries are not available
# ---------------------------------------------------------------------------

create_placeholder_launchers() {
    # Windows launcher — opens guide.html from the USB drive itself
    cat > "${MOUNT_POINT}/launch.bat" << 'BAT_EOF'
@echo off
title Cognitum Seed
echo Cognitum Seed
echo =============
echo.
echo Opening guide...
start "" "%~dp0guide.html"
BAT_EOF

    # Linux launcher
    cat > "${MOUNT_POINT}/launch.sh" << 'SH_EOF'
#!/bin/bash
# Cognitum Seed — Open guide
DIR="$(cd "$(dirname "$0")" && pwd)"
xdg-open "${DIR}/guide.html" 2>/dev/null || \
    open "${DIR}/guide.html" 2>/dev/null || \
    echo "Open guide.html in your browser"
SH_EOF
    chmod +x "${MOUNT_POINT}/launch.sh"

    # macOS launcher
    cat > "${MOUNT_POINT}/launch.command" << 'CMD_EOF'
#!/bin/bash
# Cognitum Seed — Open guide
DIR="$(cd "$(dirname "$0")" && pwd)"
open "${DIR}/guide.html" 2>/dev/null || \
    echo "Open guide.html in your browser"
CMD_EOF
    chmod +x "${MOUNT_POINT}/launch.command"
}

# ---------------------------------------------------------------------------
# Create default autorun.inf if config copy is not available
# ---------------------------------------------------------------------------

create_default_autorun_inf() {
    cat > "${MOUNT_POINT}/autorun.inf" << 'INF_EOF'
[autorun]
open=launch.bat
label=Cognitum Seed
action=Open Cognitum Guide
INF_EOF
}

# ---------------------------------------------------------------------------
# Create default .autorun desktop file if config copy is not available
# ---------------------------------------------------------------------------

create_default_autorun_desktop() {
    cat > "${MOUNT_POINT}/.autorun" << 'DESKTOP_EOF'
[Desktop Entry]
Type=Application
Name=Cognitum Seed
Exec=./launch.sh
Terminal=false
DESKTOP_EOF
}

# ---------------------------------------------------------------------------
# Create README.txt
# ---------------------------------------------------------------------------

create_readme() {
    local device_id="unknown"
    if [[ -f "${IDENTITY_DIR}/device-id" ]]; then
        device_id="$(cat "${IDENTITY_DIR}/device-id")"
    fi

    cat > "${MOUNT_POINT}/README.txt" << README_EOF
Cognitum Seed
=============

Open guide.html for the full interactive guide.

Quick Start
-----------
  Windows:  Double-click launch.bat (or open guide.html)
  Linux:    Run ./launch.sh
  macOS:    Run ./launch.command

  Or open a browser to: https://169.254.42.1:8443

Device ID: ${device_id}

Files on this drive
-------------------
  guide.html       Full interactive guide with live API testing
  open.html        Quick launcher page
  launch.bat       Windows launcher
  launch.sh        Linux launcher
  launch.command   macOS launcher
  README.txt       This file
README_EOF
}

# ---------------------------------------------------------------------------
# Cleanup trap
# ---------------------------------------------------------------------------

cleanup() {
    if mountpoint -q "${MOUNT_POINT}" 2>/dev/null; then
        log "Cleaning up: unmounting ${MOUNT_POINT}"
        umount "${MOUNT_POINT}" 2>/dev/null || true
    fi
    rmdir "${MOUNT_POINT}" 2>/dev/null || true
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    log "Cognitum Seed Gadget Image Builder"
    log "==================================="

    ensure_root
    check_tools

    # Set cleanup trap for error cases
    trap cleanup EXIT

    create_image
    mount_image
    populate_image
    unmount_image

    # Remove trap since we cleanly unmounted
    trap - EXIT

    log ""
    log "Gadget image built successfully:"
    log "  Path:   ${IMAGE_PATH}"
    log "  Size:   ${IMAGE_SIZE_MB}MB"
    log "  Format: FAT32"
    log "  Label:  ${VOLUME_LABEL}"
    log ""
    log "Done."
}

main "$@"
