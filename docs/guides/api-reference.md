# Cognitum Seed — API Reference

Base URL: `https://169.254.42.1:8443` (USB) or `https://cognitum.local:8443` (mDNS)

## Authentication

Most write endpoints require a bearer token obtained via pairing:

```
Authorization: Bearer cog_<token>
```

Read-only endpoints (status, identity) are accessible without authentication.

## Endpoints

### Status & Identity

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/` | No | HTML API explorer |
| GET | `/guide` | No | Interactive dashboard |
| GET | `/api/v1/status` | No | Device status, vector count, epoch |
| GET | `/api/v1/identity` | No | Device UUID, public key, firmware version |

### Pairing

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/pair/status` | No | Pairing state, window status |
| GET | `/api/v1/pair/clients` | Token | List paired clients |
| POST | `/api/v1/pair` | No* | Pair a new client (window must be open) |
| POST | `/api/v1/pair/window` | Localhost | Open/close pairing window |
| DELETE | `/api/v1/pair/{client_id}` | Token | Unpair a client |

### Vector Store

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/store/status` | No | Vector count, file size, epoch, dead space |
| POST | `/api/v1/store/ingest` | Token | Ingest vectors (batch) |
| POST | `/api/v1/store/query` | Token | k-NN similarity search |
| POST | `/api/v1/store/delete` | Token | Delete vectors by ID |
| POST | `/api/v1/store/compact` | Token | Compact store (reclaim dead space) |
| GET | `/api/v1/store/sync` | Token | Pull all live vectors (full sync) |
| POST | `/api/v1/store/sync` | Token | Push vectors |
| GET | `/api/v1/store/deleted` | Token | List deleted IDs |
| GET | `/api/v1/store/graph/stats` | No | kNN graph statistics |

### Witness Chain

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/witness/chain` | No | Chain depth, head hash, epoch |
| POST | `/api/v1/witness/verify` | No | Verify chain integrity |

### Custody

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/custody/epoch` | No | Current custody epoch |
| POST | `/api/v1/custody/witness` | Token | Create custody witness |
| POST | `/api/v1/custody/sign` | Token | Sign data with device key |
| POST | `/api/v1/custody/verify` | No | Verify a signature |
| GET | `/api/v1/custody/attestation` | No | Current attestation |
| GET | `/api/v1/custody/proof-stats` | No | Proof construction statistics |

### Security

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/security/status` | No | Security posture overview |
| GET | `/api/v1/security/build-key` | No | Build key status |

### Optimization

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/optimize/status` | No | Optimization status |
| POST | `/api/v1/optimize/trigger` | Token | Trigger optimization cycle |
| GET | `/api/v1/optimize/metrics` | No | Optimization metrics |

### Boundary Analysis

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/boundary` | No | Current boundary state |
| POST | `/api/v1/boundary/recompute` | Token | Trigger boundary recomputation |

### Sensor

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/sensor/status` | No | Sensor subsystem status |
| GET | `/api/v1/sensor/gpio/{pin}` | No | Read GPIO pin |
| POST | `/api/v1/sensor/gpio/{pin}` | Token | Write GPIO pin |
| GET | `/api/v1/sensor/drift` | No | Drift detection events |
| POST | `/api/v1/sensor/calibrate` | Token | Calibrate sensors |

### Temporal

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/temporal/status` | No | Temporal coherence state |
| GET | `/api/v1/temporal/ruptures` | No | Detected rupture events |
| GET | `/api/v1/temporal/phases` | No | Phase analysis |

### Thermal / DVFS

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/thermal/status` | No | CPU temperature, throttle state |
| GET | `/api/v1/thermal/profile` | No | Silicon DVFS profile |
| POST | `/api/v1/thermal/overclock` | Token | Apply frequency profile |

### Delta Sync

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/delta/stream` | Token | Incremental sync (query: `since_epoch`) |
| GET | `/api/v1/delta/history` | Token | Sync history |

### Profiles

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/profiles` | No | List workload profiles |
| POST | `/api/v1/profiles` | Token | Create profile |

### Delivery & Upgrade

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/api/v1/delivery/image` | Token | Firmware image |
| POST | `/api/v1/upgrade` | Token | Browser-mediated OTA |

## Request/Response Examples

### Ingest Vectors

```bash
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/ingest \
  -H "Authorization: Bearer cog_abc123" \
  -H "Content-Type: application/json" \
  -d '{
    "vectors": [
      {"id": 1, "vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]},
      {"id": 2, "vector": [0.9, 0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2]}
    ]
  }'
# → {"accepted": 2, "rejected": 0, "epoch": 42}
```

### Query

```bash
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/query \
  -H "Authorization: Bearer cog_abc123" \
  -H "Content-Type: application/json" \
  -d '{
    "vector": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
    "k": 5,
    "metric": "cosine"
  }'
# → [{"id": 1, "distance": 0.0, "metadata": []}, ...]
```

### Delta Sync

```bash
# Get all vectors added since epoch 100
curl -sk https://169.254.42.1:8443/api/v1/delta/stream?since_epoch=100 \
  -H "Authorization: Bearer cog_abc123"
```
