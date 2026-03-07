# ADR-038: Cognitum Seed Appliance — Custody, Optimization, and Delivery Platform

## Status
Accepted (Rev 7 — security hardening, firmware OTA endpoints, path traversal fix, 88 endpoints)

## Date
2026-02-21 (rev 2: 2026-02-21, rev 3: 2026-02-21, rev 4: 2026-02-21, rev 5: 2026-02-21, rev 6: 2026-02-23, rev 7: 2026-02-23)

## Rev 7 Changes

- **Security hardening (ADR-046 complement)**: Auto-pair removed in seed mode — device boots unpaired unless persistent pairing file exists. Virtual mode retains auto-pair for dev convenience.
- **Path traversal prevention**: Import/export endpoints use `std::path::canonicalize()` + directory allowlist (`/var/lib/cognitum`, `/tmp`, `/home`, `/opt/cognitum`) instead of naive `contains("..")` check. Blocks symlink-based and `../` traversal attacks.
- **Pairing window endpoint**: `POST /api/v1/pair/window` opens a 30-second pairing window (max 120s). Localhost-only (127.0.0.1, ::1, 169.254.42.1). Replaces the physical-button-only model for headless operation.
- **Security status endpoint**: `GET /api/v1/security/status` returns paired state, auth method, TLS/mTLS status, path validation mode, boot integrity flags, and active protections.
- **Firmware OTA endpoints**: `GET /api/v1/firmware/status` reads boot config for active/inactive slot, boot count, rollback state. `POST /api/v1/firmware/update` validates squashfs magic (`hsqs`), writes to inactive slot, computes SHA-256, rewrites boot config, schedules reboot. Both require pairing.
- **Zero-copy vector access**: `live_vector_data(slot)` returns `&[f32]` slice reference instead of cloning, reducing allocation pressure on query-heavy workloads.
- **Endpoint count**: 88 total (28 core + 9 ADR-046 store v2 + 12 sensor + 5 temporal + 13 thermal + 2 upgrade + 10 cognitive + 4 security/firmware + 5 misc)
- **Binary size**: 2.27 MB stripped ARM ELF (with all subsystems + security hardening)
- **376 tests passing** (cognitum-agent crate)

## Rev 6 Changes

- **Persistent pairing**: Pairing state saved to `/var/lib/cognitum/paired` on pair, removed on unpair. Loaded on startup — plug-in-and-go without re-pairing after reboot.
- **Localhost pairing bypass**: Requests from 127.0.0.1/::1 can pair without the physical button. Enables SSH-initiated pairing when no button is wired. Remote clients still require the 30-second button window.
- **peer_addr on Request**: HTTP request struct now carries the remote peer address (populated from `TcpStream::peer_addr()`), enabling IP-based access control decisions.
- **Private key defense (dual-layer)**: (1) Startup validation in `main.rs` refuses to load files containing `PRIVATE KEY` as the device public key. (2) Response-time filtering in `api.rs` redacts private key material if it somehow reaches the identity handler. Root cause was systemd unit pointing `DEVICE_KEY_FILE` to `device-key` (private) instead of `device-key.pub`.
- **Systemd unit fix**: `DEVICE_KEY_FILE` now points to `/var/lib/cognitum/device-key.pub` in `cognitum-agent.service`.
- **Upgrade endpoints**: `GET /api/v1/upgrade/status` (firmware version, build target, binary path). `POST /api/v1/upgrade/apply` (browser-mediated OTA — accepts raw ELF binary upload, validates magic bytes, atomic rename, schedules systemd restart). Requires pairing.
- **Improved API Explorer**: All 65 endpoint panels in `/guide` rewritten with detailed inline documentation paragraphs, better category headers with context subtitles.
- **GitHub release check fix**: Changed from `/releases/latest` (404 when no releases) to `/releases?per_page=1` (returns 200 with empty array).
- **open.html fetch fix**: USB drive landing page uses `fetch()` with `AbortSignal.timeout()` and redirects to agent's `/guide` route, eliminating cross-origin console errors.
- **Endpoint count**: 65 total (28 core + 12 sensor + 5 temporal + 13 thermal + 2 upgrade + 5 misc)
- **Binary size**: 2.01 MB stripped ARM ELF (with all subsystems)
- **331 tests passing** (cognitum-agent crate)

## Rev 5 Changes

- **Phase 2 complete**: USB gadget scripts, network setup, and systemd service fully deployed to Pi Zero 2 W
- **Seed agent implemented**: Full `cognitum-agent` shell agent (30 endpoints) deployed to `/opt/cognitum/cognitum-agent`
- **SIMD 3-tier dispatch**: AVX2 (8-wide) -> SSE4.2 (4-wide) -> NEON (4-wide, fused multiply-add) -> scalar fallback
- **Epoch-gated ingest**: `ingest_to_seed_gated()` validates `parent_epoch + content_hash` before accepting writes
- **SSE delta stream**: Real-time Server-Sent Events for 7 event types (ingest, delete, compact, witness, tier-promote, sync, optimize)
- **Systemd hardening**: `ProtectKernelTunables=no` (required for sysctl writes), `ExecStartPre=-` non-fatal prefixes, split `BIND_ADDR`/`BIND_PORT` env vars, `0.0.0.0` bind (works before network setup)
- **Idempotent gadget setup**: `setup-gadget.sh` detects already-bound UDC and skips recreation; `2>/dev/null || true` guards on configfs writes
- **Systemd-safe network script**: `setup-network.sh` tolerates `ProtectSystem=strict` (read-only `/etc`, `/proc`); Avahi service file pre-installed by `install.sh`; iptables save is best-effort
- **tmpfiles integration**: `cognitum-tmpfiles.conf` ensures `/var/log/cognitum` exists on tmpfs across reboots
- **Store API additions**: `content_hash()` (uses witness chain head), `live_vectors_ref()` (zero-copy borrow)
- **Device installed**: All 12 install steps completed, device ID `751b88ea-89f0-4818-8d75-bd15ba88d2e8`, pending reboot for USB gadget activation
- 25/25 RVF integration tests passing, zero compilation errors

## Rev 4 Changes

- Status promoted from Proposed to **Accepted** — first Cognitum.one Seed units ship as March 2026 pre-sale
- Added **product positioning** (Section 15): the seed is a node in a growing fabric, not an accessory
- Updated power profile: 2W always-on operation (confirmed on hardware)
- Added clustering/interop: multiple seeds auto-coordinate shared state and distributed optimization
- Updated roadmap: Seed (March pre-sale) -> v0 Appliance (weeks after launch, includes local LLM) -> Chip
- Added v0 Appliance capability: local LLM inference, no cloud or GPU required
- Full test suite: 394 tests passing across all targets (lib, main, tray, service, integration)

## Rev 3 Changes

- Reframe "accelerator" as **custody + serialization authority** (Pi Zero is not faster than host CPU; its value is key custody, epoch authority, and always-on optimization)
- USB Ethernet ships RNDIS (Windows) + ECM (macOS/Linux). NCM deferred to v1+
- Autorun treated as **hint only** — no autoexec guarantees on any modern OS
- Read-only mass storage update path: seed rebuilds gadget image internally; host never writes to the FAT32 partition
- **Write gating rule**: only the seed advances the canonical epoch; hosts propose changes with `parent_epoch + content_hash`
- **mTLS bootstrap**: unauthenticated pairing endpoint available only during physical button-press window (30s)
- macOS Gatekeeper fallback: `open.html` deep-links to `https://169.254.42.1:8443` when app bundle is quarantined
- WiFi isolation invariant: WiFi never bridges to usb0; `iptables` allows only port 8443 on usb0
- Added **promo/pre-sale experience layer** (Section 12): killer default workload, onboarding story, starter content, delta engine, SDK, benchmarks, simulation mode
- Added **product roadmap** (Section 13): seed → v0 appliance → chip trajectory
- Added **acceptance test** (Section 14): unbox → plug → dashboard → ingest → query → witness — no terminal

## Context

### Current State

The Cognitum device is a Pi Zero 2 W connected via USB-C, running Raspbian 13 (trixie) with WiFi and SSH configured. It holds RVF neural state (identity, witness chains, patterns) but currently requires SSH access and CLI knowledge to manage. Meanwhile, host machines running memopt have powerful CPU/GPU resources but lose all neural state on restart (ADR-037 addresses local persistence, but not portability or multi-machine state).

