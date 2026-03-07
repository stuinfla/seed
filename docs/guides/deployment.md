# Cognitum Seed — Deployment Guide

## Prerequisites

- Raspberry Pi Zero 2 W
- MicroSD card (16 GB+ recommended, Class 10)
- USB data cable (Micro-USB to USB-A, **must be data-capable**)
- Host computer (Windows 11, macOS 12+, or Linux)

## Option 1: Flash Pre-Built Image (Recommended)

### Download

Release images are available at:
- `dist/images/v1.1.0/cognitum-seed-v1.1.0.img.gz` (latest)
- SHA-256: see `cognitum-seed-v1.1.0.img.gz.sha256`

### Flash

1. Download [Raspberry Pi Imager](https://www.raspberrypi.com/software/)
2. Select **"Use custom"** → choose the `.img.gz` file
3. Select your MicroSD card as target
4. Click **Write**
5. Insert SD card into Pi Zero 2 W

### First Boot

1. Plug the Pi into your computer via USB (use the USB port, not PWR)
2. Wait ~30 seconds for boot
3. SSH in:

```bash
ssh genesis@cognitum.local
# If mDNS fails, try: ssh genesis@169.254.42.1
```

4. Generate unique identity:

```bash
sudo bash /opt/cognitum/scripts/first-boot.sh --hostname cognitum-01
sudo reboot
```

5. Verify:

```bash
curl -sk https://169.254.42.1:8443/api/v1/status
```

Each device gets its own UUID, Ed25519 keypair, and TLS certificate.

## Option 2: Build from Source

### Native Build (development)

```bash
cargo build -p cognitum-agent
cargo run -p cognitum-agent -- --virtual --no-tls --bind 127.0.0.1 --port 18443
```

### Cross-Compile for Pi Zero

**Docker (recommended):**

```bash
docker run --rm -v "$(pwd):/project" -w /project/src/cognitum-agent \
  rustlang/rust:nightly bash -c \
  "rustup target add arm-unknown-linux-gnueabihf && \
   apt-get update -qq && apt-get install -y -qq gcc-arm-linux-gnueabihf > /dev/null 2>&1 && \
   CARGO_TARGET_ARM_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc \
   cargo build --release --target arm-unknown-linux-gnueabihf"
```

**Using `cross`:**

```bash
cargo install cross
cross build --release -p cognitum-agent --target arm-unknown-linux-gnueabihf
```

### Deploy to Pi

```bash
ssh genesis@cognitum.local "sudo systemctl stop cognitum-agent"
scp target/arm-unknown-linux-gnueabihf/release/cognitum-agent genesis@cognitum.local:~/
ssh genesis@cognitum.local "sudo cp ~/cognitum-agent /opt/cognitum/cognitum-agent && \
  sudo chmod 755 /opt/cognitum/cognitum-agent && \
  sudo systemctl start cognitum-agent"
```

## Option 3: Full Install on Fresh Raspbian

```bash
# Copy install scripts to Pi
ssh genesis@cognitum.local "mkdir -p ~/cognitum-setup"
scp scripts/deploy/* genesis@cognitum.local:~/cognitum-setup/

# Run installer
ssh genesis@cognitum.local "sudo bash ~/cognitum-setup/install.sh"

# Reboot to activate USB gadget
ssh genesis@cognitum.local "sudo reboot"
```

The installer:
1. Verifies Pi Zero 2 W hardware
2. Enables USB OTG (`dtoverlay=dwc2`)
3. Loads kernel modules (`dwc2`, `libcomposite`)
4. Installs packages (`dosfstools`, `avahi-daemon`, `iptables`)
5. Generates device identity (UUID, Ed25519 keypair)
6. Generates self-signed TLS certificate
7. Builds 16 MB FAT32 USB gadget image
8. Configures USB composite gadget (mass_storage + NCM + RNDIS)
9. Configures network (static IP 169.254.42.1, mDNS, firewall)
10. Installs and enables `cognitum-agent` systemd service

## Creating Release Images

To create a sanitized image from a configured Pi:

```bash
PI_HOST=169.254.42.1 bash scripts/image/create-release-image.sh --version 1.2.0
```

This sanitizes the device (removes identity, keys, WiFi creds, data), creates a compressed image, then restores the device state. Output: `dist/images/v1.2.0/`.

See [Release Image Guide](cognitum-release-image.md) for details.

## Wi-Fi Setup (Optional)

```bash
ssh genesis@cognitum.local
sudo nmcli device wifi connect "YourNetwork" password "YourPassword"
```

## QEMU Development

Test without hardware:

```bash
# Boot in virt mode (full networking)
bash scripts/qemu/boot.sh virt

# Test endpoints
bash scripts/qemu/test-endpoints.sh --base-url https://localhost:18443

# Benchmark
bash scripts/qemu/benchmark.sh --host localhost --port 18443
```

## Troubleshooting

| Problem | Solution |
|---------|----------|
| Can't connect via USB | Try a different cable — many are charge-only |
| HTTPS fails | TLS cert missing. Regenerate: `sudo openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -keyout /var/lib/cognitum/tls/key.pem -out /var/lib/cognitum/tls/cert.pem -days 3650 -nodes -subj '/CN=cognitum.local'` then restart |
| mDNS not resolving | Use IP directly: `169.254.42.1` |
| Factory reset | `sudo rm -rf /var/lib/cognitum/rvf-store/* /var/lib/cognitum/tls/* /var/lib/cognitum/device-id && sudo bash /opt/cognitum/scripts/first-boot.sh && sudo reboot` |
