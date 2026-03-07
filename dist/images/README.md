# Release Images

Pre-built, sanitized SD card images for flashing new Cognitum Seed devices.

## Download

Images are too large for Git. Download from [Releases](https://github.com/cognitum-one/seed/releases).

## Available Versions

| Version | Date | Size (compressed) | Notes |
|---------|------|--------------------|-------|
| v1.1.0 | 2026-02-25 | 1.2 GB | Bearer auth, proof-gated vectors, seccomp, 63+ endpoints |
| v1.0.0 | 2026-02-23 | 1.1 GB | Initial release |

## Flashing

1. Download the `.img.gz` file
2. Open [Raspberry Pi Imager](https://www.raspberrypi.com/software/)
3. Choose **"Use custom"** → select the `.img.gz`
4. Select your MicroSD card
5. Click **Write**

## After Flashing

```bash
# Insert SD card into Pi Zero 2 W, plug USB into host
# Wait ~30 seconds for boot

ssh genesis@cognitum.local
sudo bash /opt/cognitum/scripts/first-boot.sh --hostname cognitum-01
sudo reboot

# Verify
curl -sk https://169.254.42.1:8443/api/v1/status
```

## Creating New Images

From a configured Pi:

```bash
PI_HOST=169.254.42.1 bash scripts/image/create-release-image.sh --version 1.2.0
```

## Sanitization

Release images are sanitized — the following are removed before imaging:

- Device UUID and Ed25519 keypair
- TLS certificate and private key
- WiFi credentials
- Paired client tokens
- Vector store data
- SSH authorized_keys
- Bash history
- DVFS profiles
- Journal logs
- apt cache
