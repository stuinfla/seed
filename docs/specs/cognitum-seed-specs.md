# Cognitum Seed — Technical Specifications

**Self-learning smart sensor. Intelligence in everything.**

---

## Overview

Cognitum Seed is the first hardware product in the **Cognitum Agentic OS** stack — a real-time self-learning sensor that puts vector intelligence directly on the chip. Built on a $4 ARM processor drawing under 1.5 watts, Seed v0 is a complete appliance: plug it into any USB port and it starts learning from the world around it.

Every sensor reading, every embedding, every inference becomes part of a cryptographically-verified memory that the device owns — not a cloud provider. Seed doesn't just store data. It detects drift, recognizes patterns, builds topological maps of its environment, and adapts in real time. It's not a database with sensors bolted on. It's a sensor that thinks.

**The vision: intelligence in everything.** Today it's a Pi Zero. Tomorrow it's a $2 chip on every motor, valve, beam, and hinge. Cognitum Seed v0 proves the architecture at the edge — low power, low cost, self-sovereign, self-learning — so it can scale down to silicon where every physical object carries its own cognitive memory.

No cloud. No accounts. No telemetry. Just plug in and it starts learning.

---

## The Cognitum Agentic OS Stack

Seed is the hardware foundation. The full stack:

| Layer | Component | Role |
|-------|-----------|------|
| **Silicon** | Cognitum Seed (this device) | Self-learning sensor + vector memory at the edge |
| **Protocol** | RVF (RuVector Format) | Open binary format for append-only vector logs with witness chains |
| **Sync** | Delta Sync | Epoch-based incremental replication between devices |
| **Compute** | RuVector WASM | Same algorithms running in browser, server, or on-device |
| **Agent** | MCP Integration | 12 tools for AI agents (Claude, GPT, any MCP-compatible) |
| **Trust** | Witness Chain + Custody | Cryptographic proof of every state transition |

Each layer is independent. Seed runs standalone. But when connected to the stack, a fleet of Seeds becomes a distributed nervous system — each node sensing, learning, and sharing knowledge without centralized control.

---

## Who It's For

**AI developers** building agents that need persistent, private vector memory — embeddings, conversation history, tool outputs, decision logs — without sending data to a third-party API.

**Industrial & IoT teams** deploying self-learning sensors at the edge. Seed detects anomalies, recognizes drift, and adapts to changing conditions in real time — no cloud round-trip, no internet dependency. Attach a temperature probe, vibration sensor, or current clamp and Seed learns what "normal" looks like, then alerts on deviation.

**Privacy-conscious professionals** — lawyers, journalists, researchers, medical practitioners — who need semantic search over sensitive documents with a verifiable audit trail and zero cloud exposure.

**Compliance teams** that need cryptographic proof of data custody. Every vector write extends a SHA-256 witness chain. Every state transition is Ed25519-signed. Auditors verify independently — they don't take the device's word for it.

**Hardware innovators** prototyping intelligent products. Seed v0 validates the architecture on commodity ARM. The same firmware compiles to any Cortex-M/A target. Use Seed as the reference platform, then take the design to your own board.

---

## What's in the Box

| Item | Detail |
|------|--------|
| **Raspberry Pi Zero 2 W** | Pre-flashed with Cognitum Seed firmware |
| **MicroSD Card** | 16 GB, Class 10 (pre-imaged, ready to boot) |
| **USB Cable** | Micro-USB to USB-A data cable (not charge-only) |
| **Quick Start Card** | Setup in 3 steps: plug in, accept cert, open dashboard |

> **Note**: A standard phone charging cable may not work — many are charge-only with no data lines. The included cable is verified for data transfer.

Optional accessories (not included):
- Pi Zero case / enclosure (any standard Pi Zero 2 W case fits)
- MicroSD card reader (for re-flashing)
- USB-C adapter (for hosts without USB-A)

---

## Hardware

| Specification | Detail |
|---------------|--------|
| **Platform** | Raspberry Pi Zero 2 W Rev 1.0 |
| **Processor** | Broadcom BCM2710A1, 4× ARM Cortex-A53 @ 1 GHz |
| **Architecture** | ARMv7l (32-bit, NEON SIMD) |
| **Memory** | 512 MB LPDDR2 SDRAM |
| **Storage** | MicroSD (16 GB included, expandable) |
| **Connectivity** | USB 2.0 OTG, 802.11 b/g/n Wi-Fi, Bluetooth 4.2/BLE |
| **USB Interface** | CDC NCM Ethernet + USB Mass Storage (composite gadget) |
| **Power** | USB bus-powered — 0.8 W idle, 1.4 W under query load |
| **Dimensions** | 65 mm × 30 mm × 5 mm |
| **Weight** | 10 g (board only) |
| **Operating Temp** | 0–50°C (measured: 44°C under sustained load) |
| **Thermal Throttling** | None observed under continuous operation |

