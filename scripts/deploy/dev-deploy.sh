#!/bin/bash
# Cognitum Seed -- Dev Deploy Script
# Fast edit-deploy-test cycle for Pi Zero 2 W development
#
# Usage:
#   ./scripts/cognitum/dev-deploy.sh [PI_HOST] [OPTIONS]
#
# Examples:
#   ./scripts/cognitum/dev-deploy.sh                    # Auto-discover via USB
#   ./scripts/cognitum/dev-deploy.sh 169.254.42.1       # Explicit IP
#   ./scripts/cognitum/dev-deploy.sh pi-zero.local      # mDNS hostname
#   ./scripts/cognitum/dev-deploy.sh --setup            # First-time Pi setup
#   ./scripts/cognitum/dev-deploy.sh --test             # Deploy + run validation
#   ./scripts/cognitum/dev-deploy.sh --bench            # Deploy + run benchmarks
#   ./scripts/cognitum/dev-deploy.sh --cross-compile    # Build ARM binary locally
#
# Requires: ssh, scp (or rsync)

set -euo pipefail

# ---------------------------------------------------------------------------
# Configuration
# ---------------------------------------------------------------------------

PI_USER="${PI_USER:-pi}"
PI_HOST="${1:-}"
PI_SSH_PORT="${PI_SSH_PORT:-22}"
REMOTE_DIR="/opt/cognitum"
REMOTE_DATA="/var/lib/cognitum"
LOCAL_SCRIPTS="scripts/cognitum"
LOCAL_CONFIG="config/cognitum"
LOCAL_PI_BOOT="config/pi-zero-boot"

# ARM cross-compilation target for Pi Zero 2 W (64-bit)
ARM_TARGET="aarch64-unknown-linux-gnu"
# Fallback for 32-bit Raspbian
ARM_TARGET_32="armv7-unknown-linux-gnueabihf"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

# ---------------------------------------------------------------------------
# Color output
# ---------------------------------------------------------------------------

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

log()  { printf "${GREEN}[dev-deploy]${NC} %s\n" "$*"; }
warn() { printf "${YELLOW}[dev-deploy]${NC} WARNING: %s\n" "$*" >&2; }
err()  { printf "${RED}[dev-deploy]${NC} ERROR: %s\n" "$*" >&2; }
info() { printf "${CYAN}[dev-deploy]${NC} %s\n" "$*"; }

# ---------------------------------------------------------------------------
# Auto-discover Pi via USB Ethernet
# ---------------------------------------------------------------------------

discover_pi() {
    if [[ -n "${PI_HOST}" ]] && [[ "${PI_HOST}" != --* ]]; then
        return 0
    fi

    log "Auto-discovering Pi Zero over USB Ethernet..."

    # Try link-local address first (set by setup-network.sh)
    local candidates=(
        "169.254.42.1"
        "cognitum.local"
        "raspberrypi.local"
    )

    for host in "${candidates[@]}"; do
        if ping -c 1 -W 2 "${host}" &>/dev/null; then
            PI_HOST="${host}"
            log "Found Pi at ${PI_HOST}"
            return 0
        fi
    done

    # Try mDNS/Avahi discovery
    if command -v avahi-browse &>/dev/null; then
        local mdns_host
        mdns_host=$(avahi-browse -rpt _cognitum._tcp 2>/dev/null | grep "^=" | head -1 | cut -d';' -f8 || true)
        if [[ -n "${mdns_host}" ]]; then
            PI_HOST="${mdns_host}"
            log "Found Pi via mDNS at ${PI_HOST}"
            return 0
        fi
    fi

    # Try Windows mDNS (dns-sd)
    if command -v dns-sd &>/dev/null; then
        warn "dns-sd discovery not automated -- trying default 169.254.42.1"
        PI_HOST="169.254.42.1"
        return 0
    fi

    err "Could not auto-discover Pi Zero."
    err "Connect via USB-C and specify IP: $0 <PI_IP>"
    err "Or set PI_HOST environment variable."
    exit 1
}

# ---------------------------------------------------------------------------
# SSH helper
# ---------------------------------------------------------------------------

pi_ssh() {
    ssh -o ConnectTimeout=5 \
        -o StrictHostKeyChecking=accept-new \
        -p "${PI_SSH_PORT}" \
        "${PI_USER}@${PI_HOST}" "$@"
}

