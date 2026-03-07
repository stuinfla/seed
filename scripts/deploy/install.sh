#!/bin/bash
# Cognitum Seed -- One-Shot Installer
# Installs and configures the Cognitum Seed appliance on Pi Zero 2 W
#
# Reference: ADR-038 (Cognitum Seed Appliance Architecture)
#
# The Pi appliance is "the seed" -- the canonical source of truth for
# identity, witness chains, root RVF store, and provenance. The local
# computer is a compute node that derives from the seed.
#
# This installer:
#   1. Verifies we are running on a Pi Zero 2 W
#   2. Enables dwc2 USB device mode overlay
#   3. Installs scripts and service files
#   4. Installs tmpfiles.d config (for tmpfs /var/log survival)
#   5. Creates data directories and device identity
#   6. Generates Ed25519 keypair for device signing
#   7. Builds the initial gadget image
#   8. Enables and starts the systemd service

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

INSTALL_DIR="/opt/cognitum"
SCRIPTS_DIR="${INSTALL_DIR}/scripts"
DATA_DIR="/var/lib/cognitum"
LOG_DIR="/var/log/cognitum"
RVF_STORE_DIR="${DATA_DIR}/rvf-store"
TLS_DIR="${DATA_DIR}/tls"
DEVICE_ID_FILE="${DATA_DIR}/device-id"
DEVICE_KEY_FILE="${DATA_DIR}/device-key"
DEVICE_PUBKEY_FILE="${DATA_DIR}/device-key.pub"

BOOT_CONFIG="/boot/config.txt"
BOOT_FIRMWARE_CONFIG="/boot/firmware/config.txt"
MODULES_FILE="/etc/modules"

SERVICE_NAME="cognitum-agent"
SERVICE_FILE="/etc/systemd/system/${SERVICE_NAME}.service"

# Path to this script's directory (where all cognitum scripts live)
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# ---------------------------------------------------------------------------
# Helper functions
# ---------------------------------------------------------------------------

log() {
    printf '[cognitum-install] %s\n' "$*"
}

warn() {
    printf '[cognitum-install] WARNING: %s\n' "$*" >&2
}

die() {
    printf '[cognitum-install] ERROR: %s\n' "$*" >&2
    exit 1
}

ensure_root() {
    if [[ $EUID -ne 0 ]]; then
        die "This installer must be run as root. Try: sudo $0"
    fi
}

# ---------------------------------------------------------------------------
# Step 1: Verify we are on a Pi Zero 2 W
# ---------------------------------------------------------------------------

check_hardware() {
    log "Step 1: Checking hardware"

    if [[ ! -f /proc/cpuinfo ]]; then
        die "Cannot read /proc/cpuinfo -- is this a Linux system?"
    fi

    # The Pi Zero 2 W has a BCM2710 (BCM2837-based) quad-core ARM Cortex-A53
    # Hardware field shows BCM2835 (kernel reports this for all Pi models)
    local hardware
    hardware="$(grep -i 'Hardware' /proc/cpuinfo | head -1 | awk -F': ' '{print $2}' || true)"

    if [[ -z "${hardware}" ]]; then
        warn "Could not detect hardware type from /proc/cpuinfo"
        warn "Continuing anyway -- ensure this is a Pi Zero 2 W with USB OTG support"
        return 0
    fi

    # Check for Broadcom BCM2835/BCM2710 (Pi Zero 2 W reports BCM2835)
    if [[ "${hardware}" != *"BCM2835"* ]] && [[ "${hardware}" != *"BCM2710"* ]]; then
        warn "Detected hardware: ${hardware}"
        warn "Expected BCM2835 or BCM2710 (Pi Zero 2 W)"
        warn "This script is designed for Pi Zero 2 W. Continuing anyway..."
    fi

    # Additional check: look for Pi Zero 2 W in device tree model
    if [[ -f /proc/device-tree/model ]]; then
        local model
        model="$(tr -d '\0' < /proc/device-tree/model)"
        log "Detected board: ${model}"

        if [[ "${model}" != *"Pi Zero 2"* ]] && [[ "${model}" != *"Zero2"* ]]; then
            warn "Board model does not appear to be Pi Zero 2 W: ${model}"
            warn "Continuing -- USB gadget support requires Pi with USB OTG port"
        fi
    fi

    log "Hardware check passed"
}

# ---------------------------------------------------------------------------
# Step 2: Enable dwc2 USB overlay in boot config
# ---------------------------------------------------------------------------

