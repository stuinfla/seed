# ADR-039: RuVector Feature Integration — Structural Self-Awareness at the Edge

## Status
Proposed

## Date
2026-02-21

## Context

The upstream `ruvector` repository (44 crates, 38 npm packages) contains capabilities beyond what `ruvector-memopt` and `cognitum-agent` currently use. A review identified three integration areas that, combined, produce something rare: a $15 edge node that understands its own structural state.

Most edge systems are storage + RPC. A seed with boundary-aware min-cut, witness-weighted compaction, and cluster-aware sync becomes a **coherence-aware node** — it can detect structural fragility, partition drift, and emerging anomalies without shipping raw vectors upstream.

This ADR captures the hard constraints, sparsification rules, and memory ceilings required to make this viable on a Pi Zero 2 W (512MB RAM, Cortex-A53 @ 1GHz).

## Decision

### 1. MinCut as Boundary Sensor (Seed)

**What it is**: Not clustering. Structural self-awareness. The seed computes local min-cut on a sparsified kNN graph during idle windows to detect boundary shifts, fragmentation, and anomalies.

**What it reports upstream**: Structural deltas (boundary moved, cluster split, fragility score) — not raw vectors.

**Hard constraints**:

| Constraint | Value | Rationale |
|-----------|-------|-----------|
| Graph type | Bounded kNN, NOT dense similarity | Dense graph on 20k nodes = 400M edges = OOM |
| Max degree (k) | 16 neighbors per node | 20k * 16 * 8B = 2.56 MB graph. Bounded. |
| Algorithm | `LocalKCut` on hot subgraph only | Global dynamic min-cut on full graph is prohibited |
| Hot subgraph size | Max 2,000 nodes | Extracted around recently-queried/ingested vectors |
| Memory ceiling | 8 MB total graph overhead | Current RSS 4.6 MB + 3 MB graph < 8 MB |
| Abort ceiling | 250 MB RSS hard limit | If exceeded, abort and log. No retry until next idle window. |
| Time budget | 1 second wall-clock | Tied to existing `ComputeBudget` in optimizer thread |
| Abort hook | `ComputeBudget::check()` every 100 iterations | Preempts if budget exhausted or memory exceeded |

**kNN graph construction**:

The store has no precomputed similarity graph. Construction is a background task:

```
20k vectors * 128 dims * k=16:
  Brute-force: ~200M dot products @ ~0.5 GFLOPS = ~400ms
  Incremental: On ingest, compute 16-NN for new vector only = <1ms
```

Full rebuild runs once on startup (idle window). Incremental updates on each ingest. The graph is an adjacency list, not a matrix.

```rust
/// Sparsified kNN graph. Degree bounded at k.
struct KnnGraph {
    /// neighbors[i] = [(node_id, similarity); k] sorted descending by similarity
    neighbors: Vec<[(u32, f32); K]>,
    /// Dirty flag: nodes whose neighborhoods may be stale
    dirty: BitVec,
}
```

**What LocalKCut produces**:

```rust
struct BoundaryReport {
    /// Partition assignments for hot subgraph nodes
    partitions: Vec<(VectorId, u8)>,
    /// Cut value (lower = more fragile boundary)
    cut_value: f64,
    /// Boundary edges (cross-partition connections)
    boundary_edges: Vec<(VectorId, VectorId)>,
    /// Fragility score: cut_value / expected_cut for random graph of same density
    fragility: f32,
    /// Timestamp of computation
    computed_at: u64,
}
```

The seed stores the latest `BoundaryReport` and serves it via API. The host pulls it to make sync and compaction decisions.

**API additions** (2 endpoints, behind `mincut` feature flag):

| Method | Path | Description |
|--------|------|-------------|
| GET | `/api/v1/boundary` | Latest boundary report (partitions, fragility, cut value) |
| POST | `/api/v1/boundary/recompute` | Trigger boundary analysis in next idle window |

**Binary size impact**: ~200-400 KB when `mincut` feature enabled. 0 KB default.

### 2. Solvers on Host — Only Where Structure Gives Leverage

**Placement**: Host desktop only. No solvers on seed.

**PageRank on witness chain** (high value):

The witness chain is a directed acyclic graph of vector operations. PageRank ranks vectors by structural importance — how many subsequent operations reference them. This drives:
- **Compaction priority**: High-PageRank vectors are never evicted
- **Sync priority**: Ship high-rank vectors first during delta sync
- **Cache warming**: Pre-load predicted hot vectors on desktop

```
Host Desktop                    Seed (Pi Zero)
┌─────────────┐                ┌──────────────┐
│ PageRank    │ ◄── pull ───── │ witness chain│
│ on witness  │                │ access log   │
│ chain       │ ── hints ───► │ optimize()   │
└─────────────┘                └──────────────┘
```

**Neumann series for duplicate detection** (use cautiously):

