# Cognitum Seed Release Image Guide

## Overview

This guide covers creating a **clean, production-ready** SD card image for the
Cognitum Seed appliance (Pi Zero 2 W). The image is sanitized of all
device-specific data (keys, WiFi, vector store, history) and ready to flash
onto any 8 GB+ SD card for shipping or distribution.

## Quick Start

```bash
# From Windows Git Bash (USB cable connected to Pi):
PI_HOST=169.254.42.1 bash scripts/cognitum/create-release-image.sh --version 1.1.0

# Or with mDNS:
bash scripts/cognitum/create-release-image.sh --version 1.1.0
```

## What Gets Sanitized

The script removes all device-specific data before imaging, then **restores**
your Pi to its running state afterward. You lose nothing.

| Data | Removed from image | Restored on your Pi |
|------|--------------------|---------------------|
| Device UUID | Yes | Yes |
| Ed25519 keypair | Yes | Yes |
| TLS certificate & key | Yes | Yes |
| Paired client tokens | Yes | Yes |
| RVF vector store | Yes | No (wiped) |
| WiFi credentials (NM) | Yes | Yes |
| SSH `authorized_keys` | Yes | Yes |
| Bash history | Yes | Yes |
| DVFS/silicon profiles | Yes | Yes |
| Journal logs | Truncated | N/A |
| apt cache | Cleaned | N/A |

## Image Directory Structure

```
dist/images/
  v1.0.0/
    cognitum-seed-v1.0.0.img.gz     # Image file
    cognitum-seed-v1.0.0.img.gz.sha256
    RELEASE.txt                       # Manifest
  v1.1.0/
    cognitum-seed-v1.1.0.img.gz
    cognitum-seed-v1.1.0.img.gz.sha256
    RELEASE.txt
  backups/
    cognitum-seed-backup-*.img.gz    # Raw backups (not sanitized)
```

## Flashing a New Device

### Option A: Raspberry Pi Imager (recommended)

1. Download and install [Raspberry Pi Imager](https://www.raspberrypi.com/software/)
2. Select **"Use custom"** and pick `cognitum-seed-vX.Y.Z.img.gz`
3. **Do NOT** set hostname, WiFi, or SSH in the Imager settings — the image
   handles all of this
4. Flash to an 8 GB+ microSD card
5. Insert into Pi Zero 2 W and boot

### Option B: Command line (Linux/macOS)

```bash
gunzip -c cognitum-seed-v1.1.0.img.gz | sudo dd of=/dev/sdX bs=4M status=progress
sync
```

### Option C: Command line (Windows)

Use [balenaEtcher](https://etcher.balena.io/) or:
```powershell
# In WSL:
gunzip -c cognitum-seed-v1.1.0.img.gz | sudo dd of=/dev/sdX bs=4M status=progress
```

## First Boot Setup

After flashing and booting the new Pi:

### 1. Connect via USB

Plug the Pi into your computer via the USB **data** port (not power). Wait
~30 seconds for it to appear as a USB Ethernet adapter.

### 2. SSH in

```bash
ssh genesis@169.254.42.1
# or
ssh genesis@cognitum.local
```

**Note:** The default password is the one set during initial OS install.
The image ships with no SSH authorized_keys — you must know the password
or use Raspberry Pi Connect.

### 3. Run first-boot identity reset

```bash
sudo bash /opt/cognitum/scripts/first-boot.sh
# Or with a custom hostname:
sudo bash /opt/cognitum/scripts/first-boot.sh --hostname cognitum-02
```

This generates:
- New device UUID
- New Ed25519 keypair
- New TLS certificate (SAN: hostname.local, 169.254.42.1)
- Fresh empty RVF vector store
- New machine ID (for unique mDNS)
- New SSH host keys

### 4. Add your SSH key

```bash
# On the Pi (still in the SSH session):
echo "ssh-ed25519 AAAA... you@host" >> ~/.ssh/authorized_keys
chmod 600 ~/.ssh/authorized_keys
```

### 5. Set up WiFi (optional)

```bash
sudo nmcli device wifi connect "MyNetwork" password "MyPassword"
```

### 6. Reboot

```bash
sudo reboot
```

### 7. Verify

After reboot (~30 seconds):

```bash
curl -sk https://169.254.42.1:8443/api/v1/status
```

Expected response:
```json
{
  "device_id": "<new-uuid>",
  "paired": false,
  "total_vectors": 0,
  "uptime_secs": 12,
  ...
}
```

## Batch Provisioning

For multiple devices:

```bash
# Flash N SD cards with the same image, then for each:
for i in $(seq 1 $N); do
    HOST="cognitum-$(printf '%02d' $i)"
    ssh genesis@${HOST}.local \
        "sudo bash /opt/cognitum/scripts/first-boot.sh --hostname ${HOST} && sudo reboot"
done
```

Time per device: ~6 minutes (5 min flash + 30s boot + 5s first-boot + 30s reboot).

## Validating an Image

Before shipping, validate the image:

```bash
bash scripts/cognitum/validate-image.sh dist/images/v1.1.0/cognitum-seed-v1.1.0.img.gz
```

Checks: gzip integrity, partition table, boot config, cognitum-agent binary,
systemd service, first-boot script, USB keepalive service, TLS cert.

## Script Reference

| Script | Location | Purpose |
|--------|----------|---------|
| `create-release-image.sh` | `scripts/cognitum/` | Create sanitized release image |
| `create-image.sh` | `scripts/cognitum/` | Create raw backup image (not sanitized) |
| `validate-image.sh` | `scripts/cognitum/` | QEMU-based image validation |
| `first-boot.sh` | `scripts/cognitum/` | Identity reset on new device |
| `install.sh` | `scripts/cognitum/` | Full installer (for fresh OS) |

## Security Notes

- The image contains **no secrets**: no keys, no WiFi, no tokens, no store data
- SSH access requires knowing the OS password or using Raspberry Pi Connect
- `first-boot.sh` generates all cryptographic material on-device using `/dev/urandom`
- The image includes the `seccomp` sandbox — syscall filtering is active from first boot
- Bearer token auth (ADR-048) is active — pairing requires physical USB presence

## Troubleshooting

### "Permission denied" on SSH after flashing
The image ships with empty `authorized_keys`. Use the OS password to log in,
then add your SSH key.

### Pi not appearing as USB Ethernet
Wait 30+ seconds after boot. Check that you used the **data** USB port (the
one closer to the HDMI port on Pi Zero 2 W), not the power-only port.

### mDNS not resolving
Use the IP directly: `ssh genesis@169.254.42.1`. If that fails, check that
your USB Ethernet adapter has a `169.254.x.x` address assigned.

### Image too large
The image is a full SD card dump. For smaller images, consider PiShrink:
```bash
wget https://raw.githubusercontent.com/Drewsif/PiShrink/master/pishrink.sh
gunzip cognitum-seed-v1.1.0.img.gz
sudo bash pishrink.sh cognitum-seed-v1.1.0.img
gzip -1 cognitum-seed-v1.1.0.img
```
