#!/bin/bash
# Cognitum Seed -- Linux/macOS Launcher
# Detects the Cognitum device and opens the management interface
#
# Reference: ADR-038 (Cognitum Seed Appliance Architecture)
#
# The Pi appliance is "the seed" -- the canonical source of truth for
# identity, witness chains, root RVF store, and provenance. The local
# computer is a compute node that derives from the seed.
#
# This launcher:
#   1. Detects the USB Ethernet interface to the Cognitum device
#   2. Resolves the device IP (static or via mDNS)
#   3. Opens the management UI in the default browser
#   4. Falls back to a CLI status check if no browser is available

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

STATIC_IP="169.254.42.1"
MDNS_HOST="cognitum.local"
API_PORT="8443"
API_URL_STATIC="https://${STATIC_IP}:${API_PORT}"
API_URL_MDNS="https://${MDNS_HOST}:${API_PORT}"
STATUS_ENDPOINT="/api/v1/status"

# ---------------------------------------------------------------------------
# Helper functions
# ---------------------------------------------------------------------------

log() {
    printf '[cognitum] %s\n' "$*"
}

err() {
    printf '[cognitum] ERROR: %s\n' "$*" >&2
}

# ---------------------------------------------------------------------------
# Detect USB Ethernet interface
# ---------------------------------------------------------------------------