---

## Software Platform

| Component | Detail |
|-----------|--------|
| **OS** | Raspbian 13 (Trixie), Linux 6.12 |
| **Agent** | `cognitum-agent` — single Rust binary, no runtime dependencies |
| **Binary Size** | 3.0 MB (ARM ELF, stripped, release) |
| **Memory Footprint** | 8.9 MB RSS (10k+ vectors loaded) |
| **Startup Time** | < 2 seconds (cold boot to API ready) |
| **Language** | 100% Rust — no Python, no Node.js, no JVM |
| **TLS** | rustls with ECDSA P-256 (self-signed, auto-generated) |
| **Crypto** | Ed25519 signatures, SHA-256 witness chains, ring backend |

---

## Vector Engine

| Metric | Value |
|--------|-------|
| **Storage Format** | RVF (RuVector Format) — binary append-only log |
| **Max Vectors** | 100,000+ (tested at 20k, 512 MB limit) |
| **Dimensions** | Configurable (default: 8, supports up to 65,536) |
| **Distance Metrics** | Cosine similarity, L2 (Euclidean), Dot product |
| **Query Latency** | 85 ms @ k=10, 20k vectors (brute-force) |
| **LSH Accelerated** | < 30 ms @ k=10, 20k vectors (sublinear, cosine) |
| **Ingest Throughput** | 100 vectors in 84 ms (batch mode) |
| **Memory Layout** | Contiguous `Vec<f32>` — cache-line optimized for ARM |
| **Norm Precompute** | Reciprocal L2 norms cached (multiply, no divide) |
| **kNN Graph** | Bounded k=16, O(n log k) BinaryHeap |
| **LSH Index** | 4 hash tables × 7 bits, multi-probe, auto-rebuild |
| **Content Dedup** | SHA-256 content-hash IDs — identical vectors stored once |

---

## Security Architecture

| Layer | Mechanism |
|-------|-----------|
| **Transport** | TLS 1.3 (ECDSA P-256 certificate, auto-generated on first boot) |
| **Authentication** | Bearer token per-client, issued during pairing window |
| **Pairing** | Time-limited window, localhost-initiated, max 16 clients |
| **Integrity** | SHA-256 witness chain — every write extends the chain |
| **Identity** | Ed25519 device keypair, UUID (generated once, never exported) |
| **Custody** | Cryptographic attestation of every state transition |
| **Sandbox** | seccomp-bpf syscall allowlist — only essential syscalls permitted |
| **Boot** | Measured boot with component hashing |
| **Updates** | Two-slot A/B squashfs with automatic rollback |
| **Firewall** | iptables: port 8443 (HTTPS) + port 80 (USB-only HTTP) |
| **Rate Limiting** | Adaptive: 200/s localhost, 20/s paired, 2/s unpaired; auto-block on auth failures |

---

## API Surface

**63+ RESTful endpoints** over HTTPS, organized by domain:

| Domain | Endpoints | Description |
|--------|-----------|-------------|
| **Store** | 9 | Ingest, query, delete, compact, sync, graph stats |
| **Witness** | 2 | Chain inspection, integrity verification |
| **Custody** | 6 | Epoch, witness signing, signature verify, attestation, proof stats |
| **Identity** | 1 | Device UUID, public key, firmware version |
| **Pairing** | 5 | Pair, unpair, window control, client list, status |
| **Security** | 2 | Security status, build key |
| **Optimize** | 3 | Auto-compaction status, manual trigger, metrics |
| **Boundary** | 2 | Topological boundary analysis, recompute |
| **Sensor** | 8 | GPIO subsystem, drift detection, calibration |
| **Temporal** | 6 | Coherence surface, rupture detection, phase analysis |
| **Thermal** | 13 | DVFS profiling, frequency scaling, silicon characterization |
| **Delta** | 2 | Epoch-based incremental sync, history |
| **Delivery** | 1 | Firmware image delivery |
| **Profiles** | 2 | Workload profile management |
| **Upgrade** | 1 | Browser-mediated OTA |

---

## Connectivity

### USB Plug-and-Play

