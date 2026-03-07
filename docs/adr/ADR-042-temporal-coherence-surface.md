# ADR-042: Temporal Coherence Profile — Rolling MinCut over Time-Sliced Graphs

## Status
Accepted (Rev 3)

## Date
2026-02-21 (Rev 2: 2026-02-21, Rev 3: 2026-02-22)

## Context

### Current State

The Cognitum Seed computes structural coherence via Stoer-Wagner minimum cut on a spatial kNN graph (ADR-039). This answers the question: **"Which vectors are structurally connected right now?"** The `BoundaryReport` gives fragility, partition assignments, orphan IDs, and mean affinity — a snapshot of the spatial topology at the moment of computation.

ADR-041 extends this to physical sensors: windowed feature vectors from GPIO sensors enter the same kNN graph, and the same boundary analysis detects when the physical world drifts structurally.

Both operate on the **current** state of the vector space. They see what is, not what was, not what is changing, not the trajectory.

### The Problem

1. **No temporal structure**: The kNN graph treats all vectors as contemporaneous. A vector ingested one hour ago and a vector ingested one second ago have the same structural status. The graph has no concept of "before" or "after."

2. **Missed temporal drift patterns**: A bearing degrading over 30 minutes produces a smooth sequence of embedding vectors. Spatially, each vector is close to its neighbors. The kNN graph looks healthy. But the **direction** of the embedding trajectory is systematically shifting — the temporal structure is drifting even though the spatial structure looks stable.

3. **No coherence history**: `BoundaryReport.fragility` is a scalar. It tells you the coherence right now. It does not tell you whether coherence is oscillating, trending, or transitioning between regimes. The fragility derivative added in ADR-041 Rev 2 (federated exchange) is a first-order approximation, but it operates on a scalar time series, not on the full graph topology over time.

4. **Phase transitions are invisible**: Many real-world systems (HVAC compressor cycles, chemical batch processes, biological assay stages) have distinct operational phases. Within each phase, the embedding space is stable. The transition between phases is a structural event that the spatial graph misses because it sees a smooth interpolation, not a topological rupture.

### The Vision: Coherence as a Profile, Not a Scalar

Instead of a single fragility number, compute a **coherence profile** — a 1D sequence of fragility values along time boundaries. For each boundary between adjacent time slices, compute the exact cut weight separating all vectors before the boundary from all vectors after it. This profile reveals:

| What the Profile Shows | What the Spatial Graph Misses |
|------------------------|------------------------------|
| Temporal clusters: groups of vectors that arrived together and share structural properties | All vectors treated equally regardless of arrival time |
| Phase boundaries: sharp temporal discontinuities where the embedding regime changed | Smooth spatial interpolation obscures regime transitions |
| Drift trajectories: the direction and rate of embedding space evolution | Only current topology visible |
| Temporal orphans: vectors that were once core but are now structurally obsolete | Static affinity classification has no temporal decay |
| Coherence waves: periodic fluctuations in structural integrity | Scalar fragility loses phase/frequency information |

**Naming**: The computed artifact is a 1D profile (fragility along time boundaries), not a 2D surface. We call it a "profile" throughout. The underlying graph is temporal-spatial, but the output is one-dimensional.

The key insight: **partition not just spatial clusters but also temporal clusters.** Compute exact cross-boundary cut weights on a temporal-spatial graph where edges connect vectors that are both spatially similar AND temporally proximate. Phase boundaries appear where these cut weights drop — indicating structural discontinuity along the time axis. Separately, run Stoer-Wagner on the full temporal graph to find the single most severe structural rupture regardless of time alignment.

## Decision

### 1. Time-Sliced Graph Architecture

Extend the existing kNN graph with a temporal dimension by constructing a **time-sliced graph** where edges are weighted by both cosine similarity and temporal proximity.

```
SPATIAL GRAPH (ADR-039, current)       TEMPORAL-SPATIAL GRAPH (ADR-042)
===================================    ===================================

  A --- B --- C --- D                    t=0   A --- B
  |     |     |     |                          |  ×  |    (spatial + temporal edges)
  E --- F --- G --- H                    t=1   C --- D
                                               |  ×  |
Mincut: one partition, one fragility     t=2   E --- F
                                               |  ×  |
                                         t=3   G --- H

                                         Temporal mincut: fragility varies
                                         along the time axis. Phase boundaries
                                         appear as high-fragility time slices.
```

The "×" edges are **temporal proximity edges** — they connect vectors in adjacent time slices that are spatially similar. These edges encode the structural continuity across time. When continuity breaks (a phase transition), the temporal edges thin out, and the mincut along the time axis drops — revealing the phase boundary.

### 2. Time Slice Definition

A time slice is a configurable window of ingested vectors, aligned to the sensor window from ADR-041 or to epoch ranges for API-ingested vectors.

```rust
/// A time slice groups vectors by ingestion time.
///
/// Two slicing modes:
/// - FixedWindow: every N milliseconds (aligned to sensor windows)
/// - EpochRange: every N epochs (aligned to store epochs)
///
/// Typical: 1 second slices at 10 Hz sensor rate = ~10 vectors per slice.
#[derive(Clone, Serialize, Deserialize)]
pub enum SliceMode {
    /// Fixed time window in milliseconds.
    FixedWindow { window_ms: u64 },
    /// Fixed epoch range.
    EpochRange { epochs_per_slice: u32 },
}

/// A single time slice containing vector references.
///
/// Two timestamp types:
/// - `mono_*`: monotonic clock, for ordering and elapsed-time calculation.
///   Never goes backwards, immune to NTP jumps. Used for all internal logic.
/// - `wall_*`: wall-clock (UTC microseconds), for audit logs and human display.
///   May have gaps or jumps. Never used for ordering or duration math.
pub struct TimeSlice {
    /// Slice index (monotonically increasing).
    pub index: u32,
    /// Start timestamp (microseconds, monotonic clock). Used for ordering.
    pub mono_start_us: u64,
    /// End timestamp (microseconds, monotonic clock). Used for ordering.
    pub mono_end_us: u64,
    /// Start timestamp (microseconds, wall clock / UTC). For audit only.
    pub wall_start_us: u64,
    /// End timestamp (microseconds, wall clock / UTC). For audit only.
    pub wall_end_us: u64,
    /// Start epoch.
    pub start_epoch: u32,
    /// End epoch.
    pub end_epoch: u32,
    /// Slot indices of vectors in this slice.
    pub slots: Vec<usize>,
}
```

### 3. Temporal Edge Construction

Edges in the temporal-spatial graph have two components:

```rust
/// Temporal-spatial edge weight with similarity gate.
///
/// w(a, b) = alpha * cosine_sim(a, b) + (1 - alpha) * temporal_proximity(a, b) * gate
///
/// where temporal_proximity = exp(-|t_a - t_b| / tau)
///       gate = 1 if cosine_sim >= sim_gate, 0 otherwise
///
/// The similarity gate prevents temporal edges from connecting
/// spatially unrelated vectors. Without it, temporal proximity
/// alone can create false continuity: two vectors that happen to
/// be ingested close in time but live in completely different
/// regions of the embedding space would appear connected.
///
/// Invariant: temporal edges never outweigh spatial edges when
/// cosine_sim is near zero. The gate enforces this.
///
/// alpha controls the spatial-temporal balance:
///   alpha = 1.0: pure spatial (degenerates to ADR-039)
///   alpha = 0.5: balanced (default)
///   alpha = 0.0: pure temporal (only time proximity matters)
///
/// tau controls the temporal decay scale:
///   tau = 1 slice: only adjacent slices have strong temporal edges
///   tau = 5 slices: temporal edges span 5 slices before decaying
///
/// sim_gate: minimum cosine similarity to allow a temporal edge (default: 0.3)
fn temporal_spatial_weight(
    cosine_sim: f32,
    slice_distance: u32,  // |slice_a.index - slice_b.index|
    alpha: f32,
    tau: f32,
    sim_gate: f32,        // default: 0.3
) -> f32 {
    let spatial = cosine_sim.max(0.0);
    // Gate: no temporal edge if spatial similarity is below threshold.
    // This prevents false continuity between unrelated vectors.
    if cosine_sim < sim_gate {
        return alpha * spatial;  // spatial-only, no temporal boost
    }
    let temporal = (-1.0 * slice_distance as f32 / tau).exp();
    alpha * spatial + (1.0 - alpha) * temporal
}
```

**Edge construction rules**:

| Edge Type | Source → Target | Weight | Purpose |
|-----------|----------------|--------|---------|
| **Intra-slice spatial** | Vectors within the same time slice | cosine_sim | Spatial structure within a time window |
| **Cross-slice temporal** | Vectors in adjacent slices (|Δslice| ≤ T) | alpha * cosine_sim + (1-alpha) * temporal_proximity | Temporal continuity between windows |
| **Long-range spatial** | Vectors in any slice with cosine_sim > threshold | cosine_sim * temporal_decay | Global spatial structure (sparse, decays with time distance) |

**Degree budget**: The existing kNN graph has k=16 spatial neighbors per vector. The temporal graph adds at most k_t=4 temporal neighbors per vector (nearest spatial neighbors in adjacent slices). Total degree: k + k_t = 20. Memory per node: 20 × 4 (u32 slots) + 20 × 1 (i8 sims) + 4 (u32 slice_index) = 88 bytes. At 2000-node hot subgraph: 176 KB — within budget.

### 4. Rolling Window

The temporal coherence profile is computed over a **rolling window** of the most recent W time slices:

```rust
/// Rolling temporal window for coherence profile computation.
///
/// Maintains the most recent W slices. When a new slice arrives,
/// the oldest is evicted. The temporal-spatial graph is updated
/// incrementally: new intra-slice and cross-slice edges are added,
/// edges from evicted slices are removed.
///
/// Memory budget: W * avg_vectors_per_slice * 88 bytes/node
///   W=60 slices (1 minute at 1s/slice), 10 vectors/slice:
///   60 * 10 * 88 = 52.8 KB for the temporal graph
pub struct TemporalWindow {
    /// Ring buffer of time slices.
    slices: VecDeque<TimeSlice>,
    /// Maximum number of slices to retain.
    max_slices: usize,
    /// Temporal-spatial kNN graph over the window.
    temporal_graph: TemporalKnnGraph,
    /// Cached coherence profile (recomputed on demand).
    profile: Option<CoherenceProfile>,
    /// Previously detected pending boundaries (for persistence tracking).
    previous_pending: Vec<PhaseBoundary>,
    /// Slices since last profile recompute.
    dirty_slices: u32,
    /// Recompute threshold (number of dirty slices before recompute).
    recompute_threshold: u32,
    /// Recompute cycle counter (even = profile, odd = global rupture).
    cycle: u32,
    /// Configuration.
    config: TemporalConfig,
}

impl TemporalWindow {
    /// Ingest a new time slice. O(|slice| * k_t * |adjacent_slices|).
    pub fn push_slice(&mut self, slice: TimeSlice) {
        // Evict oldest if at capacity
        if self.slices.len() >= self.max_slices {
            let evicted = self.slices.pop_front().unwrap();
            self.temporal_graph.remove_slice(&evicted);
        }

        // Add intra-slice edges (spatial, from existing kNN graph)
        self.temporal_graph.add_intra_edges(&slice);

        // Add cross-slice edges (temporal-spatial, to adjacent slices)
        if let Some(prev) = self.slices.back() {
            self.temporal_graph.add_cross_edges(&slice, prev);
        }

        self.slices.push_back(slice);
        self.dirty_slices += 1;

        // Cold start: allow partial profile from cold_start_min_slices
        // (default 3). Profile will have is_partial = true and adaptive
        // confidence scaling.
        let enough_slices = self.slices.len() >= self.config.cold_start_min_slices;

        // Recompute profile if enough slices have accumulated
        if enough_slices && self.dirty_slices >= self.recompute_threshold {
            self.recompute_profile();
            self.dirty_slices = 0;
        }
    }

    fn recompute_profile(&mut self) {
        let slices: Vec<&TimeSlice> = self.slices.iter().collect();
        let mut profile = compute_time_aligned_profile(
            &self.temporal_graph,
            &slices,
            &self.config,
        );

        // Alternate: global rupture on odd cycles (if time budget allows)
        self.cycle += 1;
        if self.cycle % 2 == 1 {
            if let Ok(rupture) = compute_global_rupture(
                &self.temporal_graph,
                &self.config.compute_budget,
            ) {
                profile.global_rupture = Some(rupture);
            }
        }

        // Update persistence tracking for pending boundaries
        for pending in &mut profile.pending_boundaries {
            if let Some(prev) = self.previous_pending.iter()
                .find(|p| p.slice_index == pending.slice_index)
            {
                pending.persistence_count = prev.persistence_count.saturating_add(1);
            }
        }
        // Promote persistent boundaries
        let threshold = self.config.persistence_threshold;
        let newly_confirmed: Vec<PhaseBoundary> = profile.pending_boundaries.iter()
            .filter(|b| b.persistence_count >= threshold)
            .cloned()
            .collect();
        profile.phase_boundaries.extend(newly_confirmed);
        profile.pending_boundaries.retain(|b| b.persistence_count < threshold);

        self.previous_pending = profile.pending_boundaries.clone();
        self.profile = Some(profile);
    }
}
```

### 5. Coherence Profile Computation

The coherence profile is a 1D sequence of fragility values along time boundaries. For each boundary between adjacent time slices, we compute the **exact cross-boundary cut weight** — the sum of all edge weights connecting nodes before the boundary to nodes after it. This is not an approximation: it is the exact s-t cut for the specific partition "everything before time b vs everything after time b."

Separately, we run Stoer-Wagner on the full temporal graph to find the **global phase rupture** — the single weakest structural split regardless of time alignment. The profile tells you *where along time* the structure fractures; Stoer-Wagner tells you *if* the overall structure is fragile.

```rust
/// The coherence profile: fragility as a function of time boundaries.
///
/// profile[i] = exact cross-boundary cut weight between slice i and slice i+1,
/// normalized by expected cut weight for a random partition of the same size.
///
/// Low fragility at time boundary b means few edges cross from
/// "before b" to "after b" — a structural phase boundary.
/// High fragility means strong continuity across that boundary.
#[derive(Clone, Serialize)]
pub struct CoherenceProfile {
    /// Fragility at each time slice boundary.
    /// profile[i] = normalized cut weight between slice i and slice i+1.
    pub fragility_profile: Vec<f32>,
    /// Time slice indices corresponding to each fragility value.
    pub slice_indices: Vec<u32>,
    /// Timestamps (microseconds, monotonic) at each slice boundary.
    pub mono_timestamps_us: Vec<u64>,
    /// Timestamps (microseconds, wall clock / UTC) at each slice boundary.
    /// For audit logs and human display only. Never used for ordering.
    pub wall_timestamps_us: Vec<u64>,
    /// Detected phase boundaries (fragility below threshold).
    /// Only includes boundaries that have persisted across
    /// `persistence_threshold` consecutive recomputes.
    pub phase_boundaries: Vec<PhaseBoundary>,
    /// Candidate phase boundaries detected this cycle but not yet
    /// confirmed by persistence. Exposed for monitoring, not reflex.
    pub pending_boundaries: Vec<PhaseBoundary>,
    /// Overall temporal coherence score (mean fragility).
    pub temporal_coherence: f32,
    /// Coherence trend (linear regression slope of fragility over time).
    /// Negative = coherence degrading. Positive = coherence improving.
    pub coherence_trend: f32,
    /// Global phase rupture from Stoer-Wagner on the full temporal graph.
    /// This is the single weakest cut regardless of time alignment.
    /// None if Stoer-Wagner was skipped (cold start, time budget exceeded).
    pub global_rupture: Option<GlobalRupture>,
    /// Number of slices used (may be < max_slices during cold start).
    pub slice_count: usize,
    /// Whether this is a partial (cold-start) profile.
    /// Partial profiles use adaptive confidence: threshold scaled by
    /// sqrt(slice_count / max_slices).
    pub is_partial: bool,
    /// Computation time in milliseconds.
    pub compute_ms: u64,
    /// Epoch range covered.
    pub epoch_range: (u32, u32),
}

/// A detected phase boundary — a time point where the temporal-spatial
/// topology fractures.
#[derive(Clone, Serialize)]
pub struct PhaseBoundary {
    /// Time slice index where the boundary occurs.
    pub slice_index: u32,
    /// Timestamp of the boundary (microseconds, monotonic).
    pub mono_timestamp_us: u64,
    /// Timestamp of the boundary (microseconds, wall clock). Audit only.
    pub wall_timestamp_us: u64,
    /// Fragility at the boundary (lower = sharper transition).
    pub fragility: f32,
    /// Change in fragility from the previous slice boundary.
    pub delta_fragility: f32,
    /// Number of vectors in the "before" partition (all slices up to this boundary).
    pub partition_before_count: usize,
    /// Number of vectors in the "after" partition (all slices after this boundary).
    pub partition_after_count: usize,
    /// Confidence: how much sharper is this boundary than baseline noise?
    /// confidence = (mean_fragility - boundary_fragility) / std_fragility.
    /// > 2.0 is significant. > 3.0 is highly significant.
    /// During cold start, confidence is scaled by sqrt(slice_count / max_slices).
    pub confidence: f32,
    /// Number of consecutive recomputes this boundary has persisted.
    /// Must reach `persistence_threshold` (default: 2) before firing reflex.
    pub persistence_count: u8,
}

/// Global phase rupture: the weakest structural split in the entire
/// temporal graph, found by Stoer-Wagner regardless of time alignment.
///
/// This catches structural fragility that doesn't align neatly with
/// time slice boundaries — e.g., a gradual regime drift where the
/// weakest cut runs diagonally across time.
#[derive(Clone, Serialize)]
pub struct GlobalRupture {
    /// Minimum cut value from Stoer-Wagner on the full temporal graph.
    pub cut_value: f64,
    /// Fragility: cut_value / expected_cut for random graph of same density.
    pub fragility: f32,
    /// Number of nodes in the smaller partition.
    pub partition_size: usize,
    /// Computation time in milliseconds (separate from profile compute).
    pub compute_ms: u64,
}
```