detect_usb_interface() {
    log "Detecting Cognitum USB Ethernet interface..."

    # Strategy 1: Look for common USB Ethernet interface names
    local candidates=("usb0" "enp0s20u1" "enx*")
    for iface_pattern in "${candidates[@]}"; do
        for iface in /sys/class/net/${iface_pattern}; do
            if [[ -e "${iface}" ]]; then
                local name
                name="$(basename "${iface}")"
                log "Found USB Ethernet interface: ${name}"
                printf '%s' "${name}"
                return 0
            fi
        done
    done

    # Strategy 2: Look for interfaces with USB in the device path
    for iface in /sys/class/net/*/device; do
        if [[ -e "${iface}" ]]; then
            local real_path
            real_path="$(readlink -f "${iface}" 2>/dev/null || true)"
            if [[ "${real_path}" == *"usb"* ]]; then
                local name
                name="$(basename "$(dirname "${iface}")")"
                log "Found USB-connected interface: ${name}"
                printf '%s' "${name}"
                return 0
            fi
        fi
    done

    # Strategy 3: macOS -- look for en* interfaces that appeared recently
    if [[ "$(uname)" == "Darwin" ]]; then
        # On macOS, USB RNDIS/ECM creates an en* interface
        local iface
        iface="$(ifconfig 2>/dev/null | grep -B1 "169.254.42" | head -1 | awk -F: '{print $1}' || true)"
        if [[ -n "${iface}" ]]; then
            log "Found macOS USB interface: ${iface}"
            printf '%s' "${iface}"
            return 0
        fi
    fi

    return 1
}

# ---------------------------------------------------------------------------
# Resolve the Cognitum device IP address
# ---------------------------------------------------------------------------

resolve_device_ip() {
    log "Resolving Cognitum device address..."

    # Strategy 1: Try the known static IP directly
    if ping -c 1 -W 2 "${STATIC_IP}" &>/dev/null; then
        log "Device reachable at static IP: ${STATIC_IP}"
        printf '%s' "${STATIC_IP}"
        return 0
    fi

    # Strategy 2: Try mDNS resolution
    if command -v avahi-resolve &>/dev/null; then
        local resolved
        resolved="$(avahi-resolve --name "${MDNS_HOST}" -4 2>/dev/null | awk '{print $2}' || true)"
        if [[ -n "${resolved}" ]]; then
            log "Device resolved via mDNS: ${resolved}"
            printf '%s' "${resolved}"
            return 0
        fi
    fi

    # Strategy 3: Try DNS resolution (might work if mDNS is configured system-wide)
    if command -v getent &>/dev/null; then
        local resolved
        resolved="$(getent hosts "${MDNS_HOST}" 2>/dev/null | awk '{print $1}' || true)"
        if [[ -n "${resolved}" ]]; then
            log "Device resolved via DNS: ${resolved}"
            printf '%s' "${resolved}"
            return 0
        fi
    fi

    # Strategy 4: Try ping to mDNS hostname
    if ping -c 1 -W 2 "${MDNS_HOST}" &>/dev/null; then
        log "Device reachable via mDNS: ${MDNS_HOST}"
        printf '%s' "${MDNS_HOST}"
        return 0
    fi

    return 1
}

# ---------------------------------------------------------------------------
# Open URL in default browser
# ---------------------------------------------------------------------------

open_browser() {
    local url="$1"
    log "Opening browser: ${url}"

    # Try platform-specific openers
    if command -v xdg-open &>/dev/null; then
        xdg-open "${url}" 2>/dev/null &
        return 0
    elif command -v open &>/dev/null; then
        # macOS
        open "${url}" 2>/dev/null &
        return 0
    elif command -v wslview &>/dev/null; then
        # WSL
        wslview "${url}" 2>/dev/null &
        return 0
    elif [[ -n "${BROWSER:-}" ]]; then
        "${BROWSER}" "${url}" 2>/dev/null &
        return 0
    fi

    return 1
}

# ---------------------------------------------------------------------------
# Fallback: curl-based status check
# ---------------------------------------------------------------------------

cli_status_check() {
    local ip="$1"
    local url="https://${ip}:${API_PORT}${STATUS_ENDPOINT}"

    log ""
    log "No graphical browser available. Running CLI status check..."
    log "============================================"
    log ""

    if command -v curl &>/dev/null; then
        # Use -k to accept self-signed certificate
        local response
        response="$(curl -sk --connect-timeout 5 --max-time 10 "${url}" 2>&1)" || true

        if [[ -n "${response}" ]]; then
            log "Cognitum Seed Status:"
            log "---------------------"
            # Pretty-print JSON if jq is available
            if command -v jq &>/dev/null; then
                printf '%s\n' "${response}" | jq . 2>/dev/null || printf '%s\n' "${response}"
            else
                printf '%s\n' "${response}"
            fi
        else
            err "Could not retrieve status from ${url}"
            err "The device may still be starting up. Try again in a few seconds."
        fi
    elif command -v wget &>/dev/null; then
        wget -qO- --no-check-certificate --timeout=5 "https://${ip}:${API_PORT}${STATUS_ENDPOINT}" 2>/dev/null || \
            err "Could not retrieve status. The device may still be starting up."
    else
        err "Neither curl nor wget found."
    fi

    log ""
    log "To access the management UI manually, open this URL in a browser:"
    log "  ${API_URL_MDNS}"
    log "  or ${API_URL_STATIC}"
    log ""
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    log "Cognitum Seed Launcher"
    log "======================"
    log ""

    # Detect the USB interface (informational, not required for connection)
    local usb_iface
    usb_iface="$(detect_usb_interface 2>/dev/null)" || true

    if [[ -n "${usb_iface}" ]]; then
        log "USB interface: ${usb_iface}"
    else
        log "USB Ethernet interface not detected -- trying direct connection"
    fi

    # Resolve the device IP
    local device_ip
    device_ip="$(resolve_device_ip 2>/dev/null)" || true

    if [[ -z "${device_ip}" ]]; then
        err "Could not find the Cognitum Seed device."
        err ""
        err "Troubleshooting:"
        err "  1. Is the Pi Zero 2 W connected via USB?"
        err "  2. Is the COGNITUM drive visible in your file manager?"
        err "  3. Check your network interfaces for a USB Ethernet connection"
        err "  4. Try manually: ping 169.254.42.1"
        err ""
        exit 1
    fi

    # Build the URL
    local target_url
    if [[ "${device_ip}" == "${MDNS_HOST}" ]]; then
        target_url="${API_URL_MDNS}"
    else
        target_url="https://${device_ip}:${API_PORT}"
    fi

    log "Device found at: ${device_ip}"
    log "Management URL: ${target_url}"
    log ""

    # Try to open in browser, fall back to CLI
    if open_browser "${target_url}"; then
        log "Browser opened. If the page does not load:"
        log "  - The device may use a self-signed certificate (accept the warning)"
        log "  - Try: ${API_URL_STATIC}"
        log "  - Try: ${API_URL_MDNS}"
    else
        cli_status_check "${device_ip}"
    fi
}

main "$@"