### The Problem

1. **No portable intelligence**: Neural state is trapped on a single machine. Moving between workstations means cold-starting the neural engine each time.
2. **No custody for state ops**: Witness chain authority, Ed25519 signing, and identity management have no dedicated custodian — keys live on whichever machine last ran memopt.
3. **No background optimization**: Compaction, quantization tier promotion, and pattern consolidation only happen when memopt is actively running.
4. **No zero-install delivery**: Getting memopt onto a new machine requires installation, configuration, and cold-start training.

### The Vision: Seed as Custody + Optimizer + Delivery

The Cognitum Seed is not a storage device. It is three things:

| Role | What It Does | Why It Matters |
|------|-------------|----------------|
| **Custody + Serialization Authority** | Holds the Ed25519 private key (never exported), advances the canonical epoch, serializes all witness chain operations, and gates write access | Single source of truth for identity and provenance; prevents witness chain forks; hosts cannot unilaterally mutate canonical state |
| **Optimizer** | Runs continuous background optimization: compaction, quantization tier promotion (hot/warm/cold), pattern consolidation, dead vector reclamation | Neural state is always optimized, even when host is idle or disconnected |
| **Delivery** | USB plug-and-play delivery of the entire RVF intelligence stack to any machine — zero install, instant warm-start | Portable intelligence: plug the seed into any machine, get full neural context in seconds |

The host machine is a **compute node** — it pulls data from the seed, runs SIMD-accelerated queries and GPU-powered batch operations locally, and pushes proposed changes back. The seed is the canonical source of truth and the sole epoch authority.

**Clarification on "acceleration"**: The Pi Zero 2 W (ARM Cortex-A53, 512 MB) is not faster than host CPUs for raw computation. The seed's value is **custody** (private key never leaves the device), **serialization** (single authority prevents forks), and **always-on optimization** (runs while host is off). Host-side SIMD and GPU handle all performance-critical compute.

This builds on ADR-037 (RVF integration), ADR-026 (wry/tao WebView desktop app), and ADR-036 (OSpipe screen embeddings).

## Decision

### 1. Hybrid Architecture — Seed-First Design

The seed (Pi Zero 2 W) is the **canonical authority** for all neural state. The host is a high-performance compute node that derives from the seed.

```
+------------------------------------------------------------------+
|  COGNITUM SEED (Pi Zero 2 W via USB-C)                           |
|  ====================================                            |
|  Canonical source of truth for identity, provenance, and state   |
|                                                                  |
|  +---------------+  +---------------+  +--------------------+    |
|  | CUSTODY +     |  |  OPTIMIZER    |  |     DELIVERY       |    |
|  | SERIALIZATION |  |               |  |                    |    |
|  |               |  | Background:   |  | USB Mass Storage:  |    |
|  | Authority:    |  | - Compaction  |  | - Platform launchers|   |
|  | - Epoch       |  | - Quant tier  |  | - WebView UI       |    |
|  |   advancement |  |   promotion   |  | - .rvf identity    |    |
|  | - Witness     |  | - Pattern     |  | - Zero-install     |    |
|  |   chain ops   |  |   consolidate |  | - Instant warm-    |    |
|  | - Ed25519 key |  | - Dead vector |  |   start on any     |    |
|  |   custody     |  |   reclamation |  |   machine          |    |
|  | - Write       |  | - EWC merge   |  | - Demo app +       |    |
|  |   gating      |  |               |  |   starter data     |    |
|  +---------------+  +---------------+  +--------------------+    |
|                                                                  |
|  device.rvf --- ROOT STORE (canonical, witness-chained)          |
|  Ed25519 keypair --- DEVICE IDENTITY (never leaves the seed)     |
|  Witness authority --- SHAKE-256 chain head (seed is the signer) |
+-------------------------+----------------------------------------+
                          | USB Composite Gadget
                          | +-- Mass Storage (FAT32, read-only)
                          | +-- Ethernet (RNDIS + ECM, mTLS, link-local)
                          |
+-------------------------+----------------------------------------+
|  HOST COMPUTE NODE (Windows / macOS / Linux)                     |
|  =========================================                       |
|  High-performance derived compute layer                          |
|                                                                  |
|  +-----------------------------------------------------------+  |
|  |  COMPUTE ENGINE (SOTA)                                     |  |
|  |  - AVX2/SSE4.2/NEON SIMD-accelerated distance functions   |  |
|  |  - Parallel k-NN across all CPU cores (thread::scope)     |  |
|  |  - LRU query cache (generation-counter, default 10K)      |  |
|  |  - GPU batch offload (CUDA/Metal via optional features)   |  |
|  |  - Local index built from seed data (sub-ms queries)      |  |
|  +-----------------------------------------------------------+  |
|                                                                  |
|  +-----------------------------------------------------------+  |
|  |  HYBRID RVF STORE                                          |  |
|  |  - memopt.rvf --- local cache (derived from seed)         |  |
|  |  - profiles/*.rvf --- COW branches (synced to seed)       |  |
|  |  - ospipe.rvf --- 384-dim screen embeddings (local)       |  |
|  |  - Modes: SeedAuthority | SeedMirror | ComputeNode        |  |
|  |  - Graceful degradation: seed disconnect -> local-only    |  |
|  +-----------------------------------------------------------+  |
+------------------------------------------------------------------+
```

### 2. Seed as Custody + Serialization Authority

The seed's primary role is **custodianship**, not raw speed. The Pi Zero 2 W holds the private key and serializes all state mutations:

| Operation | What the Seed Does | What the Host Does |
|-----------|-------------------|-------------------|
| **Epoch advancement** | Sole authority. Only the seed increments the canonical epoch counter. | Host proposes changes with `{parent_epoch, content_hash}`. Seed validates and accepts/rejects. |
| **Witness chain** | Computes SHAKE-256 hash, links to chain, signs with Ed25519 | Host receives signed witness entries. Cannot extend chain independently. |
| **Ed25519 signing** | Holds private key; signs on request via API | Host sends payloads for signing. Never receives private key. |
| **Identity attestation** | Signs store integrity attestation on demand | Host verifies attestation against known public key. |
| **Compaction** | Compacts store in background; rebuilds gadget image | Host pulls compacted result via delta sync. |

**Write gating rule**: A host submits proposed writes as `{vectors, parent_epoch, content_hash}`. The seed:
1. Verifies `parent_epoch` matches the seed's current epoch (rejects stale writes)
2. Verifies `content_hash` matches the SHA-256 of the submitted vectors
3. Appends vectors to canonical store
4. Extends witness chain with new entry
5. Increments epoch
6. Returns `{accepted: true, new_epoch, witness_entry}`

If `parent_epoch` is stale (another host wrote in between), the seed returns `{accepted: false, reason: "epoch_conflict", current_epoch}`. The host must re-sync and retry.

**API for custody operations**:

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/api/v1/custody/witness` | Seed computes and signs witness entry for given payload |
| `POST` | `/api/v1/custody/sign` | Seed signs arbitrary data with device Ed25519 key |
| `POST` | `/api/v1/custody/verify` | Seed verifies a witness chain or signature |
| `GET` | `/api/v1/custody/attestation` | Seed returns signed attestation of current store integrity |
| `GET` | `/api/v1/custody/epoch` | Current canonical epoch and chain head |

### 3. Seed as Optimizer

The seed runs continuous background optimization even when no host is connected:

| Optimization | Trigger | What It Does | Benefit |
|-------------|---------|-------------|---------|
| **Compaction** | Dead ratio > 20% or timer (24h) | Rewrite store removing tombstoned vectors | Reclaim disk space, faster queries |
| **Quantization tier promotion** | Access frequency via CountMinSketch | Hot -> ScalarQuantizer (4x), Warm -> ProductQuantizer (8-16x), Cold -> Binary (32x) | 4-32x storage reduction |
| **Pattern consolidation** | After N ingests or timer | Merge similar patterns, deduplicate near-duplicates (cosine distance < 0.01) | Reduce index size, faster queries |
| **EWC state merge** | On sync from multiple hosts | Merge Fisher diagonals from different compute nodes using weighted average | Multi-machine learning |
| **Witness chain checkpointing** | Every 1000 entries | Snapshot chain state for fast verification | O(1) recent verification |
| **Dead vector reclamation** | Post-compaction | Free physical storage from deleted vectors | Prevent storage exhaustion |
| **Gadget image rebuild** | Post-compaction or on demand | Rebuild FAT32 mass storage image with updated identity snapshot and metrics | Host always sees current status on USB drive |

The optimization loop runs as a background task in the `cognitum-agent`:

```
loop {
    sleep(optimization_interval);

    if store.dead_space_ratio() > compaction_threshold {
        store.compact();
        rebuild_gadget_image();  // update read-only USB drive
    }

    if store.epoch() - last_quant_epoch > quant_interval {
        promote_quantization_tiers(&mut store);
        last_quant_epoch = store.epoch();
    }

    if store.epoch() - last_consolidation > consolidation_interval {
        consolidate_patterns(&mut store, dedup_threshold);
        last_consolidation = store.epoch();
    }
}
```

**API for optimization status**:

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/api/v1/optimize/status` | Current optimization state, last run times, next scheduled |
| `POST` | `/api/v1/optimize/trigger` | Manually trigger optimization cycle |
| `GET` | `/api/v1/optimize/metrics` | Compaction savings, tier distribution, dedup stats |
| `PUT` | `/api/v1/optimize/config` | Update optimization parameters (thresholds, intervals) |