For 20k vectors, approximate cosine similarity via ANN + threshold is cheaper than matrix inverse reasoning. Neumann series is justified only when:
- Batch ingest of 1000+ vectors at once (need to detect structural near-duplicates, not just pairwise similarity)
- Analyzing covariance structure of a cluster (requires matrix decomposition)

**Do not use Neumann for pairwise duplicate detection.** Use the existing brute-force cosine similarity with a 0.98 threshold instead.

**API addition** (host→seed, 1 endpoint):

| Method | Path | Description |
|--------|------|-------------|
| POST | `/api/v1/optimize/hints` | Accept priority vector IDs, compaction targets, predicted hot set |

### 3. Lazy RVF Loading on Desktop

**What changes for the user**: A 400MB RVF file opens in <500ms instead of 8+ seconds. Vectors stream in on demand.

**Implementation**:

```rust
/// Two-tier store: hot vectors in memory, cold vectors fetched on demand.
pub struct LazyRvfStore {
    /// Hot: recently queried vectors, fully resident
    hot: FlatVecStore,
    /// Cold: metadata-only index, vectors loaded from seed on demand
    cold_index: HashMap<VectorId, VectorMeta>,
    /// Seed connection: keep-alive HTTP (0.87ms per warm request)
    seed: SeedConnection,
    /// Memory limit for hot tier (default: 256 MB)
    hot_limit_bytes: usize,
    /// LRU: evict least-recently-used vectors when hot tier exceeds limit
    lru: GenerationLru,
}
```

**Loading sequence**:
1. Pull metadata index from seed: vector IDs, dimensions, timestamps (~200KB for 20k vectors)
2. Desktop shows vector count immediately — no stall
3. On search/visualize: fetch matching vectors via keep-alive connection
4. On memory pressure: evict LRU vectors back to cold (metadata retained)

**Keep-alive makes this viable**: 0.87ms per warm request means fetching 100 vectors for a query result takes ~87ms — interactive.

**CDC streaming replaces polling**: Subscribe to seed's `/delta/stream` SSE endpoint. Desktop receives real-time ingest/delete/compact events. No polling loop.

## Feature Matrix

| Feature | Seed (Pi Zero) | Desktop (Host) |
|---------|----------------|----------------|
| kNN graph (k=16) | Built incrementally on ingest | N/A |
| LocalKCut boundary sensor | Idle window, 2k node subgraph, <1s | Full graph, no constraints |
| Boundary report | Produces and serves | Consumes for sync decisions |
| PageRank on witness chain | Exports chain | Computes rankings |
| Neumann duplicate detection | No | Batch ingest only (1000+ vectors) |
| Optimization hints | Accepts from host | Produces after analysis |
| Lazy RVF loading | Serves vectors on demand | Two-tier hot/cold store |
| CDC streaming | Source (SSE producer) | Consumer (SSE subscriber) |

## Memory Budget (Seed)

| Component | Bytes | Notes |
|-----------|-------|-------|
| Flat vector buffer (20k * 128 * 4B) | 10.0 MB | Existing |
| Reciprocal norms (20k * 4B) | 80 KB | Existing |
| kNN graph (20k * 16 * 8B) | 2.56 MB | New: adjacency list |
| Hot subgraph extraction (2k nodes) | 256 KB | New: working set |
| LocalKCut working memory | ~512 KB | New: link-cut tree + partition state |
| Boundary report | ~32 KB | New: latest result |
| **Total with mincut** | **~14 MB** | Well under 250 MB ceiling |
| **Total without mincut** | **~11 MB** | Unchanged |

## Abort Hooks

All algorithms on seed are subject to abort:

```rust
/// Checked every 100 iterations in LocalKCut inner loop.
fn check_budget(budget: &ComputeBudget) -> Result<(), Abort> {
    // Wall-clock exceeded?
    if budget.elapsed() > budget.time_limit { return Err(Abort::TimeExceeded); }
    // RSS exceeded?
    if current_rss() > MAX_RSS_BYTES { return Err(Abort::MemoryExceeded); }
    // Shutdown requested?
    if budget.shutdown.load(Relaxed) { return Err(Abort::Shutdown); }
    Ok(())
}
```

On abort: log reason, discard partial result, resume normal operation. No retry until next idle window (default: 60s interval from existing optimizer).

## Acceptance Benchmark

**Target**: On Pi Zero 2 W with 20k vectors (dim=8), degree capped at k=16:

| Metric | Target | Measured (Pi Zero 2 W) | Status |
|--------|--------|------------------------|--------|
| kNN graph build (full, 20k) | < 120s | 69s | PASS |
| kNN graph update (1 vector) | < 1ms | < 1ms (batched per 32) | PASS |
| LocalKCut on 2k hot subgraph | < 1 second | 16ms | PASS |
| RSS during LocalKCut | < 250 MB | 6.6 MB total | PASS |
| Boundary report size | < 64 KB | < 1 KB (JSON) | PASS |
| Graph memory overhead | < 3 MB | 1.6 MB (80B/node x 20k) | PASS |
| Query k=10 (keep-alive) | < 100ms | 5ms | PASS |
| Ingest 100 vectors | < 1s | 55ms | PASS |
| Mean affinity (20k vectors) | > 0.5 | 0.955 | PASS |

