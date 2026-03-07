# ADR-044: Cognitum Seed Image Cloning & Provisioning

| Field | Value |
|-------|-------|
| **Status** | Proposed |
| **Date** | 2026-02-22 |
| **Authors** | ruv, claude-flow |
| **Depends on** | ADR-038 (Cognitum Seed Appliance), ADR-043 (Structural-Thermal Overclock) |

## 1. Context

The Cognitum Seed appliance (ADR-038) requires a reliable, repeatable
process for cloning the fully-configured Pi Zero 2 W SD card image to
provision new devices at scale. Currently, each device must be manually
installed via `install.sh`, which takes ~20 minutes of interactive setup
per unit. A golden image approach reduces provisioning to: flash, boot,
run first-boot identity reset, reboot.

### 1.1 Requirements

| Req | Description | Priority |
|-----|-------------|----------|
| R1 | Compressed SD card image < 3 GB (from 14.6 GB card) | Must |
| R2 | Flashable via Raspberry Pi Imager, balenaEtcher, or dd | Must |
| R3 | Per-device identity regeneration (UUID, keys, TLS cert) | Must |
| R4 | Target any 8 GB+ SD card (auto-expand root partition) | Must |
| R5 | QEMU-based offline validation before physical deploy | Should |
| R6 | No secrets from source device leak to clones | Must |
| R7 | USB gadget sleep prevention (stable USB ethernet) | Must |
| R8 | Scriptable end-to-end (no GUI required) | Must |

### 1.2 Threat Model — Identity Leakage

Cloning a disk image copies ALL device-specific secrets:
- Device UUID (used for RVF witness chain, pairing)
- Ed25519 private key (device authentication)
- TLS private key (HTTPS endpoint)
- SSH host keys (host verification)
- Machine ID (mDNS uniqueness)
- RVF vector store (device-specific data)
- Silicon/DVFS profile (device-specific characterization)

**All of these MUST be regenerated on each new device.**

## 2. Decision

Implement a two-script cloning pipeline:

1. **`create-image.sh`** — Runs on the build host (Windows/Linux/macOS),
   streams a compressed SD card image from the running Pi over SSH.
2. **`first-boot.sh`** — Runs on each new device after flashing,
   regenerates all device-specific identity and secrets.

Additionally:
- **`validate-image.sh`** — QEMU-based offline validation of the image
  (boots the image in emulation, checks filesystem integrity).
- **USB sleep prevention** — systemd service + kernel parameter to keep
  USB gadget alive.

## 3. Image Creation Pipeline

### 3.1 `create-image.sh`

```
Host (Git Bash)                    Pi Zero 2 W
     │                                  │
     ├── SSH: test connectivity ──────►│
     ├── SSH: read card info ─────────►│ lsblk, df
     ├── SSH: stop cognitum-agent ────►│ systemctl stop
     ├── SSH: zero-fill free space ───►│ dd if=/dev/zero of=/tmp/zero.fill
     ├── SSH: dd | gzip ──────────────►│ dd if=/dev/mmcblk0 bs=4M | gzip -1
     │◄── compressed stream ───────────│
     ├── [write to .img.gz] ──────────►│
     ├── SSH: restart service ────────►│ systemctl start
     └── sha256sum ───────────────────►│
```

**Key parameters:**
- Block size: 4 MB (`bs=4M` for throughput on ARM)
- Compression: `gzip -1` (fast, Pi CPU-bound at higher levels)
- Zero-fill: fills free space with zeros before imaging for ~70% compression
- Output: `cognitum-seed-YYYYMMDD-HHMMSS.img.gz` + `.sha256` checksum

**Expected sizes:**
| SD Card | Used | Compressed Image |
|---------|------|-----------------|
| 16 GB | 3.8 GB | ~1.5-2.0 GB |
| 32 GB | 3.8 GB | ~1.5-2.0 GB |