### 4. Seed as Delivery Method

The USB mass storage gadget delivers the entire intelligence stack:

```
/COGNITUM/                          Volume label: COGNITUM
  autorun.inf                       Windows AutoPlay hint (advisory only)
  launch.exe                        Windows launcher (~2 MB, wry/tao WebView2)
  launch.app/                       macOS launcher (app bundle, WKWebView)
  open.html                         macOS Gatekeeper fallback (deep-links to seed API)
  launch.sh                         Linux launcher (shell script)
  .autorun                          Linux desktop autorun (freedesktop.org hint)
  app/
    index.html                      Management + dashboard UI
    assets/
      app.js                        Application logic
      app.css                       Styles
      logo.svg                      Branding
  demo/
    coherence-monitor.rvf           Preloaded demo: structural coherence monitor
    sample-embeddings.rvf           10K sample embeddings for instant queries
    tutorial.html                   Interactive guided tutorial
  cognitum.rvf                      Device identity snapshot (read-only)
  README.txt                        Human-readable quick start
```

**Autorun is advisory only**. No modern OS auto-executes programs from USB drives:
- **Windows**: `autorun.inf` shows AutoPlay dialog suggesting the launcher. User must click.
- **macOS**: Volume mounts in Finder. User double-clicks `launch.app`. If Gatekeeper quarantines the unsigned bundle, `open.html` provides a fallback deep-link to `https://169.254.42.1:8443`.
- **Linux**: Volume mounts per desktop environment policy. User runs `./launch.sh` or clicks desktop entry.

**Read-only mass storage update path**: The host never writes to the FAT32 partition. When the seed compacts or updates its identity, the `cognitum-agent` rebuilds `gadget.img` internally and the updated image appears on the next USB re-enumeration.

**Delivery flow**:

1. User plugs seed into any machine via USB-C
2. OS mounts COGNITUM volume (appears as USB drive)
3. User clicks platform-native launcher (one click)
4. Launcher detects USB Ethernet (RNDIS on Windows, ECM on macOS/Linux), discovers seed at 169.254.42.1
5. WebView opens management UI connecting to seed API over mTLS
6. If first time: guided onboarding wizard (pair -> import data -> run query -> sync)
7. If returning: dashboard shows live coherence metrics, optimization status, sync state
8. If memopt is installed: hybrid store syncs from seed -> local warm-start in seconds
9. If memopt is not installed: launcher provides one-click install option

### 5. USB Composite Gadget Configuration

The Pi configures the composite gadget at boot via a systemd service using configfs.

**Ship configuration**: RNDIS (Windows) + ECM (macOS/Linux). NCM deferred to v1+.

```
/sys/kernel/config/usb_gadget/cognitum/
  idVendor   = 0x1d6b  (Linux Foundation)
  idProduct  = 0x0104  (Multifunction Composite Gadget)
  bcdDevice  = 0x0100
  bcdUSB     = 0x0200
  strings/0x409/
    serialnumber = <device_identity_uuid>
    manufacturer = "RuVector"
    product      = "Cognitum Seed"
  configs/c.1/
    MaxPower = 250
    strings/0x409/
      configuration = "Cognitum USB Config"
  functions/
    mass_storage.usb0/
      stall = 0
      lun.0/
        cdrom    = 0
        ro       = 1          # READ-ONLY -- host cannot write
        nofua    = 0
        removable = 1
        file     = /opt/cognitum/gadget.img
    rndis.usb0/               # Windows Ethernet (first ship)
      host_addr = <generated>
      dev_addr  = <generated>
    ecm.usb0/                 # macOS/Linux Ethernet (first ship)
      host_addr = <generated>
      dev_addr  = <generated>
```

**Decision matrix — USB Ethernet protocol**:

| Option | Windows | macOS | Linux | Complexity | Ship? |
|--------|---------|-------|-------|-----------|-------|
| **RNDIS + ECM** | Native (10+) | Native (all) | Native (all) | Low — two well-tested functions | **Yes (v0)** |
| NCM | Requires driver | Native (12+) | Native (5.x+) | Medium — Windows driver needed | Deferred to v1+ |
| RNDIS only | Native | Partial | Native | Low | No — breaks macOS |
| ECM only | No | Native | Native | Low | No — breaks Windows |

### 6. Host-Seed Sync Protocol

The sync protocol maintains consistency between the seed (authority) and host (compute node):

```
Host                              Seed (Authority)
  |                                   |
  |  1. Connect + identify            |
  |  ----> GET /api/v1/identity       |
  |  <---- {device_id, pubkey, epoch} |
  |                                   |
  |  2. Delta sync (pull)             |
  |  ----> GET /api/v1/store/sync     |
  |        ?since=<local_epoch>       |
  |  <---- {vectors, deletes,         |
  |         witness_entries,           |
  |         from_epoch, to_epoch}     |
  |                                   |
  |  3. Apply to local cache          |
  |  [local memopt.rvf updated]       |
  |                                   |
  |  4. Host computes (SIMD/GPU)      |
  |  [queries, pattern matching,      |
  |   EWC updates -- all local]       |
  |                                   |
  |  5. Propose writes to seed        |
  |  ----> POST /api/v1/store/sync    |
  |        {vectors, parent_epoch,    |
  |         content_hash}             |
  |  <---- {accepted, new_epoch}      |
  |     or {rejected, reason,         |
  |         current_epoch}            |
  |                                   |
  |  6. Seed witnesses + signs        |
  |  [witness chain extended,         |
  |   epoch incremented,              |
  |   segments signed with device key]|
```

**Write gating**: The seed rejects any write where `parent_epoch != seed.current_epoch`. This prevents concurrent hosts from creating witness chain forks. Hosts must re-sync and retry on conflict.

**Conflict resolution** (configurable):

| Strategy | Behavior | Use Case |
|----------|----------|----------|
| `SeedWins` | Seed data always takes precedence | Single-user, seed is the authority (default) |
| `LocalWins` | Host data takes precedence on conflict | Offline-first workflows |
| `LatestWins` | Most recent epoch wins | Multi-machine sync |
| `MergeAll` | Union of both; duplicates deduplicated by cosine distance | Collaborative/multi-host |

### 7. Compute Engine (SOTA)

The host runs a state-of-the-art compute engine for performance-critical operations:

| Technique | Implementation | Speedup | Use Case |
|-----------|---------------|---------|----------|
| **AVX2 SIMD** | `_mm256_*` 8-wide cosine/L2/dot (auto-detected) | 4-8x vs scalar | 8+ dim vectors on modern x86_64 |
| **SSE4.2 fallback** | `_mm_*` 4-wide cosine/L2/dot (auto-detected) | 2-4x vs scalar | Older x86_64 without AVX2 |
| **NEON (ARM)** | `float32x4_t` with `vfmaq_f32` fused multiply-add | 4x vs scalar | Apple Silicon, ARM hosts, Pi |
| **3-tier dispatch** | AVX2 -> SSE4.2 -> NEON -> scalar at runtime | Best available | All platforms, no recompile |
| **Parallel k-NN** | `std::thread::scope` chunked across cores | Linear with core count | Large candidate sets (>1K vectors) |
| **LRU query cache** | Generation-counter HashMap, O(1) promote | Cache hit = 0 compute | Repeated/similar queries |
| **Batch distances** | Vectorized loop over all candidates | Amortized overhead | Full-index scans |
| **GPU offload** | Optional CUDA/Metal for batch operations | 10-100x for large batches | OSpipe 384-dim embeddings |