When connected via USB, the Seed appears as **two devices simultaneously**:

| Device | Purpose |
|--------|---------|
| **USB Ethernet Adapter** | CDC NCM network interface at `169.254.42.1` |
| **USB Flash Drive** | `COGNITUM` (16 MB, read-only) with launchers and guide |

No drivers needed on Windows 11, macOS, or Linux. Just plug in.

### Network Access

| Method | Address |
|--------|---------|
| **USB HTTPS** | `https://169.254.42.1:8443/` |
| **USB HTTP** | `http://169.254.42.1/` (USB interface only) |
| **mDNS** | `https://cognitum.local:8443/` |
| **Wi-Fi** | Optional — device joins your network, accessible by IP |

### Browser Dashboard

Navigate to `https://169.254.42.1:8443/guide` for a comprehensive live dashboard with:

- Real-time vector store status
- Interactive query console
- Witness chain explorer
- Pairing management
- Sensor and thermal monitoring

---

## Protocols

| Protocol | Purpose | Detail |
|----------|---------|--------|
| **RVF** | Vector storage | Binary append-only log, content-hash dedup, witness chain |
| **Delta Sync** | Replication | Epoch-based incremental vector sync between devices |
| **Witness Chain** | Integrity | SHA-256 hash chain — every write extends the tamper-evident log |
| **Bearer Auth** | Access control | Per-client tokens issued during pairing window |
| **MCP** | AI integration | 12 Model Context Protocol tools via JSON-RPC (stdio) |

---

## MCP Integration

Cognitum Seed is a native **Model Context Protocol (MCP)** server. Connect it to Claude, GPT, or any MCP-compatible AI agent:

```bash
claude mcp add cognitum-seed -- ssh genesis@cognitum.local /opt/cognitum/cognitum-agent --mcp
```

**12 MCP Tools:**

| Tool | Description |
|------|-------------|
| `cognitum_status` | Device status, vector count, epoch |
| `cognitum_query` | Semantic similarity search |
| `cognitum_ingest` | Store vectors with metadata |
| `cognitum_delete` | Remove vectors by ID |
| `cognitum_witness` | Inspect witness chain integrity |
| `cognitum_custody_sign` | Sign data with device Ed25519 key |
| `cognitum_custody_verify` | Verify signatures |
| `cognitum_pair` | Manage client pairing |
| `cognitum_optimize` | Trigger store compaction |
| `cognitum_sensor_read` | Read GPIO sensor data |
| `cognitum_boundary` | Topological boundary analysis |
| `cognitum_sync` | Delta sync with peer devices |

---

## Quickstart — First 60 Seconds

```bash
# 1. Plug the Seed into any USB port. Wait 10 seconds.

# 2. Check it's alive
curl -sk https://169.254.42.1:8443/api/v1/status

# 3. Open the pairing window (required once)
curl -sk -X POST https://169.254.42.1:8443/api/v1/pair/window \
  -H "Content-Type: application/json" \
  -d '{"duration_secs": 300}'

# 4. Pair your client — save the token
curl -sk -X POST https://169.254.42.1:8443/api/v1/pair \
  -H "Content-Type: application/json" \
  -d '{"client_name": "my-laptop"}'
# → {"token": "cog_abc123...", "client_id": "..."}

# 5. Store a vector
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/ingest \
  -H "Authorization: Bearer cog_abc123..." \
  -H "Content-Type: application/json" \
  -d '{"vectors": [{"id": 1, "vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]}]}'

# 6. Query it
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/query \
  -H "Authorization: Bearer cog_abc123..." \
  -H "Content-Type: application/json" \
  -d '{"vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8], "k": 5}'

# 7. Verify the witness chain
curl -sk https://169.254.42.1:8443/api/v1/witness/chain
```

**Python:**
```python
import requests

API = "https://169.254.42.1:8443/api/v1"
TOKEN = "cog_abc123..."
HEADERS = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}

# Ingest
requests.post(f"{API}/store/ingest", json={
    "vectors": [{"id": 1, "vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]}]
}, headers=HEADERS, verify=False)

# Query
results = requests.post(f"{API}/store/query", json={
    "vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8], "k": 5
}, headers=HEADERS, verify=False).json()
```

---

## Multi-Device Clustering

Multiple Cognitum Seeds can form a peer-to-peer cluster:

| Feature | Detail |
|---------|--------|
| **Discovery** | Automatic via mDNS (`_cognitum._tcp.local`) on shared network |
| **Sync** | Epoch-based delta replication — only changed vectors transfer |
| **Conflict resolution** | Append-only logs with content-hash dedup — no conflicts possible |
| **Topology** | Flat peer mesh — no leader, every device is authoritative for its own writes |
| **Bandwidth** | Delta sync of 100 vectors: ~4 KB. Full sync of 20k vectors: ~200 KB gzip |

**Scale by adding more seeds.** Each device holds a full replica. Queries run locally. Writes propagate via delta sync. A cluster of 5 seeds provides 5× read throughput and full redundancy — if one device fails, the others have every vector.

```bash
# Check cluster peers from any seed
curl -sk https://169.254.42.1:8443/api/v1/cluster/peers

# Pull deltas from a peer
curl -sk https://169.254.42.1:8443/api/v1/delta/stream?since_epoch=1000
```

---

## Data Portability

Your data is never locked in.

| Method | How |
|--------|-----|
| **Copy the SD card** | Power off, remove MicroSD, image with `dd` or Raspberry Pi Imager. Byte-identical clone. |
| **Export via API** | `GET /api/v1/store/sync` returns all vectors + metadata as JSON. Pipe to a file. |
| **Delta export** | `GET /api/v1/delta/stream?since_epoch=0` — full history as incremental events |
| **Raw RVF file** | `scp genesis@cognitum.local:/var/lib/cognitum/rvf-store/memopt.rvf ./` — binary format, documented spec |
| **Witness chain** | `GET /api/v1/witness/chain` — full SHA-256 hash chain exportable for independent audit |

The RVF format is open, documented, and binary-compatible across all RuVector tools. No proprietary encoding.

---

## Wi-Fi Setup

The Seed works over USB with zero configuration. Wi-Fi is optional — for wireless access or multi-device clustering.

```bash
# SSH into the device
ssh genesis@cognitum.local

# Connect to a Wi-Fi network
sudo nmcli device wifi connect "YourNetwork" password "YourPassword"

# Verify
ip addr show wlan0
# → e.g., 192.168.1.42

# Now accessible from any device on your network
curl -sk https://192.168.1.42:8443/api/v1/status
```

> **Security note**: Wi-Fi exposes port 8443 to your local network. All endpoints require bearer token authentication (except status and identity). The firewall blocks all other ports.

---

## WASM Bridge (Planned)

Browser-side compute offload using pre-compiled RuVector WASM modules:

| Capability | Benefit |
|------------|---------|
| **Client-side vector search** | Queries run in your browser — zero Pi load |
| **Trustless witness verification** | Verify integrity without trusting the device |
| **Offline operation** | Full read access after initial sync |
| **Delta sync** | Incremental updates, IndexedDB persistence |

WASM modules: ~50 KB inline. Same algorithms, compiled from the same Rust source.

---

## Performance Benchmarks

*Measured on production hardware (Pi Zero 2 W, 20k vectors, dim=8):*

| Operation | Latency | Notes |
|-----------|---------|-------|
| Query k=10 (cosine, brute-force) | 85 ms | Includes TLS + HTTP overhead |
| Query k=10 (cosine, LSH) | < 30 ms | Sublinear scan, 4-table multi-probe |
| Ingest 100 vectors (batch) | 84 ms | Buffered I/O, single flush |
| Ingest 1 vector | < 1 ms | Append-only, no reindex |
| Witness chain extend | < 0.1 ms | SHA-256 hash + append |
| Ed25519 sign | < 1 ms | ring backend, pure asm |
| TLS handshake | ~60 ms | ECDSA P-256, first connection |
| Startup (10k vectors) | < 1 s | Replay append-only log |
| Store file: 10k vectors | 9.4 MB | RVF binary format |
| RSS memory: 10k vectors | 8.9 MB | Flat buffer + index |

---

## Deployment

### Flash a New Device