### 3.2 `first-boot.sh`

Runs as root on each new device after flashing:

```
first-boot.sh [--hostname cognitum-02]
    │
    ├── Stop cognitum-agent
    ├── Generate new device UUID (/var/lib/cognitum/device-id)
    ├── Generate new Ed25519 keypair (/var/lib/cognitum/device-key)
    ├── Set hostname (optional, for mDNS uniqueness)
    ├── Generate new TLS certificate (SAN: hostname.local, 169.254.42.1)
    ├── Wipe RVF store (/var/lib/cognitum/rvf-store/*)
    ├── Regenerate machine ID (/etc/machine-id)
    ├── Regenerate SSH host keys (/etc/ssh/ssh_host_*)
    ├── Remove silicon/DVFS profiles (device-specific)
    └── Print new identity summary
```

**Identity regeneration checklist:**

| Asset | Path | Method |
|-------|------|--------|
| Device UUID | `/var/lib/cognitum/device-id` | `/proc/sys/kernel/random/uuid` |
| Ed25519 key | `/var/lib/cognitum/device-key` | `openssl genpkey -algorithm Ed25519` |
| Ed25519 pub | `/var/lib/cognitum/device-key.pub` | `openssl pkey -pubout` |
| TLS cert | `/var/lib/cognitum/tls/cert.pem` | `openssl req -x509` (P-256, 10yr) |
| TLS key | `/var/lib/cognitum/tls/key.pem` | Generated with cert |
| Machine ID | `/etc/machine-id` | `systemd-machine-id-setup` |
| SSH host keys | `/etc/ssh/ssh_host_*` | `ssh-keygen -A` |
| RVF store | `/var/lib/cognitum/rvf-store/*` | `rm -rf` |
| DVFS profile | `/var/lib/cognitum/dvfs-profile.json` | `rm -f` |
| Silicon profile | `/var/lib/cognitum/silicon-profile.json` | `rm -f` |

## 4. QEMU Validation

### 4.1 Approach

QEMU `versatilepb` machine emulates ARM926 — not a Pi Zero 2 W
(Cortex-A53), but sufficient for filesystem integrity validation:

1. Decompress image
2. Mount partitions via loop device (or QEMU direct boot)
3. Verify: partition table, filesystem integrity, key files present,
   service unit installed, binary executable
4. Optionally boot with initrd for smoke test

### 4.2 Validation Checks

| Check | Method | Pass Criteria |
|-------|--------|--------------|
| Partition table | `fdisk -l` on image | 2 partitions (boot vfat + root ext4) |
| Boot partition | Mount + ls | `cmdline.txt`, `config.txt` present |
| Root filesystem | `e2fsck` | Clean (no errors) |
| Cognitum binary | File check | `/opt/cognitum/cognitum-agent` exists, ELF ARM |
| Systemd service | File check | `/etc/systemd/system/cognitum-agent.service` |
| First-boot script | File check | `/opt/cognitum/scripts/first-boot.sh` executable |
| USB keepalive | File check | `cognitum-usb-keepalive.service` enabled |
| TLS cert | File check | `/var/lib/cognitum/tls/cert.pem` exists |
| Device identity | File check | `/var/lib/cognitum/device-id` exists |
| Kernel cmdline | Content check | `usbcore.autosuspend=-1` present |
| Network config | File check | Static IP 169.254.42.1 configured |

### 4.3 Windows Validation (without loop mount)

On Windows, QEMU cannot mount ext4 partitions natively. The validation
script uses `qemu-img` to inspect the image and `7z` or WSL to extract
files for checking.

## 5. USB Sleep Prevention

### 5.1 Problem

The Pi Zero 2 W's USB gadget (RNDIS ethernet) enters low-power mode,
causing the USB ethernet connection to drop. Windows loses the RNDIS
adapter, requiring Raspberry Pi Connect (WiFi wake) to re-establish.

### 5.2 Solution