### 8. Configuration System

Every aspect of the hybrid system is configurable via TOML + env var overrides:

```toml
[rvf.hybrid]
enabled = true
mode = "SeedAuthority"  # LocalOnly | SeedAuthority | SeedMirror | ComputeNode

[rvf.hybrid.local]
store_dir = ""              # empty = <config_dir>
dimension = 8
metric = "Cosine"
hnsw_m = 16
hnsw_ef_construction = 200
hnsw_ef_search = 100
signing_enabled = true
encryption_enabled = true
compaction_interval_hours = 24
max_store_size_mb = 512

[rvf.hybrid.appliance]
enabled = true
host = "169.254.42.1"
port = 8443
use_tls = true
mdns_name = "cognitum.local"
connect_timeout_ms = 5000
request_timeout_ms = 30000
retry_count = 3
auto_discover = true

[rvf.hybrid.compute]
prefer_local_compute = true
gpu_enabled = false
gpu_device_id = 0
max_batch_size = 1024
simd_enabled = true
parallel_queries = true
thread_pool_size = 0        # 0 = auto-detect
query_cache_size = 10000
prefetch_enabled = true

[rvf.hybrid.sync]
mode = "OnWrite"            # Manual | OnWrite | Periodic | Bidirectional
sync_interval_secs = 300
conflict_resolution = "SeedWins"  # SeedWins | LocalWins | LatestWins | MergeAll
sync_patterns = true
sync_ewc_state = true
sync_profiles = true
sync_witness_chain = true
bandwidth_limit_kbps = 0    # 0 = unlimited

[rvf.hybrid.performance]
profile = "Balanced"        # LowPower | Balanced | HighPerformance | Custom
memory_budget_mb = 256
index_in_memory = true
lazy_load = false
mmap_enabled = true
write_buffer_size = 65536
query_timeout_ms = 100
```

**Performance profiles** (presets):

| Profile | Memory Budget | SIMD | Parallel | Cache | GPU | Use Case |
|---------|:------------:|:----:|:--------:|:-----:|:---:|----------|
| LowPower | 64 MB | On | Off | 1K | Off | Battery-constrained laptops |
| Balanced | 256 MB | On | On | 10K | Off | Default for most machines |
| HighPerformance | 1024 MB | On | On | 100K | On | Workstations with GPU |

**Environment variable overrides** (prefix `MEMOPT_RVF_`):

```bash
MEMOPT_RVF_MODE=SeedAuthority
MEMOPT_RVF_APPLIANCE_HOST=169.254.42.1
MEMOPT_RVF_COMPUTE_GPU=true
MEMOPT_RVF_SYNC_MODE=Bidirectional
MEMOPT_RVF_PERF_PROFILE=HighPerformance
```

### 9. Seed-Side Agent Service

The `cognitum-agent` systemd service manages all three seed roles:

```
[Unit]
Description=Cognitum Seed Agent -- Custody, Optimizer, Delivery
After=network.target
Wants=network.target

[Service]
Type=simple
ExecStartPre=-/opt/cognitum/scripts/setup-gadget.sh
ExecStartPre=-/opt/cognitum/scripts/setup-network.sh
ExecStart=/opt/cognitum/cognitum-agent
Environment=RVF_STORE=/var/lib/cognitum/rvf-store
Environment=BIND_ADDR=0.0.0.0
Environment=BIND_PORT=8443
Environment=LOG_LEVEL=info
Environment=DEVICE_ID_FILE=/var/lib/cognitum/device-id
Environment=DEVICE_KEY_FILE=/var/lib/cognitum/device-key
Environment=TLS_CERT_FILE=/var/lib/cognitum/tls/cert.pem
Environment=TLS_KEY_FILE=/var/lib/cognitum/tls/key.pem
Environment=OPTIMIZATION_INTERVAL=3600
Restart=always
RestartSec=5
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
NoNewPrivileges=yes
ProtectKernelTunables=no
ProtectKernelModules=no
ReadWritePaths=/var/lib/cognitum
ReadWritePaths=/var/log/cognitum
ReadWritePaths=/sys/kernel/config/usb_gadget
LogsDirectory=cognitum

[Install]
WantedBy=multi-user.target
```

**Design notes on systemd configuration**:
- `Type=simple` (not `notify`): the shell agent does not implement `sd_notify`
- `ExecStartPre=-` prefix: non-fatal — gadget/network may already be configured from boot
- `BIND_ADDR=0.0.0.0`: agent starts before USB network is up; binds to all interfaces
- `ProtectKernelTunables=no`: required for sysctl writes in `setup-network.sh` (IPv6, forwarding)
- `LogsDirectory=cognitum`: systemd creates `/var/log/cognitum` automatically
- `cognitum-tmpfiles.conf`: ensures log directory survives tmpfs reboots

**Complete API surface** (33 endpoints, 30 implemented in seed agent):

| Category | Method | Path | Description |
|----------|--------|------|-------------|
| **Status** | `GET` | `/api/v1/status` | Device status, uptime, storage, roles |
| **Identity** | `GET` | `/api/v1/identity` | Public key, UUID, lineage, firmware |
| **Pairing** | `POST` | `/api/v1/pair` | Initiate pairing (physical confirm required) |
| | `GET` | `/api/v1/pair/status` | Pairing state |
| | `DELETE` | `/api/v1/pair/{host_id}` | Revoke host pairing |
| **Store** | `GET` | `/api/v1/store/status` | Vector count, epochs, file size, tier distribution |
| | `POST` | `/api/v1/store/query` | k-NN query (witnessed) |
| | `POST` | `/api/v1/store/ingest` | Propose ingest (parent_epoch + content_hash gated) |
| | `POST` | `/api/v1/store/delete` | Propose deletion (parent_epoch gated) |
| | `GET` | `/api/v1/store/sync` | Delta sync -- pull changes since epoch |
| | `POST` | `/api/v1/store/sync` | Delta sync -- push proposed changes from host |
| **Witness** | `GET` | `/api/v1/witness/chain` | Chain summary (head, depth, timestamps) |
| | `POST` | `/api/v1/witness/verify` | Verify chain integrity |
| **Profiles** | `GET` | `/api/v1/profiles` | List workspace profiles |
| | `POST` | `/api/v1/profiles` | Create profile branch |
| | `PUT` | `/api/v1/profiles/{id}/activate` | Switch active profile |
| | `DELETE` | `/api/v1/profiles/{id}` | Delete profile |
| **Custody** | `POST` | `/api/v1/custody/witness` | Compute + sign witness entry |
| | `POST` | `/api/v1/custody/sign` | Sign data with device key |
| | `POST` | `/api/v1/custody/verify` | Verify signature or chain |
| | `GET` | `/api/v1/custody/attestation` | Signed store integrity attestation |
| | `GET` | `/api/v1/custody/epoch` | Current canonical epoch + chain head |
| **Optimize** | `GET` | `/api/v1/optimize/status` | Optimization state, schedules |
| | `POST` | `/api/v1/optimize/trigger` | Manually trigger optimization |
| | `GET` | `/api/v1/optimize/metrics` | Compaction/quant/dedup stats |
| | `PUT` | `/api/v1/optimize/config` | Update optimization parameters |
| **Delivery** | `GET` | `/api/v1/delivery/image` | Gadget image metadata |
| | `POST` | `/api/v1/delivery/update` | Trigger gadget image rebuild |
| | `GET` | `/api/v1/delivery/installer/{platform}` | Download platform installer |
| **Delta** | `GET` | `/api/v1/delta/stream` | SSE stream of real-time state transitions |
| | `GET` | `/api/v1/delta/history` | Compaction savings, tier movements, witness growth |
| **Demo** | `GET` | `/api/v1/demo/coherence` | Live structural coherence metrics |
| | `POST` | `/api/v1/demo/ingest-sample` | Ingest preloaded sample embeddings for demo |

### 10. Network and Security

**Network**: Static link-local 169.254.42.1/16 on usb0, Avahi mDNS advertising `cognitum.local`, IPv6 link-local auto-configured.

**WiFi isolation invariant**: WiFi (wlan0) is **never bridged** to usb0. The `cognitum-agent` listens only on usb0. Firewall rules:

```bash
# usb0: only mTLS API port
iptables -A INPUT -i usb0 -p tcp --dport 8443 -j ACCEPT
iptables -A INPUT -i usb0 -j DROP

# wlan0: only outbound for OTA updates (no inbound services)
iptables -A INPUT -i wlan0 -m state --state ESTABLISHED,RELATED -j ACCEPT
iptables -A INPUT -i wlan0 -j DROP

# No forwarding between interfaces
iptables -P FORWARD DROP
```

**mTLS bootstrap** (first pairing):

The mTLS chicken-and-egg problem: the host has no client certificate to present before pairing. Resolution:

1. When the physical pairing button is pressed, the seed opens an **unauthenticated** HTTPS endpoint on port 8443 for a 30-second window
2. During this window, `POST /api/v1/pair` accepts a client public key and returns a signed client certificate
3. After the window closes, the endpoint reverts to mTLS-only
4. All subsequent communication requires the client certificate issued during pairing
5. The pairing event is recorded in the witness chain

**Security model**:

| Layer | Mechanism | Details |
|-------|-----------|---------|
| **Physical** | Read-only mass storage | `ro=1` prevents host writes to Pi filesystem |
| **Transport** | mTLS on USB Ethernet | Ed25519 device identity; host presents pairing certificate |
| **First Pairing** | Physical button + time window | 30s unauthenticated window; button press required; prevents remote exploitation |
| **At Rest** | ChaCha20-Poly1305 | RVF store encrypted; key never leaves seed |
| **Integrity** | Witness chains | SHAKE-256 hash-linked; seed is the sole signing authority |
| **Write Gating** | Epoch validation | Host must submit `parent_epoch + content_hash`; seed rejects stale writes |
| **Authenticity** | Ed25519 segment signing | Device keypair never exported; seed signs all operations |
| **Isolation** | USB Ethernet only | WiFi never bridges to usb0; iptables drops all non-8443 on usb0 |
| **Key custody** | Seed-only | Private key stored in seed's secure partition; host never receives it |

### 11. Commercial Appliance — Standard Factory Image

The Cognitum Seed is a **commercial appliance**. The Pi image must be a clean, reproducible factory build with no developer artifacts.

**Factory image requirements**:

| Requirement | Implementation |
|-------------|---------------|
| No SSH keys | Image ships with SSH enabled but **no authorized_keys**; first-time setup generates unique host keys on first boot |
| No hardcoded credentials | Default password disabled; first-time setup requires physical pairing to set device passphrase |
| Unique device identity | Ed25519 keypair + UUID generated on **first boot**, not baked into the image |
| Reproducible build | Image built via `scripts/cognitum/build-image.sh` from a clean Raspbian base; CI/CD verified |
| Read-only root | Root filesystem mounted read-only; writable overlay for `/var/lib/cognitum/` (RVF store + keys) |
| Factory reset | Physical button hold (10s) wipes `/var/lib/cognitum/`, regenerates identity on next boot |
| Preloaded demo data | `demo/` directory on FAT32 contains sample RVF datasets and interactive tutorial |

**First boot flow** (out-of-box experience):

```
1. Customer unpacks Cognitum Seed, plugs into any computer via USB-C
2. COGNITUM USB drive appears with launcher + README
3. Customer clicks launcher -> WebView shows "Welcome to Cognitum Seed"
4. First boot detected: device generates unique Ed25519 keypair + UUID
5. Guided onboarding wizard:
   a. "Press the button on your Cognitum to confirm pairing"
   b. Customer presses physical button (Pi GPIO)
   c. 30-second pairing window opens; device generates certificate for this host
6. First mission:
   a. "Let's explore your seed. Here are 10,000 sample embeddings."
   b. Demo ingest -> live coherence dashboard -> instant query
   c. "Your seed is optimizing in the background. Check back in an hour."
7. Optional: customer sets WiFi credentials for OTA updates
8. Setup complete -- device is paired, demo data loaded, ready for real use
```

### 12. Pre-Sale Experience Layer

The seed must feel like a **platform**, not a USB accessory. For early adopters and pre-sale buyers, the seed must deliver immediate, tangible value.

#### 12.1 Killer Default Workload

One opinionated, high-value RVF application ships preloaded:

**Structural Coherence Monitor** — a live dashboard showing:
- Dynamic mincut-based coherence metrics across the vector store
- Real-time state transitions as vectors are ingested, optimized, and compacted
- Witness chain growth visualization
- Quantization tier distribution (hot/warm/cold) with savings metrics

This is not a toy demo. It is the first real application of the RVF architecture, and it runs immediately on plug-in with preloaded data.

**Additional demo apps** (bundled on USB drive):
- **Semantic search**: Query 10K sample embeddings with natural language, see cosine distances and nearest neighbors
- **Pattern recall**: Import a folder of text files, convert to embeddings, semantic search across them
- **Embeddings explorer**: 2D/3D projection of vector space with clustering visualization

#### 12.2 User Onboarding Story

| Step | Action | What the User Sees |
|------|--------|-------------------|
| 1 | Plug in seed | USB drive mounts, COGNITUM volume appears |
| 2 | Click launcher | Dashboard opens: "Welcome to Cognitum Seed" |
| 3 | Press pairing button | "Paired! Your seed identity: `cog-7f3a...`" |
| 4 | First mission | "Ingesting 10K sample embeddings..." (3 seconds) |
| 5 | Run query | Type a question, see nearest neighbors in < 10ms |
| 6 | View delta engine | Live dashboard: witness growth, quant tiers, compaction savings |
| 7 | Connect your data | "Import folder -> RVF" wizard for personal embeddings |
| 8 | Sync to another machine | Unplug, plug into laptop #2, instant warm-start |

#### 12.3 Visible Delta Engine

The seed is a **delta machine**, not just storage. The management UI exposes:

- **Real-time state transitions**: Every ingest, delete, compact, and tier promotion visible as a live event stream
- **Witness chain growth**: Visual chain with timestamps, epoch numbers, and signed hashes
- **Quantization tier movement**: Vectors migrating between hot (full precision) -> warm (4x compressed) -> cold (32x compressed)
- **Compaction savings**: Before/after file sizes, dead space reclaimed, optimization timeline
- **Coherence metrics**: Structural integrity scores derived from dynamic mincut analysis

Early adopters want to **see the machine thinking about itself**.

#### 12.4 Developer SDK

Ship a minimal Rust SDK crate: `ruvector-seed-client`

```rust
// 50-line example: ingest embeddings and push to seed
use ruvector_seed_client::{SeedClient, SeedConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = SeedClient::discover().await?;  // auto-discover via link-local
    client.pair().await?;                          // pairs if not already paired

    // Ingest embeddings
    let vectors: Vec<(u64, Vec<f32>)> = load_my_embeddings();
    let result = client.submit_delta(vectors).await?;
    println!("Accepted: epoch {} -> {}", result.parent_epoch, result.new_epoch);

    // Query
    let query = vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
    let neighbors = client.query(&query, 10).await?;
    for n in &neighbors {
        println!("  id={} distance={:.4}", n.id, n.distance);
    }

    // Read witness chain
    let chain = client.witness_chain().await?;
    println!("Chain head: {} (depth: {})", chain.head_hash, chain.depth);

    Ok(())
}
```

**SDK surface**:
- `SeedClient::discover()` — auto-discover seed via link-local
- `SeedClient::connect(host, port)` — explicit connection
- `client.pair()` — initiate pairing (requires physical button)
- `client.submit_delta(vectors)` — propose writes with epoch gating
- `client.sync_from(since_epoch)` — pull delta since epoch
- `client.query(vector, k)` — k-NN query via seed
- `client.witness_chain()` — read witness chain state
- `client.request_witness(payload)` — request witness entry for payload
- `client.attestation()` — get signed store integrity attestation
- `client.optimize_trigger()` — trigger optimization cycle
- `client.metrics()` — optimization and store metrics

If developers cannot extend the seed in an hour, they will not tinker.

#### 12.5 Benchmark Table

Developers respond to numbers. Ship a benchmark table measured on real hardware:

| Operation | Local Only | Seed (Pi Zero 2 W) | Delta | Hardware |
|-----------|-----------|-------------|-------|----------|
| 8-dim cosine k-NN (20K vectors, k=10) | < 1 ms | 5 ms (keep-alive) / 57 ms (new TLS) | -- | Host: AVX2, Seed: ARM NEON |
| Ingest 100 vectors (dim=8) | < 1 ms | 55 ms (incl. kNN batch) | -- | Seed: Pi Zero 2 W |
| Witness chain append | < 0.1 ms | included in ingest | -- | SHA-256 witness per entry |
| kNN graph build (20K, k=16) | < 1 s | 69 s (full) / batched at startup | -- | O(n^2), single-threaded |
| Boundary analysis (2K subgraph) | < 10 ms | 16 ms | -- | Sparse Stoer-Wagner + NEON |
| Binary size | N/A | 1.5 MB (stripped ARM ELF) | -- | Rust, no GUI deps |
| RSS memory (20K vectors) | N/A | 6.6 MB | -- | 473 MB total on Pi |
| Startup (20K vector replay) | N/A | < 1 s | -- | Buffered binary file I/O |
| Delta sync (1K vectors over USB) | N/A | TBD | -- | USB Ethernet ~100Mbps |
| Warm-start from seed (full sync) | Cold start | < 1 s | -- | Binary RVF log replay |

*Measured 2026-02-21 on Pi Zero 2 W (ARM Cortex-A53, 512 MB RAM, Raspbian 13). 20,695 vectors, dim=8, k=16. Query latency is end-to-end including TLS (52ms handshake). Keep-alive connections: 5ms total.*

#### 12.6 Simulation Mode

Developers can run a **virtual seed on localhost** without physical hardware:

```bash
# Run virtual seed (uses same cognitum-agent binary)
cognitum-agent --virtual --bind 127.0.0.1:8443 --store ./virtual-seed.rvf

# SDK connects to virtual seed identically
let client = SeedClient::connect("127.0.0.1", 8443).await?;
```

This reduces friction and increases contribution velocity. The virtual seed has identical API surface and behavior, minus the USB gadget layer.

#### 12.7 Value Positioning

> **"Your permanent neural memory anchor -- use it now to save, sync, and warm-start your AI patterns -- and it will be the foundation of your full Cognitum experience."**

Key benefit statements:
- **Warm-start your intelligence across machines** -- never cold-start again
- **Never rewrite or retrain from scratch** -- your patterns follow you
- **Automatic background optimization** -- the seed thinks while you sleep
- **Secure custody of your identity and patterns** -- private key never leaves the device
- **Plug in, instant value, no install required** -- works on any Windows/Mac/Linux machine
- **See the machine thinking** -- live coherence metrics, delta visualization, witness chain growth

### 13. Product Roadmap

Three milestones with architectural continuity:

| Phase | Hardware | Capability | Power | Timeline |
|-------|----------|-----------|-------|----------|
| **Seed** | Pi Zero 2 W | Single authority node: custody, optimization, delivery. Hybrid model with host compute. Always-on persistent node. | 2W | **March 2026 pre-sale** |
| **v0 Appliance** | Pi 5 / CM4 | Full bounded reasoning runtime: local LLM inference (no cloud, no GPU required), agent execution, deeper sensor integration | 5-15W | Weeks after Seed launch |
| **Chip** | Custom ASIC | Always-on agent fabric: hundreds of bounded reasoning tiles with hardware mincut gating | <1W | Future |

**The Seed is the first entry point. Then v0 Appliance. Then the chip.**

**Architectural continuity guarantee**:
- Same RVF format across all three phases
- Same witness chain semantics
- Same Ed25519 identity model
- **No reimport**: data created on the seed works identically on v0 and chip
- Seed upgrades to v0 appliance seamlessly (same `/var/lib/cognitum/` data partition)
- v0 Appliance adds local LLM capability on top of existing seed functionality

**Migration path**: When v0 ships, the seed's RVF store, witness chain, and identity migrate with zero data loss. The `cognitum-agent` binary is replaced; the data is immutable.

### 14. Clustering and Interoperability

Seeds are **interoperable and clusterable by design**. Plug one in and whatever machine it touches becomes smarter, faster, and more capable. Add more and they automatically coordinate.

**Single seed**: One authority node attached to one host. The host pulls state, runs local SIMD/GPU compute, pushes results back. The seed optimizes in the background at 2W.

**Multiple seeds**: When multiple seeds are present on the same network (via WiFi after initial USB pairing), they can:
- **Share state**: Witness chains reference each other via cross-seed attestations
- **Share learning**: EWC Fisher diagonal merge across seeds enables distributed multi-machine learning
- **Distributed optimization**: Seeds coordinate compaction and quantization schedules to avoid redundant work
- **Automatic discovery**: Avahi mDNS enables zero-configuration peer discovery between paired seeds

**Cluster protocol** (deferred to v0, designed now):

| Capability | Seed (v0) | v0 Appliance | Chip |
|-----------|-----------|-------------|------|
| Single-host authority | Yes | Yes | Yes |
| Multi-host sync | Yes (USB) | Yes (USB + WiFi + Ethernet) | Yes (fabric) |
| Peer-to-peer seed discovery | WiFi mDNS | WiFi + wired mDNS | Hardware mesh |
| Cross-seed state sharing | Manual sync | Automatic gossip | Hardware CRDT |
| Distributed LLM inference | No (host only) | Yes (local, no cloud) | Yes (tile-parallel) |

**This is not a gadget. It is a node in a growing fabric.**

### 15. Product Positioning — March 2026 Pre-Sale

Instead of a t-shirt or stickers, pre-sale buyers receive a **working Cognitum Seed appliance**. You plug it in and it runs.

**What the Seed is**:
- It holds identity, witness chains, and vector state
- It introduces you to RuVector and RVF in a tangible way
- Portable intelligence you can inspect and experiment with
- In less than 15 seconds it is running
- It makes anything it can attach to smarter

**Always-on, ultra-low power**:
- 2 watts. Leave it plugged in without thinking about it
- Persistent, low-energy node that keeps optimizing, compacting, and maintaining state in the background
- No fan, no heat, no noise

**Interoperable and clusterable**:
- Plug one in and whatever machine it touches becomes smarter, faster, and more capable
- Add more and they automatically coordinate
- Shared state. Shared learning. Distributed optimization.

**The trajectory**:
- **Seed** (March pre-sale): Your permanent neural memory anchor
- **v0 Appliance** (weeks after launch): More performance, deeper integration, local LLM inference — no cloud or GPU required
- **Chip** (future): Always-on agent fabric

Real hardware. Real systems.

### 16. Acceptance Test

An early adopter unboxes the seed, plugs it in, runs the desktop app, sees a live dashboard with coherence metrics, ingests 10K embeddings, queries in under 10ms locally, pushes a witnessed update, and reads the signed chain head **without touching a terminal**.

| Step | Action | Expected Result | Pass Criteria |
|------|--------|----------------|--------------|
| 1 | Unbox + plug USB-C | COGNITUM drive mounts | Volume visible in file manager |
| 2 | Click launcher | Dashboard opens in WebView | Window renders within 3 seconds |
| 3 | Press pairing button | "Paired" confirmation in UI | Device identity displayed |
| 4 | Click "Run Demo" | 10K sample embeddings ingested | Ingest completes < 5 seconds |
| 5 | Type query in search box | Nearest neighbors returned | Results in < 10ms, distances shown |
| 6 | View delta dashboard | Live metrics visible | Witness count, tier distribution, compaction savings |
| 7 | Click "Push Update" | Witnessed write confirmed | New epoch number displayed |
| 8 | View witness chain | Signed chain head visible | Hash, signature, timestamp shown |
| 9 | Unplug, plug into machine #2 | Warm-start on second machine | Full state available < 15 seconds |

If this flow feels **obvious and exciting**, the seed is ready. If not, it needs sharpening.

**The seed should not feel like a preview. It should feel like the first nerve ending of a larger organism.**

## Pre-Sale Shipping Checklist

**Value Additions** (must-have before shipping):
- [ ] Example RVF dataset preloaded (10K sample embeddings)
- [ ] Coherence monitor demo app with live dashboard
- [ ] Guided "first mission" flow in management UI
- [ ] Data import wizard (folder -> RVF embeddings)
- [ ] Desktop app auto-detect seed insertion + sync assistant
- [ ] Tutorial + help content bundled on USB drive
- [ ] `ruvector-seed-client` SDK crate published

