#!/bin/bash
# Cognitum Seed -- USB Ethernet Network Configuration
# Configures the USB Ethernet interface with static IP and mDNS
#
# Reference: ADR-038 (Cognitum Seed Appliance Architecture)
#
# The Pi appliance is "the seed" -- the canonical source of truth for
# identity, witness chains, root RVF store, and provenance. The local
# computer is a compute node that derives from the seed.
#
# Network design:
#   - usb0 gets a link-local static IP: 169.254.42.1/16
#   - IPv6 link-local is enabled for zero-conf discovery
#   - Avahi/mDNS advertises cognitum.local on usb0 only
#   - Firewall restricts usb0 to port 8443 only (TLS API)
#   - usb0 is NOT bridged to WiFi (security isolation)

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

USB_IFACE="usb0"
STATIC_IP="169.254.42.1"
NETMASK="16"
AGENT_PORT="8443"
HTTP_PORT="80"
AVAHI_SERVICE_DIR="/etc/avahi/services"
AVAHI_SERVICE_FILE="${AVAHI_SERVICE_DIR}/cognitum.service"

# ---------------------------------------------------------------------------
# Helper functions
# ---------------------------------------------------------------------------

log() {
    printf '[cognitum-network] %s\n' "$*"
}

die() {
    printf '[cognitum-network] ERROR: %s\n' "$*" >&2
    exit 1
}

ensure_root() {
    if [[ $EUID -ne 0 ]]; then
        die "This script must be run as root"
    fi
}

# ---------------------------------------------------------------------------
# Wait for the USB network interface to appear
# ---------------------------------------------------------------------------

wait_for_interface() {
    log "Waiting for ${USB_IFACE} interface..."

    local attempts=0
    local max_attempts=30

    while [[ ${attempts} -lt ${max_attempts} ]]; do
        if ip link show "${USB_IFACE}" &>/dev/null; then
            log "Interface ${USB_IFACE} is available"
            return 0
        fi
        sleep 1
        attempts=$((attempts + 1))
    done

    die "Interface ${USB_IFACE} did not appear after ${max_attempts} seconds. Is the USB gadget configured?"
}

# ---------------------------------------------------------------------------
# Configure static IP address
# ---------------------------------------------------------------------------

configure_ip() {
    log "Configuring static IP ${STATIC_IP}/${NETMASK} on ${USB_IFACE}"

    # Bring interface up
    ip link set "${USB_IFACE}" up

    # Use NetworkManager if available (persistent across interface cycles)
    if command -v nmcli &>/dev/null && systemctl is-active --quiet NetworkManager 2>/dev/null; then
        # USB gadget generates a random MAC each boot, so NM profiles bound
        # by MAC will fail to activate. Always bind by ifname, not MAC.
        # Delete any existing stale profile and recreate fresh.
        nmcli connection delete "${USB_IFACE}" 2>/dev/null || true
        nmcli connection add type ethernet ifname "${USB_IFACE}" \
            con-name "${USB_IFACE}" \
            ipv4.method manual \
            ipv4.addresses "${STATIC_IP}/${NETMASK}" \
            connection.autoconnect yes 2>/dev/null || true
        nmcli connection up "${USB_IFACE}" 2>/dev/null || true
        log "Static IP configured via NetworkManager: ${STATIC_IP}/${NETMASK}"
    else
        # Fallback: raw ip commands
        ip addr flush dev "${USB_IFACE}" 2>/dev/null || true
        ip addr add "${STATIC_IP}/${NETMASK}" dev "${USB_IFACE}"
        log "Static IP configured: ${STATIC_IP}/${NETMASK}"
    fi
}

# ---------------------------------------------------------------------------
# Enable IPv6 link-local
# ---------------------------------------------------------------------------

