# ADR-040: Cognitum Swarm — Distributed Graph Clustering on Pi Zero Mesh

## Status
Proposed (Rev 3)

## Date
2026-02-21 (rev 2: 2026-02-21, rev 3: 2026-02-21)

## Rev 3 Changes

- **Fix #1 — Two-plane transport**: Control plane uses QUIC-lite datagrams (gossip, heartbeat, boundary deltas). Data plane uses chunked transfer with ACK/retry for bulk vector migration (>1400B). No vector payloads in gossip datagrams.
- **Fix #2 — Witness as provenance**: Witness chain provides per-shard single-writer ordering and cross-shard partial ordering. Reframed from "global ordering" to "global provenance." Merge witness references both parents but does not impose total order.
- **Fix #3 — Shard lease token**: Primary promotion requires a signed lease with TTL. Replica promotes only when lease expires AND it can announce promotion to peers. Prevents dual-primary during network partitions.
- **Fix #4 — Parallel array kNN layout**: Implemented. `KnnGraph` stores neighbors as `[u32; K]` + `[i8; K]` parallel arrays (80 bytes/node vs 128 bytes with struct padding). Cache-friendly: BFS touches only slot array, affinity scan touches only sim array.
- **Fix #5 — Deterministic hot set**: Hot set built from windowed access + ingest sets, expanded 2-hop via kNN, capped at 2000 by (access_count desc, slot asc), with minimum 50% overlap between consecutive sets unless hard trigger fires.
- **Fix #6 — Content-hash vector IDs**: `SHA-256(vector_le_bytes || meta_json)` truncated to u64. Deterministic: same content always produces same ID regardless of which node receives it. Enables shard-stable addressing via rendezvous hashing.
- **Stability benchmark addendum**: 30-minute no-change test — boundary delta gossip rate must be < 1% per recompute cycle when data is stable.
- **Positioning update**: Cognitum Seed positioned as privacy-first edge intelligence node for AI memory and drift detection (Section 12 expanded).

## Context

ADR-039 gave a single Pi Zero 2 W structural self-awareness: bounded kNN graph (k=16), LocalKCut boundary sensor, affinity-based orphan detection. A single seed can understand its own vector space's structure in under 1 second.

The natural next question: what happens when you connect multiple seeds?

Three Pi Zero 2 W devices cost $45. Together they provide 1.5 GB RAM, 12 ARM NEON cores, and 48 GB/s aggregate memory bandwidth. Connected over USB or WiFi, using QUIC-lite (already implemented, <5ms per datagram), they form a mesh that can:

- **Shard** the vector space across nodes (3x capacity)
- **Gossip** structural reports between peers (no central coordinator)
- **Cluster** — each node runs hyper-optimized graph clustering locally, then shares boundary reports so the swarm understands global structure without any single node seeing all vectors
- **Survive** node loss (any 2-of-3 hold enough state to reconstruct)

This is not a distributed database. It is a **distributed structural intelligence** — a swarm where each node understands its own neighborhood and shares boundary conditions with peers.

**Operational mode**: The swarm runs without a host. USB provides power, not coordination. The host is a client that queries the swarm — never a member. Conflict resolution is last-writer-wins by signed monotonic counter. The host can optionally pull witness chains for offline reconciliation, but the swarm must never block on host availability.

**Transport priority**: USB Ethernet first (deterministic latency, power and data on same cable). WiFi mesh second, once the protocol is proven on the wire.

## Decision

### 1. Swarm Topology

**Peer-to-peer mesh over QUIC-lite.** No leader. No coordinator. Every node is equal.

```
  ┌──────────────┐
  │  Cognitum-0   │ ◄─── QUIC-lite UDP ───► ┌──────────────┐
  │  shard [0,7)  │                          │  Cognitum-1   │
  │  169.254.42.1 │                          │  shard [7,14) │
  └──────┬───────┘                          │  169.254.42.2 │
         │                                   └──────┬───────┘
         │          ┌──────────────┐                │
         └────────► │  Cognitum-2   │ ◄──────────────┘
                    │  shard [14,20)│
                    │  169.254.42.3 │
                    └──────────────┘
```

**Why no leader?** The witness chain provides global ordering. Every ingest/delete is witnessed. Peer-to-peer gossip converges in O(log N) rounds for N nodes. A 3-node mesh converges in 1 round.

