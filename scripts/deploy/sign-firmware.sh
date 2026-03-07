#!/usr/bin/env bash
# Cognitum Seed -- Firmware Signing
#
# Signs a firmware binary for OTA delivery to the cognitum-agent.
# Produces a hex-encoded Ed25519 signature suitable for the X-Signature
# header on POST /firmware/update.
#
# Signing protocol (must match firmware_verify.rs):
#   1. Compute SHA-256 of the firmware binary
#   2. Sign the 32-byte digest with Ed25519 (RFC 8032)
#   3. Output the 64-byte signature as 128 hex characters
#
# Usage:
#   ./scripts/cognitum/sign-firmware.sh <firmware-binary> [OPTIONS]
#
# Options:
#   --key PATH         Path to Ed25519 private key (default: ./build-key.pem)
#   --output PATH      Write signature to file instead of stdout
#   --verify           Also verify the signature against build-key.pub
#   --help, -h         Show this help
#
# Example (sign + upload in one line):
#   SIG=$(./scripts/cognitum/sign-firmware.sh firmware.squashfs)
#   curl -sk -X POST \
#     -H "X-Signature: $SIG" \
#     --data-binary @firmware.squashfs \
#     https://cognitum.local:8443/api/v1/firmware/update

set -euo pipefail

# ── Defaults ────────────────────────────────────────────────────────

PRIVATE_KEY="./build-key.pem"
OUTPUT_FILE=""
VERIFY=false
FIRMWARE_PATH=""

# ── Color output ────────────────────────────────────────────────────

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

# Use stderr for log messages so stdout stays clean for the signature
log()  { printf "${GREEN}[sign]${NC} %s\n" "$*" >&2; }
warn() { printf "${YELLOW}[sign]${NC} WARNING: %s\n" "$*" >&2; }
err()  { printf "${RED}[sign]${NC} ERROR: %s\n" "$*" >&2; }
info() { printf "${CYAN}[sign]${NC} %s\n" "$*" >&2; }

# ── Usage ───────────────────────────────────────────────────────────

usage() {
    cat <<EOF
Cognitum Seed -- Firmware Signing

Signs a firmware binary with Ed25519 for OTA delivery.
The signature is hex-encoded (128 chars) and goes in the X-Signature header.

Usage: $0 <firmware-binary> [OPTIONS]

Options:
  --key PATH       Path to Ed25519 private key (default: ./build-key.pem)
  --output PATH    Write signature to file instead of stdout
  --verify         Also verify signature against build-key.pub
  --help, -h       Show this help text

Signing protocol (matches firmware_verify.rs):
  1. digest  = SHA-256(firmware_binary)
  2. sig     = Ed25519_Sign(private_key, digest)
  3. output  = hex(sig)  (128 hex chars = 64 bytes)

Examples:
  # Sign and print signature to stdout
  $0 firmware.squashfs

  # Sign with specific key
  $0 firmware.squashfs --key keys/build-key.pem

  # Sign, verify, and save to file
  $0 firmware.squashfs --verify --output firmware.sig

  # Sign + upload in one command
  SIG=\$($0 firmware.squashfs)
  curl -sk -X POST \\
    -H "X-Signature: \$SIG" \\
    --data-binary @firmware.squashfs \\
    https://cognitum.local:8443/api/v1/firmware/update
EOF
}

# ── Argument parsing ────────────────────────────────────────────────

if [[ $# -eq 0 ]]; then
    usage
    exit 1
fi

while [[ $# -gt 0 ]]; do
    case "$1" in
        --key)
            PRIVATE_KEY="$2"
            shift 2
            ;;
        --output)
            OUTPUT_FILE="$2"
            shift 2
            ;;
        --verify)
            VERIFY=true
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        -*)
            err "Unknown option: $1"
            usage
            exit 1
            ;;
        *)
            if [[ -z "${FIRMWARE_PATH}" ]]; then
                FIRMWARE_PATH="$1"
            else
                err "Unexpected argument: $1"
                usage
                exit 1
            fi
            shift
            ;;
    esac
done

# ── Validation ──────────────────────────────────────────────────────

if [[ -z "${FIRMWARE_PATH}" ]]; then
    err "No firmware binary specified."
    usage
    exit 1
fi

if [[ ! -f "${FIRMWARE_PATH}" ]]; then
    err "Firmware binary not found: ${FIRMWARE_PATH}"
    exit 1
fi

if [[ ! -f "${PRIVATE_KEY}" ]]; then
    err "Private key not found: ${PRIVATE_KEY}"
    err "Run provision-build-key.sh first to generate a keypair."
    exit 1
fi

if ! command -v openssl &>/dev/null; then
    err "openssl not found. Install OpenSSL to continue."
    exit 1
fi

if ! command -v xxd &>/dev/null; then
    err "xxd not found. Install vim or xxd to continue."
    exit 1
fi

# ── Compute SHA-256 digest ──────────────────────────────────────────