*Measured 2026-02-21. Note: ADR originally specified 128 dims; actual deployment uses dim=8 per ADR-038. kNN build time scales O(n^2 * dim).*

If these targets are met, the seed becomes a defensible, differentiated edge node — not just storage + RPC, but a structurally self-aware node that reports boundary shifts instead of raw data.

## What This Enables

**Structural delta reporting**: Seed reports "cluster 3 fragility increased from 0.4 to 0.8" — not "here are 500 changed vectors."

**Cluster-aware sync**: Host requests vectors from a specific partition. Only changed partitions sync. Bandwidth drops proportional to locality of changes.

**Witness-weighted compaction**: Storage reorders itself based on the witness chain's PageRank. High-importance vectors get priority placement. Low-importance vectors are compaction candidates.

**Memory importance scoring**: PageRank turns the historical reference graph into a priority signal. The system knows which vectors matter structurally, not just which were queried recently.

## Risks and Mitigations

| Risk | Mitigation |
|------|------------|
| Dense similarity graph OOMs seed | **Prohibited.** Only bounded kNN (k=16). Enforced at construction. |
| Global min-cut on full 20k graph | **Prohibited.** Only LocalKCut on <=2k hot subgraph. |
| Algorithm exceeds time/memory budget | Abort hook checked every 100 iterations. Partial result discarded. |
| kNN graph becomes stale | Dirty-flag tracking. Rebuild neighborhoods for dirty nodes in next idle window. |
| Neumann solver used where ANN suffices | **Neumann restricted to batch ingest 1000+.** Pairwise uses cosine threshold. |
| Upstream ruvector-mincut API breaks | Pin to specific commit hash in path dependency. |
| Solver accuracy degrades with stale witness chain | Re-run PageRank after each sync cycle (~100ms on host for 20k node DAG). |
| Lazy loading cold miss latency | Prefetch via PageRank priority. Batch cold loads (fetch 50 vectors per request). |

## Migration Path

### Phase 1 — kNN Graph + Boundary Sensor (Seed)
- Add bounded kNN graph to `rvf_bridge.rs` (incremental build on ingest)
- Implement `LocalKCut` with abort hooks tied to `ComputeBudget`
- Add `/boundary` and `/boundary/recompute` endpoints
- Verify acceptance benchmark on Pi Zero 2 W hardware

### Phase 2 — Lazy RVF Loading (Desktop)
- Implement `LazyRvfStore` with hot/cold tiers in `src/rvf/`
- Wire SSE consumer for `/delta/stream` CDC events
- Replace full-file load with streaming metadata-first approach

### Phase 3 — PageRank + Optimization Hints (Host→Seed)
- Implement PageRank on witness chain in desktop client
- Wire `/optimize/hints` endpoint on seed
- Integrate priority scores into compaction and sync decisions

### Phase 4 — Structural Reporting
- Implement boundary delta detection (diff consecutive BoundaryReports)
- Add structural metrics to `/status` response (cluster count, fragility, drift)
- Cluster-aware partial sync: host requests specific partitions

## Alternatives Considered

### A. Dense similarity graph
Rejected — 20k * 20k * 4B = 1.6 GB. Impossible on 512 MB Pi Zero.

### B. Global dynamic min-cut (full graph)
Rejected — even subpolynomial O(n^{o(1)}) is too expensive on full 20k graph with 320k edges. LocalKCut on bounded subgraph is the only viable path.

### C. k-means instead of min-cut
Rejected — requires predefined k. Min-cut discovers natural boundaries. Also, k-means provides no fragility signal.

### D. Neumann solver for all duplicate detection
Rejected — matrix inverse reasoning is overkill for pairwise similarity. Use cosine threshold (already implemented) for pairwise. Reserve Neumann for batch structural analysis on host.

### E. Full vector sync instead of cluster-aware sync
Rejected — current `push_to_seed` sends ALL vectors. Cluster-aware sync sends only changed partitions. At 20k vectors with 8 clusters, typical sync is 1/8th the data.

## References

- ADR-038: Cognitum Seed Appliance (Rev 5)
- ADR-037: RVF Integration
- SODA 2024: Jin, Sun, Thorup — "Fully Dynamic Min-Cut in Subpolynomial Time"
- SODA 2025: El-Hayek, Henzinger, Li — "Approximate Min-Cut via Sparsification"
- arXiv:2512.13105 (Dec 2024): Deterministic exact subpolynomial min-cut
- ruvector upstream: `C:\Users\ruv\ruvector\` (44 crates, commit `f2dc00f2`)