### 2. Identity and Discovery

**mDNS finds addresses. Keys establish trust.**

Each device advertises `cognitum-N.local` via mDNS with a TXT record containing device-id and shard range. But mDNS only gives you names. Trust comes from the signed HELLO handshake.

**Peer record**:

```rust
struct PeerRecord {
    device_id: [u8; 16],      // UUID from /var/lib/cognitum/device-id
    pubkey: [u8; 32],         // Ed25519 public key
    addr: SocketAddr,         // UDP address (169.254.42.N:8443)
    last_seen: u64,           // Unix timestamp of last verified message
    capabilities: u8,         // Bitmap: 0x01=store, 0x02=boundary, 0x04=compact
    epoch: u32,               // Peer's last known epoch
    shard_lo: u64,            // Shard range low (inclusive)
    shard_hi: u64,            // Shard range high (exclusive)
}
```

**HELLO protocol** (join):

1. New node broadcasts signed HELLO datagram: `(device_id, pubkey, epoch, capabilities)`
2. Receiver verifies HMAC, verifies Ed25519 signature over `(device_id || epoch || capabilities)`
3. If valid, inserts or refreshes peer record, responds with own signed HELLO
4. Mutual authentication completes in one round-trip (<10ms over USB)

**Eviction**: Peer removed from table after 3 missed heartbeats (15s). Soft state — re-HELLO to rejoin.

**Hard limit**: Peer table max 8 entries. 9th node rejected with SWARM_FULL response.

### 3. Wire Protocol

Extend QUIC-lite with a structured datagram header. Adds replay protection, ordering, and auditability while staying stateless on the wire.

**Datagram format** (fits in 1400-byte MTU):

```
Offset  Size  Field
0       4     magic: "QLSW" (QUIC-Lite SWarm)
4       1     version: 0x01
5       1     msg_type
6       1     flags (0x01=ack_requested, 0x02=compressed)
7       4     epoch (sender's current epoch)
11      4     seq (per-sender monotonic sequence number)
15      16    device_id (sender)
31      2     payload_len
33      var   payload
33+len  32    HMAC-SHA256 over bytes [0..33+len)
```

**Total header overhead**: 65 bytes. Leaves 1335 bytes for payload.

**Replay protection**: Receiver tracks `(device_id, max_seen_seq)` per peer. Accepts seq > max_seen - WINDOW_SIZE (window = 64). Drops duplicates and ancient messages.

**Message types**:

| Type | Code | Direction | Description |
|------|------|-----------|-------------|
| HELLO | 0x01 | Broadcast | Signed identity + capabilities + join request |
| HELLO_ACK | 0x02 | Unicast | Peer acceptance response |
| HEARTBEAT | 0x10 | Broadcast | Alive + load metrics (RSS, vectors, CPU%, shard range) |
| EPOCH_SYNC | 0x20 | Unicast | Exchange (device_id, epoch, witness_head) |
| BOUNDARY_DELTA | 0x30 | Broadcast | Compact structural change notification |
| BOUNDARY_FETCH | 0x31 | Unicast | Request full boundary report from peer |
| BOUNDARY_FULL | 0x32 | Unicast | Full boundary report response |
| ORPHAN_LIST | 0x40 | Unicast | Orphan vector IDs for target shard owner |
| ORPHAN_RESOLVED | 0x41 | Unicast | Orphan re-homed or reclassified |
| VECTOR_FORWARD | 0x50 | Unicast | Vector ingested at wrong node |
| VECTOR_REPLICATE | 0x51 | Unicast | Hot vector replication to backup shard |
| SHARD_ANNOUNCE | 0x60 | Broadcast | Shard boundary change (join/leave/split) |
| COMPACT_LEASE | 0x70 | Broadcast | Compaction lease request/grant/release |
| ACK | 0xF0 | Unicast | Generic ack (references seq of acked message) |
| NACK | 0xF1 | Unicast | Rejection (unknown peer, invalid signature, swarm full) |

### 4. Gossip: Boundary Deltas

**Do not gossip full reports.** Gossip deltas with an explicit base hash.

**BOUNDARY_DELTA payload** (compact, fits in one datagram):

