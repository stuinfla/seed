# ADR-054: WASM Bridge for Browser-Side Compute Offload

| Field | Value |
|-------|-------|
| **Status** | Proposed |
| **Revision** | 1 |
| **Date** | 2026-02-25 |
| **Authors** | ruv, claude-flow |
| **Depends on** | ADR-038 (Cognitum Seed), ADR-046 (Vector Store v2), ADR-048 (Bearer Token Auth), ADR-053 (Graph Transformer / LSH) |

## Context

The Cognitum Seed is a Pi Zero 2 W (512 MB RAM, 4× Cortex-A53 @ 1 GHz) serving as the authoritative vector store. All queries, witness verification, boundary analysis, and kNN graph operations currently execute on-device. When multiple browser clients connect simultaneously, the Pi becomes the bottleneck — every search is an O(n) scan on a single-threaded HTTP handler behind a 32-thread semaphore.

Meanwhile, each connected browser runs on a laptop or desktop with 10–100× more compute, memory, and parallelism than the Pi. Today that compute sits idle — the browser only renders JSON responses.

The RuVector project (`c:\Users\ruv\ruvector`) already ships **25 WASM crates** compiled to `wasm32-unknown-unknown` via `wasm-bindgen`. These are production-quality modules covering vector search, delta sync, graph databases, sublinear solvers, attention mechanisms, LoRA adaptation, neuromorphic search, and CRDT-based distributed ledgers. They are the exact algorithms running natively on the Pi, repackaged for browser execution.

### The opportunity

Flip the architecture: the Pi becomes a **write authority and sync server**; browsers become **compute replicas** running the same algorithms via WASM. Reads scale horizontally with the number of connected clients. The Pi's workload drops to append-only writes + delta serving.

### Existing infrastructure that enables this

| Component | Location | Role |
|-----------|----------|------|
| Append-only RVF log | `rvf_bridge.rs` | Immutable event stream — any client can replay |
| Epoch-based delta sync | `GET /api/v1/delta/stream`, `GET /store/sync` | Incremental replication to clients |
| Deletion tombstones | `GET /api/v1/store/deleted` | Client prunes local replica |
| SHA-256 witness chain | `GET /api/v1/witness/chain` | Client verifies log integrity |
| Bearer token auth | ADR-048 | Client authenticates for sync |
| `guide.html` | `GET /guide` | Self-contained HTML dashboard already served by Pi |
| USB drive `open.html` | `COGNITUM` FAT32 image | `file://` launcher with HTTP beacon |

### Design constraints

1. **Single-file property**: `guide.html` is a self-contained HTML file compiled into the binary (`GUIDE_HTML` const) and also served from the `COGNITUM` USB FAT32 image. Tier 1 WASM must be inlineable as base64 without breaking `file://` origin.
2. **Binary size budget**: Pi ARM binary is 1.4 MB. Serving WASM files from flash adds to the 16 MB gadget image. Total WASM budget: <500 KB gzip.
3. **Memory budget on Pi**: Serving WASM blobs is a read-from-disk operation. The Pi does not execute WASM — it only stores and transmits the files.
4. **Offline operation**: After initial sync, the browser must function fully for reads without network connectivity. Writes queue locally and replay on reconnect.
5. **Trustless verification**: Witness chain verification MUST run client-side. Asking the Pi to verify its own integrity defeats the purpose.
6. **No new build toolchain on Pi**: WASM files are cross-compiled on CI (x86_64) and deployed to the Pi as static assets. The Pi never runs `wasm-pack`.

## Decision

Introduce a **WASM Bridge** architecture where the Pi serves pre-compiled RuVector WASM modules and the browser instantiates them as a local compute replica. The bridge has three tiers, matching deployment size constraints.

### Architecture Overview