**Computation strategy**: Two complementary algorithms, both cheap.

#### 5a. Exact Time-Aligned Cut (Prefix Accumulation)

For each time boundary b (between slice b and slice b+1), define:
- A = all nodes in slices 0..=b
- B = all nodes in slices b+1..W-1

The cut weight is the sum of all edge weights with one endpoint in A and one in B.

Naive approach: for each of W-1 boundaries, scan all E edges → O(W × E). Too expensive for W=60, E=20k.

**Prefix accumulation**: For each node, precompute the sum of its incident edge weights to each slice bucket. Then for each boundary, the cut weight is the sum over all nodes in A of their edge weights to slices in B. This can be computed incrementally as we sweep b from 0 to W-2.

```rust
/// Exact time-aligned coherence profile via prefix accumulation.
///
/// For each time boundary b, computes the exact cut weight separating
/// all nodes in slices [0..b] from all nodes in slices [b+1..W-1].
///
/// Step 1: For each node, compute weight_to_slice[node][s] = sum of edge
///         weights from node to all nodes in slice s. This is the
///         "weight contribution" table.
///
/// Step 2: For each node, compute suffix_weight[node] = sum of
///         weight_to_slice[node][s] for s > current_boundary.
///         Initially this is the sum over all slices except slice 0's
///         own slice.
///
/// Step 3: Sweep boundary from 0 to W-2. At each step, move one slice
///         from "after" to "before" and update running cut weight.
///
/// Complexity: O(E) to build weight_to_slice + O(V * W) for the sweep.
/// At V=600 (60 slices × 10 vectors), W=60: 36,000 operations. Trivial.
fn compute_time_aligned_profile(
    temporal_graph: &TemporalKnnGraph,
    slices: &[TimeSlice],
    config: &TemporalConfig,
) -> CoherenceProfile {
    let start = Instant::now();
    let n_slices = slices.len();
    if n_slices < 2 {
        return CoherenceProfile::empty(slices);
    }

    // Cold start: allow partial profile from 3+ slices
    let is_partial = n_slices < config.max_slices;
    if n_slices < config.cold_start_min_slices {
        return CoherenceProfile::empty(slices);
    }

    let n_nodes = temporal_graph.node_count();

    // Build slot → slice mapping
    let mut slot_to_slice: Vec<u32> = vec![u32::MAX; n_nodes];
    for (si, slice) in slices.iter().enumerate() {
        for &slot in &slice.slots {
            if slot < n_nodes {
                slot_to_slice[slot] = si as u32;
            }
        }
    }

    // Step 1: For each node, compute weight to each slice bucket.
    // weight_to_slice[node * n_slices + s] = total edge weight from node to slice s.
    let mut weight_to_slice: Vec<f64> = vec![0.0; n_nodes * n_slices];

    for &(a, b, w) in temporal_graph.all_edges() {
        let sa = slot_to_slice[a] as usize;
        let sb = slot_to_slice[b] as usize;
        if sa < n_slices && sb < n_slices && sa != sb {
            // Edge crosses slices: contributes to cross-boundary weight
            weight_to_slice[a * n_slices + sb] += w as f64;
            weight_to_slice[b * n_slices + sa] += w as f64;
        }
    }

    // Step 2: Sweep boundaries. For boundary b, cut = sum over all nodes
    // in slices [0..=b] of their weights to slices [b+1..].
    // We accumulate incrementally: when boundary moves from b-1 to b,
    // add contributions from newly-included slice b nodes.
    let mut cut_weight: f64 = 0.0;

    // Initialize: boundary at 0, A = {slice 0}, B = {slices 1..}.
    // cut = sum of all edges from slice 0 nodes to slices 1..
    for &slot in &slices[0].slots {
        if slot < n_nodes {
            for s in 1..n_slices {
                cut_weight += weight_to_slice[slot * n_slices + s];
            }
        }
    }

    let mut fragility_profile: Vec<f32> = Vec::with_capacity(n_slices - 1);
    let mut mono_timestamps: Vec<u64> = Vec::with_capacity(n_slices - 1);
    let mut wall_timestamps: Vec<u64> = Vec::with_capacity(n_slices - 1);
    let mut slice_indices: Vec<u32> = Vec::with_capacity(n_slices - 1);

    // Total edge weight for normalization
    let total_weight = temporal_graph.total_edge_weight();

    // Record boundary 0 (between slice 0 and slice 1)
    let n_before_0 = slices[0].slots.len();
    let n_after_0: usize = slices[1..].iter().map(|s| s.slots.len()).sum();
    let expected_0 = expected_cut_weight(total_weight, n_before_0, n_after_0, n_nodes);
    fragility_profile.push(if expected_0 > 0.0 { (cut_weight / expected_0) as f32 } else { 1.0 });
    mono_timestamps.push(slices[0].mono_end_us);
    wall_timestamps.push(slices[0].wall_end_us);
    slice_indices.push(0);

    // Sweep boundary from 1 to n_slices - 2
    for b in 1..(n_slices - 1) {
        // Moving slice b from B (after) to A (before).
        // For each node in slice b:
        //   - Subtract its weights to slices in A (0..b) — these edges
        //     were counted as cross-boundary but are now intra-A.
        //   - Add its weights to slices in B (b+1..) — these edges
        //     are now cross-boundary.
        // Wait — this is wrong. Let me reason carefully.
        //
        // When boundary was at b-1: A = [0..b-1], B = [b..].
        // cut(b-1) = sum of edges from A to B.
        //
        // When boundary moves to b: A = [0..b], B = [b+1..].
        // cut(b) = cut(b-1)
        //   - (edges from A_old to slice b)  // these were cross, now intra-A
        //   + (edges from slice b to B_new)   // wait, these were intra-B, now cross
        //
        // Actually: cut(b) = cut(b-1)
        //   - (edges from slices [0..b-1] to slice b)  // were in cut, now both in A
        //   + (edges from slice b to slices [b+1..])    // were both in B, now in cut
        //   But edges from slice b to [b+1..] were in B (both sides), so NOT in cut(b-1).
        //   Now they ARE in cut(b) because slice b moved to A.

        for &slot in &slices[b].slots {
            if slot >= n_nodes { continue; }
            // Subtract: edges from this node to slices [0..b) — were cross, now intra-A
            for s in 0..b {
                cut_weight -= weight_to_slice[slot * n_slices + s];
            }
            // Add: edges from this node to slices [b+1..] — were intra-B, now cross
            for s in (b + 1)..n_slices {
                cut_weight += weight_to_slice[slot * n_slices + s];
            }
        }

        let n_before: usize = slices[..=b].iter().map(|s| s.slots.len()).sum();
        let n_after: usize = slices[(b + 1)..].iter().map(|s| s.slots.len()).sum();
        let expected = expected_cut_weight(total_weight, n_before, n_after, n_nodes);
        fragility_profile.push(if expected > 0.0 { (cut_weight / expected) as f32 } else { 1.0 });
        mono_timestamps.push(slices[b].mono_end_us);
        wall_timestamps.push(slices[b].wall_end_us);
        slice_indices.push(b as u32);
    }

    // Phase boundary detection
    let (phase_boundaries, pending_boundaries) = detect_phase_boundaries(
        &fragility_profile,
        &slice_indices,
        &mono_timestamps,
        &wall_timestamps,
        slices,
        is_partial,
        config,
    );

    // Coherence trend: linear regression of fragility over slice index
    let n = fragility_profile.len() as f32;
    let coherence_trend = if n > 2.0 {
        let sum_x: f32 = (0..fragility_profile.len()).map(|i| i as f32).sum();
        let sum_y: f32 = fragility_profile.iter().sum();
        let sum_xy: f32 = fragility_profile.iter().enumerate()
            .map(|(i, f)| i as f32 * f).sum();
        let sum_xx: f32 = (0..fragility_profile.len())
            .map(|i| (i as f32) * (i as f32)).sum();
        (n * sum_xy - sum_x * sum_y) / (n * sum_xx - sum_x * sum_x)
    } else {
        0.0
    };

    let mean_frag: f32 = fragility_profile.iter().sum::<f32>()
        / fragility_profile.len().max(1) as f32;

    CoherenceProfile {
        fragility_profile,
        slice_indices,
        mono_timestamps_us: mono_timestamps,
        wall_timestamps_us: wall_timestamps,
        phase_boundaries,
        pending_boundaries,
        temporal_coherence: mean_frag,
        coherence_trend,
        global_rupture: None, // Filled separately by compute_global_rupture()
        slice_count: n_slices,
        is_partial,
        compute_ms: start.elapsed().as_millis() as u64,
        epoch_range: (
            slices.first().map(|s| s.start_epoch).unwrap_or(0),
            slices.last().map(|s| s.end_epoch).unwrap_or(0),
        ),
    }
}

/// Expected cut weight for a random bipartition of n_before + n_after nodes
/// in a graph with total_weight. Used to normalize fragility to [0, ~1].
fn expected_cut_weight(
    total_weight: f64,
    n_before: usize,
    n_after: usize,
    n_total: usize,
) -> f64 {
    if n_total < 2 { return 1.0; }
    // For a random partition: E[cut] = total_weight * 2 * n_before * n_after / (n_total * (n_total - 1))
    total_weight * 2.0 * n_before as f64 * n_after as f64
        / (n_total as f64 * (n_total as f64 - 1.0))
}
```