```
Offset  Size  Field
0       16    base_report_hash (truncated SHA-256 of previous report)
16      16    new_report_hash
32      2     fragility (fixed-point, 0.001 resolution)
34      4     cut_value (fixed-point, 0.0001 resolution)
38      1     changed_partition_count
39      var   changed_partitions: [(vector_id: u64, new_partition: u8)] packed
var     1     boundary_edge_sample_count (max 16)
var     var   boundary_edge_sample: [(slot_a: u32, slot_b: u32)] packed
var     1     dirty_ratio (0-255 mapping 0.0-1.0)
```

**Receiver behavior**:
- If `base_report_hash` matches receiver's last-known hash for that peer: apply delta
- If mismatch: send BOUNDARY_FETCH to request compact full report
- Never block on missing data — stale view is better than no view

**Gossip schedule**:

| Message | Trigger | Max Rate |
|---------|---------|----------|
| HEARTBEAT | Timer | 1 per 5s per peer |
| EPOCH_SYNC | After ingest/delete batch | 1/s max |
| BOUNDARY_DELTA | After boundary recompute | Event-gated (ADR-039: ≥50 changes) |
| ORPHAN_LIST | After affinity scan detects change | On change only |
| COMPACT_LEASE | Before/after compaction | 1 per compaction cycle |

**Bandwidth budget** (3-node mesh):
- Heartbeats: 2 peers × 0.2/s × 128B = 51 B/s
- Epoch sync: 2 × 1/s × 72B = 144 B/s
- Boundary delta: 2 × 0.02/s × 256B = 10 B/s
- **Total: < 300 B/s per node** — negligible

### 5. Shard Assignment

**Rendezvous hashing** (highest random weight). More stable than consistent hashing under churn — adding or removing a node reshuffles only 1/N of vectors, not 2 adjacent ranges.

```
owner(vector_id) = peer with max(hash(vector_id || peer.device_id))
replica(vector_id) = peer with second-highest hash score
```

**Properties**:
- Adding a node: each existing node loses ~1/N of its vectors to the newcomer
- Removing a node: its vectors distribute evenly across remaining nodes
- Deterministic: any node can compute ownership for any vector_id without coordination

**Write authority**: Only the shard owner may append to the witness chain for a vector. Replicas receive VECTOR_REPLICATE but do not witness.

**Wrong-node ingest**: If vector arrives at non-owner, forward via VECTOR_FORWARD. One hop maximum. The forwarder does not store the vector.

### 6. Per-Device Hyper-Optimized Graph Clustering

Each node runs the full structural intelligence stack from ADR-039, optimized for ARM Cortex-A53:

**Layer 1 — Bounded kNN Graph (k=16)**

| Optimization | Technique | Gain |
|-------------|-----------|------|
| Quantized similarity | i8 [-127..127] not f32 | 37% memory per edge |
| Zero-alloc insertion sort | Stack `[u8; 16]` index array | 0 heap allocs per insert |
| Batched kNN updates | Defer inserts, flush every 32 | Amortize O(n) scan |
| NEON dot product | `vfmaq_f32` + `vaddvq_f32` | ~2x at dim≥32 |
| Reciprocal norms | Pre-computed 1/‖v‖ | 4x cheaper multiply vs divide |
| 4-wide manual unroll | Breaks FMA dependency chains | Fills NEON pipeline |

**Layer 2 — LocalKCut Boundary Sensor**

| Optimization | Technique | Gain |
|-------------|-----------|------|
| Sparse Stoer-Wagner | HashMap adjacency, BinaryHeap | O(V·E·log V) not O(V³) |
| Early termination | Patience=200 phases | 5-10x on clustered data |
| Event-gated compute | ≥50 changes threshold, not timer | 3x CPU reduction |
| Governor spiking | `performance` during compute only | ~20% clock boost |
| Checksum guard | Witness head pre/post verify | Fail-closed on corruption |

**Layer 3 — Affinity Scanner (Cluster the Zeros)**

| Feature | Description |
|---------|-------------|
| Orphan detection | max neighbor sim < 0.10 (sim_q < 13) |
| Boundary detection | max neighbor sim 0.10–0.50 |
| Core classification | max neighbor sim ≥ 0.50 |
| Mean affinity | Global health metric |
| O(n·k) single pass | Zero allocation, cache-linear scan |