```
┌─────────────────────────────────────────────────────────────┐
│                     Browser Client                          │
│  ┌───────────────────────────────────────────────────────┐  │
│  │                  CognitumBridge (JS)                   │  │
│  │  ┌─────────────┐ ┌──────────────┐ ┌───────────────┐  │  │
│  │  │ micro-hnsw   │ │ ruvector-wasm│ │ ruvector-      │  │  │
│  │  │ -wasm        │ │ (full DB)    │ │ attention-wasm │  │  │
│  │  │ <12KB inline │ │ lazy-load    │ │ LSH+flash      │  │  │
│  │  └──────┬───────┘ └──────┬───────┘ └──────┬────────┘  │  │
│  │         │                │                │            │  │
│  │  ┌──────┴────────────────┴────────────────┴─────────┐  │  │
│  │  │              SyncEngine                           │  │  │
│  │  │  ruvector-delta-wasm (capture/apply)              │  │  │
│  │  │  IndexedDB (persistent cache)                     │  │  │
│  │  │  Witness verifier (SHA-256, client-side)          │  │  │
│  │  └──────────────────────┬───────────────────────────┘  │  │
│  └─────────────────────────┼─────────────────────────────┘  │
│                            │ HTTPS (delta sync, writes)     │
│                            ▼                                │
│  ┌──────────────────────────────────────────────────────┐   │
│  │              Pi Zero 2 W (Authority)                  │   │
│  │  - Append-only RVF log (write authority)              │   │
│  │  - Witness chain extension                            │   │
│  │  - Identity + pairing + custody (hardware-bound)      │   │
│  │  - Delta stream server (epoch-based)                  │   │
│  │  - Static WASM file server (/wasm/*.wasm)             │   │
│  └──────────────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────────────┘
```

### Operation Split

| Operation | Executes | Reason |
|-----------|----------|--------|
| Vector query (cosine, L2, dot) | Browser WASM | Offloads O(n) scan from Pi entirely |
| LSH approximate search | Browser WASM | Sublinear search at zero Pi cost |
| kNN graph exploration | Browser WASM | Graph walk is CPU-heavy |
| Boundary analysis | Browser WASM | Solver + graph combination |
| Witness chain verification | Browser WASM | **Trustless** — Pi must not vouch for itself |
| Content-hash dedup check | Browser WASM | Predict ID before upload, save bandwidth |
| Vector normalization/validation | Browser WASM | Reject bad input before ingest |
| Temporal tensor compression | Browser WASM | Compress before upload to Pi |
| Online LoRA adaptation | Browser WASM | Browser learns local query patterns |
| **Ingest (append to log)** | **Pi only** | Write authority; witness chain integrity |
| **Delete (tombstone)** | **Pi only** | Write authority |
| **Custody sign** | **Pi only** | Ed25519 private key never leaves device |
| **Pairing / identity** | **Pi only** | Hardware-bound |
| **Delta sync serve** | **Pi only** | Source of truth |
| **Witness chain extend** | **Pi only** | Append-only; new hashes require device key |

### Tier 1: Inline in guide.html (~100 KB gzip)

Compiled as base64-encoded WASM embedded directly in the HTML. Works from `file://` origin (USB drive launcher). No additional network requests.

| Module | Source Crate | Size (gzip) | Capability |
|--------|-------------|-------------|------------|
| `micro-hnsw` | `micro-hnsw-wasm` | ~12 KB | Instant kNN search (32 vectors/core × 256 cores, beam search, neuromorphic SNN) |
| `delta-engine` | `ruvector-delta-wasm` | ~18 KB | Delta capture, apply, SIMD-accelerated diff, shared memory zero-copy |
| `witness-verify` | SHA-256 extracted from `ruvector-wasm` kernel-pack | ~12 KB | Client-side witness chain re-walk and integrity verification |
| `dag-viz` | `ruvector-dag-wasm` | ~8 KB | Minimal DAG for witness chain and kNN graph visualization |
| `temporal-compress` | `ruvector-temporal-tensor-wasm` | ~10 KB | Temporal tensor compression before Pi upload |
| JS bridge glue | `wasm-bindgen` generated | ~8 KB | Type conversions, Promise wrappers |
| **Total** | | **~68 KB** | |

**Inline encoding**: Base64 adds 33% overhead → ~90 KB in HTML. Gzip of the full HTML page absorbs most of this.

**Instantiation**:
```javascript
// Decode base64 → ArrayBuffer → WebAssembly.instantiate
const wasmBytes = Uint8Array.from(atob(WASM_B64), c => c.charCodeAt(0));
const { instance } = await WebAssembly.instantiate(wasmBytes, imports);
```

### Tier 2: Lazy-load from Pi `/wasm/` endpoint (~200 KB)

Fetched on demand when the user opens advanced dashboard panels. Requires network connectivity to the Pi.

