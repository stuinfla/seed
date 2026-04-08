# Running Cognitum Seed on Raspberry Pi 5 (aarch64)

The Cognitum Seed agent was originally built for the Pi Zero 2W (32-bit ARM).
This guide covers running it natively on the Raspberry Pi 5 (64-bit ARM / aarch64),
including cross-compilation, deployment, and multi-seed mesh clustering.

## What's Different on Pi 5

| Aspect | Pi Zero 2W | Pi 5 |
|--------|-----------|------|
| Architecture | armv7l (32-bit) | aarch64 (64-bit) |
| CPU | Cortex-A53 (1 GHz) | Cortex-A76 (2.4 GHz) |
| RAM | 512 MB | 4-8 GB |
| USB gadget mode | Full (dwc2 OTG) | Not available (xHCI host only) |
| OTA binary | Delivered via cloud | Must build from source (until aarch64 added to OTA) |

The Pi 5 is significantly more powerful and runs the full agent with room to spare
for additional workloads (sensor fusion, ML inference, etc).

## Cross-Compilation from Source

### Prerequisites

- Docker (any platform)
- Git

### Build

```bash
# Clone the repository
git clone https://github.com/cognitum-one/seed.git
cd seed

# Build for aarch64 via Docker (one command)
docker run --rm \
  -v "$(pwd)":/project \
  -w /project \
  rust:1.91-bookworm \
  bash -c "
    rustup target add aarch64-unknown-linux-gnu && \
    apt-get update -qq && apt-get install -y -qq gcc-aarch64-linux-gnu && \
    export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc && \
    cargo build --release --target aarch64-unknown-linux-gnu
  "
```

The binary is at `target/aarch64-unknown-linux-gnu/release/cognitum-agent`.

### What Changed for aarch64

The aarch64 Linux kernel does not expose certain legacy syscalls that exist on
x86_64 and 32-bit ARM. The seccomp filter in `seccomp.rs` was updated to use
the correct equivalents:

| Legacy syscall | aarch64 equivalent | Why |
|---------------|-------------------|-----|
| `SYS_epoll_wait` | `SYS_epoll_pwait` | aarch64 only has the `pwait` variant |
| `SYS_fstatat` | `SYS_newfstatat` | aarch64 uses the `new` prefix variant |
| `SYS_vfork` | (removed) | aarch64 uses `clone` instead |
| `SYS_dup2` | `SYS_dup3` | aarch64 only has `dup3` (superset of `dup2`) |

These are all standard Linux kernel ABI differences — aarch64 was designed after
x86_64 and omitted deprecated syscalls.

## Deployment on Pi 5

### 1. Prepare the Pi 5

Flash Raspberry Pi OS (64-bit, Bookworm) using Raspberry Pi Imager:
- Username: `genesis`, Password: `cognitum`
- Enable SSH, configure WiFi

### 2. Create Data Directories and Identity

```bash
# On the Pi 5:
sudo mkdir -p /opt/cognitum /var/lib/cognitum/tls /var/lib/cognitum/rvf-store/profiles /var/log/cognitum
sudo chown -R genesis:genesis /var/lib/cognitum /var/log/cognitum /opt/cognitum

# Generate self-signed TLS certificate
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
  -keyout /var/lib/cognitum/tls/key.pem \
  -out /var/lib/cognitum/tls/cert.pem \
  -days 3650 -nodes \
  -subj '/CN=cognitum-seed/O=Cognitum'

# Generate device identity
python3 -c 'import uuid; print(uuid.uuid4())' > /var/lib/cognitum/device-id

# Generate Ed25519 keypair
openssl genpkey -algorithm ed25519 -out /var/lib/cognitum/device-key
openssl pkey -in /var/lib/cognitum/device-key -pubout -out /var/lib/cognitum/device-key.pub
```

### 3. Deploy the Binary

```bash
# From your build machine:
scp target/aarch64-unknown-linux-gnu/release/cognitum-agent genesis@<PI5_IP>:/opt/cognitum/
ssh genesis@<PI5_IP> "chmod 755 /opt/cognitum/cognitum-agent"
```

### 4. Create systemd Service