enable_dwc2_overlay() {
    log "Step 2: Enabling dwc2 USB device mode overlay"

    # Determine which boot config file to use
    # Newer Pi OS uses /boot/firmware/config.txt, older uses /boot/config.txt
    local config_file="${BOOT_CONFIG}"
    if [[ -f "${BOOT_FIRMWARE_CONFIG}" ]]; then
        config_file="${BOOT_FIRMWARE_CONFIG}"
    fi

    if [[ ! -f "${config_file}" ]]; then
        die "Boot config not found at ${BOOT_CONFIG} or ${BOOT_FIRMWARE_CONFIG}"
    fi

    log "Using boot config: ${config_file}"

    # Add dtoverlay=dwc2 if not already present
    if grep -q '^dtoverlay=dwc2' "${config_file}"; then
        log "dtoverlay=dwc2 already enabled in ${config_file}"
    else
        log "Adding dtoverlay=dwc2 to ${config_file}"
        # Add under [all] section if it exists, otherwise append
        if grep -q '^\[all\]' "${config_file}"; then
            sed -i '/^\[all\]/a dtoverlay=dwc2' "${config_file}"
        else
            printf '\n[all]\ndtoverlay=dwc2\n' >> "${config_file}"
        fi
    fi
}

# ---------------------------------------------------------------------------
# Step 3: Add kernel modules to /etc/modules
# ---------------------------------------------------------------------------

enable_kernel_modules() {
    log "Step 3: Enabling kernel modules (dwc2, libcomposite)"

    if [[ ! -f "${MODULES_FILE}" ]]; then
        touch "${MODULES_FILE}"
    fi

    # Add dwc2 if not present
    if grep -q '^dwc2$' "${MODULES_FILE}"; then
        log "dwc2 already in ${MODULES_FILE}"
    else
        log "Adding dwc2 to ${MODULES_FILE}"
        printf 'dwc2\n' >> "${MODULES_FILE}"
    fi

    # Add libcomposite if not present
    if grep -q '^libcomposite$' "${MODULES_FILE}"; then
        log "libcomposite already in ${MODULES_FILE}"
    else
        log "Adding libcomposite to ${MODULES_FILE}"
        printf 'libcomposite\n' >> "${MODULES_FILE}"
    fi
}

# ---------------------------------------------------------------------------
# Step 4: Copy scripts to /opt/cognitum/
# ---------------------------------------------------------------------------

install_scripts() {
    log "Step 4: Installing scripts to ${INSTALL_DIR}"

    mkdir -p "${INSTALL_DIR}"
    mkdir -p "${SCRIPTS_DIR}"
    mkdir -p "${INSTALL_DIR}/config"
    mkdir -p "${INSTALL_DIR}/launchers"
    mkdir -p "${INSTALL_DIR}/webui"

    # Copy all scripts
    local scripts=(
        "setup-gadget.sh"
        "setup-network.sh"
        "build-gadget-image.sh"
        "launch.sh"
    )

    for script in "${scripts[@]}"; do
        local src="${SCRIPT_DIR}/${script}"
        local dst="${SCRIPTS_DIR}/${script}"
        if [[ -f "${src}" ]]; then
            cp "${src}" "${dst}"
            chmod 0755 "${dst}"
            log "  Installed: ${dst}"
        else
            warn "Script not found: ${src}"
        fi
    done

    # Copy guide.html for filesystem-served /guide endpoint
    local guide_src="${SCRIPT_DIR}/usb-drive/guide.html"
    if [[ -f "${guide_src}" ]]; then
        cp "${guide_src}" "${INSTALL_DIR}/guide.html"
        chmod 0644 "${INSTALL_DIR}/guide.html"
        log "  Installed: ${INSTALL_DIR}/guide.html"
    fi

    # Copy config files if present
    local config_src="${SCRIPT_DIR}/../../config/cognitum"
    if [[ -d "${config_src}" ]]; then
        cp "${config_src}/autorun.inf" "${INSTALL_DIR}/config/" 2>/dev/null || true
        cp "${config_src}/autorun.desktop" "${INSTALL_DIR}/config/" 2>/dev/null || true
        log "  Installed config files"
    fi
}

# ---------------------------------------------------------------------------
# Step 5: Install systemd service
# ---------------------------------------------------------------------------

install_service() {
    log "Step 5: Installing systemd service"

    local service_src="${SCRIPT_DIR}/cognitum-agent.service"
    if [[ ! -f "${service_src}" ]]; then
        die "Service file not found: ${service_src}"
    fi

    cp "${service_src}" "${SERVICE_FILE}"
    chmod 0644 "${SERVICE_FILE}"

    systemctl daemon-reload
    log "Systemd service installed: ${SERVICE_FILE}"
}

# ---------------------------------------------------------------------------
# Step 6: Install tmpfiles.d config (for tmpfs /var/log survival)
# ---------------------------------------------------------------------------