| Module | Source Crate | Size (gzip) | Capability |
|--------|-------------|-------------|------------|
| `vectordb` | `ruvector-wasm` | ~80 KB | Full VectorDB: insert, search, delete, batch, SIMD, IndexedDB persistence, kernel-pack |
| `attention` | `ruvector-attention-wasm` | ~35 KB | Scaled dot-product, multi-head, hyperbolic, linear, flash, local-global, MoE attention |
| `math` | `ruvector-math-wasm` | ~30 KB | Optimal transport (Sinkhorn, Wasserstein), Fisher information, spherical geometry |
| `graph` | `ruvector-graph-wasm` | ~40 KB | Full graph DB: nodes, edges, hyperedges, Cypher queries, temporal hyperedges |
| **Total** | | **~185 KB** | |

**Loading strategy**: `<link rel="modulepreload">` hint in guide.html head. Actual `import()` deferred until the user opens the relevant panel (e.g., "Graph Explorer", "Advanced Search").

### Tier 3: Optional power-user modules (~300 KB)

Available via a "Download WASM Pack" button in the guide. Stored in IndexedDB for subsequent sessions.

| Module | Source Crate | Size (gzip) | Capability |
|--------|-------------|-------------|------------|
| `solver` | `ruvector-solver-wasm` | ~45 KB | Sublinear sparse linear solver, PageRank, complexity estimation |
| `learning` | `ruvector-learning-wasm` | ~25 KB | Rank-2 LoRA, <100us adaptation, per-operator scoping |
| `nervous` | `ruvector-nervous-system-wasm` | ~40 KB | BTSP one-shot learning, HDC 10K-bit hypervectors, WTA, global workspace |
| `domain` | `ruvector-domain-expansion-wasm` | ~35 KB | Cross-domain transfer, Meta Thompson Sampling, PolicyKernel search |
| `economy` | `ruvector-economy-wasm` | ~30 KB | CRDT ledger, stake/slash, reputation — for multi-seed swarm credits |
| `gnn` | `ruvector-gnn-wasm` | ~40 KB | Graph neural networks: message passing, node classification |
| `sparse` | `ruvector-sparse-inference-wasm` | ~50 KB | GGUF model loading, sparse inference engine |
| `exotic` | `ruvector-exotic-wasm` | ~30 KB | Exotic distance metrics and experimental algorithms |
| **Total** | | **~295 KB** | |

### Sync Protocol

The sync engine uses the existing Pi API endpoints with no server-side changes:

```
INITIAL LOAD (first connect or empty IndexedDB):
  Browser → GET /api/v1/store/sync
  ← All live vectors (JSON array of {id, vector, metadata})
  → ruvector-delta-wasm: load into local store
  → IndexedDB: persist for offline use
  → Store last_epoch

INCREMENTAL SYNC (subsequent connects, periodic poll):
  Browser → GET /api/v1/delta/stream?since_epoch={last_epoch}
  ← Vectors with epoch > last_epoch
  → ruvector-delta-wasm: apply deltas to local store
  → IndexedDB: update persisted cache
  → Update last_epoch

  Browser → GET /api/v1/store/deleted
  ← Set of deleted IDs
  → Remove from local store + IndexedDB

WITNESS VERIFICATION (on demand or on sync):
  Browser → GET /api/v1/witness/chain
  ← Chain of SHA-256 hashes
  → Tier 1 witness-verify WASM: re-walk chain, compare roots
  → Display verified/unverified badge in UI

WRITE (ingest):
  Browser → POST /api/v1/store/ingest  (JSON body)
  ← { accepted, rejected, epoch }
  → Trigger incremental sync to pull authoritative state
  → (Optional: optimistic local insert, reconcile on sync)

OFFLINE QUEUE:
  If Pi unreachable:
    → Queue writes in IndexedDB
    → All reads served from local WASM store
    → On reconnect: replay queue → POST /store/ingest → sync
```

**Sync budget** (20k vectors, dim=8):
- Full sync payload: 20,000 × (8 + 8×4) = ~800 KB JSON (~200 KB gzip)
- Delta sync (100 new vectors): ~4 KB
- Witness chain (20k entries): ~640 KB (~160 KB gzip)
- Over USB Ethernet: full sync < 100 ms; delta < 5 ms