log "Computing SHA-256 of ${FIRMWARE_PATH} ..."

DIGEST_HEX=$(openssl dgst -sha256 -binary "${FIRMWARE_PATH}" | od -An -tx1 -v | tr -d ' \n')
FIRMWARE_SIZE=$(wc -c < "${FIRMWARE_PATH}" | tr -d ' ')

info "Firmware size: ${FIRMWARE_SIZE} bytes"
info "SHA-256: ${DIGEST_HEX}"

# Write the raw 32-byte digest to a temp file for signing
DIGEST_TMP=$(mktemp)
trap 'rm -f "${DIGEST_TMP}"' EXIT

openssl dgst -sha256 -binary "${FIRMWARE_PATH}" > "${DIGEST_TMP}"

# ── Sign the digest ─────────────────────────────────────────────────

log "Signing digest with Ed25519 key ${PRIVATE_KEY} ..."

# openssl pkeyutl -sign with Ed25519 uses RFC 8032 internally.
# The -rawin flag tells openssl to pass the input bytes directly to
# the Ed25519 sign operation (which does its own SHA-512 internally
# per the RFC). This matches how ring::signature::Ed25519 verifies:
# it takes arbitrary message bytes and does the RFC 8032 protocol.

# Write raw signature to temp file, then convert to hex.
# We cannot pipe the raw output through printf/od reliably because
# binary data may contain null bytes that get swallowed by shell
# variable assignment. Instead, write to a file first.
SIG_BIN_TMP_SIGN=$(mktemp)
trap 'rm -f "${DIGEST_TMP}" "${SIG_BIN_TMP_SIGN}"' EXIT
openssl pkeyutl -sign \
    -inkey "${PRIVATE_KEY}" \
    -rawin \
    -in "${DIGEST_TMP}" \
    -out "${SIG_BIN_TMP_SIGN}"

# Convert raw signature to hex
SIG_HEX=$(od -An -tx1 -v "${SIG_BIN_TMP_SIGN}" | tr -d ' \n')

# Validate signature length (Ed25519 = 64 bytes = 128 hex chars)
if [[ ${#SIG_HEX} -ne 128 ]]; then
    err "Unexpected signature length: ${#SIG_HEX} hex chars (expected 128)."
    err "This may indicate an incompatible OpenSSL version."
    exit 1
fi

log "Signature (${#SIG_HEX} hex chars):"
info "${SIG_HEX}"

# ── Optional verification ──────────────────────────────────────────

if [[ "${VERIFY}" == true ]]; then
    PUB_KEY_DIR="$(dirname "${PRIVATE_KEY}")"
    PUB_KEY="${PUB_KEY_DIR}/build-key.pub"

    if [[ ! -f "${PUB_KEY}" ]]; then
        warn "Public key not found at ${PUB_KEY} -- skipping verification."
    else
        log "Verifying signature against ${PUB_KEY} ..."

        # Reconstruct the PEM public key from raw 32 bytes for openssl verify.
        # Ed25519 SPKI DER = 12-byte header + 32-byte raw key.
        # Header (hex): 302a300506032b6570032100
        PUB_DER_TMP=$(mktemp)
        SIG_BIN_TMP=$(mktemp)
        PUB_PEM_TMP=$(mktemp)
        trap 'rm -f "${DIGEST_TMP}" "${SIG_BIN_TMP_SIGN}" "${PUB_DER_TMP}" "${SIG_BIN_TMP}" "${PUB_PEM_TMP}"' EXIT

        # Build DER: fixed 12-byte SPKI header + 32-byte raw key
        {
            printf '\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00'
            cat "${PUB_KEY}"
        } > "${PUB_DER_TMP}"

        # Convert DER to PEM
        {
            printf '%s\n' '-----BEGIN PUBLIC KEY-----'
            openssl base64 -in "${PUB_DER_TMP}"
            printf '%s\n' '-----END PUBLIC KEY-----'
        } > "${PUB_PEM_TMP}"

        # Write raw signature bytes to temp file
        printf '%s' "${SIG_HEX}" | xxd -r -p > "${SIG_BIN_TMP}"

        if openssl pkeyutl -verify \
            -pubin -inkey "${PUB_PEM_TMP}" \
            -rawin \
            -in "${DIGEST_TMP}" \
            -sigfile "${SIG_BIN_TMP}" >/dev/null 2>&1; then
            log "Verification PASSED"
        else
            err "Verification FAILED -- signature does not match public key"
            exit 1
        fi
    fi
fi

# ── Output ──────────────────────────────────────────────────────────

if [[ -n "${OUTPUT_FILE}" ]]; then
    printf '%s' "${SIG_HEX}" > "${OUTPUT_FILE}"
    log "Signature written to ${OUTPUT_FILE}"
else
    # Print only the hex signature to stdout (all logs go to stderr)
    printf '%s\n' "${SIG_HEX}"
fi