install_tmpfiles_config() {
    log "Step 6: Installing tmpfiles.d config for /var/log/cognitum"

    local tmpfiles_src="${SCRIPT_DIR}/cognitum-tmpfiles.conf"
    local tmpfiles_dst="/etc/tmpfiles.d/cognitum.conf"

    if [[ -f "${tmpfiles_src}" ]]; then
        cp "${tmpfiles_src}" "${tmpfiles_dst}"
        chmod 0644 "${tmpfiles_dst}"
        log "  Installed: ${tmpfiles_dst}"

        # Apply immediately so the directory exists now
        systemd-tmpfiles --create 2>/dev/null || true
        log "  Applied tmpfiles config (systemd-tmpfiles --create)"
    else
        warn "tmpfiles config not found: ${tmpfiles_src}"
        warn "If /var/log is on tmpfs, /var/log/cognitum may not survive reboot"
    fi
}

# ---------------------------------------------------------------------------
# Step 7: Create data directories
# ---------------------------------------------------------------------------

create_data_dirs() {
    log "Step 7: Creating data directories"

    mkdir -p "${DATA_DIR}"
    mkdir -p "${RVF_STORE_DIR}"
    mkdir -p "${TLS_DIR}"
    mkdir -p "${LOG_DIR}"

    # Set restrictive permissions on sensitive directories
    chmod 0700 "${TLS_DIR}"
    chmod 0750 "${DATA_DIR}"
    chmod 0755 "${RVF_STORE_DIR}"
    chmod 0755 "${LOG_DIR}"

    log "  Created: ${DATA_DIR}"
    log "  Created: ${RVF_STORE_DIR}"
    log "  Created: ${TLS_DIR}"
    log "  Created: ${LOG_DIR}"
}

# ---------------------------------------------------------------------------
# Step 8: Generate device identity
# ---------------------------------------------------------------------------

generate_device_identity() {
    log "Step 8: Generating device identity"

    # Generate device UUID if not exists
    if [[ -f "${DEVICE_ID_FILE}" ]]; then
        log "  Device ID already exists: $(cat "${DEVICE_ID_FILE}")"
    else
        local uuid
        uuid="$(cat /proc/sys/kernel/random/uuid)"
        printf '%s' "${uuid}" > "${DEVICE_ID_FILE}"
        chmod 0444 "${DEVICE_ID_FILE}"
        log "  Generated device ID: ${uuid}"
    fi
}

# ---------------------------------------------------------------------------
# Step 9: Generate Ed25519 keypair
# ---------------------------------------------------------------------------

generate_keypair() {
    log "Step 9: Generating Ed25519 keypair"

    if [[ -f "${DEVICE_KEY_FILE}" ]]; then
        log "  Keypair already exists, skipping generation"
        return 0
    fi

    # Check for required tools
    if command -v openssl &>/dev/null; then
        # Generate Ed25519 private key
        openssl genpkey -algorithm Ed25519 -out "${DEVICE_KEY_FILE}" 2>/dev/null
        # Extract public key
        openssl pkey -in "${DEVICE_KEY_FILE}" -pubout -out "${DEVICE_PUBKEY_FILE}" 2>/dev/null
        log "  Generated Ed25519 keypair using openssl"
    elif command -v ssh-keygen &>/dev/null; then
        # Fallback: use ssh-keygen
        ssh-keygen -t ed25519 -f "${DEVICE_KEY_FILE}" -N "" -C "cognitum-seed" -q
        mv "${DEVICE_KEY_FILE}.pub" "${DEVICE_PUBKEY_FILE}"
        log "  Generated Ed25519 keypair using ssh-keygen"
    else
        die "Neither openssl nor ssh-keygen found. Cannot generate keypair."
    fi

    # Restrictive permissions: private key readable only by root
    chmod 0400 "${DEVICE_KEY_FILE}"
    chmod 0444 "${DEVICE_PUBKEY_FILE}"

    log "  Private key: ${DEVICE_KEY_FILE} (mode 0400)"
    log "  Public key:  ${DEVICE_PUBKEY_FILE} (mode 0444)"
}

# ---------------------------------------------------------------------------
# Step 10: Generate self-signed TLS certificate
# ---------------------------------------------------------------------------

