#!/bin/bash
# Cognitum Seed -- USB Composite Gadget Setup
# Configures Pi Zero 2 W as USB mass storage + Ethernet device
# Run once during initial setup, then managed by systemd service
#
# Reference: ADR-038 (Cognitum Seed Appliance Architecture)
#
# The Pi appliance is "the seed" -- the canonical source of truth for
# identity, witness chains, root RVF store, and provenance. The local
# computer is a compute node that derives from the seed.
#
# This script creates a USB composite gadget with three functions:
#   1. mass_storage.usb0 -- Read-only FAT32 image with launcher/identity
#   2. ncm.usb0          -- USB Ethernet (CDC NCM — native on Win11/Mac/Linux)
#   3. rndis.usb0        -- Fallback Windows USB Ethernet (Win10 and older)

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

GADGET_BASE="/sys/kernel/config/usb_gadget"
GADGET_NAME="cognitum"
GADGET_PATH="${GADGET_BASE}/${GADGET_NAME}"

# Linux Foundation composite gadget class IDs
VENDOR_ID="0x1d6b"   # Linux Foundation
PRODUCT_ID="0x0104"  # Multifunction Composite Gadget

DEVICE_ID_FILE="/var/lib/cognitum/device-id"
GADGET_IMAGE="/opt/cognitum/gadget.img"

# ---------------------------------------------------------------------------
# Helper functions
# ---------------------------------------------------------------------------

log() {
    printf '[cognitum-gadget] %s\n' "$*"
}

die() {
    printf '[cognitum-gadget] ERROR: %s\n' "$*" >&2
    exit 1
}

ensure_root() {
    if [[ $EUID -ne 0 ]]; then
        die "This script must be run as root"
    fi
}

# ---------------------------------------------------------------------------
# Read or generate device identity UUID
# ---------------------------------------------------------------------------

get_device_serial() {
    if [[ -f "${DEVICE_ID_FILE}" ]]; then
        cat "${DEVICE_ID_FILE}"
    else
        log "No device identity found, generating new UUID"
        mkdir -p "$(dirname "${DEVICE_ID_FILE}")"
        local uuid
        uuid="$(cat /proc/sys/kernel/random/uuid)"
        printf '%s' "${uuid}" > "${DEVICE_ID_FILE}"
        chmod 0444 "${DEVICE_ID_FILE}"
        printf '%s' "${uuid}"
    fi
}

# ---------------------------------------------------------------------------
# Idempotency helpers
# ---------------------------------------------------------------------------

# Check if the gadget is already fully configured and bound
gadget_already_configured() {
    [[ -d "${GADGET_PATH}" ]] && \
    [[ -d "${GADGET_PATH}/functions/mass_storage.usb0" ]] && \
    [[ -d "${GADGET_PATH}/functions/ncm.usb0" ]] && \
    [[ -d "${GADGET_PATH}/functions/rndis.usb0" ]] && \
    [[ -d "${GADGET_PATH}/configs/c.1" ]]
}

# Ensure a configfs directory exists without failing if it already does
ensure_dir() {
    [[ -d "$1" ]] || mkdir -p "$1"
}