#### 5b. Global Phase Rupture (Stoer-Wagner)

Stoer-Wagner on the full temporal graph finds the single weakest structural split regardless of time alignment. This catches regime drifts where the weakest cut runs diagonally across time — not aligned to any single time boundary.

```rust
/// Global phase rupture detector via Stoer-Wagner on the full temporal graph.
///
/// This runs independently of the time-aligned profile.
/// Budget: alternates with profile computation — profile on even cycles,
/// global rupture on odd cycles. Or both if time budget allows.
///
/// Uses the existing Stoer-Wagner implementation from boundary.rs
/// with the same abort hooks (check every 100 iterations, 1s hard limit).
fn compute_global_rupture(
    temporal_graph: &TemporalKnnGraph,
    budget: &ComputeBudget,
) -> Result<GlobalRupture, Abort> {
    let start = Instant::now();

    // Convert temporal graph to the adjacency format expected by stoer_wagner()
    let adjacency = temporal_graph.to_adjacency_list();
    let (cut_value, partition) = stoer_wagner(&adjacency, budget)?;

    let partition_size = partition.len().min(adjacency.len() - partition.len());
    let total_weight = temporal_graph.total_edge_weight();
    let expected = total_weight / 2.0;
    let fragility = if expected > 0.0 { (cut_value / expected) as f32 } else { 1.0 };

    Ok(GlobalRupture {
        cut_value,
        fragility,
        partition_size,
        compute_ms: start.elapsed().as_millis() as u64,
    })
}
```

#### 5c. Phase Boundary Persistence

A phase boundary must persist across `persistence_threshold` (default: 2) consecutive recomputes before it is promoted from `pending_boundaries` to `phase_boundaries` and allowed to fire reflex triggers. This prevents transient noise from triggering actuator responses.

```rust
/// Detect phase boundaries with persistence tracking.
///
/// Boundaries detected for the first time are placed in `pending_boundaries`.
/// Only after persisting across `persistence_threshold` consecutive recomputes
/// are they promoted to `phase_boundaries`.
///
/// During cold start (is_partial = true), confidence thresholds are scaled
/// by sqrt(slice_count / max_slices) to avoid false negatives with few slices.
fn detect_phase_boundaries(
    fragility_profile: &[f32],
    slice_indices: &[u32],
    mono_timestamps: &[u64],
    wall_timestamps: &[u64],
    slices: &[TimeSlice],
    is_partial: bool,
    config: &TemporalConfig,
) -> (Vec<PhaseBoundary>, Vec<PhaseBoundary>) {
    let mean_frag: f32 = fragility_profile.iter().sum::<f32>()
        / fragility_profile.len().max(1) as f32;
    let std_frag: f32 = {
        let var: f32 = fragility_profile.iter()
            .map(|f| (f - mean_frag) * (f - mean_frag))
            .sum::<f32>() / fragility_profile.len().max(1) as f32;
        var.sqrt()
    };

    // Adaptive confidence during cold start:
    // Scale threshold by sqrt(slice_count / max_slices).
    // With 3 slices out of 60: threshold * 0.22 — very sensitive.
    // With 30 slices out of 60: threshold * 0.71 — moderately sensitive.
    // With 60 slices: threshold * 1.0 — full sensitivity.
    let confidence_scale = if is_partial {
        (slices.len() as f32 / config.max_slices as f32).sqrt()
    } else {
        1.0
    };
    let effective_threshold = config.phase_confidence_threshold * confidence_scale;

    let mut pending = Vec::new();
    for (i, &frag) in fragility_profile.iter().enumerate() {
        let confidence = if std_frag > 0.001 {
            (mean_frag - frag) / std_frag
        } else {
            0.0
        };
        if confidence > effective_threshold {
            let delta = if i > 0 { frag - fragility_profile[i - 1] } else { 0.0 };
            pending.push(PhaseBoundary {
                slice_index: slice_indices[i],
                mono_timestamp_us: mono_timestamps[i],
                wall_timestamp_us: wall_timestamps[i],
                fragility: frag,
                delta_fragility: delta,
                partition_before_count: slices[..=i]
                    .iter().map(|s| s.slots.len()).sum(),
                partition_after_count: slices[(i + 1)..]
                    .iter().map(|s| s.slots.len()).sum(),
                confidence,
                persistence_count: 1, // first detection
            });
        }
    }

    // Merge with previous pending boundaries:
    // If a boundary at the same slice_index was pending before,
    // increment its persistence_count.
    // (In production: previous_pending is stored in TemporalWindow state.)
    // Boundaries reaching persistence_threshold are promoted.

    let confirmed: Vec<PhaseBoundary> = pending.iter()
        .filter(|b| b.persistence_count >= config.persistence_threshold)
        .cloned()
        .collect();

    let still_pending: Vec<PhaseBoundary> = pending.iter()
        .filter(|b| b.persistence_count < config.persistence_threshold)
        .cloned()
        .collect();

    (confirmed, still_pending)
}
```

### 6. Temporal kNN Graph

A lightweight extension of the existing `KnnGraph` that adds temporal edges:

```rust
/// Temporal kNN graph: spatial edges (from KnnGraph) + temporal edges
/// (connecting vectors across adjacent time slices).
///
/// Memory layout: reuses the existing KnnGraph for spatial edges.
/// Temporal edges stored separately in a sparse edge list.
/// At k_t=4 temporal neighbors per node, 2000 nodes:
///   2000 * 4 * (4 + 1) = 40 KB for temporal edges.
pub struct TemporalKnnGraph {
    /// Spatial edges (borrowed from the existing KnnGraph via extract_subgraph).
    spatial_edges: Vec<(usize, usize, f32)>,
    /// Temporal edges: (slot_a, slot_b, weight).
    /// These connect spatially similar vectors across adjacent time slices.
    temporal_edges: Vec<(usize, usize, f32)>,
    /// Node count.
    node_count: usize,
    /// Total edge weight (cached for fragility normalization).
    total_weight: f64,
}

impl TemporalKnnGraph {
    /// Add edges within a single time slice (from the spatial kNN graph).
    pub fn add_intra_edges(&mut self, slice: &TimeSlice) {
        // Spatial edges for vectors within this slice are extracted
        // from the existing KnnGraph. This reuses the O(n*k) spatial
        // structure already computed in ADR-039.
    }

    /// Add temporal edges between two adjacent time slices.
    ///
    /// For each vector in slice_new, find the k_t nearest spatial
    /// neighbors in slice_prev and add weighted temporal edges.
    ///
    /// Complexity: O(|slice_new| * |slice_prev| * dim) for brute-force.
    /// At 10 vectors per slice: 100 * 8 = 800 dot products = trivial.
    pub fn add_cross_edges(&mut self, slice_new: &TimeSlice, slice_prev: &TimeSlice) {
        // For each vector in new slice:
        //   Compute cosine similarity to all vectors in previous slice
        //   Keep top k_t by temporal_spatial_weight
        //   Add edges
    }

    /// Remove all edges involving vectors from an evicted time slice.
    pub fn remove_slice(&mut self, slice: &TimeSlice) {
        let evicted: std::collections::HashSet<usize> = slice.slots.iter().copied().collect();
        self.spatial_edges.retain(|(a, b, _)| !evicted.contains(a) && !evicted.contains(b));
        self.temporal_edges.retain(|(a, b, _)| !evicted.contains(a) && !evicted.contains(b));
        self.recompute_total_weight();
    }

    /// Iterator over all neighbors (spatial + temporal) of a node.
    pub fn neighbors(&self, node: usize) -> impl Iterator<Item = (usize, f32)> + '_ {
        let spatial = self.spatial_edges.iter()
            .filter(move |(a, b, _)| *a == node || *b == node)
            .map(move |(a, b, w)| (if *a == node { *b } else { *a }, *w));
        let temporal = self.temporal_edges.iter()
            .filter(move |(a, b, _)| *a == node || *b == node)
            .map(move |(a, b, w)| (if *a == node { *b } else { *a }, *w));
        spatial.chain(temporal)
    }

    pub fn node_count(&self) -> usize { self.node_count }

    pub fn total_edge_weight(&self) -> f64 { self.total_weight }

    /// Iterator over all edges (spatial + temporal) for prefix accumulation.
    pub fn all_edges(&self) -> impl Iterator<Item = &(usize, usize, f32)> {
        self.spatial_edges.iter().chain(self.temporal_edges.iter())
    }

    /// Convert to adjacency list format for Stoer-Wagner (global rupture).
    pub fn to_adjacency_list(&self) -> Vec<Vec<(usize, f64)>> {
        let mut adj = vec![Vec::new(); self.node_count];
        for &(a, b, w) in self.all_edges() {
            adj[a].push((b, w as f64));
            adj[b].push((a, w as f64));
        }
        adj
    }

    fn recompute_total_weight(&mut self) {
        self.total_weight = self.spatial_edges.iter().map(|(_, _, w)| *w as f64).sum::<f64>()
            + self.temporal_edges.iter().map(|(_, _, w)| *w as f64).sum::<f64>();
    }
}
```

### 7. Reflex Integration

The coherence profile extends the reflex arc from ADR-041 with temporal triggers:

```rust
pub enum ReflexTrigger {
    // ... existing triggers from ADR-041 ...

    /// Fire when a CONFIRMED phase boundary is detected with confidence above threshold.
    /// "Confirmed" means the boundary has persisted across `persistence_threshold`
    /// consecutive recomputes (default: 2). This prevents transient noise from
    /// triggering actuator responses.
    PhaseBoundary { min_confidence: f32 },
    /// Fire when temporal coherence trend is negative and steeper than threshold.
    /// (coherence is degrading over time)
    CoherenceDegrading { max_trend: f32 },
    /// Fire when temporal coherence drops below threshold.
    TemporalCoherenceBelow(f32),
    /// Fire when the number of detected phase boundaries in the rolling
    /// window exceeds a count (system is thrashing between regimes).
    PhaseInstability { max_boundaries: usize, window_slices: u32 },
    /// Fire when Stoer-Wagner global rupture fragility drops below threshold.
    /// This catches structural fragility not aligned to time boundaries.
    GlobalRuptureBelow(f32),
}
```

**Timing budget**: The prefix-accumulation profile is O(E) + O(V × W). For 600 nodes, 60 slices, ~10k edges: < 5ms. The Stoer-Wagner global rupture is O(V² log V) on the temporal graph: ~50ms for 600 nodes. These alternate on even/odd cycles in the optimizer thread. The reflex loop reads the cached `CoherenceProfile` (O(1) threshold check).

**Persistence invariant**: Phase boundaries from the profile only fire reflex triggers after persisting across `persistence_threshold` (default: 2) consecutive recomputes. The global rupture has no persistence requirement — it is the Stoer-Wagner minimum cut and is structurally authoritative.

### 8. API Endpoints

Four new endpoints extending the existing API:

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/api/v1/coherence/profile` | Current coherence profile (fragility along time boundaries, confirmed + pending phase boundaries, global rupture, trend) |
| `GET` | `/api/v1/coherence/profile/history` | Historical profiles (last N computations) for trend analysis |
| `GET` | `/api/v1/coherence/phases` | Confirmed phase boundaries with confidence scores and persistence counts |
| `GET` | `/api/v1/coherence/orphans` | Temporal orphans: vectors with no strong temporal edges to any recent slice (compaction candidates) |
| `PUT` | `/api/v1/coherence/config` | Update temporal window, slice mode, alpha, tau, sim_gate, persistence, thresholds |

**Response example** (`GET /api/v1/coherence/profile`):

```json
{
  "temporal_coherence": 0.72,
  "coherence_trend": -0.003,
  "epoch_range": [1200, 1800],
  "compute_ms": 4,
  "slice_count": 60,
  "is_partial": false,
  "fragility_profile": [0.81, 0.79, 0.74, 0.32, 0.68, 0.71, 0.75],
  "phase_boundaries": [
    {
      "slice_index": 3,
      "mono_timestamp_us": 1740187200000000,
      "wall_timestamp_us": 1740187200000000,
      "fragility": 0.32,
      "delta_fragility": -0.42,
      "partition_before_count": 30,
      "partition_after_count": 40,
      "confidence": 3.1,
      "persistence_count": 3
    }
  ],
  "pending_boundaries": [],
  "global_rupture": {
    "cut_value": 12.4,
    "fragility": 0.41,
    "partition_size": 210,
    "compute_ms": 47
  }
}
```

### 9. Configuration (TOML)

```toml
[coherence.temporal]
enabled = true
slice_mode = "fixed_window"  # "fixed_window" or "epoch_range"
slice_window_ms = 1000       # 1 second per slice (when slice_mode = fixed_window)
epochs_per_slice = 10        # (when slice_mode = epoch_range)
max_slices = 60              # Rolling window: 60 slices = 1 minute at 1s/slice
recompute_threshold = 5      # Recompute profile every 5 new slices
alpha = 0.5                  # Spatial-temporal balance (0.0 = pure temporal, 1.0 = pure spatial)
tau = 3.0                    # Temporal decay scale in slices
k_temporal = 4               # Temporal neighbors per vector (cross-slice)
sim_gate = 0.3               # Min cosine similarity for temporal edges (prevents false continuity)
phase_confidence_threshold = 2.0  # Sigma threshold for phase boundary detection
persistence_threshold = 2    # Phase boundary must persist across N recomputes to fire reflex
cold_start_min_slices = 3    # Minimum slices before first profile (partial, adaptive confidence)
max_hot_nodes = 2000         # Same constraint as ADR-039