**UX Improvements**:
- [ ] One-click launch verified across Windows 10+, macOS 12+, Ubuntu 22+
- [ ] macOS Gatekeeper fallback (`open.html` deep-link) tested
- [ ] Clear non-technical messaging in README.txt and launcher UI
- [ ] Visual feedback on optimization progress and storage savings
- [ ] Instant local queries right after pairing

**Technical Enhancements**:
- [ ] Virtual seed simulation mode (`--virtual` flag)
- [ ] Benchmark table filled with measured values
- [ ] Rich sync analytics in desktop dashboard
- [ ] SSE delta stream endpoint for real-time UI updates
- [ ] Contextual onboarding tips in management UI

## Alternatives Considered

### A. Host-Authoritative Architecture (local is source of truth)

- Local machine holds canonical store; seed is just a backup
- **Rejected**: Loses portability; seed becomes a dumb mirror; no offline optimization; no identity custody

### B. Cloud-Based Sync (instead of USB Ethernet)

- Use cloud storage (S3/GCS) for multi-machine sync
- **Rejected**: Requires internet; exposes neural state to third parties; high latency; no physical security

### C. USB HID (Keyboard Emulation) for Auto-Launch

- Emulate keyboard to auto-open management URL
- **Rejected**: Indistinguishable from BadUSB attack; blocked by endpoint security; fragile across OSes

### D. Bluetooth for Control Plane

- Use Bluetooth instead of USB Ethernet
- **Rejected**: Higher latency; worse pairing UX; no mass storage channel; less reliable

### E. Electron-Based Launcher

- Use Electron for cross-platform launcher
- **Rejected**: ~80 MB binary (vs ~3 MB for wry/tao); cannot run portably from USB drive

### F. Symmetric Architecture (both peers equal)

- No designated authority; CRDT-style eventual consistency
- **Rejected**: Adds complexity; witness chain requires a single signer; identity custody requires a designated holder; epoch gating prevents forks

### G. NCM USB Ethernet (instead of RNDIS+ECM)

- NCM is more modern and higher throughput than RNDIS
- **Deferred to v1+**: Windows requires third-party driver for NCM; RNDIS+ECM covers all three platforms natively

## Consequences

### Positive

- **Portable intelligence**: Plug seed into any machine, get full neural context in seconds
- **Zero-install management UI**: USB drive + one-click launcher works without installing anything
- **Custody + serialization authority**: Witness chain integrity guaranteed; no fork risk from concurrent hosts
- **Continuous optimization**: Compaction, quantization, consolidation run even when host is off
- **SOTA compute on host**: AVX2/NEON SIMD, parallel k-NN, LRU cache, optional GPU
- **Fully configurable**: Every parameter tunable via TOML config + env vars + performance profiles
- **Graceful degradation**: Seed disconnect -> seamless fallback to local-only mode
- **Secure by design**: Key custody on seed; mTLS transport; physical pairing; write gating; read-only USB
- **Multi-machine support**: Plug seed into different machines; all sync to same canonical store
- **Cross-platform**: Windows 10+, macOS 12+, Linux -- single gadget image
- **Immediate value for early adopters**: Demo app, starter data, SDK, simulation mode
- **Architectural continuity**: Same RVF format from seed to v0 to chip -- no reimport

### Negative

- **USB dependency**: Requires physical USB-C connection (mitigated by WiFi fallback for paired hosts in v1+)
- **Pi Zero 2 W performance ceiling**: ARM Cortex-A53 is modest (mitigated: seed handles custody/serialization, not compute)
- **Cross-compilation complexity**: Building launchers for 4+ targets adds CI/CD complexity
- **Sync conflicts**: Multi-host scenarios can produce epoch conflicts (mitigated: write gating + configurable resolution)
- **Power draw**: Pi Zero 2 W draws ~350 mA (mitigated: most USB-C ports supply 500+ mA)

### Risks

| Risk | Likelihood | Impact | Mitigation |
|------|-----------|--------|------------|
| RNDIS driver missing on some Windows builds | Low | Medium | Include signed `.inf` on mass storage |
| macOS Gatekeeper blocks unsigned launcher | Medium | Low | Sign with Developer ID; `open.html` deep-link fallback |
| USB power insufficient | Low | High | Low-power mode; document power requirements |
| Seed storage exhaustion | Medium | Medium | Aggressive compaction + quantization; configurable max size |
| Write gating epoch conflict under high contention | Medium | Low | Retry with backoff; typical use is single-host |
| Seed hardware failure | Low | High | Export/backup API; local cache preserves recent state |
| Witness chain fork (multi-host race) | **Eliminated** | N/A | Write gating prevents forks: seed serializes all epoch advances |

## Implementation Plan

### Phase 1: Hybrid RVF Core (DONE)

- [x] `src/rvf/config.rs` -- Full configuration system with performance profiles
- [x] `src/rvf/compute.rs` -- SIMD-accelerated compute engine with parallel k-NN and LRU cache
- [x] `src/rvf/appliance.rs` -- Async HTTP client for seed communication
- [x] `src/rvf/hybrid.rs` -- Unified hybrid store with real compute engine + appliance client
- [x] Update `src/rvf/mod.rs` -- Wire new modules
- [x] Update `Cargo.toml` -- Add `appliance` feature flag
- [x] `tests/rvf_hybrid_test.rs` -- Integration tests (25 passing)
- [x] Remove all stubs; use real ComputeEngine, ApplianceClient, config types

### Phase 2: USB Gadget + Seed Agent (DONE)

- [x] `scripts/cognitum/setup-gadget.sh` -- configfs composite gadget (RNDIS + ECM), idempotent UDC binding
- [x] `scripts/cognitum/setup-network.sh` -- USB Ethernet + Avahi mDNS + firewall (WiFi isolation), systemd-safe
- [x] `scripts/cognitum/build-gadget-image.sh` -- FAT32 image builder with demo content
- [x] `scripts/cognitum/cognitum-agent.service` -- systemd service (Type=simple, ExecStartPre=- non-fatal)
- [x] `scripts/cognitum/cognitum-tmpfiles.conf` -- tmpfs /var/log/cognitum persistence
- [x] `scripts/cognitum/install.sh` -- One-shot Pi installer (12 steps, all completed on device)
- [x] Device installed: ID `751b88ea-89f0-4818-8d75-bd15ba88d2e8`, pending reboot for USB gadget
- [ ] Test: Pi appears as USB drive + Ethernet on all 3 platforms (blocked on reboot)

### Phase 3: Seed Agent HTTP API (DONE — shell agent)

- [x] Implement `cognitum-agent` as shell agent (30 endpoints, deployed to `/opt/cognitum/cognitum-agent`)
- [x] Core endpoints: status, identity, store CRUD, pairing (with 30s button window)
- [x] Custody endpoints: witness, sign, verify, attestation, epoch
- [x] Optimizer endpoints: status, trigger, metrics, config
- [x] Sync endpoints: delta pull, delta push with epoch gating + content hash validation
- [x] Delta stream: SSE endpoint for 7 real-time event types (ingest, delete, compact, witness, tier-promote, sync, optimize)
- [x] Background optimization loop (compaction, quantization, consolidation, gadget image rebuild)
- [x] Binds to `0.0.0.0:8443` (works before network setup completes)
- [x] `SeedWins` default conflict resolution, `OnWrite` default sync mode
- [x] `strict-witness` feature flag for witness verification
- [ ] Rewrite as compiled Rust binary (`axum` or `hyper`) for production performance
- [ ] mTLS listener with Ed25519 device identity + pairing bootstrap (currently self-signed TLS)

### Phase 4: Platform Launchers + Management UI (1 week)

- [ ] Windows launcher (wry/tao WebView2, RNDIS detection)
- [ ] macOS launcher (WKWebView app bundle, ECM detection)
- [ ] macOS Gatekeeper fallback: `open.html` deep-link to `https://169.254.42.1:8443`
- [ ] Linux launcher (shell script, browser fallback)
- [ ] Management UI: dashboard, pairing, store browser, profiles, optimization status
- [ ] Delta engine visualization: live state transitions, witness growth, tier movement
- [ ] Coherence monitor: structural metrics dashboard
- [ ] Guided onboarding wizard (pair -> demo -> import -> query)
- [ ] Test: full flow on Windows, macOS, Linux

### Phase 5: Developer SDK + Simulation (1 week)