teardown_existing_gadget() {
    if [[ -d "${GADGET_PATH}" ]]; then
        log "Tearing down existing gadget configuration"

        # Unbind UDC if bound
        local udc_file="${GADGET_PATH}/UDC"
        if [[ -f "${udc_file}" ]] && [[ -n "$(cat "${udc_file}" 2>/dev/null)" ]]; then
            printf '' > "${udc_file}" 2>/dev/null || true
        fi

        # Remove function symlinks from config
        local config_dir="${GADGET_PATH}/configs/c.1"
        if [[ -d "${config_dir}" ]]; then
            for link in "${config_dir}"/*.usb0; do
                [[ -L "${link}" ]] && rm -f "${link}"
            done
            # Remove strings directories
            for lang_dir in "${config_dir}"/strings/*; do
                [[ -d "${lang_dir}" ]] && rmdir "${lang_dir}" 2>/dev/null || true
            done
            rmdir "${config_dir}" 2>/dev/null || true
        fi

        # Remove functions
        for func_dir in "${GADGET_PATH}"/functions/*; do
            [[ -d "${func_dir}" ]] && rmdir "${func_dir}" 2>/dev/null || true
        done

        # Remove strings
        for lang_dir in "${GADGET_PATH}"/strings/*; do
            [[ -d "${lang_dir}" ]] && rmdir "${lang_dir}" 2>/dev/null || true
        done

        rmdir "${GADGET_PATH}" 2>/dev/null || true
    fi
}

# ---------------------------------------------------------------------------
# Load required kernel modules
# ---------------------------------------------------------------------------

load_modules() {
    log "Loading kernel modules"

    if ! modprobe dwc2; then
        die "Failed to load dwc2 module. Is dtoverlay=dwc2 in /boot/config.txt?"
    fi

    if ! modprobe libcomposite; then
        die "Failed to load libcomposite module"
    fi

    # Verify configfs is mounted
    if ! mountpoint -q /sys/kernel/config; then
        mount -t configfs none /sys/kernel/config || \
            die "Failed to mount configfs at /sys/kernel/config"
    fi
}

# ---------------------------------------------------------------------------
# Validate prerequisites
# ---------------------------------------------------------------------------

validate_prerequisites() {
    if [[ ! -f "${GADGET_IMAGE}" ]]; then
        die "Gadget image not found at ${GADGET_IMAGE}. Run build-gadget-image.sh first."
    fi

    if [[ ! -d "${GADGET_BASE}" ]]; then
        die "USB gadget configfs not available at ${GADGET_BASE}. Is libcomposite loaded?"
    fi
}

# ---------------------------------------------------------------------------
# Create the composite USB gadget
# ---------------------------------------------------------------------------

create_gadget() {
    local serial
    serial="$(get_device_serial)"

    log "Creating USB composite gadget: ${GADGET_NAME}"
    log "Device serial: ${serial}"

    # -- Gadget descriptor --------------------------------------------------

    ensure_dir "${GADGET_PATH}"
    printf '%s' "${VENDOR_ID}"  > "${GADGET_PATH}/idVendor"
    printf '%s' "${PRODUCT_ID}" > "${GADGET_PATH}/idProduct"

    # USB 2.0
    printf '0x0200' > "${GADGET_PATH}/bcdUSB"
    # Device version
    printf '0x0100' > "${GADGET_PATH}/bcdDevice"

    # Composite device class (defined at interface level)
    printf '0xEF' > "${GADGET_PATH}/bDeviceClass"
    printf '0x02' > "${GADGET_PATH}/bDeviceSubClass"
    printf '0x01' > "${GADGET_PATH}/bDeviceProtocol"

    # -- Strings (English) --------------------------------------------------

    local strings_dir="${GADGET_PATH}/strings/0x409"
    ensure_dir "${strings_dir}"
    printf 'RuVector'       > "${strings_dir}/manufacturer"
    printf 'Cognitum Seed'  > "${strings_dir}/product"
    printf '%s' "${serial}" > "${strings_dir}/serialnumber"

    # -- Configuration c.1 --------------------------------------------------

    local config_dir="${GADGET_PATH}/configs/c.1"
    ensure_dir "${config_dir}"
    printf '250' > "${config_dir}/MaxPower"

    local config_strings="${config_dir}/strings/0x409"
    ensure_dir "${config_strings}"
    printf 'Cognitum Seed: Storage + Network' > "${config_strings}/configuration"

    # -- Function: Mass Storage (read-only) ---------------------------------

    log "Adding mass_storage.usb0 function"
    local ms_func="${GADGET_PATH}/functions/mass_storage.usb0"
    ensure_dir "${ms_func}"
    printf '1' > "${ms_func}/stall" 2>/dev/null || true

    local lun_dir="${ms_func}/lun.0"
    # lun.0 is created automatically, but ensure it exists
    [[ -d "${lun_dir}" ]] || mkdir -p "${lun_dir}"
    printf '1'              > "${lun_dir}/ro"        2>/dev/null || true
    printf '1'              > "${lun_dir}/removable"  2>/dev/null || true
    printf '0'              > "${lun_dir}/cdrom"       2>/dev/null || true
    printf '%s' "${GADGET_IMAGE}" > "${lun_dir}/file" 2>/dev/null || true

    # -- Function: RNDIS (Windows Ethernet) ---------------------------------

    log "Adding rndis.usb0 function"
    local rndis_func="${GADGET_PATH}/functions/rndis.usb0"
    ensure_dir "${rndis_func}"

    # Set OS descriptor for automatic Windows RNDIS driver binding
    printf '1'       > "${GADGET_PATH}/os_desc/use"           2>/dev/null || true
    printf '0xcd'    > "${GADGET_PATH}/os_desc/b_vendor_code" 2>/dev/null || true
    printf 'MSFT100' > "${GADGET_PATH}/os_desc/qw_sign"      2>/dev/null || true

    # Windows compatible ID for RNDIS
    if [[ -d "${rndis_func}/os_desc/interface.rndis" ]]; then
        printf 'RNDIS'    > "${rndis_func}/os_desc/interface.rndis/compatible_id"
        printf '5162001'  > "${rndis_func}/os_desc/interface.rndis/sub_compatible_id"
    fi

    # -- Function: NCM (Windows 11 + Mac/Linux Ethernet) ---------------------
    # CDC NCM is natively supported on Windows 11 (UsbNcm.sys), macOS, and Linux.
    # It replaces the old ECM function which has no Windows driver.

    log "Adding ncm.usb0 function"
    local ncm_func="${GADGET_PATH}/functions/ncm.usb0"
    ensure_dir "${ncm_func}"

    # -- Link functions to configuration ------------------------------------
    # Order matters: mass_storage first, then NCM (primary network), then RNDIS (fallback)

    log "Linking functions to configuration c.1"
    ln -sf "${ms_func}"    "${config_dir}/mass_storage.usb0"
    ln -sf "${ncm_func}"   "${config_dir}/ncm.usb0"
    ln -sf "${rndis_func}" "${config_dir}/rndis.usb0"

    # Link OS descriptor to config for RNDIS auto-detection on Windows
    ln -sf "${config_dir}" "${GADGET_PATH}/os_desc/c.1" 2>/dev/null || true

    # -- Bind to UDC (idempotent) -------------------------------------------

    local desired_udc
    desired_udc="$(ls /sys/class/udc/ 2>/dev/null | head -n1)"
    if [[ -z "${desired_udc}" ]]; then
        die "No USB Device Controller found in /sys/class/udc/. Is this a Pi Zero?"
    fi

    local current_udc
    current_udc="$(cat "${GADGET_PATH}/UDC" 2>/dev/null || echo "")"

    if [[ -n "${current_udc}" ]]; then
        if [[ "${current_udc}" == "${desired_udc}" ]]; then
            log "USB gadget already bound to ${current_udc}, skipping"
        else
            log "USB gadget bound to wrong UDC (${current_udc}), rebinding to ${desired_udc}"
            printf '' > "${GADGET_PATH}/UDC"
            printf '%s' "${desired_udc}" > "${GADGET_PATH}/UDC"
        fi
    else
        log "Binding gadget to UDC: ${desired_udc}"
        printf '%s' "${desired_udc}" > "${GADGET_PATH}/UDC"
    fi

    log "USB composite gadget configured successfully"
    log "  Mass storage: ${GADGET_IMAGE} (read-only)"
    log "  NCM:          USB Ethernet (Win11/Mac/Linux)"
    log "  RNDIS:        USB Ethernet fallback (Win10)"
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    log "Cognitum Seed USB Gadget Setup"
    log "=============================="

    ensure_root
    load_modules

    # If the gadget is already fully configured and bound, skip teardown/create
    if gadget_already_configured; then
        local current_udc
        current_udc="$(cat "${GADGET_PATH}/UDC" 2>/dev/null || echo "")"
        if [[ -n "${current_udc}" ]]; then
            log "USB gadget already configured and bound to ${current_udc}, nothing to do"
            log "Done."
            return 0
        fi
        # Gadget dirs exist but UDC not bound — just bind, don't recreate
        log "USB gadget configured but not bound, binding UDC only"
        local desired_udc
        desired_udc="$(ls /sys/class/udc/ 2>/dev/null | head -n1)"
        if [[ -z "${desired_udc}" ]]; then
            die "No USB Device Controller found in /sys/class/udc/"
        fi
        printf '%s' "${desired_udc}" > "${GADGET_PATH}/UDC"
        log "Bound gadget to UDC: ${desired_udc}"
        log "Done."
        return 0
    fi

    # Partial or no configuration -- clean up and recreate
    teardown_existing_gadget

    validate_prerequisites
    create_gadget

    log "Done."
}

main "$@"