```bash
sudo tee /etc/systemd/system/cognitum-agent.service << 'EOF'
[Unit]
Description=Cognitum Seed Agent
After=network.target

[Service]
Type=simple
ExecStart=/opt/cognitum/cognitum-agent --cluster
Environment=RVF_STORE=/var/lib/cognitum/rvf-store
Environment=BIND_ADDR=0.0.0.0
Environment=BIND_PORT=8443
Environment=DEVICE_ID_FILE=/var/lib/cognitum/device-id
Environment=DEVICE_KEY_FILE=/var/lib/cognitum/device-key.pub
Environment=TLS_CERT_FILE=/var/lib/cognitum/tls/cert.pem
Environment=TLS_KEY_FILE=/var/lib/cognitum/tls/key.pem
Restart=on-failure
RestartSec=5
LimitNOFILE=4096
MemoryMax=256M
ReadWritePaths=/var/lib/cognitum
ReadWritePaths=/var/log/cognitum
LogsDirectory=cognitum
StandardOutput=journal
StandardError=journal
SyslogIdentifier=cognitum-agent

[Install]
WantedBy=multi-user.target
EOF

sudo systemctl daemon-reload
sudo systemctl enable --now cognitum-agent
```

### 5. Verify

```bash
curl -sk https://localhost:8443/api/v1/status
```

### Note: USB Gadget Mode

The Pi 5's USB-C port is host-only (xHCI controller) — it does not support USB
device/gadget mode like the Pi Zero 2W's dwc2 OTG controller. The USB gadget
features (mass storage presentation, link-local HTTP on port 80, USB-first
pairing) are not available on Pi 5. Pairing is done over the network from
localhost instead.

## Multi-Seed Mesh Clustering

Two or more Cognitum Seeds on the same LAN can form a mesh cluster for data
replication and peer discovery.

### Enable Clustering

Add `--cluster` to the `ExecStart` line in the systemd service (shown above).
This enables:
- mDNS service advertisement (`_cognitum._tcp.local`)
- Auto-sync (checks peers every 60 seconds)
- Delta replication (epoch-based vector sync)

### mDNS Discovery via Avahi

The agent's built-in mDNS listener may conflict with `avahi-daemon` (both want
port 5353). If you see `bind mDNS port failed: Address already in use`, register
the service through avahi instead:

```bash
sudo tee /etc/avahi/services/cognitum.service << EOF
<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<service-group>
  <name>Cognitum Seed ($(hostname))</name>
  <service>
    <type>_cognitum._tcp</type>
    <port>8443</port>
    <txt-record>device_id=$(cat /var/lib/cognitum/device-id)</txt-record>
    <txt-record>role=custody</txt-record>
  </service>
</service-group>
EOF

sudo systemctl restart avahi-daemon
```

Seeds on the same network will discover each other via `avahi-browse -t _cognitum._tcp`.

### Manual Peer Registration

If mDNS discovery doesn't automatically populate the peer list, you can register
peers manually. First, pair from localhost to get a bearer token:

```bash
# On the seed:
curl -sk -X POST https://localhost:8443/api/v1/pair/window
curl -sk -X POST https://localhost:8443/api/v1/pair \
  -H 'Content-Type: application/json' \
  -d '{"host_id":"my-client","public_key":"placeholder"}'
# Note the token from the response
```

Then register a peer:

```bash
curl -sk -X POST https://<THIS_SEED>:8443/api/v1/peers/sync \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer <TOKEN>" \
  -d '{
    "device_id": "<PEER_DEVICE_ID>",
    "ip": "<PEER_IP>",
    "port": 8443,
    "epoch": 0,
    "vector_count": 0
  }'
```

Repeat on the other seed to register this one as a peer. Once registered, the
auto-sync loop (every 60s) will handle delta replication.

### Verify Mesh

```bash
# Check peers
curl -sk https://localhost:8443/api/v1/peers

# Check swarm status
curl -sk https://localhost:8443/api/v1/swarm/status
```

## OTA Updates

The current OTA build pipeline produces `arm-unknown-linux-gnueabihf` (32-bit)
binaries only. Pi 5 users must build from source until `aarch64-unknown-linux-gnu`
is added to the OTA build matrix. See the feature request in the issue tracker.