pi_scp() {
    scp -o ConnectTimeout=5 \
        -o StrictHostKeyChecking=accept-new \
        -P "${PI_SSH_PORT}" \
        "$@"
}

# ---------------------------------------------------------------------------
# Commands
# ---------------------------------------------------------------------------

cmd_setup() {
    log "=== First-time Pi Zero setup ==="
    info "This will install all Cognitum scripts and configure USB gadget mode."

    # Copy install script and run it
    log "Uploading installer..."
    pi_scp "${PROJECT_ROOT}/${LOCAL_SCRIPTS}/install.sh" "${PI_USER}@${PI_HOST}:~/install.sh"
    log "Running installer (this may take a few minutes)..."
    pi_ssh "chmod +x ~/install.sh && sudo ~/install.sh"
    log "Setup complete. The Pi will configure USB gadget on next boot."
    info "Reboot the Pi: ssh ${PI_USER}@${PI_HOST} 'sudo reboot'"
}

cmd_deploy_scripts() {
    log "=== Deploying scripts to Pi ==="

    # Create temp staging dir on Pi
    pi_ssh "sudo mkdir -p ${REMOTE_DIR}/scripts ${REMOTE_DIR}/config"

    # Upload all cognitum scripts
    log "Uploading cognitum scripts..."
    for script in "${PROJECT_ROOT}/${LOCAL_SCRIPTS}"/*.sh; do
        [[ -f "${script}" ]] || continue
        local fname
        fname="$(basename "${script}")"
        pi_scp "${script}" "${PI_USER}@${PI_HOST}:/tmp/${fname}"
        pi_ssh "sudo mv /tmp/${fname} ${REMOTE_DIR}/scripts/${fname} && sudo chmod +x ${REMOTE_DIR}/scripts/${fname}"
        info "  -> ${fname}"
    done

    # Upload service file
    if [[ -f "${PROJECT_ROOT}/${LOCAL_SCRIPTS}/cognitum-agent.service" ]]; then
        log "Uploading systemd service..."
        pi_scp "${PROJECT_ROOT}/${LOCAL_SCRIPTS}/cognitum-agent.service" "${PI_USER}@${PI_HOST}:/tmp/cognitum-agent.service"
        pi_ssh "sudo mv /tmp/cognitum-agent.service /etc/systemd/system/cognitum-agent.service && sudo systemctl daemon-reload"
    fi

    # Upload config files
    if [[ -d "${PROJECT_ROOT}/${LOCAL_CONFIG}" ]]; then
        log "Uploading config files..."
        for cfg in "${PROJECT_ROOT}/${LOCAL_CONFIG}"/*; do
            [[ -f "${cfg}" ]] || continue
            local fname
            fname="$(basename "${cfg}")"
            pi_scp "${cfg}" "${PI_USER}@${PI_HOST}:/tmp/${fname}"
            pi_ssh "sudo mv /tmp/${fname} ${REMOTE_DIR}/config/${fname}"
            info "  -> ${fname}"
        done
    fi

    log "Scripts deployed successfully."
}

cmd_restart_service() {
    log "Restarting cognitum-agent service..."
    pi_ssh "sudo systemctl restart cognitum-agent 2>/dev/null || echo 'Service not yet installed'"
    pi_ssh "sudo systemctl status cognitum-agent --no-pager 2>/dev/null || true"
}

cmd_status() {
    log "=== Pi Zero Status ==="
    info "Host: ${PI_HOST}"
    echo ""

    pi_ssh "
        echo '--- System ---'
        uname -a
        echo ''
        echo '--- Memory ---'
        free -h
        echo ''
        echo '--- Disk ---'
        df -h /
        echo ''
        echo '--- USB Gadget ---'
        ls /sys/kernel/config/usb_gadget/ 2>/dev/null || echo 'No USB gadget configured'
        echo ''
        echo '--- Cognitum Service ---'
        systemctl is-active cognitum-agent 2>/dev/null || echo 'Service not installed'
        echo ''
        echo '--- RVF Store ---'
        ls -lh ${REMOTE_DATA}/rvf-store/ 2>/dev/null || echo 'No RVF store yet'
        echo ''
        echo '--- Device Identity ---'
        if [ -f ${REMOTE_DATA}/device-id ]; then
            cat ${REMOTE_DATA}/device-id
        else
            echo 'No device identity (run setup first)'
        fi
        echo ''
        echo '--- Temperature ---'
        vcgencmd measure_temp 2>/dev/null || echo 'N/A'
    "
}

cmd_validate() {
    log "=== Running validation suite on Pi ==="

    # Check USB gadget
    info "Checking USB gadget configuration..."
    pi_ssh "
        if [ -d /sys/kernel/config/usb_gadget/cognitum ]; then
            echo 'PASS: USB gadget configured'
            echo '  Functions:'
            ls /sys/kernel/config/usb_gadget/cognitum/functions/ 2>/dev/null
        else
            echo 'FAIL: USB gadget not configured'
        fi
    "

    # Check network
    info "Checking USB Ethernet interface..."
    pi_ssh "
        if ip addr show usb0 &>/dev/null; then
            echo 'PASS: usb0 interface exists'
            ip -4 addr show usb0 | grep inet
        else
            echo 'WARN: usb0 not found (normal if not in gadget mode)'
        fi
    "

    # Check device identity
    info "Checking device identity..."
    pi_ssh "
        if [ -f ${REMOTE_DATA}/device-key.pub ]; then
            echo 'PASS: Device keypair exists'
            echo '  Public key:' \$(head -c 44 ${REMOTE_DATA}/device-key.pub)...
        else
            echo 'FAIL: No device keypair'
        fi
    "

    # Check RVF store
    info "Checking RVF store..."
    pi_ssh "
        if [ -d ${REMOTE_DATA}/rvf-store ]; then
            echo 'PASS: RVF store directory exists'
            echo '  Files:' \$(ls ${REMOTE_DATA}/rvf-store/ | wc -l)
            echo '  Size:' \$(du -sh ${REMOTE_DATA}/rvf-store/ | cut -f1)
        else
            echo 'INFO: RVF store not yet created (will be created on first use)'
        fi
    "

    # Check systemd service
    info "Checking cognitum-agent service..."
    pi_ssh "
        if systemctl is-enabled cognitum-agent &>/dev/null; then
            echo 'PASS: Service enabled'
            systemctl is-active cognitum-agent && echo '  Status: running' || echo '  Status: stopped'
        else
            echo 'INFO: Service not yet enabled'
        fi
    "

    # Check TLS
    info "Checking TLS certificates..."
    pi_ssh "
        if [ -f ${REMOTE_DATA}/tls/cert.pem ]; then
            echo 'PASS: TLS certificate exists'
            openssl x509 -in ${REMOTE_DATA}/tls/cert.pem -noout -subject -dates 2>/dev/null || echo '  (openssl not available)'
        else
            echo 'INFO: No TLS cert yet (will be generated on setup)'
        fi
    "

    log "Validation complete."
}

cmd_bench() {
    log "=== Running performance benchmarks on Pi ==="

    pi_ssh "
        echo '--- CPU Info ---'
        lscpu 2>/dev/null || cat /proc/cpuinfo | head -20
        echo ''
        echo '--- Memory bandwidth (dd) ---'
        dd if=/dev/zero of=/tmp/bench_test bs=1M count=64 oflag=dsync 2>&1 | tail -1
        rm -f /tmp/bench_test
        echo ''
        echo '--- Disk I/O (sequential write) ---'
        dd if=/dev/zero of=/tmp/disk_bench bs=4K count=4096 oflag=dsync 2>&1 | tail -1
        rm -f /tmp/disk_bench
        echo ''
        echo '--- Temperature under load ---'
        vcgencmd measure_temp 2>/dev/null || echo 'N/A'
        echo ''
        echo '--- Network latency to host ---'
        ping -c 5 169.254.42.2 2>/dev/null || echo 'Host not reachable via USB Ethernet'
    "

    log "Benchmark complete."
}

cmd_logs() {
    log "=== Cognitum agent logs ==="
    pi_ssh "sudo journalctl -u cognitum-agent -n 50 --no-pager 2>/dev/null || echo 'No logs available'"
}

cmd_cross_compile() {
    log "=== Cross-compiling for Pi Zero 2 W (aarch64) ==="

    cd "${PROJECT_ROOT}"

    # Check for cross-compilation toolchain
    if ! rustup target list --installed | grep -q "${ARM_TARGET}"; then
        log "Installing Rust target ${ARM_TARGET}..."
        rustup target add "${ARM_TARGET}"
    fi

    # Check for linker
    if ! command -v aarch64-linux-gnu-gcc &>/dev/null; then
        warn "aarch64-linux-gnu-gcc not found."
        warn "Install cross-compilation toolchain:"
        warn "  Ubuntu/Debian: sudo apt install gcc-aarch64-linux-gnu"
        warn "  Windows (WSL): sudo apt install gcc-aarch64-linux-gnu"
        warn "  macOS: brew install aarch64-elf-gcc"
        warn ""
        warn "Alternatively, use 'cross' tool: cargo install cross"
        warn "  Then: cross build --target ${ARM_TARGET} --features rvf --release"
        exit 1
    fi

    log "Building for ${ARM_TARGET}..."
    cargo build --target "${ARM_TARGET}" --features rvf --release

    local binary="target/${ARM_TARGET}/release/ruvector-memopt"
    if [[ -f "${binary}" ]]; then
        log "Binary built: ${binary}"
        log "Size: $(du -sh "${binary}" | cut -f1)"

        if [[ -n "${PI_HOST}" ]] && [[ "${PI_HOST}" != --* ]]; then
            log "Deploying binary to Pi..."
            pi_scp "${binary}" "${PI_USER}@${PI_HOST}:/tmp/ruvector-memopt"
            pi_ssh "sudo mv /tmp/ruvector-memopt ${REMOTE_DIR}/bin/ruvector-memopt && sudo chmod +x ${REMOTE_DIR}/bin/ruvector-memopt"
            log "Binary deployed to ${REMOTE_DIR}/bin/ruvector-memopt"
        fi
    else
        err "Binary not found at ${binary}"
        exit 1
    fi
}

# ---------------------------------------------------------------------------
# Usage
# ---------------------------------------------------------------------------

usage() {
    cat <<USAGE
Cognitum Seed -- Dev Deploy Script

Usage: $0 [PI_HOST] [COMMAND]

Commands:
  (default)        Deploy scripts + restart service
  --setup          First-time Pi setup (runs install.sh)
  --status         Show Pi system status
  --test           Deploy + run validation suite
  --bench          Deploy + run performance benchmarks
  --logs           Show cognitum-agent service logs
  --cross-compile  Cross-compile Rust binary for ARM64
  --help           Show this help

Environment:
  PI_USER          SSH user (default: pi)
  PI_HOST          Pi hostname/IP (auto-discovers if not set)
  PI_SSH_PORT      SSH port (default: 22)

Examples:
  $0                          # Auto-discover + deploy
  $0 169.254.42.1             # Deploy to specific IP
  $0 169.254.42.1 --test      # Deploy + validate
  $0 --cross-compile          # Build ARM64 binary
  PI_USER=admin $0 --setup    # Setup with custom user
USAGE
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    cd "${PROJECT_ROOT}"

    # Parse args
    local command="deploy"
    for arg in "$@"; do
        case "${arg}" in
            --setup)         command="setup" ;;
            --status)        command="status" ;;
            --test)          command="test" ;;
            --bench)         command="bench" ;;
            --logs)          command="logs" ;;
            --cross-compile) command="cross-compile" ;;
            --help|-h)       usage; exit 0 ;;
            --*)             err "Unknown option: ${arg}"; usage; exit 1 ;;
        esac
    done

    # Cross-compile doesn't need Pi connection
    if [[ "${command}" == "cross-compile" ]]; then
        discover_pi 2>/dev/null || true
        cmd_cross_compile
        exit 0
    fi

    # All other commands need Pi connection
    discover_pi

    log "Connecting to Pi at ${PI_HOST}..."
    if ! pi_ssh "echo 'Connected'" &>/dev/null; then
        err "Cannot SSH to ${PI_USER}@${PI_HOST}:${PI_SSH_PORT}"
        err "Ensure SSH is enabled and the Pi is reachable."
        exit 1
    fi

    case "${command}" in
        setup)
            cmd_setup
            ;;
        deploy)
            cmd_deploy_scripts
            cmd_restart_service
            ;;
        status)
            cmd_status
            ;;
        test)
            cmd_deploy_scripts
            cmd_restart_service
            cmd_validate
            ;;
        bench)
            cmd_deploy_scripts
            cmd_bench
            ;;
        logs)
            cmd_logs
            ;;
    esac
}

main "$@"