configure_ipv6() {
    log "Enabling IPv6 link-local on ${USB_IFACE}"

    # Ensure IPv6 is not disabled for this interface
    # May fail under ProtectSystem=strict (read-only /proc) — non-fatal
    local sysctl_path="/proc/sys/net/ipv6/conf/${USB_IFACE}/disable_ipv6"
    if [[ -f "${sysctl_path}" ]]; then
        printf '0' > "${sysctl_path}" 2>/dev/null || \
            log "WARNING: Could not write to ${sysctl_path} (read-only fs?), skipping"
    fi

    # Accept router advertisements for link-local only
    local accept_ra_path="/proc/sys/net/ipv6/conf/${USB_IFACE}/accept_ra"
    if [[ -f "${accept_ra_path}" ]]; then
        printf '1' > "${accept_ra_path}" 2>/dev/null || \
            log "WARNING: Could not write to ${accept_ra_path} (read-only fs?), skipping"
    fi

    log "IPv6 link-local enabled"
}

# ---------------------------------------------------------------------------
# Configure Avahi/mDNS
# ---------------------------------------------------------------------------

configure_avahi() {
    log "Configuring Avahi/mDNS for cognitum.local"

    # Check if avahi-daemon is installed
    if ! command -v avahi-daemon &>/dev/null; then
        log "WARNING: avahi-daemon not found. Install with: apt install avahi-daemon"
        log "Skipping mDNS configuration"
        return 0
    fi

    # Under ProtectSystem=strict, /etc is read-only.
    # Avahi service file must be pre-installed by install.sh (runs outside systemd).
    # Here we just check it exists and restart avahi if needed.
    if [[ -f "${AVAHI_SERVICE_FILE}" ]]; then
        log "Avahi service file already configured: ${AVAHI_SERVICE_FILE}"
    else
        # Try to write — will fail under systemd sandboxing, that's OK
        mkdir -p "${AVAHI_SERVICE_DIR}" 2>/dev/null || true
        if cat > "${AVAHI_SERVICE_FILE}" 2>/dev/null << 'AVAHI_EOF'
<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<service-group>
  <name replace-wildcards="yes">Cognitum Seed on %h</name>
  <service>
    <type>_cognitum._tcp</type>
    <port>8443</port>
    <txt-record>version=1.0</txt-record>
    <txt-record>role=seed</txt-record>
    <txt-record>protocol=rvf</txt-record>
  </service>
  <service>
    <type>_https._tcp</type>
    <port>8443</port>
    <txt-record>path=/api/v1</txt-record>
  </service>
</service-group>
AVAHI_EOF
        then
            chmod 0644 "${AVAHI_SERVICE_FILE}" 2>/dev/null || true
            log "Wrote Avahi service file"
        else
            log "WARNING: Could not write Avahi service file (read-only /etc?)"
            log "Run install.sh to pre-configure Avahi, or run this script outside systemd"
        fi
    fi

    # Restart avahi to pick up changes (best effort)
    if systemctl is-active --quiet avahi-daemon 2>/dev/null; then
        systemctl reload avahi-daemon 2>/dev/null || \
            systemctl restart avahi-daemon 2>/dev/null || true
        log "Avahi daemon reloaded"
    else
        systemctl start avahi-daemon 2>/dev/null || \
            log "WARNING: Could not start avahi-daemon"
    fi

    log "mDNS configured: cognitum.local -> ${STATIC_IP}:${AGENT_PORT}"
}

# ---------------------------------------------------------------------------
# Configure firewall (iptables)
# ---------------------------------------------------------------------------

