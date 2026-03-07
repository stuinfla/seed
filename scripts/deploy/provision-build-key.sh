#!/usr/bin/env bash
# Cognitum Seed -- Build Key Provisioning
#
# Generates an Ed25519 keypair for firmware OTA signature verification
# and deploys the public key to the Pi Zero 2 W.
#
# The private key stays local (for CI/build signing).
# The public key (raw 32 bytes) is deployed to the Pi at
# /var/lib/cognitum/build-key.pub, where cognitum-agent reads it
# to enforce firmware signature verification.
#
# Usage:
#   ./scripts/cognitum/provision-build-key.sh [OPTIONS]
#
# Options:
#   --host HOST        Pi hostname/IP (default: cognitum.local)
#   --user USER        SSH user (default: genesis)
#   --output-dir DIR   Where to write keypair files (default: .)
#   --deploy-only      Skip keygen, just deploy existing build-key.pub
#   --help, -h         Show this help
#
# Output files:
#   <output-dir>/build-key.pem    Ed25519 private key (PEM, mode 0400)
#   <output-dir>/build-key.pub    Raw 32-byte Ed25519 public key (mode 0444)
#
# After provisioning, use sign-firmware.sh to sign firmware images.

set -euo pipefail

# ── Defaults ────────────────────────────────────────────────────────

PI_HOST="cognitum.local"
PI_USER="genesis"
OUTPUT_DIR="."
DEPLOY_ONLY=false
REMOTE_KEY_PATH="/var/lib/cognitum/build-key.pub"

# ── Color output ────────────────────────────────────────────────────

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

log()  { printf "${GREEN}[provision]${NC} %s\n" "$*"; }
warn() { printf "${YELLOW}[provision]${NC} WARNING: %s\n" "$*" >&2; }
err()  { printf "${RED}[provision]${NC} ERROR: %s\n" "$*" >&2; }
info() { printf "${CYAN}[provision]${NC} %s\n" "$*"; }

# ── Usage ───────────────────────────────────────────────────────────

usage() {
    cat <<EOF
Cognitum Seed -- Build Key Provisioning

Generates an Ed25519 keypair for firmware OTA signature verification
and deploys the raw 32-byte public key to the Pi.

Usage: $0 [OPTIONS]

Options:
  --host HOST        Pi hostname or IP (default: cognitum.local)
  --user USER        SSH user on Pi (default: genesis)
  --output-dir DIR   Directory for keypair files (default: current dir)
  --deploy-only      Skip key generation, deploy existing build-key.pub
  --help, -h         Show this help text

Examples:
  $0                                      # Generate + deploy to cognitum.local
  $0 --host 169.254.42.1                  # Deploy to specific IP
  $0 --output-dir keys/                   # Save keypair in keys/ directory
  $0 --deploy-only --host cognitum.local  # Re-deploy existing key

Output files:
  <output-dir>/build-key.pem   Private key (keep secret, for CI signing)
  <output-dir>/build-key.pub   Raw 32-byte public key (deployed to Pi)

After provisioning, sign firmware with:
  ./scripts/cognitum/sign-firmware.sh <firmware-binary>
EOF
}

# ── Argument parsing ────────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
    case "$1" in
        --host)
            PI_HOST="$2"
            shift 2
            ;;
        --user)
            PI_USER="$2"
            shift 2
            ;;
        --output-dir)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --deploy-only)
            DEPLOY_ONLY=true
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            err "Unknown option: $1"
            usage
            exit 1
            ;;
    esac
done

# ── Prerequisites ───────────────────────────────────────────────────

check_prereqs() {
    if ! command -v openssl &>/dev/null; then
        err "openssl not found. Install OpenSSL to continue."
        exit 1
    fi

    # Verify openssl supports Ed25519
    if ! openssl genpkey -algorithm ed25519 -out /dev/null 2>/dev/null; then
        err "openssl does not support Ed25519. Upgrade to OpenSSL 1.1.1+."
        exit 1
    fi

    if ! command -v ssh &>/dev/null; then
        err "ssh not found. Install an SSH client to continue."
        exit 1
    fi

    if ! command -v scp &>/dev/null; then
        err "scp not found. Install an SCP client to continue."
        exit 1
    fi

    if ! command -v xxd &>/dev/null; then
        err "xxd not found. Install vim or xxd to continue."
        exit 1
    fi
}

# ── Key generation ──────────────────────────────────────────────────

