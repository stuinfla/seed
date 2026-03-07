#!/usr/bin/env bash
# first-boot.sh — Run on each new Cognitum device after flashing the image
#
# Regenerates unique device identity so each clone has its own:
#   - Device UUID
#   - Ed25519 keypair
#   - TLS certificate
#   - RVF store (wiped to start fresh)
#   - Machine ID (for mDNS uniqueness)
#   - SSH host keys
#
# Usage (on the freshly flashed Pi):
#   sudo bash /opt/cognitum/scripts/first-boot.sh [--hostname cognitum-02]
#
# After running, reboot the device.

set -euo pipefail

HOSTNAME_ARG=""
while [[ $# -gt 0 ]]; do
    case $1 in
        --hostname)
            HOSTNAME_ARG="$2"
            shift 2
            ;;
        *)
            echo "Unknown option: $1"
            echo "Usage: sudo bash $0 [--hostname <name>]"
            exit 1
            ;;
    esac
done

if [[ $(id -u) -ne 0 ]]; then
    echo "ERROR: Must run as root (sudo)"
    exit 1
fi

echo "=== Cognitum First-Boot Identity Reset ==="
echo ""

# 1. Stop the service
echo "[1/8] Stopping cognitum-agent..."
systemctl stop cognitum-agent 2>/dev/null || true

# 2. Generate new device UUID
echo "[2/8] Generating new device UUID..."
NEW_UUID=$(cat /proc/sys/kernel/random/uuid)
echo "${NEW_UUID}" > /var/lib/cognitum/device-id
chmod 644 /var/lib/cognitum/device-id
echo "  Device ID: ${NEW_UUID}"

# 3. Generate new Ed25519 keypair
echo "[3/8] Generating new Ed25519 keypair..."
rm -f /var/lib/cognitum/device-key /var/lib/cognitum/device-key.pub

# Use openssl if available, otherwise ssh-keygen
if command -v openssl &>/dev/null; then
    openssl genpkey -algorithm Ed25519 -out /var/lib/cognitum/device-key 2>/dev/null
    openssl pkey -in /var/lib/cognitum/device-key -pubout -out /var/lib/cognitum/device-key.pub 2>/dev/null
else
    ssh-keygen -t ed25519 -f /var/lib/cognitum/device-key -N "" -q
fi
chmod 400 /var/lib/cognitum/device-key
chmod 644 /var/lib/cognitum/device-key.pub
echo "  Keypair generated"

# 4. Set hostname if requested
if [[ -n "${HOSTNAME_ARG}" ]]; then
    echo "[4/8] Setting hostname to '${HOSTNAME_ARG}'..."
    hostnamectl set-hostname "${HOSTNAME_ARG}" 2>/dev/null || echo "${HOSTNAME_ARG}" > /etc/hostname
    sed -i "s/127.0.1.1.*/127.0.1.1\t${HOSTNAME_ARG}/" /etc/hosts
    echo "  Hostname: ${HOSTNAME_ARG}"
else
    CURRENT_HOSTNAME=$(hostname)
    echo "[4/8] Keeping hostname '${CURRENT_HOSTNAME}'"
    echo "  (Use --hostname <name> to set a unique hostname for mDNS)"
fi

# 5. Generate new TLS certificate
echo "[5/8] Generating new self-signed TLS certificate..."
CERT_HOSTNAME="${HOSTNAME_ARG:-$(hostname)}"
mkdir -p /var/lib/cognitum/tls

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -keyout /var/lib/cognitum/tls/key.pem \
    -out /var/lib/cognitum/tls/cert.pem \
    -days 3650 -nodes \
    -subj "/CN=${CERT_HOSTNAME}.local" \
    -addext "subjectAltName=DNS:${CERT_HOSTNAME}.local,IP:169.254.42.1,IP:127.0.0.1" \
    2>/dev/null

chmod 400 /var/lib/cognitum/tls/key.pem
chmod 644 /var/lib/cognitum/tls/cert.pem
echo "  TLS cert generated for ${CERT_HOSTNAME}.local"

# 6. Wipe RVF store (start with clean vector database)
echo "[6/8] Wiping RVF store for fresh start..."
rm -rf /var/lib/cognitum/rvf-store/*
echo "  Store wiped"

# 7. Regenerate machine ID (ensures unique mDNS)
echo "[7/8] Regenerating machine ID..."
rm -f /etc/machine-id /var/lib/dbus/machine-id
systemd-machine-id-setup
echo "  Machine ID: $(cat /etc/machine-id)"

# 8. Regenerate SSH host keys
echo "[8/8] Regenerating SSH host keys..."
rm -f /etc/ssh/ssh_host_*
ssh-keygen -A -q
echo "  SSH host keys regenerated"

# Remove any saved DVFS/silicon profile (device-specific)
rm -f /var/lib/cognitum/dvfs-profile.json
rm -f /var/lib/cognitum/silicon-profile.json

# Clear paired clients (start fresh for new device owner)
rm -f /var/lib/cognitum/clients.json
rm -f /var/lib/cognitum/paired
echo "  Paired clients cleared"

# Clear SSH authorized_keys (new owner should add their own)
truncate -s 0 /home/genesis/.ssh/authorized_keys 2>/dev/null || true
echo "  SSH authorized_keys cleared (add your own key after reboot)"

echo ""
echo "=== First-boot complete ==="
echo "  Device ID:  ${NEW_UUID}"
echo "  Hostname:   ${HOSTNAME_ARG:-$(hostname)}"
echo "  TLS cert:   /var/lib/cognitum/tls/cert.pem"
echo "  RVF store:  wiped (ready for new data)"
echo ""
echo "IMPORTANT: Reboot now to apply all changes:"
echo "  sudo reboot"
echo ""
echo "After reboot, the device will be accessible at:"
echo "  ssh genesis@${HOSTNAME_ARG:-$(hostname)}.local"
echo "  https://169.254.42.1:8443/api/v1/status"