### Pi-Side Changes

#### 1. Static WASM endpoint: `GET /wasm/{module}.wasm`

New route in `api.rs` serving pre-compiled WASM files from `/opt/cognitum/wasm/`:

```rust
("GET", p) if p.starts_with("/wasm/") && p.ends_with(".wasm") => {
    let filename = &p[6..]; // strip "/wasm/"
    handle_wasm_file(filename, state)
}
```

Files served with:
- `Content-Type: application/wasm`
- `Cache-Control: public, max-age=86400, immutable` (content-addressed by build hash)
- `Access-Control-Allow-Origin: *` (CORS for `file://` USB launcher)

No authentication required — WASM modules contain no secrets. They are the same algorithms published on crates.io.

#### 2. WASM manifest: `GET /wasm/manifest.json`

```json
{
  "version": "1.0.0",
  "build": "2026-02-25T12:00:00Z",
  "tiers": {
    "1": {
      "inline": true,
      "modules": ["micro-hnsw", "delta-engine", "witness-verify", "dag-viz", "temporal-compress"]
    },
    "2": {
      "modules": {
        "vectordb": { "file": "ruvector-wasm.wasm", "size": 82400, "sha256": "..." },
        "attention": { "file": "ruvector-attention-wasm.wasm", "size": 36200, "sha256": "..." },
        "math": { "file": "ruvector-math-wasm.wasm", "size": 31000, "sha256": "..." },
        "graph": { "file": "ruvector-graph-wasm.wasm", "size": 41500, "sha256": "..." }
      }
    },
    "3": {
      "modules": {
        "solver": { "file": "ruvector-solver-wasm.wasm", "size": 46000, "sha256": "..." },
        "learning": { "file": "ruvector-learning-wasm.wasm", "size": 25800, "sha256": "..." },
        "nervous": { "file": "ruvector-nervous-system-wasm.wasm", "size": 41000, "sha256": "..." },
        "domain": { "file": "ruvector-domain-expansion-wasm.wasm", "size": 36000, "sha256": "..." },
        "economy": { "file": "ruvector-economy-wasm.wasm", "size": 31000, "sha256": "..." },
        "gnn": { "file": "ruvector-gnn-wasm.wasm", "size": 41200, "sha256": "..." },
        "sparse": { "file": "ruvector-sparse-inference-wasm.wasm", "size": 51000, "sha256": "..." },
        "exotic": { "file": "ruvector-exotic-wasm.wasm", "size": 30500, "sha256": "..." }
      }
    }
  }
}
```

The SHA-256 hashes enable client-side integrity verification of downloaded modules using the same witness-verify WASM (Tier 1 bootstraps trust for Tier 2+3).

#### 3. guide.html Tier 1 integration

The build script (`scripts/cognitum/build-guide.sh`) base64-encodes the Tier 1 WASM bundle and injects it into the HTML template:

```html
<script id="cognitum-wasm-tier1" type="application/wasm-base64">
  ${BASE64_ENCODED_WASM_BUNDLE}
</script>
<script type="module">
  import { CognitumBridge } from './cognitum-bridge.mjs';
  const bridge = await CognitumBridge.init({
    wasmSource: document.getElementById('cognitum-wasm-tier1').textContent,
    apiBase: window.location.origin,  // or discovered via USB beacon
    persistCache: true,  // IndexedDB
  });
  window.cognitum = bridge;
</script>
```

#### 4. Gadget image update

The 16 MB FAT32 `COGNITUM` USB image gains a `/wasm/` directory with Tier 1 WASM inlined in `guide.html` and Tier 2 WASM as standalone files:

```
COGNITUM (USB drive)
├── guide.html          ← Tier 1 WASM inlined (~90 KB added)
├── open.html           ← USB launcher (unchanged)
├── wasm/
│   ├── manifest.json
│   ├── ruvector-wasm.wasm
│   ├── ruvector-attention-wasm.wasm
│   ├── ruvector-math-wasm.wasm
│   └── ruvector-graph-wasm.wasm
├── launch.sh
└── README.txt
```

Total WASM on USB: ~350 KB. Well within the 16 MB image budget.

### JS API Surface: CognitumBridge