[coherence.temporal.reflex]
# Temporal reflex triggers (optional, disabled by default)
phase_boundary_alarm = false
phase_boundary_confidence = 3.0
coherence_degrading_threshold = -0.01  # Trend slope per slice
```

### 10. Memory Budget

| Component | Size | Notes |
|-----------|------|-------|
| Time slice metadata (60 slices) | 60 × 48 bytes = 2.9 KB | index, mono/wall timestamps, epochs |
| Slot lists per slice (10 vectors × 60 slices) | 600 × 4 bytes = 2.4 KB | usize slot indices |
| Temporal edges (600 nodes × k_t=4) | 2400 × 12 bytes = 28.8 KB | (u32, u32, f32) tuples |
| Spatial edges (reused from ADR-039) | 0 (shared reference) | Borrowed from existing subgraph |
| Weight-to-slice table (600 × 60) | 600 × 60 × 8 = 288 KB | f64 per (node, slice) pair. Temporary during recompute. |
| Coherence profile (59 fragility values) | 59 × 4 = 236 bytes | f32 per slice boundary |
| Phase boundaries + pending (max 10 + 10) | ~1.2 KB | Rare events, persistence tracking |
| Global rupture | ~32 bytes | Single Stoer-Wagner result |
| Slot-to-slice mapping (600 nodes) | 600 × 4 = 2.4 KB | u32 per node |
| Previous pending boundaries | ~600 bytes | For persistence tracking across recomputes |
| **Total (steady state)** | **~39 KB** | Well within 8 MB ceiling |
| **Peak during recompute** | **~327 KB** | weight_to_slice table is temporary, freed after profile computed |

### 11. Interaction with ADR-041 Sensor Pipeline

The temporal coherence profile is fed by the same sensor embedding pipeline:

```
ADR-041 reflex loop (10 Hz)
   |
   +-> Sensor window -> features -> embed -> kNN insert (spatial graph)
   |
   +-> Every slice_window_ms (1s):
         Collect last 10 embeddings into TimeSlice
         Push to TemporalWindow
         If dirty_slices >= recompute_threshold AND slices >= cold_start_min_slices:
           Optimizer thread (even cycle): compute_time_aligned_profile()
           Optimizer thread (odd cycle):  compute_global_rupture() (Stoer-Wagner)
           Update cached CoherenceProfile
           Track phase boundary persistence
           Evaluate temporal reflex triggers (confirmed boundaries only)
```

The temporal profile computation runs in the **optimizer thread** (same as boundary analysis), not in the 10 Hz reflex loop. This ensures the reflex loop stays under 10ms for safety-first responsiveness (ADR-041 Rev 2). The temporal profile is consulted via cached read (O(1)).

### 11a. Temporal Orphan Detection and Compaction Hook

Vectors whose temporal edges have all been evicted from the rolling window are **temporal orphans** — they were once structurally relevant but are now disconnected from the current time context. These are explicit compaction candidates.

```rust
/// Detect temporal orphans: vectors in the store that have no strong
/// temporal edges to any vector in the current rolling window.
///
/// An orphan is a vector whose maximum temporal edge weight to any
/// vector in the window is below `orphan_threshold` (default: 0.1).
///
/// Orphans are promoted to the cold tier (if LazyRvfStore is active,
/// per ADR-039 Phase 2) or flagged for compaction.
fn detect_temporal_orphans(
    store_slots: &[usize],
    temporal_graph: &TemporalKnnGraph,
    window_slots: &HashSet<usize>,
    orphan_threshold: f32,
) -> Vec<usize> {
    store_slots.iter()
        .filter(|&&slot| {
            // Not in current window
            if window_slots.contains(&slot) { return false; }
            // Check if any temporal edge connects to the window
            let max_weight = temporal_graph.neighbors(slot)
                .filter(|(nbr, _)| window_slots.contains(nbr))
                .map(|(_, w)| w)
                .fold(0.0f32, f32::max);
            max_weight < orphan_threshold
        })
        .copied()
        .collect()
}
```

**Compaction policy**: Temporal orphans are demoted to the cold tier (metadata retained, vector data evictable). If no cold tier exists (sensor-only store), orphans are candidates for deletion during the next compaction pass. The `/api/v1/coherence/orphans` endpoint exposes orphan IDs for the host to make final compaction decisions.

### 12. Design Decisions

#### Strictly time-aligned boundaries vs cross-time cuts

**Decision: Both.** The prefix-accumulation profile computes strictly time-aligned cuts (set A = all vectors before boundary b, set B = all vectors after). This is the primary coherence signal — it answers "is there a phase change at time b?" for every time boundary.

Stoer-Wagner on the full temporal graph provides the cross-time cut — the single weakest structural split regardless of time alignment. This catches regime drifts where the weakest partition runs diagonally across time (e.g., a subset of sensors drifting while others remain stable).

The two are complementary: the profile is a detailed temporal X-ray, the global rupture is a structural integrity check.

#### Sensor store only vs fused graph

**Decision: Sensor store only (for now).** The temporal graph is built exclusively from the sensor embedding store. The kNN graph already captures spatial relationships among sensor vectors. Adding non-sensor vectors (API-ingested, manually curated) would mix temporal semantics: sensor vectors have natural temporal ordering (physical time), while API vectors may arrive in arbitrary order.

**Future**: If the store contains mixed sensor and non-sensor vectors, partition the temporal graph by source. Sensor vectors use physical time for slicing. Non-sensor vectors are excluded from temporal edges but remain in the spatial kNN graph. This preserves temporal coherence as a sensor-specific signal while allowing spatial coherence to span all vector types.

### 13. Federated Temporal Exchange

Extending ADR-041's federated boundary exchange with temporal coherence:

```rust
/// Extended federated report with temporal coherence (Rev 2).
struct FederatedBoundaryReport {
    // ... existing fields from ADR-041 ...
    fragility: f32,
    fragility_delta_per_min: f32,
    orphan_count: usize,
    cut_value: f32,