**Memory budget per node** (20k vectors, dim=8):

| Component | Bytes |
|-----------|-------|
| Flat vector buffer (20k × 8 × 4B) | 640 KB |
| Reciprocal norms (20k × 4B) | 80 KB |
| kNN graph (20k × 16 × 5B) | 1.6 MB |
| Hot subgraph working set | 256 KB |
| LocalKCut sparse adj + heap | 512 KB |
| Affinity report | 4 KB |
| Peer table (8 × 128B) | 1 KB |
| Gossip buffers + replay window | 8 KB |
| **Total per node** | **~3.1 MB** |

### 7. Swarm-Level Structural Composition

Individual boundary reports compose into global awareness without any node seeing all vectors.

**Merge rules**:

1. **Fragility fusion**: Global fragility = min(per-node fragility). The weakest boundary defines swarm coherence.

2. **Orphan routing**: If node B reports orphan IDs that hash to A's shard, A owns them but they're weakly connected. A re-checks affinity locally. If confirmed orphan, mark for compaction priority. If resolved (vector gained neighbors from recent ingests), send ORPHAN_RESOLVED.

3. **Cross-shard boundary detection**: If a cut boundary in A's subgraph includes vectors near B's shard boundary (by ID range), the structural fault line crosses shards. This is the most actionable signal — the sharding doesn't align with natural structure.

4. **Coherence field**: Mean affinity across all nodes forms a scalar field. Falling mean affinity = structural decay = concept drift or schema change. This is a fleet-wide signal from per-device local computation.

**What this enables**:

| Signal | Meaning | Action |
|--------|---------|--------|
| Fragility < 0.3 any node | Weak internal structure | Consider re-sharding |
| Orphan count rising globally | New data doesn't fit existing clusters | Alert: concept drift |
| Cross-shard boundary | Shards cut through natural clusters | Structure-aligned re-shard |
| Mean affinity dropping | Global structural decay | Full kNN rebuild |
| Coherence field gradient | Drift localized to a shard | Targeted investigation |

### 8. Witness Chain as Provenance (Not Global Ordering)

Each node maintains its own witness chain. The chain provides **provenance** — who wrote what, when, and in what causal context — not a global total order.

**Per-shard ordering**: Within a single shard, the primary has a single-writer chain that provides total order. Cross-shard ordering is a **partial order**: merge witnesses reference both parents but do not impose a total sequence between them.

**Minimum merge primitive**:
- Each node maintains `(head_hash, epoch)`
- Sync exchanges head hashes
- If heads differ, exchange compact witness summaries (not full logs)
- Pull only missing segments by hash
- Merge by deterministic rule: canonical parent ordering by hash, then append merge witness referencing both parents

```
Node A chain: ... → W_A3 → W_A4 (epoch 12, shard [0,7))
Node B chain: ... → W_B3 → W_B5 (epoch 14, shard [7,14))

Merge witness (provenance, not ordering):
  parent_a = W_A4
  parent_b = W_B5
  merge_hash = H(sort([W_A4, W_B5]) || merge_epoch)
  merge_epoch = max(12, 14) + 1 = 15
  semantics: "A's shard and B's shard reconciled at this point"
```

**Conflict handling**: If two operations touch the same vector_id in the same epoch window, **do not auto-resolve**. Emit a conflict witness and apply last-writer-wins by signed monotonic counter (device-id breaks ties deterministically).

**Bounded history**: Each node keeps at most 1000 witness entries. Older entries are checkpointed into a snapshot hash. This bounds witness storage at ~64 KB per node.

### 9. Coordinated Compaction

**Token ring with signed lease.**

```
Compaction lease:
  holder: device_id
  granted_at: epoch
  ttl: 60 seconds
  signature: Ed25519 over (holder || granted_at || ttl)
```

**Protocol**:
1. Node wanting to compact broadcasts COMPACT_LEASE request
2. If no active lease, peers ACK. Requester acquires lease.
3. Lease holder compacts. Others serve queries and replicate.
4. On completion, holder broadcasts COMPACT_LEASE release.
5. If TTL expires without release, lease is void. Any node may request.
6. If two nodes request simultaneously, lowest device-id wins (deterministic).