```typescript
interface CognitumBridge {
  // Lifecycle
  static init(opts: BridgeOptions): Promise<CognitumBridge>;
  connect(apiBase: string): Promise<void>;
  disconnect(): void;
  readonly connected: boolean;
  readonly synced: boolean;
  readonly lastEpoch: number;

  // Queries (local WASM — zero network)
  query(vector: Float32Array, opts?: QueryOptions): SearchResult[];
  queryLSH(vector: Float32Array, k: number): SearchResult[];  // Tier 2
  queryAttention(vector: Float32Array, mechanism: string): SearchResult[];  // Tier 2

  // Witness verification (local WASM — trustless)
  verifyWitnessChain(): Promise<VerifyResult>;
  verifyEntry(id: number): Promise<boolean>;

  // Sync
  sync(): Promise<SyncResult>;
  readonly pendingWrites: number;

  // Write (network — goes to Pi)
  ingest(entries: IngestEntry[]): Promise<IngestResult>;
  delete(ids: number[]): Promise<DeleteResult>;

  // Diagnostics (local)
  status(): StoreStatus;
  lshStats(): LshStats;
  graphStats(): GraphStats;  // Tier 2

  // Advanced (Tier 2+3, lazy-loaded)
  loadModule(name: string): Promise<void>;
  wasserstein(a: Float32Array[], b: Float32Array[]): number;  // Tier 2 math
  pagerank(adjacency: SparseMatrix): Float32Array;  // Tier 3 solver
  loraAdapt(feedback: AdaptFeedback): void;  // Tier 3 learning
}

interface BridgeOptions {
  wasmSource?: string;           // Base64 Tier 1 WASM (for file:// origin)
  apiBase?: string;              // Pi URL for network mode
  persistCache?: boolean;        // IndexedDB persistence
  syncIntervalMs?: number;       // Auto-sync interval (default: 5000)
  offlineQueue?: boolean;        // Queue writes when disconnected
}

interface QueryOptions {
  k?: number;                    // Default: 10
  metric?: 'cosine' | 'l2' | 'dot';  // Default: 'cosine'
  filter?: MetadataFilter[];
}

interface SearchResult {
  id: number;
  distance: number;
  metadata: MetadataEntry[];
}

interface VerifyResult {
  valid: boolean;
  chainLength: number;
  headHash: string;
  verifiedAt: string;
  mismatchAt?: number;           // First mismatched entry index
}
```

### CI/CD: WASM Build Pipeline

New GitHub Actions job in the existing "Build and Release" workflow:

```yaml
wasm-build:
  runs-on: ubuntu-latest
  steps:
    - uses: actions/checkout@v4
      with:
        repository: ruvnet/ruvector
    - uses: dtolnay/rust-toolchain@stable
      with:
        targets: wasm32-unknown-unknown
    - uses: cargo-bins/cargo-binstall@main
    - run: cargo binstall wasm-pack --no-confirm

    # Build each WASM crate
    - run: |
        for crate in micro-hnsw-wasm ruvector-delta-wasm ruvector-wasm \
                      ruvector-attention-wasm ruvector-math-wasm \
                      ruvector-graph-wasm ruvector-solver-wasm \
                      ruvector-learning-wasm ruvector-nervous-system-wasm \
                      ruvector-domain-expansion-wasm ruvector-economy-wasm \
                      ruvector-dag-wasm ruvector-temporal-tensor-wasm \
                      ruvector-gnn-wasm ruvector-sparse-inference-wasm \
                      ruvector-exotic-wasm; do
          wasm-pack build crates/$crate --target web --release --out-dir ../../dist/wasm/$crate
        done

    # Generate Tier 1 bundle (inline base64)
    - run: |
        cat dist/wasm/micro-hnsw-wasm/*.wasm \
            dist/wasm/ruvector-delta-wasm/*.wasm \
            dist/wasm/ruvector-dag-wasm/*.wasm \
            dist/wasm/ruvector-temporal-tensor-wasm/*.wasm \
          | base64 -w0 > dist/wasm/tier1-bundle.b64

    # Generate manifest with SHA-256 hashes
    - run: python3 scripts/generate-wasm-manifest.py dist/wasm/

    - uses: actions/upload-artifact@v4
      with:
        name: cognitum-wasm-modules
        path: dist/wasm/
```

### Security Considerations