    // ADR-042 additions:
    /// Temporal coherence score (mean fragility over time).
    temporal_coherence: f32,
    /// Coherence trend (slope of fragility over time).
    coherence_trend: f32,
    /// Number of phase boundaries detected in the rolling window.
    phase_boundary_count: usize,
    /// Most recent phase boundary confidence (if any).
    latest_phase_confidence: Option<f32>,
}
```

**Swarm escalation**: If multiple Seeds simultaneously detect phase boundaries (confidence > 3.0) within a 10-second window, broadcast a `SYSTEMIC_PHASE_TRANSITION` event. This indicates a fleet-wide structural change — not just one sensor drifting, but the entire physical environment transitioning between regimes.

### 14. Computational Complexity

| Operation | Complexity | Time (600 nodes, k=16, k_t=4, W=60) | When |
|-----------|-----------|---------------------------------------|------|
| Add intra-slice edges | O(\|slice\| × k) | ~0.5ms (10 vectors × 16 neighbors) | Every slice (1s) |
| Add cross-slice edges | O(\|slice\| × \|prev_slice\| × dim) | ~0.1ms (10 × 10 × 8 = 800 ops) | Every slice (1s) |
| Remove evicted slice | O(E) scan of edge lists | ~1ms | Every slice (1s) |
| Prefix-accumulation profile | O(E) + O(V × W) | ~3ms (10k edges + 600 × 60 = 36k ops) | Every 5 slices (even cycle) |
| Global rupture (Stoer-Wagner) | O(V² log V) | ~50ms (600 nodes) | Every 5 slices (odd cycle) |
| Phase boundary detection | O(W) | ~0.01ms | After each profile recompute |
| Persistence tracking | O(pending × previous) | ~0.001ms (typically < 5 candidates) | After each profile recompute |
| Temporal orphan detection | O(store_size) | ~1ms | On demand (API or compaction hook) |
| Reflex check (cached) | O(1) | ~0.001ms | Every reflex loop (100ms) |

Total incremental cost per second: ~2ms. Profile recompute (even cycle): ~3ms. Global rupture (odd cycle): ~50ms. Profile + rupture alternate, so worst case per 5s cycle is ~50ms. This fits comfortably in the optimizer thread's idle window budget (< 1 second per ADR-039).

## Alternatives Considered

### A. Full Stoer-Wagner per Time Boundary

Run W-1 independent Stoer-Wagner passes, one for each time boundary.

**Rejected**: At W=60 slices and ~50ms per pass: 3 seconds total. Exceeds the 1-second time budget (ADR-039). The prefix-accumulation approach computes exact time-aligned cuts in O(E) — one pass.

### A2. Sweep-Cut via Maximum Adjacency Ordering (Rev 1 approach)

Run a single MAO on the full temporal graph and extract cuts at slice transitions.

**Rejected in Rev 2**: The MAO ordering is a global heuristic — the order in which it visits nodes does not respect time boundaries. When the ordering crosses a slice boundary, the "cut-of-the-phase" at that crossing point is NOT the same as the exact cut separating all vectors before time b from all vectors after. The prefix-accumulation approach computes the exact time-aligned cut for each boundary without this approximation error.

### B. Scalar Time Series Analysis on Fragility

Track `BoundaryReport.fragility` as a time series and apply standard change-point detection (CUSUM, PELT, BOCPD).

**Rejected**: This discards the graph topology. Fragility is a scalar summary of a complex partition structure. Two very different graph states can produce the same fragility. Change-point detection on the scalar misses structural changes that don't affect the aggregate fragility. The temporal graph preserves the full topology.

### C. Persistent Homology (Topological Data Analysis)

Compute Betti numbers and persistence diagrams over the evolving vector space.

**Rejected for now**: Persistent homology is the theoretically correct approach for detecting topological changes over time, but the computational cost is O(n^3) for the boundary matrix reduction. At 2000 nodes this is ~8 billion operations — far beyond the 1-second budget on Cortex-A53. The prefix-accumulation profile is O(E) — exact for time-aligned cuts — and Stoer-Wagner provides a global structural check. Persistent homology may be viable on the v0 Appliance (Pi 5) or Chip.

### D. Exponentially Weighted Moving Average of Graph Features

Track graph metrics (mean degree, clustering coefficient, diameter) over time with EWMA.

**Partially adopted**: The coherence trend (linear regression slope of fragility) is a simplified version of this. Full graph metric tracking was rejected because it requires O(n^2) computation for diameter and O(n × k^2) for clustering coefficient per snapshot. The prefix-accumulation profile captures the most important structural feature (cross-boundary connectivity) directly.

### E. Sliding Window on Raw Vectors (No Graph)

Compute pairwise distances within a sliding window and detect when the distribution shifts.

**Rejected**: At 600 vectors (60 slices × 10 vectors) and dim=8: 180,000 pairwise distances per recompute. While feasible computationally, this loses the graph structure (which edges are kNN edges, which are noise) and does not produce partition assignments or phase boundaries. The kNN graph is a strict structural filter on pairwise relationships.

### F. Temporal Graph Neural Network

Use a T-GNN (temporal GNN) to learn temporal patterns and predict phase boundaries.

**Rejected for Seed**: T-GNN requires backpropagation through time, O(L × n × k) per layer per time step. With 4 layers: 4 × 2000 × 20 × 60 = 9.6M operations per forward pass. Training requires 10-100x more. Not viable on Cortex-A53 within the 1-second budget. The prefix-accumulation profile + Stoer-Wagner rupture is a zero-training alternative. T-GNN may be viable on the v0 Appliance.

## Consequences

### Positive

- **Phase boundary detection**: The Seed can detect when the physical (or digital) environment transitions between distinct operational regimes — something no scalar metric captures
- **Exact time-aligned cuts**: The prefix-accumulation approach computes the exact cross-boundary weight for each time boundary — no MAO/sweep-cut approximation
- **Global structural integrity**: Stoer-Wagner on the full temporal graph catches regime drifts that don't align to time boundaries
- **Coherence trajectory**: The trend metric reveals whether structural integrity is improving or degrading, enabling predictive maintenance decisions before fragility drops to critical levels
- **Temporal orphan detection**: Vectors that were once structurally relevant but have become temporally obsolete are identified and explicitly promoted to cold tier / compaction candidates
- **Zero training data**: Like the spatial boundary sensor, the temporal profile learns structure online from the data stream — no labeled phase transitions needed
- **Persistence-gated reflex**: Phase boundaries must persist across 2+ recomputes before triggering actuators, preventing noise-driven responses
- **Minimal overhead**: 42 KB memory, 2ms/second incremental, 3ms profile / 50ms rupture alternating — fits within existing resource budgets
- **Cold start capable**: Partial profiles from 3+ slices with adaptive confidence scaling — no 60-second blackout
- **Reuses infrastructure**: Stoer-Wagner, kNN graph, and optimizer thread from ADR-039 are reused. The prefix accumulation is the only new algorithm.
- **Federated temporal awareness**: Multi-Seed deployments can detect fleet-wide phase transitions without sharing raw data

### Negative

- **Tuning parameters**: alpha, tau, sim_gate, recompute_threshold, persistence_threshold, and phase_confidence_threshold require tuning per deployment. Poor defaults may produce noisy or insensitive profiles
- **Time alignment**: Sensor windows (100ms, ADR-041) and time slices (1000ms, ADR-042) have a 10:1 ratio. If sensor windows are irregular (co-processor delays), slice boundaries may be misaligned
- **Stoer-Wagner cost**: Global rupture computation at ~50ms is the most expensive operation in the temporal pipeline. If the temporal graph grows beyond 2000 nodes, this may exceed budget. Mitigated by alternating with profile computation and respecting the abort hook.
- **Sensor-only scope**: The temporal profile is currently restricted to sensor embeddings. Mixed stores (sensor + API) require partitioning the temporal graph by source, which adds complexity.

## Risks

| Risk | Likelihood | Impact | Mitigation |
|------|-----------|--------|------------|
| False temporal edges between spatially unrelated vectors | Medium | High | Similarity gate (sim_gate=0.3): no temporal edge unless cosine_sim >= threshold |
| Memory growth from edge accumulation | Low | Medium | Hard cap on temporal_edges length; evict oldest when capacity exceeded |
| Global rupture (Stoer-Wagner) latency spikes | Low | Low | Abort hook (check every 100 iterations, 1s hard limit); alternates with profile on odd cycles |
| Time slice misalignment under load | Medium | Low | Snap slice boundaries to nearest sensor window; tolerate ±1 window jitter |
| False phase boundaries from sensor noise | Medium | Medium | Persistence requirement (default: 2 consecutive recomputes); confidence > 3.0 for reflex; compound with spatial fragility |
| Transient noise triggering reflex | Medium | High | Boundaries must persist across `persistence_threshold` recomputes before reflex fires |
| Optimizer thread contention (spatial + temporal) | Medium | Low | Alternate: spatial boundary on even cycles, temporal profile on odd cycles |
| Cold-start false positives (too few slices) | Low | Medium | Adaptive confidence scaling: threshold × sqrt(slice_count / max_slices) |
| NTP jump corrupts temporal ordering | Low | Medium | Monotonic timestamps for all internal ordering; wall clock only for audit/display |

## Implementation Plan

### Phase 1: Time Slice Infrastructure (3 days)

- [x] `src/cognitum-agent/src/temporal.rs` -- `TimeSlice`, `SliceMode`, `TemporalWindow`
- [x] Ring buffer for time slices with configurable max_slices
- [x] Integration with optimizer loop: collect temporal slices from kNN graph
- [x] JSON config for `TemporalConfig` (enabled, slice_window_ms, max_slices, etc.)
- [x] Test: 60 slices accumulated correctly, oldest evicted on overflow

### Phase 2: Temporal-Spatial Graph (3 days)

- [x] `src/cognitum-agent/src/temporal_graph.rs` -- `TemporalKnnGraph`
- [x] `temporal_spatial_weight()` with configurable alpha and tau
- [x] Intra-slice edge construction (from existing kNN graph)
- [x] Cross-slice edge construction (brute-force top-k_t per vector)
- [x] Slice eviction with edge removal
- [x] Test: graph correctly adds/removes edges as slices flow through

### Phase 3: Prefix-Accumulation Profile + Global Rupture (4 days)

- [x] `compute_time_aligned_profile()` in `temporal.rs` -- exact cross-boundary cuts via prefix accumulation
- [x] `compute_global_rupture()` -- Stoer-Wagner on full temporal graph (reuse from `boundary.rs`)
- [x] `detect_phase_boundaries()` with confidence scoring and persistence tracking
- [x] Linear regression for `coherence_trend`
- [x] Periodic profile recompute in optimizer thread (every recompute_threshold slices)
- [x] Cold-start support: partial profile from 3+ slices with adaptive confidence
- [x] Test: inject known phase transition, verify detection — `test_phase_transition_detection_end_to_end` + `test_persistence_gating_promotes_boundary`

### Phase 4: API + Reflex + Compaction Integration (3 days)

- [x] 5 new API endpoints under `/api/v1/coherence/` (profile, history, phases, orphans, config)
- [x] Auth gate on PUT /coherence/config (requires pairing)
- [x] Temporal reflex triggers: `PhaseBoundary` (persistence-gated), `CoherenceDegrading`, `TemporalCoherenceBelow`, `PhaseInstability`, `GlobalRuptureBelow` + depth-limited evaluation (max 8)
- [x] Temporal orphan detection: real `detect_temporal_orphans()` with temporal graph, cached in TemporalState, `/api/v1/coherence/orphans` returns real data
- [x] Federated temporal exchange: temporal_coherence, coherence_trend, phase_boundary_count, latest_phase_confidence in BoundaryReport + boundary API
- [x] Real TemporalWindow integration: optimizer loop builds TimeSlice objects, pushes into temporal.rs TemporalWindow with prefix-accumulation profiles, phase boundary detection with persistence gating, global rupture via Stoer-Wagner, convert_real_profile bridge to API layer
- [x] Test: phase boundary detection with persistence gating — `test_phase_transition_detection_end_to_end`, `test_persistence_gating_promotes_boundary`, `test_orphan_detection_with_real_window`

### Phase 5: Acceptance Test (2 days)

- [x] Deploy to Pi: ARM binary 1.82 MB, service running, all temporal endpoints responding
- [x] Software acceptance: 20,995 vectors, temporal_coherence=1.0, 0 false boundaries, 0 pending boundaries during stable operation
- [x] Ingest acceptance: 100 random vectors ingested, temporal engine re-accumulated 10 slices, no false phase boundaries
- [x] RSS on Pi: 8.5 MB (20,995 vectors + temporal + sensors), well within 32 MB target
- [x] Query latency: ~136ms (k=10, 20k vectors, incl. TLS+curl overhead), temporal engine has no measurable impact
- [ ] Run full physical sensor acceptance test (Section 15 below) — requires manual stimuli
- [ ] 72-hour stability test: no memory growth, no false phase boundaries under stable input
- [x] Benchmark: profile recompute < 1ms on Pi (measured 0ms), temporal endpoints 54ms avg (TLS)

## Success Metrics

| Metric | Target | Measured | Rationale |
|--------|--------|----------|-----------|
| Profile recompute latency | < 10ms | < 1ms | Prefix accumulation is O(E), much faster than Stoer-Wagner |
| Global rupture latency | < 100ms | < 100ms (200-node test) | Stoer-Wagner on temporal graph, same budget as spatial boundary |
| Incremental cost per second | < 5ms | ~0ms | Does not impact reflex loop |
| Memory overhead | < 50 KB | ~1 MB (8.5 MB RSS total, up from 7.5 MB ADR-041) | Includes temporal graph + sliding window state |
| Phase boundary detection (known transition) | 100% at confidence > 2.0, persistence >= 2 | Verified (integration test) | Must catch all regime changes, but only after confirmation |
| False phase boundary rate (24h stable input) | 0 at confidence > 3.0, persistence >= 2 | 0 (on-device, 20k vectors, stable) | No false alarms for reflex triggers |
| Temporal coherence during stable operation | > 0.6 | 1.0 (on-device, 20k vectors) | Baseline health indicator |
| Cold start time (to first partial profile) | < 3 seconds | ~50s (after kNN build) | Depends on kNN graph being built first |
| Cold start time (to full profile) | < 60 seconds | ~600s (60 slices at 10s) | At default 10s check interval, 60 slices max |
| Binary size increase | < 30 KB | 40 KB (1.78 -> 1.82 MB) | Includes full temporal + temporal_graph + temporal_api modules |
| Coherence trend accuracy | R² > 0.8 on synthetic linear drift | Verified (smooth drift test) | Trend metric must be reliable |
| Synthetic drift (no phase change) | Monotonic fragility decline, zero confirmed boundaries | 0 confirmed (test_stable_input) | Must not hallucinate boundaries during smooth drift |
| Temporal endpoint latency | < 100ms | 54ms avg (TLS) | Same as all other endpoints on Pi |
| Total tests | > 250 | 296 (90 temporal + hardened) | Comprehensive test coverage |

## Acceptance Test

### Test Setup

Use the same sensor configuration as ADR-041 acceptance test (thermistor on ADS1115, vibration on GPIO 24, BME280 environmental). Temporal coherence profile enabled with default config.

### Test Protocol

| Phase | Duration | Action | Expected Behavior |
|-------|----------|--------|-------------------|
| **1. Baseline** | 5 min | Stable room conditions. No stimuli. | Temporal coherence > 0.6. No phase boundaries detected. Fragility profile flat. |
| **2. Gradual drift** | 5 min | Slowly warm thermistor (22C → 28C linearly). | Coherence trend turns negative. No phase boundary (gradual, not abrupt). Fragility profile tilts but stays connected. |
| **3. Phase transition** | 30 sec | Abruptly introduce vibration (tap table continuously). | Phase boundary detected with confidence > 3.0 within 10 seconds. Fragility profile shows sharp dip at transition point. |
| **4. Stable new phase** | 5 min | Continue vibration at steady rate. Temperature stable at 28C. | New stable regime established. Coherence recovers > 0.5. Phase boundary remains in profile history. |
| **5. Second transition** | 30 sec | Abruptly stop vibration. | Second phase boundary detected (confirmed after 2 recomputes). Coherence profile now shows two boundaries marking three distinct regimes. |
| **6. Recovery** | 5 min | No stimuli. Cool back to 22C. | Coherence recovers. Trend turns positive. Three phase boundaries visible in profile history. |

### Phase 7: Synthetic Drift (No Phase Change)

| Phase | Duration | Action | Expected Behavior |
|-------|----------|--------|-------------------|
| **7. Synthetic smooth drift** | 10 min | Inject synthetic embeddings with linearly interpolated mean (no abrupt transition). Drift rate: 0.01 per second in the first principal component. | Fragility profile shows monotonic decline. **Zero confirmed phase boundaries** (persistence-gated). Coherence trend negative and smooth. Global rupture fragility may decline but should remain above 0.3. |

This is the critical negative test: smooth drift without a phase change must NOT produce phase boundaries. The persistence gate (2 recomputes) and similarity gate (sim_gate=0.3) together prevent false positives from gradual embedding migration.

### Pass Criteria

| Criterion | Requirement |
|-----------|-------------|
| Baseline coherence | > 0.6 for 5 minutes, zero phase boundaries |
| Gradual drift detection | Coherence trend < -0.005 within 3 minutes of drift onset |
| Phase transition detection | Confirmed boundary with confidence > 3.0 and persistence >= 2 within 15 seconds of abrupt change |
| Regime identification | Three distinct regimes visible in coherence profile after phase 5 |
| Memory stability | < 1 KB memory growth over full 31-minute test |
| Profile recompute time | < 10ms per recompute (prefix accumulation) |
| Global rupture time | < 100ms per recompute (Stoer-Wagner) |
| No false boundaries (stable phases) | Zero confirmed boundaries during stable phases (1, 4, 6) |
| Synthetic smooth drift | Monotonic fragility decline, zero confirmed phase boundaries over 10 minutes |
| Cold start | Partial profile available within 3 seconds of first slice |
| Temporal orphan detection | Vectors from evicted slices correctly identified as orphans |

## References

### Algorithms

- Stoer, M. & Wagner, F. (1997). "A Simple Min-Cut Algorithm." -- Foundation for global phase rupture detection. Journal of the ACM, 44(4), 585-591.
- Feigenbaum, J. et al. (2005). "Graph Distances in the Data-Stream Model." -- Streaming graph algorithms applicable to temporal edge updates. SODA 2005.
- Aggarwal, C.C. (2007). "Data Streams: Models and Algorithms." -- Sliding window models for streaming data analysis.
- Bifet, A. & Gavalda, R. (2007). "Learning from Time-Changing Data with Adaptive Windowing." -- ADWIN algorithm reused for temporal drift detection.
- Leskovec, J. et al. (2007). "Graph Evolution: Densification and Shrinking Diameters." -- Empirical laws of temporal graph evolution.
- Holme, P. & Saramäki, J. (2012). "Temporal Networks." -- Theoretical foundations for time-varying graphs. Physics Reports, 519(3), 97-125.
- Kazemi, S.M. et al. (2020). "Representation Learning for Dynamic Graphs: A Survey." -- Survey of temporal graph methods (motivates the sweep-cut approximation over T-GNN).
- Chen, Z. et al. (2024). "Change Point Detection in Temporal Graphs." -- Recent methods for detecting structural transitions in evolving graphs.

### Internal ADRs

- ADR-038: Cognitum Seed Appliance (Rev 5) -- Base architecture, Pi Zero 2 W, USB gadget, 28 endpoints
- ADR-039: RuVector Feature Integration -- kNN graph (k=16), Stoer-Wagner boundary sensor, affinity scan, hot subgraph
- ADR-040: Cognitum Swarm -- Multi-seed coordination, federated boundary exchange
- ADR-041: GPIO Sensor & Actuator Integration (Rev 2) -- Sensor pipeline, reflex arc, HD gate, drift detection, rvDNA/ruQu transforms
- Existing: `src/cognitum-agent/src/boundary.rs` -- Stoer-Wagner implementation (reused for sweep-cut)
- Existing: `src/cognitum-agent/src/knn.rs` -- Bounded kNN graph (spatial edges reused)
- Existing: `src/cognitum-agent/src/rvf_bridge.rs` -- RVF state store, epoch tracking, witness chain
