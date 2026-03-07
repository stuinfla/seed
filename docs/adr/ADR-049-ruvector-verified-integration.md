# ADR-049: ruvector-verified Integration for Proof-Carrying Vector Operations

| Field | Value |
|-------|-------|
| **Status** | Accepted |
| **Revision** | 2 |
| **Date** | 2026-02-25 |
| **Authors** | ruv, claude-flow |
| **Depends on** | ADR-038 (Cognitum Seed), ADR-042 (Temporal Coherence), ADR-046 (Vector Store v2) |

## Context

The Cognitum Seed appliance currently validates vector operations with runtime checks (dimension length comparison, type assertions) and records integrity via a SHA-256 witness chain. These checks are correct but carry no machine-verifiable proof — a compromised binary could skip them silently.

[`ruvector-verified`](https://crates.io/crates/ruvector-verified) v0.1.1 is a formal verification layer that produces **proof-carrying vector operations** using dependent types from the [`lean-agentic`](https://crates.io/crates/lean-agentic) kernel. Each operation (insert, query, pipeline compose) yields a `VerifiedOp<T>` with a machine-checked proof term that dimensional and type constraints hold.

### Key properties of the crate

| Property | Value |
|----------|-------|
| Size | 1,508 lines Rust (+ 1,871 lines lean-agentic) |
| Hard deps | `lean-agentic`, `thiserror` |
| Optional deps | `ruvector-core`, `ruvector-cognitive-container`, `ruvector-coherence`, `serde` |
| MSRV | 1.77+ (cognitum-agent currently 1.75) |
| C deps | None (pure Rust, cross-compiles to ARM) |
| Attestation | 82-byte `ProofAttestation` for RVF `WITNESS_SEG` |
| Witness type | `0x0E` (extends existing 0x01=PROVENANCE, 0x02=COMPUTATION) |
| Performance | Sub-microsecond per proof (hash-consed O(1) equality) |

### Design constraints

1. Binary size budget: current ARM binary is 1.4 MB — must stay under 2 MB.
2. Memory budget: 4.5 MB RSS on Pi Zero 2 W (512 MB total).
3. Must not regress ingest throughput (100 vectors in 84 ms).
4. Must cross-compile to `arm-unknown-linux-gnueabihf` without C toolchain.
5. Feature-gated: disabled by default, zero cost when off.

## Decision

Integrate `ruvector-verified` behind a Cargo feature flag `verified-proofs`, with a **proof-gated mutation** architecture as the core design principle.

### Core Principle: Proof-Gated State Mutation

The central architectural insight: **proof becomes required for state mutation**.

```
Traditional:    check → mutate → log        (check is bypassable)
Proof-gated:    prove → mutate-if-proof → attest  (no proof = no mutation)
```

In a proof-gated system, `VerifiedOp<T>` is the *only key* that unlocks a write path. A compromised binary cannot skip the proof — the store mutation function requires a proof term as input, not a boolean. This creates **structural law inside cognition**: the type kernel is a constitution that no operation can violate.

On the Cognitum Seed, this creates a double barrier:

| Layer | Enforces | Mechanism |
|-------|----------|-----------|
| **seccomp** | What *instructions* can run | Syscall allowlist (OS level) |
| **lean-agentic** | What *state transitions* are legal | Dependent type proofs (logic level) |
| **Ed25519** | Who performed the operation | Cryptographic signature (identity level) |

The hardware sandbox prevents syscall escape. The formal sandbox prevents semantic escape. The attestation makes both externally verifiable. Together they produce a device where cognition is governed by structural law.

### Implementation Tiers

### Tier 1: Verified Ingest (Practical)

**What**: Gate all store mutations behind `VerifiedOp<T>`. No embedding insert without proof. The store's `ingest()` function signature changes to require a proof term — not a boolean flag, not a check result, but an opaque proof ID that can only be produced by the type kernel.

**Why**: Makes the dimension check *unforgeable*. A compromised code path cannot produce a valid proof term without actually running the verifier. The proof ID is recorded in the witness chain — an auditor can verify post-hoc that every ingested vector was type-checked.

**Where**: `src/cognitum-agent/src/rvf_bridge.rs`, ingest path.

```rust
// Before (bypassable runtime check):
if vector.len() != store.dim() { return Err("dimension mismatch") }
store.insert(vector);

// After (proof-gated mutation):
let proof = verified_dim_check(&mut env, store.dim() as u32, vector)?;
store.insert_with_proof(vector, proof.proof_id);  // no proof_id = won't compile
```

**Overhead**: <1 μs per vector (hash-consed Nat equality).

**API impact**: None externally — same endpoints, same behavior. Internally, the write path requires a proof term as a parameter.

### Tier 2: Witness Chain Attestation (Practical)

**What**: Embed 82-byte `ProofAttestation` in the RVF witness chain as `WITNESS_TYPE_FORMAL_PROOF = 0x0E`.

**Why**: Creates a two-layer audit trail: cryptographic integrity (SHA-256 chain) plus formal type-safety proof (lean-agentic attestation). Any third party can verify that vector operations on this device were type-checked.

**Where**: `src/cognitum-agent/src/rvf_bridge.rs`, witness chain append.

```rust
let attestation = create_attestation(&env, op.proof_id);
// attestation.to_bytes() → 82 bytes for WITNESS_SEG
```

**New endpoint**: `GET /api/v1/custody/proof-stats` — returns `ProofStats` (proofs constructed, verified, cache hits/misses, reduction steps).

### Tier 3: Signed Proof Receipts (Practical)

**What**: Sign the `ProofAttestation` with the device's Ed25519 custody key. Return the signed receipt via the existing custody API.

**Why**: Proves that a *specific device* performed formally verified vector operations at a *specific time*. Non-repudiation for high-assurance supply chains.

**Where**: `src/cognitum-agent/src/api.rs`, `handle_custody_attestation()`.

```rust
// Extend existing attestation response:
{
  "device_id": "...",
  "signature": "<ed25519-sig-of-attestation>",
  "attestation": {
    "proof_term_hash": "...",
    "environment_hash": "...",
    "verification_timestamp_ns": ...,
    "reduction_steps": ...,
    "cache_hit_rate_bps": ...
  }
}
```

### Tier 4: Pipeline Composition Proofs (Advanced)

**What**: Formally verify that sensor processing pipeline stages have compatible input/output types using `VerifiedStage<A, B>` and `compose_stages()`.

**Why**: The cognitum-agent has multi-stage pipelines: sensor → embedding → drift detection → boundary analysis → temporal coherence. A type mismatch between stages currently causes a runtime panic. Formal verification catches this at pipeline construction time.

**Where**: `src/cognitum-agent/src/sensor_api.rs`, `src/cognitum-agent/src/temporal_api.rs`.

```rust
let sensor_stage  = VerifiedStage::<RawSensor, Embedding>::new("sensor", &env)?;
let drift_stage   = VerifiedStage::<Embedding, DriftReport>::new("drift", &env)?;
let pipeline      = compose_stages(&sensor_stage, &drift_stage, &env)?;
// Compile-time + runtime proof that types align
```

### Tier 5: Coherence-Gated Proof Depth (Advanced)

**What**: Use the `gated-proofs` feature to route proof verification depth based on coherence scores. High-coherence operations get lightweight checks; low-coherence (anomalous) operations get deep formal verification.

**Why**: Reduces proof overhead on normal operations while increasing scrutiny on anomalies — exactly when formal guarantees matter most.

**Where**: Integration with ADR-042 temporal coherence scoring.

```rust
// Coherence score determines proof depth:
// > 0.8 → lightweight (cache-only, 0 reductions)
// 0.5-0.8 → standard (dimension proof)
// < 0.5 → deep (full type-check with attestation)
```

### Tier 6: Cross-Device Proof Relay (Experimental)

**What**: When two Cognitum Seeds sync vectors via delta sync (ADR-051), relay the `ProofAttestation` alongside the vector data. The receiving device can verify that the sending device formally checked the vectors.

**Why**: Distributed formal verification — a vector's type-safety proof follows it across the network.

**Where**: `src/cognitum-agent/src/delta_sync.rs`, sync protocol extension.

### Tier 7: WASM Proof Verifier on USB Drive (Experimental)

**What**: Compile `ruvector-verified` to WASM and embed it in the USB drive's `guide.html`. The browser can independently verify proof attestations fetched from the API without trusting the device.

**Why**: Client-side verification — the browser becomes an independent proof checker. Zero-trust audit from a web page.

**Feasibility**: `lean-agentic` is pure Rust (no C deps), so `wasm32-unknown-unknown` target should compile. The 82-byte `ProofAttestation` can be fetched via `GET /api/v1/custody/proof-stats` and verified in-browser.

### Tier 8: Proof-Carrying OTA Updates (Exotic)

**What**: Firmware updates (ADR-045 A/B slot OTA) carry formal proofs that the new binary preserves the type invariants of the vector store. The device verifies the proof before applying the update.

**Why**: Prevents a malicious or buggy OTA from breaking store invariants. The proof is checked by the current (trusted) binary before replacing itself.

**How**: The OTA payload includes a `ProofAttestation` signed by the build key. The device verifies: (1) Ed25519 signature (existing), (2) formal proof that new binary's type declarations are compatible with the store's current type environment.

### Tier 9: Proof-of-Computation Tokenization (Exotic)

**What**: Each `ProofAttestation` is a verifiable record of computation. Batch attestations into a Merkle tree and publish the root hash to an on-chain registry. Third parties can verify that N formally-checked vector operations occurred on a specific device.

**Why**: Enables "proof-of-useful-work" — the device produces verifiable computation receipts that could be exchanged for credits, used in DePIN networks, or serve as audit evidence.

**Where**: New module `src/cognitum-agent/src/proof_chain.rs`.

### Tier 10: Dependent-Type API Schema (Exotic)

**What**: Express the entire Cognitum API schema as dependent types in `lean-agentic`. Each endpoint's request/response types are formally specified, and the type-checker verifies that the handler implementation matches the spec.

**Why**: The ultimate guarantee — the API cannot return a response that doesn't match its declared type. Combined with seccomp sandboxing, this creates a formally verified + sandboxed appliance.

**Feasibility**: Requires extending `lean-agentic` with record types and sum types. Significant research effort. 6+ months.

## Implementation Plan

| Phase | Tiers | Effort | Priority |
|-------|-------|--------|----------|
| 1 | Tier 1 + 2 (verified ingest + witness attestation) | 2 days | High |
| 2 | Tier 3 (signed receipts) | 1 day | High |
| 3 | Tier 4 (pipeline proofs) | 3 days | Medium |
| 4 | Tier 5 (coherence-gated) | 2 days | Medium |
| 5 | Tier 6 (cross-device relay) | 2 days | Low |
| 6 | Tier 7 (WASM verifier) | 3 days | Low |
| 7 | Tiers 8-10 (exotic) | Research | Future |

### Cargo.toml changes

```toml
[features]
verified-proofs = ["dep:ruvector-verified"]
verified-full = ["verified-proofs", "ruvector-verified/all-proofs", "ruvector-verified/serde"]

[dependencies]
ruvector-verified = { version = "0.1", optional = true, default-features = false }
```

### MSRV bump

Requires Rust 1.77+ (from current 1.75). This is a minor bump with no breaking changes.

## Consequences

### Positive

- **Formal guarantees**: Every vector operation carries a machine-checked proof.
- **Zero runtime cost when disabled**: Feature-gated, no overhead when `verified-proofs` is off.
- **Audit trail**: 82-byte attestations in witness chain enable third-party verification.
- **Pure Rust**: No C dependencies, clean ARM cross-compilation.
- **Small footprint**: ~3,400 lines total (verified + lean-agentic), estimated <100 KB binary addition.
- **Existing ecosystem fit**: Same `ruvnet/ruvector` ecosystem as `ruvector-cognitive-container`.
- **Sub-microsecond overhead**: Hash-consed proof terms with O(1) equality.

### Negative

- **MSRV bump**: 1.75 → 1.77 (minor, but requires CI update).
- **New dependency**: `lean-agentic` v0.1.0 is very new (same-day publish). Risk of API churn.
- **Proof terms are opaque**: Without a lean-agentic proof dumper, the proof IDs are numbers — useful for attestation but not human-readable.
- **Batch overhead at scale**: `verify_batch_dimensions()` for 10k vectors still iterates (O(n)), though each check is <1 μs.
- **32-bit ARM NEON**: The `simd-hash` feature targets AVX2/NEON but `armhf` has limited NEON support vs `aarch64`.

### Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| `lean-agentic` API breaks | Build failure | Pin exact version (`=0.1.0`) |
| Binary size exceeds 2 MB | Deployment issue | Measure with `--features verified-proofs` before merge |
| Proof construction fails on ARM | Runtime error | Feature-gated, fallback to runtime checks |
| Performance regression on Pi Zero | Throughput drop | Benchmark ingest with/without proofs before merge |

## References

- [ruvector-verified v0.1.1 on crates.io](https://crates.io/crates/ruvector-verified)
- [lean-agentic v0.1.0 on crates.io](https://crates.io/crates/lean-agentic)
- [RuVector GitHub repository](https://github.com/ruvnet/ruvector)
- [ADR-038: Cognitum Seed Appliance](ADR-038-cognitum-seed-appliance.md)
- [ADR-042: Temporal Coherence](ADR-042-temporal-coherence.md)
- [ADR-046: Vector Store API v2](ADR-046-vector-store-v2.md)