| Threat | Mitigation |
|--------|------------|
| Tampered WASM served by compromised Pi | SHA-256 in manifest; Tier 1 (witness-verify) is inline — bootstraps trust for Tier 2+3 |
| WASM module executes malicious code | Modules are deterministic builds from public crates.io source; reproducible build hashes |
| Browser-side replica diverges from Pi | Epoch-based sync; writes always go to Pi; local state is advisory, not authoritative |
| Offline write queue replay attacks | Queue is FIFO with client-side dedup; Pi applies its own dedup via content-hash IDs |
| WASM memory exhaustion (DoS) | `WebAssembly.Memory` has configurable max pages; bridge caps at 64 MB (4 million vectors × dim=8) |
| Cross-origin WASM loading | `file://` origin served from USB image; network origin scoped to Pi IP; CORS headers explicit |

### Performance Projections

| Scenario | Current (Pi-side) | With WASM Bridge (browser-side) |
|----------|-------------------|-------------------------------|
| Query k=10, 20k vectors, cosine | 85 ms (Pi CPU, TLS overhead) | <5 ms (browser WASM, no network) |
| Query k=10, 20k vectors, LSH | N/A (ADR-053 just merged) | <2 ms (browser LSH, sublinear) |
| Witness verify, 20k chain | ~200 ms (Pi SHA-256, ARM) | <50 ms (browser SHA-256, x86 SIMD) |
| 5 concurrent clients querying | 5 × 85 ms serialized = 425 ms | 5 × <5 ms parallel = <5 ms each |
| Boundary analysis, 1k nodes | ~500 ms (Pi, single-thread) | <50 ms (browser, multi-core) |
| Initial sync (20k vectors) | N/A | ~100 ms transfer + 50 ms parse |
| Delta sync (100 new vectors) | N/A | <5 ms transfer + <1 ms apply |

The key win: with 5 browser clients, Pi workload drops from 5×85 ms queries to 1 delta-sync response per 5 seconds (~4 KB). A **100× reduction** in Pi compute load.

### Disk and Memory Budget

| Component | Size | Where |
|-----------|------|-------|
| Tier 1 WASM (inline) | ~90 KB (base64 in HTML) | guide.html in Pi flash + USB image |
| Tier 2 WASM (files) | ~185 KB (gzip on disk) | `/opt/cognitum/wasm/` + USB `/wasm/` |
| Tier 3 WASM (files) | ~295 KB (gzip on disk) | `/opt/cognitum/wasm/` |
| Manifest | <2 KB | `/opt/cognitum/wasm/manifest.json` |
| **Total on Pi** | **~572 KB** | < 4% of 16 MB gadget image |
| Browser WASM memory | 1-64 MB (configurable) | Client-side only; Pi unaffected |
| Browser IndexedDB | ~1-5 MB (20k vectors) | Client-side only; Pi unaffected |

### Migration Path

1. **Phase 1** (this ADR): Tier 1 inline in guide.html. Witness verification + micro-hnsw search + delta sync. No Pi API changes needed — uses existing endpoints.
2. **Phase 2**: `/wasm/` endpoint on Pi. Tier 2 lazy-loading. `CognitumBridge` JS class. IndexedDB persistence.
3. **Phase 3**: Tier 3 optional modules. Multi-seed CRDT economy. LoRA adaptation. Neuromorphic search.
4. **Phase 4**: Web Worker pool for parallel WASM execution. SharedArrayBuffer for zero-copy between workers. Service Worker for offline-first PWA.

### Relationship to Other ADRs

| ADR | Relationship |
|-----|-------------|
| ADR-038 (Cognitum Seed) | Bridge extends the appliance to browser-side compute |
| ADR-046 (Vector Store v2) | Bridge consumes the v2 API endpoints for sync |
| ADR-047 (MCP Proxy) | MCP tools can delegate to browser WASM for compute-heavy operations |
| ADR-048 (Bearer Token Auth) | Sync requests authenticate via bearer token |
| ADR-049 (Verified Proofs) | Proof attestations can be verified client-side via witness chain |
| ADR-053 (Graph Transformer / LSH) | LSH index runs both Pi-side (native) and browser-side (WASM attention crate) |

## Consequences

### Positive