generate_tls_cert() {
    log "Step 10: Generating self-signed TLS certificate"

    local cert_file="${TLS_DIR}/cert.pem"
    local key_file="${TLS_DIR}/key.pem"

    if [[ -f "${cert_file}" ]] && [[ -f "${key_file}" ]]; then
        log "  TLS certificate already exists, skipping generation"
        return 0
    fi

    if ! command -v openssl &>/dev/null; then
        warn "openssl not found, skipping TLS certificate generation"
        warn "The agent will need a TLS certificate before it can start"
        return 0
    fi

    local device_id
    device_id="$(cat "${DEVICE_ID_FILE}" 2>/dev/null || echo "cognitum-seed")"

    # Generate a self-signed certificate valid for 10 years
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -keyout "${key_file}" \
        -out "${cert_file}" \
        -days 3650 \
        -nodes \
        -subj "/CN=cognitum.local/O=Cognitum Seed/OU=${device_id}" \
        -addext "subjectAltName=DNS:cognitum.local,IP:169.254.42.1" \
        2>/dev/null

    chmod 0400 "${key_file}"
    chmod 0444 "${cert_file}"

    log "  TLS cert: ${cert_file} (valid 10 years)"
    log "  TLS key:  ${key_file} (mode 0400)"
    log "  SAN:      cognitum.local, 169.254.42.1"
}

# ---------------------------------------------------------------------------
# Step 11: Build initial gadget image
# ---------------------------------------------------------------------------

build_initial_image() {
    log "Step 11: Building initial gadget image"

    local build_script="${SCRIPTS_DIR}/build-gadget-image.sh"
    if [[ -x "${build_script}" ]]; then
        "${build_script}"
    else
        warn "build-gadget-image.sh not found or not executable at ${build_script}"
        warn "The gadget image will need to be built manually"
    fi
}

# ---------------------------------------------------------------------------
# Step 12: Install required packages
# ---------------------------------------------------------------------------

install_packages() {
    log "Step 12: Installing required packages"

    local packages=(
        "dosfstools"       # mkfs.vfat for gadget image
        "avahi-daemon"     # mDNS/Bonjour discovery
        "avahi-utils"      # avahi-browse, avahi-resolve
        "iptables"         # Firewall
    )

    local to_install=()
    for pkg in "${packages[@]}"; do
        if ! dpkg -l "${pkg}" &>/dev/null; then
            to_install+=("${pkg}")
        fi
    done

    if [[ ${#to_install[@]} -gt 0 ]]; then
        log "  Installing: ${to_install[*]}"
        apt-get update -qq
        apt-get install -y -qq "${to_install[@]}"
    else
        log "  All required packages already installed"
    fi
}

# ---------------------------------------------------------------------------
# Step 13: Enable and start service
# ---------------------------------------------------------------------------

enable_service() {
    log "Step 13: Enabling and starting ${SERVICE_NAME} service"

    systemctl enable "${SERVICE_NAME}"
    log "Service enabled: ${SERVICE_NAME}"

    # Only start if the agent binary exists
    if [[ -x "${INSTALL_DIR}/cognitum-agent" ]]; then
        systemctl start "${SERVICE_NAME}"
        log "Service started: ${SERVICE_NAME}"

        # Show status
        systemctl status "${SERVICE_NAME}" --no-pager || true
    else
        warn "Agent binary not found at ${INSTALL_DIR}/cognitum-agent"
        warn "Service is enabled but not started. Deploy the agent binary and run:"
        warn "  systemctl start ${SERVICE_NAME}"
    fi
}

# ---------------------------------------------------------------------------
# Print summary
# ---------------------------------------------------------------------------

print_summary() {
    local device_id
    device_id="$(cat "${DEVICE_ID_FILE}" 2>/dev/null || echo "unknown")"

    log ""
    log "============================================"
    log "Cognitum Seed Installation Complete"
    log "============================================"
    log ""
    log "Device ID:    ${device_id}"
    log "Install dir:  ${INSTALL_DIR}"
    log "Data dir:     ${DATA_DIR}"
    log "RVF store:    ${RVF_STORE_DIR}"
    log "Log dir:      ${LOG_DIR}"
    log ""
    log "Network:"
    log "  USB IP:     169.254.42.1"
    log "  mDNS:       cognitum.local"
    log "  API port:   8443 (TLS)"
    log ""
    log "Service:      ${SERVICE_NAME}"
    log "  Status:     systemctl status ${SERVICE_NAME}"
    log "  Logs:       journalctl -u ${SERVICE_NAME} -f"
    log ""
    log "Next steps:"
    log "  1. Deploy the cognitum-agent binary to ${INSTALL_DIR}/cognitum-agent"
    log "  2. Reboot to activate USB gadget mode: sudo reboot"
    log "  3. Connect the Pi Zero 2 W to a computer via USB"
    log "  4. The COGNITUM drive should appear, and the agent API"
    log "     will be reachable at https://cognitum.local:8443"
    log ""
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    log "Cognitum Seed Installer"
    log "======================="
    log ""

    ensure_root
    check_hardware
    enable_dwc2_overlay
    enable_kernel_modules
    install_packages
    install_scripts
    install_service
    install_tmpfiles_config
    create_data_dirs
    generate_device_identity
    generate_keypair
    generate_tls_cert
    build_initial_image
    enable_service
    print_summary
}

main "$@"