- [ ] `ruvector-seed-client` crate: pair, sync, submit_delta, query, witness, attestation
- [ ] 50-line example: ingest embeddings and query
- [ ] Virtual seed mode: `cognitum-agent --virtual --bind 127.0.0.1:8443`
- [ ] Benchmark harness: measure all operations in benchmark table
- [ ] Publish crate to crates.io (or private registry)

### Phase 6: Pre-Sale Experience (1 week)

- [ ] Preloaded demo RVF datasets (10K sample embeddings, coherence corpus)
- [ ] Demo apps: coherence monitor, semantic search, embeddings explorer
- [ ] Interactive tutorial bundled on USB drive
- [ ] Data import wizard: folder -> embeddings -> RVF
- [ ] Desktop app auto-detect seed insertion
- [ ] README.txt with non-technical benefit statements
- [ ] Fill benchmark table with measured values

### Phase 7: Commercial Factory Image (1 week)

- [ ] `scripts/cognitum/build-image.sh` -- Reproducible Pi image from clean Raspbian base
- [ ] First-boot service: generate Ed25519 keypair + UUID on initial power-on
- [ ] Read-only root filesystem with writable overlay for `/var/lib/cognitum/`
- [ ] Remove all dev artifacts: SSH keys, bash history, apt cache, logs
- [ ] Factory reset: GPIO button hold (10s) wipes identity + store
- [ ] Security hardening: no default password, SSH disabled, AppArmor, firewall
- [ ] OTA update mechanism via WiFi (delta updates for agent + gadget image)
- [ ] Test: flash clean image -> first-boot -> pairing -> demo -> full operation

### Phase 8: Security Hardening + Polish (1 week)

- [ ] mTLS certificate rotation
- [ ] Rate limiting on API endpoints
- [ ] Tamper detection on boot (witness chain validation)
- [ ] Export/backup API for seed data
- [ ] Penetration test of USB Ethernet interface
- [ ] Fill all TBD benchmark values
- [ ] Final acceptance test (Section 14) on all three platforms

## Known Technical Debt (Rev 5)

Items identified during code review that remain open:

| Item | Status | Severity | Notes |
|------|--------|----------|-------|
| Witness hash is non-cryptographic (XOR/add) | Open | High | Needs SHAKE-256 per spec |
| Witness verification disabled in `store.rs` | Open | Medium | Gated behind `strict-witness` feature flag |
| `danger_accept_invalid_certs(true)` in appliance.rs | Intentional | Low | Required for self-signed TLS; needs mTLS later |
| `push_to_seed` sends ALL vectors, not deltas | Open | Medium | Should send only vectors since last sync epoch |
| `live_vectors()` clones all vectors on every call | Fixed | -- | `live_vector_data(slot)` returns `&[f32]` zero-copy slice; `live_vectors_ref()` also available |
| NEON intrinsics: detection added, scalar fallback | Partial | Low | `float32x4_t` + `vfmaq_f32` implemented, needs hardware test on Pi |
| SSE4.2 fallback for x86_64 without AVX2 | Done | -- | 4-wide `_mm_*` cosine/L2/dot implemented |
| Seed agent is shell script, not compiled binary | Fixed | -- | Compiled Rust binary since Rev 5; 2.27 MB stripped ARM ELF |
| Auto-pair on boot (security gap) | Fixed | -- | Rev 7: seed mode boots unpaired, loads from persistent file |
| Path traversal in import/export | Fixed | -- | Rev 7: `canonicalize()` + directory allowlist |
| No firmware OTA endpoint | Fixed | -- | Rev 7: `GET/POST /firmware/status|update` with A/B slot swap |
| OTA bundles not Ed25519-signed | Open | Medium | Currently accepts unsigned squashfs; needs build-key signature verification |
| No mTLS (client cert) | Open | High | Self-signed TLS only; needs client certificate infrastructure |
| No dm-verity on squashfs slots | Open | Medium | Specified in ADR-045 Section 9.4; not yet implemented |
| No rate limiting on API | Open | Low | GCRA rate limiter specified in ADR-045 Section 9.7; not yet implemented |

## Success Metrics

| Metric | Target | Rationale |
|--------|--------|-----------|
| Time from plug-in to warm-start query | < 15 seconds | USB enum (3s) + mount (2s) + sync (5s) + first query |
| SIMD query speedup (8-dim) | >= 4x vs scalar | AVX2 processes 8 floats in one instruction |
| Parallel k-NN speedup (10K vectors) | >= 3x on 4-core | Linear scaling with core count |
| Query cache hit latency | < 1 us | HashMap lookup, no computation |
| Seed sync delta (1000 vectors) | < 2 seconds | Over USB Ethernet (~100 Mbps) |
| Background compaction savings | >= 20% file size | After 30 days of typical use |
| Quantization storage reduction | >= 4x for cold vectors | Binary quantization (32x) for rarely accessed |
| Platforms supported | Win10+, macOS12+, Ubuntu22+ | Covers 95%+ desktop users |
| Launcher binary size | < 5 MB per platform | Fits on 16 MB gadget image |
| API response latency | < 50 ms | Over USB Ethernet link-local |
| Witness chain integrity | 100% | Seed-signed, SHAKE-256 linked |
| Graceful degradation | 0 data loss on disconnect | Local cache preserves all pending writes |
| Epoch conflict rate | < 1% typical | Single-host is dominant use case |
| Acceptance test pass rate | 100% | All 9 steps in Section 14 |

## Targeted Questions (Answered)

**Q1: Does the seed execute RVF apps locally, or is it strictly authority/optimizer/delivery?**

A: The seed is **strictly authority + optimizer + delivery** in v0. It does not run user-facing RVF applications. The demo apps (coherence monitor, semantic search) run in the **host's WebView** and call the seed's API for data. The seed serves data and manages state; the host renders UI and runs compute. Local app execution on the seed is deferred to the v0 appliance (Pi 5) which has sufficient resources.

**Q2: Who is the first target buyer?**

A: **Developers who want to tinker** — and specifically, developers optimizing performance and validating coherence control. The seed's UI should be developer-friendly first: real metrics, raw data, CLI-accessible SDK, simulation mode. Consumer-friendly polish comes in v0 appliance. The pre-sale narrative is: "This is the first nerve ending of a larger organism. Build on it."

**Q3: Primary narrative — performance, agents, or coherence?**

A: **Coherence control**. The seed's unique proposition is not raw speed (hosts are faster) or agent execution (deferred to v0). It is that the seed provides **provable structural coherence** — every state transition is witnessed, every write is gated, every pattern is optimized under a single custody authority. The killer demo is the coherence monitor showing this in real time.

**Q4: Seed positioning — developer tool, research instrument, or production trust anchor?**

A: **Developer tool first**, evolving into a production trust anchor. The seed ships with SDK, simulation mode, benchmark table, and raw API access. It earns trust through transparency (open metrics, witness chain audit trail). Production trust anchor status comes after benchmarks are filled and the acceptance test consistently passes.

## References

- [Linux USB Gadget API](https://www.kernel.org/doc/html/latest/usb/gadget_configfs.html) -- configfs composite gadget
- [Pi Zero USB Gadget Mode](https://www.raspberrypi.com/documentation/computers/config_txt.html#dwc2) -- dwc2 OTG controller
- ADR-026: Cross-Platform Backend Architecture -- wry/tao WebView desktop app
- ADR-037: RVF Integration -- secure persistent neural state, witness chains, COW branching, encryption
- ADR-036: OSpipe Native Integration -- screen embedding store (separate 384-dim .rvf)
- [RNDIS](https://docs.microsoft.com/en-us/windows-hardware/drivers/network/overview-of-remote-ndis--rndis-) -- Windows USB Ethernet
- [CDC-ECM](https://www.usb.org/document-library/class-definitions-communication-devices-12) -- Mac/Linux USB Ethernet
- [Avahi mDNS](https://avahi.org/) -- Zero-configuration networking
- [ChaCha20-Poly1305](https://tools.ietf.org/html/rfc8439) -- AEAD encryption (IETF RFC 8439)
- [Ed25519](https://tools.ietf.org/html/rfc8032) -- Digital signatures (IETF RFC 8032)
- Existing: `src/rvf/` -- RVF store, patterns, EWC state, encryption, profiles, witness
- Existing: `src/accel/` -- CPU capabilities, SIMD optimizer
- Existing: `src/ai/gpu.rs` -- GPU detection