- **Horizontal read scaling**: Each browser is an independent query engine. Pi serves only writes + sync.
- **100× Pi load reduction**: 5 concurrent clients drop from 425 ms cumulative query time to near-zero.
- **Trustless verification**: Witness chain verified in browser SHA-256. The device being audited is not the auditor.
- **Offline operation**: Full read capability without network. Writes queue and replay.
- **Zero new Pi dependencies**: Pi serves static files. All WASM execution is client-side.
- **Reuses 25 existing crates**: No new algorithms — same code paths, different compile target.
- **Progressive enhancement**: Guide works without WASM (server-rendered JSON). WASM adds client-side compute.
- **Multi-device dashboards**: One browser monitors multiple Pi seeds, each with its own WASM replica.
- **Mobile support**: Same WASM runs in mobile browsers, React Native (Hermes), or Capacitor.

### Negative

- **Stale reads**: Browser replica may lag Pi by up to one sync interval (default 5s). Acceptable for dashboard use; not suitable for consistency-critical workloads.
- **Duplicate state**: Each browser holds a full copy of the vector store. At 20k vectors × dim=8, this is ~800 KB per client — negligible for browsers, but scales linearly with vector count.
- **Build complexity**: CI must cross-compile 15 WASM crates in addition to the ARM binary. Adds ~5 minutes to CI pipeline.
- **WASM debugging**: Browser DevTools WASM debugging is less mature than native. Source maps partially mitigate this.
- **No write-through cache**: Browser writes go to Pi, then sync back. No optimistic local insert by default (available as opt-in via `CognitumBridge` config).

### Neutral

- Pi binary size unchanged (WASM files are external static assets).
- Pi memory usage unchanged (no WASM execution on-device).
- Existing API endpoints unchanged (no breaking changes).
- Bearer token auth unchanged (sync uses existing auth flow).

## Acceptance Criteria

| # | Criterion | Validation |
|---|-----------|------------|
| 1 | Tier 1 WASM inlined in guide.html, loads from `file://` origin | Open USB drive `guide.html` in Chrome, verify WASM instantiation in DevTools console |
| 2 | Witness chain verification runs fully client-side | Disconnect Pi after initial sync, verify chain in browser, compare hash with Pi |
| 3 | micro-hnsw search returns results without network | Sync 1000 vectors, disconnect, query returns k=10 results in < 10 ms |
| 4 | Delta sync applies incrementally | Ingest 100 vectors on Pi, verify browser picks them up on next sync without full reload |
| 5 | Total Tier 1 WASM < 100 KB gzip | `wc -c tier1-bundle.wasm.gz` < 102400 |
| 6 | Total all-tier WASM < 500 KB gzip | `du -sh dist/wasm/*.wasm.gz` < 512000 |
| 7 | Pi serves `/wasm/*.wasm` with correct Content-Type | `curl -sI https://169.254.42.1:8443/wasm/ruvector-wasm.wasm` shows `application/wasm` |
| 8 | IndexedDB persistence survives browser restart | Sync, close tab, reopen — bridge loads from IndexedDB without re-sync |
| 9 | Offline write queue replays on reconnect | Queue 10 ingests offline, reconnect, verify all 10 appear on Pi |
| 10 | 5 concurrent browsers query independently | Open 5 tabs, each queries — Pi CPU stays idle (only delta sync traffic) |

## References

- RuVector WASM crates: `c:\Users\ruv\ruvector\crates\*-wasm` (25 crates)
- `ruvector-wasm` (core): Full VectorDB, HNSW, SIMD, IndexedDB, kernel-pack
- `micro-hnsw-wasm`: <12 KB, `no_std`, neuromorphic SNN, 256-core sharding
- `ruvector-delta-wasm`: Delta capture/apply, SIMD, shared memory, streaming
- `ruvector-attention-wasm`: 7 attention mechanisms including flash and LSH-bucket
- `ruvector-nervous-system-wasm`: BTSP, HDC, WTA, global workspace
- `ruvector-learning-wasm`: Rank-2 LoRA, <100us adaptation
- `ruvector-economy-wasm`: CRDT ledger, reputation, stake/slash
- ADR-053: Graph Transformer / LSH integration (Pi-side complement)
- [WebAssembly Spec](https://webassembly.org/)
- [wasm-bindgen](https://rustwasm.github.io/wasm-bindgen/)