**Guarantee**: At most one node compacts at any time. Swarm maintains minimum 2/3 query capacity.

### 10. Congestion and Loss

UDP datagrams will drop. The protocol handles it.

**Rules**:
- Gossip (HEARTBEAT, BOUNDARY_DELTA) is best-effort. Loss is tolerated.
- State changes (VECTOR_FORWARD, EPOCH_SYNC) require ACK.
- No ACK within 500ms: resend with exponential backoff (500ms, 1s, 2s, 4s). Hard cap at 3 retries.
- Never resend large payloads repeatedly. After 3 failures, fall back to summary + fetch on next heartbeat cycle.
- Receiver deduplicates by `(device_id, seq)` within sliding window of 64.

### 11. Security Invariants

| Invariant | Mechanism |
|-----------|-----------|
| Identity binding | Ed25519 signed HELLO + HMAC on every datagram |
| Replay protection | Per-device monotonic seq + sliding window (64) |
| Fail closed | Unverifiable gossip or witness segments are dropped, never applied |
| Memory bounded | Peer table max 8. Gossip cache max 256 entries. Witness pull max 64 KB/min. |
| No unsigned state changes | Every witness entry, shard change, and lease is signed |
| Untrusted peer isolation | 3 failed verifications → peer marked untrusted for 5 min |

### 12. Practical Applications

**Core**:
1. **Edge sharded vector store** — zero central coordinator. Each Pi owns a shard, serves queries for its shard. Cross-shard queries fan out and merge upstream. The swarm is one logical store.
2. **Structural drift detection** — boundary fragility is local, meaning is global. Three neighbors reporting rising fragility in related partitions = early warning before quality degrades.
3. **Hot vector replication with locality** — affinity scan finds orphans and high-importance vectors. Replicate only those, only to the closest cluster owner. Fault tolerance without full replication.
4. **Coordinated compaction** — nodes take turns. Minimum service capacity guaranteed.

**Exotic**:
5. **Reflex fabric** — local nodes detect boundary pressure and broadcast. Upstream compute only wakes when the swarm reports structural tension.
6. **Distributed coherence field** — boundary deltas become a field signal. Treat it like a sensor network for semantic stability.

### 13. Hard Constraints

| Constraint | Value | Rationale |
|-----------|-------|-----------|
| Max swarm size | 8 nodes | O(N²) gossip; 8² = 64 msgs/round |
| Gossip bandwidth | < 1 KB/s per peer | Must not saturate USB 2.0 shared bus |
| Datagram size | 1400 bytes max | No fragmentation on any link |
| Peer discovery | mDNS + signed HELLO | Zero-config + verified identity |
| Replication factor | 2 | Survive 1 node failure per shard |
| Shard migration rate | ≤ 50 vectors/s | Avoid link saturation during re-shard |
| Witness merge | < 1ms | Must not block ingest path |
| Heartbeat interval | 5s | Liveness vs bandwidth |
| Failure detection | 15s (3 missed) | USB reconnect can take 5-10s |
| Peer table max | 8 entries | Bounded memory |
| Gossip cache max | 256 entries | Bounded memory |
| Witness history | 1000 entries max | ~64 KB per node |
| Retry budget | 3 attempts, exp backoff | Prevent storm on lossy link |
| Replay window | 64 seq per peer | Bounded memory, tolerates reorder |

## Acceptance Benchmark

**3-node swarm over USB hub, 20k vectors total (dim=8, k=16):**

| Metric | Target |
|--------|--------|
| Swarm discovery (cold start to all peers verified) | < 10s |
| Ingest at correct shard (local) | < 1ms |
| Ingest at wrong shard (forward + store) | < 10ms |
| Gossip round-trip (any pair) | < 5ms |
| Boundary delta gossip propagation | < 2s to all peers |
| Structural drift detection (inject drift → peers notified) | < 2s |
| Node failure detection | < 15s |
| Shard migration (1000 vectors) | < 20s |
| Per-node RSS | < 32 MB |
| Gossip bandwidth per node | < 1 KB/s |
| Compaction: max 1 node at a time | Always |
| Boundary reports identical between scalar and NEON builds | Always |
| Witness merge deterministic | Same inputs → same merge hash |