1. Download the release image (1.2 GB compressed)
2. Write to MicroSD with [Raspberry Pi Imager](https://www.raspberrypi.com/software/)
3. Insert SD card into Pi Zero 2 W
4. Plug USB into your computer
5. Wait 30 seconds

```bash
# Generate unique identity
ssh genesis@cognitum.local
sudo bash /opt/cognitum/scripts/first-boot.sh
sudo reboot

# Verify
curl -sk https://169.254.42.1:8443/api/v1/status
```

Each device generates its own UUID, Ed25519 keypair, and TLS certificate. No two seeds are alike.

### Create Release Images

```bash
PI_HOST=169.254.42.1 bash scripts/cognitum/create-release-image.sh --version 1.2.0
```

Sanitized images ship with no identity, no keys, no data — clean slate for every new device.

---

## What Makes It Different

| Feature | Cloud Vector DBs | Smart Sensors (AWS IoT, Azure) | Cognitum Seed |
|---------|------------------|-------------------------------|---------------|
| **Data location** | Their servers | Their servers | Your desk |
| **Learning** | Server-side ML | Server-side ML | On-device, real-time |
| **Offline** | No | Degraded | Full capability |
| **Latency** | 50-200 ms (network) | 50-200 ms (network) | < 1 ms (local) |
| **Monthly cost** | $25-500/mo | $10-100/mo | $131 once |
| **Per-device cost at scale** | N/A | $15-50/sensor + cloud | $4 chip + firmware |
| **Audit trail** | Their logs | Their logs | SHA-256 witness chain you verify |
| **Privacy** | Trust their policy | Trust their policy | Verify with math |
| **Vendor lock-in** | API migration | Platform migration | Open format, copy the SD card |

---

## System Requirements

| Requirement | Detail |
|-------------|--------|
| **Host OS** | Windows 11, macOS 12+, Linux (any with USB support) |
| **USB** | One USB-A or USB-C port (data-capable cable required) |
| **Browser** | Chrome, Firefox, Safari, Edge (for dashboard) |
| **Network** | None required — works entirely over USB |

---

## Self-Learning Sensor System

This is what makes Seed a sensor, not just a database. The device continuously reads the physical world, converts measurements into vectors, and learns what "normal" looks like — all on-chip, in real time.

### How It Learns

1. **Sense** — GPIO and I2C sensors sample the environment (temperature, vibration, current, humidity)
2. **Encode** — Readings are converted to 8-dimensional vectors capturing multi-modal state
3. **Store** — Vectors append to the RVF log with witness chain integrity
4. **Detect** — Drift detection fires when new readings diverge from the learned baseline
5. **Adapt** — The baseline evolves. Seed distinguishes seasonal drift from anomalies.
6. **Alert** — Boundary analysis identifies topological changes in the sensor manifold

No training phase. No labeled data. No model deployment pipeline. Plug in a sensor and Seed starts learning from the first reading.

### Sensor Interface

| Pin | Function | API Endpoint |
|-----|----------|-------------|
| GPIO 4 | Digital input (configurable) | `GET /api/v1/sensor/gpio/4` |
| GPIO 17 | Digital input (configurable) | `GET /api/v1/sensor/gpio/17` |
| GPIO 27 | Digital output (configurable) | `POST /api/v1/sensor/gpio/27` |
| I2C (SDA/SCL) | Temperature, humidity, IMU | `GET /api/v1/sensor/status` |

**8 sensor API endpoints** with configurable polling, calibration, and drift thresholds.

### Real-Time Intelligence

| Capability | Detail |
|------------|--------|
| **Drift detection** | Automatic alerts when readings deviate from learned baseline |
| **Temporal coherence** | Rupture detection across time — finds the moment things changed |
| **Boundary analysis** | Topological mapping of sensor state space — identifies phase transitions |
| **Silicon profiling** | DVFS characterization — the device learns its own hardware thermal envelope |
| **Pattern query** | "Show me readings similar to the pattern before last week's outage" — semantic search over physical measurements |

> **Example**: Attach a vibration sensor to a motor bearing. Within hours, Seed has a vector map of normal operation. When bearing wear changes the vibration signature, drift detection fires before the bearing fails. The witness chain proves exactly when the anomaly started — timestamped, hashed, cryptographically sealed.

---

## Power & Battery Operation

| State | Power Draw | Battery Life (10,000 mAh) |
|-------|-----------|--------------------------|
| **Idle** | 0.8 W | ~60 hours |
| **Query load** | 1.4 W | ~35 hours |
| **Ingest burst** | 1.6 W | ~30 hours |
| **Wi-Fi active** | +0.3 W | Reduces by ~20% |

The Seed runs entirely from USB bus power — no external supply needed. For portable or battery-backed deployments, any USB power bank works. The agent flushes data to disk on SIGTERM and recovers cleanly on power loss.

---

## Firmware Updates

| Method | Detail |
|--------|--------|
| **Browser OTA** | Navigate to `https://169.254.42.1:8443/upgrade`, upload new binary |
| **SSH deploy** | `scp cognitum-agent genesis@cognitum.local:~/` then `sudo cp ~/cognitum-agent /opt/cognitum/ && sudo systemctl restart cognitum-agent` |
| **SD card re-flash** | Download release image, write with Raspberry Pi Imager, run `first-boot.sh` |
| **A/B slot update** | Two squashfs slots — update writes to inactive slot, boot switches, automatic rollback on failure |

All methods preserve the vector store (`/var/lib/cognitum/rvf-store/`). Identity, keys, and paired clients survive firmware updates.

---

## Recovery & Troubleshooting

| Problem | Solution |
|---------|----------|
| **Can't connect via USB** | Try a different USB cable — many are charge-only. Use a known data cable. |
| **HTTPS fails, HTTP works** | TLS cert missing. SSH in: `sudo openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -keyout /var/lib/cognitum/tls/key.pem -out /var/lib/cognitum/tls/cert.pem -days 3650 -nodes -subj '/CN=cognitum.local'` then `sudo systemctl restart cognitum-agent` |
| **Device won't boot** | Remove SD card, re-flash with release image using Raspberry Pi Imager |
| **Forgot bearer token** | SSH in, open a new pairing window: `curl -X POST http://localhost:8444/api/v1/pair/window -d '{"duration_secs":300}'` |
| **Factory reset** | SSH in: `sudo rm -rf /var/lib/cognitum/rvf-store/* /var/lib/cognitum/tls/* /var/lib/cognitum/device-id && sudo bash /opt/cognitum/scripts/first-boot.sh && sudo reboot` |
| **Vector store corrupted** | The RVF log is append-only. Run `POST /api/v1/store/compact` to rebuild. If the file is damaged, restore from SD card backup or peer delta sync. |
| **Temperature warning** | Check `GET /api/v1/thermal/status`. Add a heatsink or reduce query rate. Throttle flag: `vcgencmd get_throttled` |

---

## Known Limitations

| Limitation | Detail |
|------------|--------|
| **32-bit ARM** | ARMv7l (not 64-bit). Max addressable RAM: 4 GB (512 MB installed). |
| **512 MB RAM ceiling** | Practical limit: ~100k vectors at dim=8, ~25k vectors at dim=128 |
| **Single-threaded HTTP** | One request processed at a time per connection. 32 concurrent connections max. |
| **No GPU** | All computation on CPU. NEON SIMD for vectorized math, but no tensor cores. |
| **Self-signed TLS** | Browser shows certificate warning on first visit. Must accept manually. |
| **USB 2.0** | 480 Mbps theoretical, ~30 MB/s practical. Sufficient for vector workloads. |
| **SD card wear** | Append-only writes reduce wear. Production use: consider industrial-grade MicroSD. |
| **No built-in display** | All interaction via API, SSH, or browser dashboard. |
| **Query latency** | 85 ms at 20k vectors is adequate for interactive use, not for sub-millisecond serving. |
| **Single-user write** | One writer at a time. Concurrent reads supported. Multi-writer requires clustering. |

---

## Pricing

| SKU | Contents | ~~Regular~~ | **Launch Price** |
|-----|----------|-------------|-----------------|
| **Cognitum Seed Kit** | Pi Zero 2 W + 16 GB MicroSD (pre-flashed) + USB data cable + Quick Start card + lifetime firmware updates | ~~$293~~ | **$131** |

**Limited time offer.** Launch pricing won't last — early adopters get the full kit at 55% off.

No subscriptions. No per-query fees. No cloud costs. No recurring charges — ever. One purchase, lifetime ownership. The software is open source and firmware updates are free forever.

---

## Version History

| Version | Date | Highlights |
|---------|------|------------|
| **v1.1.0** | 2026-02-25 | Bearer token auth (ADR-048), proof-gated vectors (ADR-049), mTLS support, delta sync, clustering, seccomp hardening, measured boot, 63+ endpoints |
| **v1.0.0** | 2026-02-23 | Initial release — USB composite gadget, TLS, pairing, vector store, witness chain, sensor subsystem, temporal coherence, thermal profiling, browser guide |

---

## Open Source

- **Repository**: [github.com/ruvnet/ruvector-memopt](https://github.com/ruvnet/ruvector-memopt)
- **License**: Open source
- **Architecture Decisions**: 16 ADRs documenting every design choice
- **Build from source**: `cargo build -p cognitum-agent --release --target arm-unknown-linux-gnueabihf`
- **Issues & Support**: [github.com/ruvnet/ruvector-memopt/issues](https://github.com/ruvnet/ruvector-memopt/issues)

---

*Cognitum Seed — self-learning intelligence on a $4 chip. The edge starts here.*