generate_keypair() {
    local priv_key="${OUTPUT_DIR}/build-key.pem"
    local pub_key="${OUTPUT_DIR}/build-key.pub"

    # Safety check: do not overwrite existing private key
    if [[ -f "${priv_key}" ]]; then
        err "Private key already exists at ${priv_key}"
        err "Remove it first or use --deploy-only to re-deploy the public key."
        exit 1
    fi

    mkdir -p "${OUTPUT_DIR}"

    log "Generating Ed25519 keypair..."

    # Generate Ed25519 private key (PEM/PKCS8 format)
    openssl genpkey -algorithm ed25519 -out "${priv_key}" 2>/dev/null

    # Extract the raw 32-byte public key.
    #
    # openssl pkey -pubout produces a PEM-encoded SubjectPublicKeyInfo (SPKI).
    # For Ed25519, the DER structure is:
    #   30 2a                          -- SEQUENCE (42 bytes)
    #     30 05                        -- SEQUENCE (5 bytes)
    #       06 03 2b6570              -- OID 1.3.101.112 (Ed25519)
    #     03 21 00                    -- BIT STRING (33 bytes, 0 unused bits)
    #       <32 bytes raw public key>
    #
    # Total DER = 44 bytes, raw key = last 32 bytes.
    local der_pub
    der_pub=$(openssl pkey -in "${priv_key}" -pubout -outform DER 2>/dev/null | od -An -tx1 -v | tr -d ' \n')

    # DER is 44 bytes (88 hex chars). Raw key is the last 32 bytes (64 hex chars).
    if [[ ${#der_pub} -ne 88 ]]; then
        err "Unexpected DER public key length: ${#der_pub} hex chars (expected 88)."
        err "OpenSSL version may not be compatible."
        rm -f "${priv_key}"
        exit 1
    fi

    local raw_hex="${der_pub:24}"  # skip 12-byte SPKI header = 24 hex chars

    # Write raw 32-byte public key as binary
    printf '%s' "${raw_hex}" | xxd -r -p > "${pub_key}"

    # Verify file size
    local pub_size
    pub_size=$(wc -c < "${pub_key}" | tr -d ' ')
    if [[ "${pub_size}" -ne 32 ]]; then
        err "Public key file is ${pub_size} bytes, expected 32."
        rm -f "${priv_key}" "${pub_key}"
        exit 1
    fi

    # Set permissions
    chmod 0400 "${priv_key}"
    chmod 0444 "${pub_key}"

    log "Private key: ${priv_key} (mode 0400 -- keep secret)"
    log "Public key:  ${pub_key} (32 bytes raw Ed25519)"

    # Print public key fingerprint (hex) for visual verification
    local fingerprint
    fingerprint=$(od -An -tx1 -v "${pub_key}" | tr -d ' \n')
    info "Public key hex: ${fingerprint}"
}

# ── Deploy to Pi ────────────────────────────────────────────────────

deploy_key() {
    local pub_key="${OUTPUT_DIR}/build-key.pub"

    if [[ ! -f "${pub_key}" ]]; then
        err "Public key not found at ${pub_key}"
        err "Run without --deploy-only to generate a keypair first."
        exit 1
    fi

    local pub_size
    pub_size=$(wc -c < "${pub_key}" | tr -d ' ')
    if [[ "${pub_size}" -ne 32 ]]; then
        err "Public key is ${pub_size} bytes, expected 32. File may be corrupted."
        exit 1
    fi

    log "Deploying public key to ${PI_USER}@${PI_HOST}:${REMOTE_KEY_PATH} ..."

    # Copy to Pi (via /tmp to handle sudo)
    scp -o ConnectTimeout=10 \
        -o StrictHostKeyChecking=accept-new \
        "${pub_key}" "${PI_USER}@${PI_HOST}:/tmp/build-key.pub"

    # Move into place with correct ownership and permissions
    ssh -o ConnectTimeout=10 \
        -o StrictHostKeyChecking=accept-new \
        "${PI_USER}@${PI_HOST}" \
        "sudo mv /tmp/build-key.pub ${REMOTE_KEY_PATH} && sudo chmod 0444 ${REMOTE_KEY_PATH} && sudo chown root:root ${REMOTE_KEY_PATH}"

    log "Key deployed to ${REMOTE_KEY_PATH}"

    # Verify deployment
    log "Verifying deployment..."
    local remote_size
    remote_size=$(ssh -o ConnectTimeout=10 \
        -o StrictHostKeyChecking=accept-new \
        "${PI_USER}@${PI_HOST}" \
        "wc -c < ${REMOTE_KEY_PATH}" | tr -d ' \r')

    if [[ "${remote_size}" -eq 32 ]]; then
        log "Verification PASSED: ${REMOTE_KEY_PATH} is 32 bytes on Pi"
    else
        err "Verification FAILED: remote file is ${remote_size} bytes, expected 32"
        exit 1
    fi

    # Print remote file info
    ssh -o ConnectTimeout=10 \
        -o StrictHostKeyChecking=accept-new \
        "${PI_USER}@${PI_HOST}" \
        "ls -la ${REMOTE_KEY_PATH}"

    info ""
    info "Build key provisioned. The cognitum-agent will now require"
    info "signed firmware images (X-Signature header) for OTA updates."
    info ""
    info "To sign firmware: ./scripts/cognitum/sign-firmware.sh <binary>"
}

# ── Main ────────────────────────────────────────────────────────────

main() {
    check_prereqs

    if [[ "${DEPLOY_ONLY}" == true ]]; then
        log "Deploy-only mode: skipping key generation"
    else
        generate_keypair
    fi

    deploy_key

    log "Done."
}

main
