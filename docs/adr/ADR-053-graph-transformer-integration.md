# ADR-053: Graph Transformer Integration for Sublinear Attention and Causal Intelligence

| Field | Value |
|-------|-------|
| **Status** | Proposed |
| **Revision** | 1 |
| **Date** | 2026-02-25 |
| **Authors** | ruv, claude-flow |
| **Depends on** | ADR-038 (Cognitum Seed), ADR-042 (Temporal Coherence), ADR-046 (Vector Store v2), ADR-049 (Verified Proofs) |

## Context

The Cognitum Seed appliance currently uses brute-force O(n) linear scan for kNN queries and simple drift detection for temporal coherence. As the vector store grows beyond 10k vectors, these O(n) operations become the performance bottleneck on the Pi Zero 2 W's Cortex-A53.

[`ruvector-graph-transformer`](https://crates.io/crates/ruvector-graph-transformer) v2.0.4 is a unified graph transformer with 8 verified modules. It provides sublinear O(n log n) attention via LSH-bucket and PPR sampling, Granger causality extraction for causal graphs, verified training certificates, and a WASM variant for in-browser analysis.

### Crate overview

| Property | Value |
|----------|-------|
| Source size | 103 KB, 8,161 lines, 12 files |
| MSRV | 1.77 (matches cognitum-agent) |
| Hard deps | `ruvector-verified`, `ruvector-gnn`, `ruvector-attention`, `ruvector-mincut`, `ruvector-solver`, `ruvector-coherence` |
| Transitive deps | `rayon`, `petgraph`, `ndarray`, `dashmap`, `crossbeam` |
| Default features | `sublinear`, `verified-training` |
| WASM variant | 18.8 KB standalone reimplementation |
| npm package | NAPI-RS bindings for x64/arm64 (no armv7l) |

### Design constraints

1. Binary size budget: 1.4 MB ARM ELF — full crate would add 500 KB-1 MB.
2. Memory budget: 4.5 MB RSS on Pi Zero 2 W (512 MB total) — full crate adds 2-4 MB (rayon thread pool, ndarray, petgraph).
3. Must not regress query throughput (85 ms for k=10 at 20k vectors).
4. The npm `@ruvector/graph-transformer` package has no `armv7l` target — cannot use NAPI on the Pi.
5. Existing overlap: `ProofGate<T>` attestation chain duplicates the RVF witness chain; temporal module overlaps ADR-042.

## Decision

**Do not add `ruvector-graph-transformer` as a direct dependency.** Instead, adopt a three-tier integration strategy: extract algorithms for the Pi, compile WASM for the USB drive, and use the full crate on host-side companion tools.

### Tier 1: Sublinear kNN via LSH-Bucket Attention (On-Device)

**What**: Replace the O(n) brute-force kNN scan with LSH-bucket attention when the store exceeds a configurable threshold (default: 5,000 vectors). Below the threshold, brute-force remains faster due to cache-line contiguity on ARM.

**Why**: Current kNN query at 20k vectors takes 85 ms. LSH-bucket attention reduces this to O(n log n / B) where B is the bucket count, targeting <20 ms at 20k vectors.

**How**: Extract the LSH-bucket algorithm from `ruvector-graph-transformer/src/sublinear_attention.rs` into a new module `src/cognitum-agent/src/lsh_attention.rs`. No external crate dependency — hand-port the algorithm to work with the existing flat `Vec<f32>` buffer.

**Algorithm**:
```
1. Hash each stored vector into B buckets via locality-sensitive hash (random hyperplane)
2. On query: hash query vector, retrieve candidate bucket
3. Scan only candidates in the bucket (avg n/B vectors)
4. Apply existing cosine similarity with pre-computed reciprocal norms
5. Return top-k from candidates via BinaryHeap
```

**Key design choices**:
- Random hyperplane LSH (sign of random projection) — no external deps, just `rand`
- Hash tables built lazily on first query after ingest, invalidated on store mutation
- 4-8 hash tables with 64-128 buckets each (tunable via config)
- Fallback to brute-force if any bucket exceeds 50% of total vectors (degenerate hash)

**Overhead**: ~32 KB RAM for hash tables at 20k vectors (8 tables x 128 buckets x 8-byte pointers x 2 for slot lists).

**API impact**: None — same `query()` signature. Internal dispatch based on store size.

### Tier 2: Granger Causality for Temporal Coherence (On-Device)

**What**: Extend ADR-042 temporal coherence with Granger causality extraction. Instead of detecting drift after it happens, identify causal relationships between vector sequences to predict drift.

**Why**: Current temporal coherence uses sliding-window cosine similarity to detect phase boundaries. Granger causality adds the ability to determine *which* vectors are causing drift — not just that drift occurred.

**How**: Extract the `GrangerCausalityExtractor` algorithm from `ruvector-graph-transformer/src/temporal.rs` into the existing `src/cognitum-agent/src/temporal.rs` module. The algorithm is a simple VAR(p) regression with F-test — no ndarray or rayon required.

**Algorithm**:
```
1. Maintain a ring buffer of recent vector embeddings (last N ingest events)
2. For each pair of time series (vector dimensions), compute VAR(p) coefficients
3. F-test for significance: does series X Granger-cause series Y?
4. Build a causal graph: directed edges where F-stat exceeds threshold
5. Expose via GET /api/v1/temporal/causality
```

**Overhead**: O(N x d^2 x p) where N=window size (default 100), d=dimension (8), p=lag order (default 3). On ARM: ~2 ms per causal graph update.

**New endpoint**: `GET /api/v1/temporal/causality` — returns the causal graph as adjacency list with F-statistics and p-values.

### Tier 3: WASM Graph Analyzer in guide.html (USB Drive)

**What**: Compile `ruvector-graph-transformer-wasm` to WASM and embed in the USB drive's `guide.html`. The browser can fetch vectors and proof attestations from the API and run graph analysis client-side.

**Why**: Zero-trust client-side analysis. The browser becomes an independent graph analyzer — it can verify proof attestations (ADR-049 Tier 7), run sublinear attention to find clusters, and visualize the causal graph — all without trusting the device.

**How**: Build `ruvector-graph-transformer-wasm` for `wasm32-unknown-unknown`, optimize with `wasm-opt`, embed as base64 in `guide.html` or serve from the FAT32 gadget image.

**WASM API used**:
```javascript
const transformer = new JsGraphTransformer({ embed_dim: 8 });

// Verify a proof attestation fetched from /custody/proof-stats
const valid = transformer.verifyAttestation(attestation_bytes);

// Run sublinear attention on vectors fetched from /store/query
const result = transformer.sublinearAttention(vectors, edges, 8, 10);

// Extract causal structure from temporal data
const causal = transformer.causalAttention(vectors, timestamps, edges);
```

**Size budget**: WASM binary estimated at 200-400 KB gzipped. The FAT32 gadget image has ~12 MB free (16 MB total, ~4 MB used).

### Tier 4: Verified Training Certificates (On-Device)

**What**: When the cognitum-agent performs any learning operation (kNN graph rebuild, hot set recomputation, LSH rehash), produce a `TrainingCertificate` that cryptographically binds the operation to the input data hash and the binary build hash.

**Why**: Extends ADR-049 proof chain from "this vector was type-checked" to "this model update was verified." A third party can audit not just vector integrity but the correctness of all graph structure changes.

**How**: Adapt the `VerifiedTrainer` concept from `ruvector-graph-transformer/src/verified_training.rs`. The certificate structure is simple — no need for the full crate:

```rust
struct TrainingCertificate {
    operation: String,          // "knn_rebuild", "lsh_rehash", "hot_set_update"
    input_hash: [u8; 32],       // SHA-256 of input vectors
    output_hash: [u8; 32],      // SHA-256 of resulting graph/structure
    build_hash: [u8; 32],       // SHA-256 of binary (from measured boot)
    epoch: u32,
    timestamp: u64,
    proof_id: u64,              // From ruvector-verified (if enabled)
}
```

**Overhead**: One SHA-256 per graph rebuild (~10 ms for 20k vectors). Certificate is 128 bytes, appended to witness chain.

### Tier 5: Host-Side Companion Analysis (Off-Device)

**What**: Use the full `@ruvector/graph-transformer` npm package on a host machine (x64/arm64) to perform deep graph analysis on vectors pulled from the Pi via the API.

**Why**: Heavy operations — spectral sparsification, product manifold attention, Hamiltonian dynamics, game-theoretic equilibrium — exceed the Pi's resources. Run them on the host, push results back via the sync API.

**How**: A Node.js script or Electron app that:
1. Fetches vectors via `GET /api/v1/store/vectors`
2. Runs full graph transformer analysis (any of the 8 modules)
3. Pushes derived vectors or analysis results back via `POST /api/v1/store/ingest`

**No changes to cognitum-agent required** — uses existing API endpoints.

### Tier 6: Biological Spiking Attention (Experimental)

**What**: Extract the `SpikingGraphAttention` (LIF neuron model) from the `biological` module. Each vector in the store becomes a spiking neuron; edges from the kNN graph carry synaptic weights updated via STDP (Spike-Timing-Dependent Plasticity).

**Why**: The cognitum-agent's sensor loop already processes real-time streams. Spiking attention would enable the device to learn temporal patterns directly from sensor input — a biologically plausible alternative to drift detection.

**Feasibility**: The LIF model is computationally simple (threshold + decay), but STDP weight updates on the full kNN graph are O(E) per timestep where E = edges. At k=16 and 20k vectors, E = 320k — approximately 50 ms per spike step on ARM. Viable at reduced graph sizes or with sparse activation.

### Tier 7: Game-Theoretic Swarm Consensus (Experimental)

**What**: When multiple Cognitum Seeds form a cluster (ADR-052), use the `GameTheoreticAttention` module to compute Nash equilibrium for vector synchronization decisions.

**Why**: Current delta sync uses simple epoch comparison. Game-theoretic consensus lets each device weigh the cost/benefit of accepting vs. rejecting a remote vector — factoring in trust (attestation chain depth), freshness (epoch distance), and resource cost (storage budget).

**How**: Each device models sync as a game: accept vector (cost = storage, benefit = information gain) vs. reject (cost = staleness, benefit = resource conservation). Nash equilibrium determines the sync policy. The `ShapleyAttention` module attributes the contribution of each vector to cluster coherence.

**Feasibility**: Shapley value computation is O(n!) exact but O(k * n) with permutation sampling (k=100 samples). At 20 vectors per sync batch, this is <1 ms.

## Implementation Plan

| Phase | Tiers | Effort | Priority |
|-------|-------|--------|----------|
| 1 | Tier 1 (LSH-bucket kNN) | 2 days | High |
| 2 | Tier 2 (Granger causality) | 2 days | High |
| 3 | Tier 3 (WASM in guide.html) | 1 day | Medium |
| 4 | Tier 4 (Training certificates) | 1 day | Medium |
| 5 | Tier 5 (Host companion) | 1 day | Low |
| 6 | Tiers 6-7 (Experimental) | Research | Future |

### No Cargo.toml changes for Tiers 1-4

Tiers 1-4 are algorithm extractions — hand-ported into cognitum-agent with zero new crate dependencies. The LSH algorithm needs only `rand` (already a dep). Granger causality needs only basic linear algebra (hand-rolled, no ndarray). Training certificates use `sha2` (already a dep).

Tier 3 compiles `ruvector-graph-transformer-wasm` separately for the USB drive — it does not enter the cognitum-agent dependency tree.

Tier 5 uses the existing npm package on the host — no Pi changes.

## Consequences

### Positive

- **O(n log n) queries**: LSH-bucket attention reduces query time from 85 ms to ~20 ms at 20k vectors.
- **Causal intelligence**: Granger causality adds predictive drift analysis, not just reactive detection.
- **Zero-trust browser analysis**: WASM in guide.html enables client-side graph visualization and proof verification.
- **No new dependencies**: All on-device tiers (1-4) are algorithm extractions with zero new crates.
- **Training audit trail**: Certificates extend the proof chain to cover graph structure changes.
- **Host offload**: Heavy analysis runs on powerful host hardware, results flow back via API.

### Negative

- **Maintenance burden**: Hand-ported algorithms diverge from upstream `ruvector-graph-transformer` — must be kept in sync manually.
- **LSH accuracy trade-off**: LSH-bucket is approximate — may miss some true nearest neighbors. Configurable recall vs. speed.
- **Granger causality assumes stationarity**: Real sensor data may have non-stationary dynamics. VAR(p) model may produce spurious edges.
- **WASM binary size**: 200-400 KB gzipped in guide.html increases FAT32 image size.

### Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| LSH hash collision rate too high on dim=8 | Poor recall, worse than brute-force | Benchmark with real data; fall back to brute-force if recall < 90% |
| Granger F-test false positives at small window sizes | Spurious causal edges | Use Bonferroni correction; require p < 0.01 / (d^2) |
| WASM binary too large for FAT32 image | guide.html won't load | Stream WASM from API endpoint instead of embedding |
| Algorithm drift from upstream crate | Bug fixes not propagated | Pin upstream version in comments; review quarterly |

## References

- [ruvector-graph-transformer v2.0.4 on crates.io](https://crates.io/crates/ruvector-graph-transformer)
- [ruvector-graph-transformer-wasm v2.0.4 on crates.io](https://crates.io/crates/ruvector-graph-transformer-wasm)
- [@ruvector/graph-transformer v2.0.4 on npm](https://www.npmjs.com/package/@ruvector/graph-transformer)
- [RuVector GitHub repository](https://github.com/ruvnet/ruvector)
- [ADR-038: Cognitum Seed Appliance](ADR-038-cognitum-seed-appliance.md)
- [ADR-042: Temporal Coherence](ADR-042-temporal-coherence.md)
- [ADR-046: Vector Store API v2](ADR-046-vector-store-v2.md)
- [ADR-049: ruvector-verified Integration](ADR-049-ruvector-verified-integration.md)
- Indyk, P. & Motwani, R. (1998). "Approximate Nearest Neighbors: Towards Removing the Curse of Dimensionality." STOC.
- Granger, C.W.J. (1969). "Investigating Causal Relations by Econometric Models and Cross-spectral Methods." Econometrica.