## Migration Path

### Phase 1 — Peer Discovery + Identity
- `swarm.rs` module: PeerTable, PeerRecord, HELLO/HEARTBEAT
- Signed HELLO with Ed25519 + HMAC verification
- Replay protection: per-peer seq tracking with sliding window
- mDNS TXT record with device-id
- `/api/v1/swarm/status` and `/api/v1/swarm/peers` endpoints

### Phase 2 — Structural Gossip
- BOUNDARY_DELTA and BOUNDARY_FETCH/FULL message types
- Delta-based gossip with base_report_hash verification
- Affinity scan composition: ORPHAN_LIST/ORPHAN_RESOLVED
- `/api/v1/swarm/boundary` (composed global report)

### Phase 3 — Shard Assignment + Forwarding
- Rendezvous hashing for shard ownership
- VECTOR_FORWARD and VECTOR_REPLICATE
- Wrong-node forwarding (single hop)
- Read-only replication of hot vectors

### Phase 4 — Witness Chain Merge
- Fork/join witness semantics with deterministic merge
- EPOCH_SYNC protocol
- Conflict witness emission (same vector_id, same epoch window)
- Bounded witness history (1000 entries + checkpoint)

### Phase 5 — Compaction Lease Ring
- COMPACT_LEASE request/grant/release protocol
- Signed lease with TTL
- At-most-one compaction guarantee
- Lease rotation on completion or TTL expiry

### Phase 6 — Dynamic Re-sharding
- Structure-aligned re-shard (align shards to natural clusters)
- Load-triggered shard split
- SHARD_ANNOUNCE protocol
- Graceful join/leave with migration budget

## Reuse from RuVector Stack

| Component | Source | Reuse |
|-----------|--------|-------|
| Identity + signing | `device-key`, Ed25519 | Direct: same keypair for HELLO signing |
| Membership watcher | Upstream `ruvector` | Pattern: heartbeat + eviction logic |
| Snapshot/log compaction | Upstream snapshot format | Pattern: bounded witness history + checkpoint |
| Fork-join semantics | Witness chain (ADR-039) | Direct: deterministic merge rule |
| HMAC authentication | `quic_lite.rs` | Direct: same HMAC-SHA256 construction |
| Cosine similarity | `rvf_bridge.rs` dot_product | Direct: NEON/scalar with reciprocal norms |

## Alternatives Considered

### A. Leader-based coordination (Raft)
Rejected — Raft requires stable leader election. Pi Zeros on USB may disconnect/reconnect frequently. Leaderless gossip is more resilient. However, Raft's log compaction and snapshot patterns are reusable for witness history.

### B. Full replication (every node stores everything)
Rejected — defeats capacity scaling. Sharding with RF=2 gives 1.5x capacity and 2x query throughput for 3 nodes.

### C. External coordinator (host manages shard map)
Rejected — the swarm must function without the host. The host is a client, not a member.

### D. gRPC/HTTP for inter-node communication
Rejected — TLS handshake per connection is 60ms. QUIC-lite is <5ms. On a 3-node mesh with frequent gossip, that's 12x overhead.

### E. CRDT for state convergence
Considered — CRDTs guarantee convergence but add complexity. The witness chain provides causal ordering. CRDT may be warranted at >8 nodes; premature for 3-8.

### F. WiFi mesh first
Rejected for prototyping — USB Ethernet is deterministic, simpler, and tests the protocol under ideal conditions. WiFi adds variable latency, packet loss, and configuration complexity. Protocol first, then transport.

## References

- ADR-038: Cognitum Seed Appliance (Rev 4)
- ADR-039: RuVector Feature Integration — Structural Self-Awareness at the Edge
- Renesse, Minsky, Hayden — "A Gossip-Style Failure Detection Service" (IFIP 1998)
- Karger et al. — "Consistent Hashing and Random Trees" (STOC 1997)
- Thaler, Ravishankar — "Using Name-Based Mappings to Increase Hit Rates" (Rendezvous Hashing, 1998)
- QUIC-lite: `src/cognitum-agent/src/quic_lite.rs`
- kNN + boundary: `src/cognitum-agent/src/knn.rs`, `boundary.rs`
- Witness chain: `src/cognitum-agent/src/rvf_bridge.rs`