Three-layer defense:

| Layer | Mechanism | Persistence |
|-------|-----------|-------------|
| Kernel | `usbcore.autosuspend=-1` in `/boot/firmware/cmdline.txt` | Permanent (survives reboot) |
| Systemd | `cognitum-usb-keepalive.service` sets `power/control=on` | Permanent (enabled service) |
| Systemd | `sleep.target`, `suspend.target`, `hibernate.target` masked | Permanent |

The keepalive service runs at boot (`After=network.target`) and:
1. Sets all USB device `power/control` to `on`
2. Brings `usb0` interface UP
3. Disables WiFi power save (`iwconfig wlan0 power off`)

## 6. Provisioning Workflow

### 6.1 Single Device

```bash
# 1. Create image (one-time, from build host)
bash scripts/cognitum/create-image.sh ~/images

# 2. Flash SD card (Raspberry Pi Imager or dd)
# Select "Use custom" → cognitum-seed-*.img.gz

# 3. Boot new Pi, SSH in
ssh genesis@cognitum.local

# 4. Reset identity
sudo bash /opt/cognitum/scripts/first-boot.sh --hostname cognitum-02
sudo reboot

# 5. Verify
curl -sk https://cognitum-02.local:8443/api/v1/status
```

### 6.2 Batch Provisioning (N devices)

```bash
# Flash N SD cards with same image
# Boot each Pi, then for each:
for i in $(seq 1 $N); do
    HOST="cognitum-$(printf '%02d' $i)"
    ssh genesis@${HOST}.local \
        "sudo bash /opt/cognitum/scripts/first-boot.sh --hostname ${HOST} && sudo reboot"
done
```

### 6.3 Provisioning Time Budget

| Step | Time |
|------|------|
| Flash SD card (Class 10) | ~5 min |
| First boot | ~30 sec |
| first-boot.sh identity reset | ~5 sec |
| Reboot | ~30 sec |
| **Total per device** | **~6 min** |

vs. manual install.sh: ~20 min per device (3.3x faster).

## 7. File Inventory

| File | Purpose |
|------|---------|
| `scripts/cognitum/create-image.sh` | Image creation (host-side) |
| `scripts/cognitum/first-boot.sh` | Identity reset (device-side) |
| `scripts/cognitum/validate-image.sh` | QEMU validation (host-side) |
| `/etc/systemd/system/cognitum-usb-keepalive.service` | USB sleep prevention |

## 8. Risks & Mitigations

| Risk | Impact | Mitigation |
|------|--------|------------|
| SSH drops during imaging | Corrupt image | Retry; zero-fill means partial images are detectable |
| WiFi password in image | Credential leak | wpa_supplicant.conf should use PSK, not plaintext; document clearing |
| Root password in image | Auth leak | Default `genesis` user; document password change in first-boot |
| Image grows with SD card size | Storage waste | Zero-fill + gzip; consider pishrink for production |
| QEMU can't fully emulate BCM2710 | Incomplete validation | Filesystem checks cover 90%; final validation on hardware |

## 9. Future Work

- **Phase 2**: `pishrink.sh` integration to truncate the image to minimum
  partition size (produces ~4 GB uncompressed instead of 14.6 GB)
- **Phase 3**: Auto-expand root partition on first boot via systemd service
- **Phase 4**: OTA update mechanism (delta binary deployment without
  reimaging)
- **Phase 5**: Fleet management dashboard (device registry, health
  monitoring, batch commands)

## 10. References

- [ADR-038: Cognitum Seed Appliance](ADR-038-cognitum-seed-appliance.md)
- [ADR-043: Structural-Thermal Overclock Governor](ADR-043-structural-thermal-overclock.md)
- [Raspberry Pi documentation: SD card cloning](https://www.raspberrypi.com/documentation/computers/getting-started.html)
- [PiShrink](https://github.com/Drewsif/PiShrink)