configure_firewall() {
    log "Configuring firewall for ${USB_IFACE}"

    if ! command -v iptables &>/dev/null; then
        log "WARNING: iptables not found. Firewall rules not applied."
        log "Install with: apt install iptables"
        return 0
    fi

    # Flush existing rules for usb0 (idempotent)
    # Remove any existing cognitum rules by comment tag
    iptables -L INPUT -n --line-numbers 2>/dev/null | \
        grep "cognitum" | \
        awk '{print $1}' | \
        sort -rn | \
        while read -r line_num; do
            iptables -D INPUT "${line_num}" 2>/dev/null || true
        done

    # Allow established connections
    iptables -A INPUT -i "${USB_IFACE}" \
        -m state --state ESTABLISHED,RELATED \
        -m comment --comment "cognitum: allow established" \
        -j ACCEPT

    # Allow the Cognitum agent API port (TLS)
    iptables -A INPUT -i "${USB_IFACE}" \
        -p tcp --dport "${AGENT_PORT}" \
        -m comment --comment "cognitum: allow API port" \
        -j ACCEPT

    # Allow HTTP companion port (USB drive auto-detect, no TLS)
    iptables -A INPUT -i "${USB_IFACE}" \
        -p tcp --dport "${HTTP_PORT}" \
        -m comment --comment "cognitum: allow HTTP port" \
        -j ACCEPT

    # Allow ICMP (ping) for diagnostics
    iptables -A INPUT -i "${USB_IFACE}" \
        -p icmp \
        -m comment --comment "cognitum: allow ICMP" \
        -j ACCEPT

    # Allow mDNS (port 5353 UDP) for Avahi
    iptables -A INPUT -i "${USB_IFACE}" \
        -p udp --dport 5353 \
        -m comment --comment "cognitum: allow mDNS" \
        -j ACCEPT

    # Drop everything else on usb0
    iptables -A INPUT -i "${USB_IFACE}" \
        -m comment --comment "cognitum: drop all other" \
        -j DROP

    # Ensure we do NOT forward/NAT between usb0 and wlan0 (security isolation)
    iptables -D FORWARD -i "${USB_IFACE}" -o wlan0 -j ACCEPT 2>/dev/null || true
    iptables -D FORWARD -i wlan0 -o "${USB_IFACE}" -j ACCEPT 2>/dev/null || true

    # Explicitly block forwarding between USB and WiFi
    local forward_exists
    forward_exists=$(iptables -L FORWARD -n 2>/dev/null | grep -c "cognitum" || true)
    if [[ "${forward_exists}" -eq 0 ]]; then
        iptables -A FORWARD -i "${USB_IFACE}" -o wlan0 \
            -m comment --comment "cognitum: block usb-to-wifi" \
            -j DROP
        iptables -A FORWARD -i wlan0 -o "${USB_IFACE}" \
            -m comment --comment "cognitum: block wifi-to-usb" \
            -j DROP
    fi

    # Save rules so they persist across reboots (may fail under ProtectSystem=strict)
    if command -v iptables-save &>/dev/null; then
        if mkdir -p /etc/iptables 2>/dev/null && iptables-save > /etc/iptables/rules.v4 2>/dev/null; then
            log "Firewall rules saved to /etc/iptables/rules.v4"
        else
            log "WARNING: Could not save iptables rules (read-only /etc?). Rules are active but not persisted."
        fi
    fi

    log "Firewall configured: ports ${HTTP_PORT}/tcp + ${AGENT_PORT}/tcp allowed on ${USB_IFACE}"
    log "Security: usb0 <-> wlan0 forwarding blocked (network isolation)"
}

# ---------------------------------------------------------------------------
# Disable IP forwarding between usb0 and WiFi
# ---------------------------------------------------------------------------

disable_bridge() {
    log "Ensuring usb0 is not bridged to WiFi"

    # Disable IP forwarding globally if not needed for other purposes
    # Only disable for the specific interface pair
    local fwd_path="/proc/sys/net/ipv4/conf/${USB_IFACE}/forwarding"
    if [[ -f "${fwd_path}" ]]; then
        printf '0' > "${fwd_path}" 2>/dev/null || \
            log "WARNING: Could not write to ${fwd_path} (ProtectKernelTunables?), skipping"
    fi

    log "IP forwarding disabled on ${USB_IFACE} (or already disabled)"
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    log "Cognitum Seed Network Configuration"
    log "===================================="

    ensure_root
    wait_for_interface
    configure_ip
    configure_ipv6
    configure_avahi
    configure_firewall
    disable_bridge

    log ""
    log "Network summary:"
    log "  Interface: ${USB_IFACE}"
    log "  IPv4:      ${STATIC_IP}/${NETMASK}"
    log "  IPv6:      link-local (auto)"
    log "  mDNS:      cognitum.local"
    log "  Firewall:  ports ${HTTP_PORT}/tcp + ${AGENT_PORT}/tcp"
    log "  Isolation: usb0 NOT bridged to WiFi"
    log ""
    log "Done."
}

main "$@"
