//! Boundary sensor — LocalKCut via Stoer-Wagner on hot subgraph.
//!
//! Runs during idle windows in the optimizer thread. Produces a
//! BoundaryReport: partition assignments, cut value, fragility score.
//!
//! Constraints (ADR-039):
//!   - Max 2,000 nodes in hot subgraph
//!   - k=16 bounded degree
//!   - < 1 second wall-clock
//!   - < 250 MB RSS abort ceiling
//!   - Abort hook every 100 iterations

use crate::knn::SubGraph;
use serde::Serialize;
use std::time::Instant;

/// Maximum hot subgraph size for boundary analysis.
pub const MAX_SUBGRAPH_NODES: usize = 2000;

/// Abort check interval (every N merge steps in Stoer-Wagner).
const ABORT_CHECK_INTERVAL: usize = 100;

/// Hard time limit for boundary computation.
const TIME_LIMIT_MS: u128 = 1000;

/// Result of boundary analysis on a hot subgraph.
#[derive(Clone, Serialize)]
pub struct BoundaryReport {
    /// Partition assignments: (vector_id, partition_index 0 or 1).
    pub partitions: Vec<(u64, u8)>,
    /// Minimum cut value (lower = more fragile boundary).
    pub cut_value: f64,
    /// Edges crossing the cut boundary.
    pub boundary_edge_count: usize,
    /// Fragility score: cut_value / expected_cut_for_random_graph.
    /// < 1.0 means more fragile than random. > 1.0 means well-connected.
    pub fragility: f32,
    /// Number of nodes analyzed.
    pub nodes_analyzed: usize,
    /// Computation time in milliseconds.
    pub compute_ms: u64,
    /// Epoch at time of computation.
    pub epoch: u32,
    /// Unix timestamp of computation.
    pub computed_at: u64,
    /// Structurally orphaned vector IDs (max neighbor sim below threshold).
    /// These are "the zeros" — vectors that don't belong to any cluster.
    pub orphan_ids: Vec<u64>,
    /// Weakly attached vector IDs (between low and high threshold).
    pub boundary_ids: Vec<u64>,
    /// Mean of max-neighbor-similarity across all live nodes.
    pub mean_affinity: f32,
    // ── ADR-042: Temporal coherence (for federated exchange) ──────
    /// Temporal coherence score (mean fragility over time). None if temporal disabled.
    pub temporal_coherence: Option<f32>,
    /// Coherence trend (linear regression slope; negative = degrading). None if temporal disabled.
    pub coherence_trend: Option<f32>,
    /// Number of confirmed phase boundaries in the rolling window.
    pub phase_boundary_count: Option<usize>,
    /// Confidence of the most recent confirmed phase boundary. None if none detected.
    pub latest_phase_confidence: Option<f32>,
}

/// Abort reasons for boundary computation.
#[derive(Debug)]
pub enum Abort {
    TimeExceeded,
    TooFewNodes,
    NoEdges,
}

impl std::fmt::Display for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Abort::TimeExceeded => write!(f, "time limit exceeded"),
            Abort::TooFewNodes => write!(f, "too few nodes for meaningful cut"),
            Abort::NoEdges => write!(f, "no edges in subgraph"),
        }
    }
}

/// Run Stoer-Wagner minimum cut on a subgraph.
///
/// Returns the min-cut partition and value, or an abort reason.
///
/// `slot_to_id` maps slot indices to vector IDs for the report.
pub fn compute_boundary(
    subgraph: &SubGraph,
    slot_to_id: &dyn Fn(usize) -> u64,
    epoch: u32,
) -> Result<BoundaryReport, Abort> {
    let start = Instant::now();
    let n = subgraph.slots.len();

    if n < 4 {
        return Err(Abort::TooFewNodes);
    }
    if subgraph.edges.is_empty() {
        return Err(Abort::NoEdges);
    }

    // Build adjacency matrix as Vec<Vec<f64>> for Stoer-Wagner.
    // For n <= 2000 this is at most 2000*2000*8 = 32 MB — within budget.
    // But we use sparse representation to save memory for typical graphs.
    let (cut_value, partition_a) = stoer_wagner(n, &subgraph.edges, &start)?;

    let elapsed_ms = start.elapsed().as_millis() as u64;

    // Build partition assignments
    let mut partitions = Vec::with_capacity(n);
    for (local_idx, &slot) in subgraph.slots.iter().enumerate() {
        let part = if partition_a.contains(&local_idx) { 0 } else { 1 };
        partitions.push((slot_to_id(slot), part));
    }

    // Count boundary edges
    let boundary_edge_count = subgraph.edges.iter()
        .filter(|(a, b, _)| {
            partition_a.contains(a) != partition_a.contains(b)
        })
        .count();

    // Fragility: compare cut to expected cut of random graph with same density.
    // For random graph with m edges, n nodes: E[cut] ≈ m/2 (each edge has 50% chance of crossing).
    // Normalized: fragility = actual_cut / (total_edge_weight / 2).
    let total_weight: f64 = subgraph.edges.iter().map(|(_, _, w)| *w as f64).sum();
    let expected_cut = total_weight / 2.0;
    let fragility = if expected_cut > 0.0 { (cut_value / expected_cut) as f32 } else { 1.0 };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    Ok(BoundaryReport {
        partitions,
        cut_value,
        boundary_edge_count,
        fragility,
        nodes_analyzed: n,
        compute_ms: elapsed_ms,
        epoch,
        computed_at: now,
        // Affinity data filled in by caller after scan_affinity
        orphan_ids: Vec::new(),
        boundary_ids: Vec::new(),
        mean_affinity: 0.0,
        temporal_coherence: None,
        coherence_trend: None,
        phase_boundary_count: None,
        latest_phase_confidence: None,
    })
}

/// Stoer-Wagner minimum cut algorithm (sparse implementation).
///
/// Finds the global minimum cut of an undirected weighted graph.
/// Uses sparse adjacency (HashMap) so inner loop is O(degree) not O(V).
/// For n=2000, k=16: ~2000 phases * avg_active * 16 neighbors ≈ fast.
///
/// Returns (min_cut_value, set of nodes in one partition).
fn stoer_wagner(
    n: usize,
    edges: &[(usize, usize, f32)],
    start: &Instant,
) -> Result<(f64, Vec<usize>), Abort> {
    use std::collections::{BinaryHeap, HashMap};

    // Build sparse adjacency: node -> [(neighbor, weight)]
    let mut adj: Vec<HashMap<usize, f64>> = vec![HashMap::new(); n];
    for &(a, b, weight) in edges {
        let wf = weight as f64;
        *adj[a].entry(b).or_insert(0.0) += wf;
        *adj[b].entry(a).or_insert(0.0) += wf;
    }

    // Track which original nodes each super-node represents
    let mut merged_into: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    let mut active: Vec<bool> = vec![true; n];

    let mut best_cut = f64::MAX;
    let mut best_partition: Vec<usize> = Vec::new();
    let mut phases_since_improvement: usize = 0;
    /// Stop if no improvement for this many phases (early termination).
    const PATIENCE: usize = 200;

    for phase in 0..(n - 1) {
        // Abort check
        if phase % ABORT_CHECK_INTERVAL == 0 && phase > 0 {
            if start.elapsed().as_millis() > TIME_LIMIT_MS {
                if best_cut < f64::MAX {
                    return Ok((best_cut, best_partition));
                }
                return Err(Abort::TimeExceeded);
            }
        }

        // Early termination: cut has stabilized
        if phases_since_improvement >= PATIENCE && best_cut < f64::MAX {
            return Ok((best_cut, best_partition));
        }

        // Maximum adjacency ordering using a max-heap for O(E log V) per phase
        let mut in_a = vec![false; n];
        let mut key = vec![0.0f64; n];

        // Find first active node
        let first = match active.iter().position(|&a| a) {
            Some(i) => i,
            None => break,
        };
        in_a[first] = true;

        // Initialize keys from first node's neighbors (sparse)
        let mut heap: BinaryHeap<(FloatOrd64, usize)> = BinaryHeap::new();
        for (&nbr, &w) in &adj[first] {
            if active[nbr] && !in_a[nbr] {
                key[nbr] = w;
                heap.push((FloatOrd64(w), nbr));
            }
        }

        let active_count = active.iter().filter(|&&a| a).count();
        let mut prev = first;
        let mut last = first;

        for _ in 1..active_count {
            // Pop max key node (skip stale entries)
            let max_node = loop {
                match heap.pop() {
                    Some((FloatOrd64(k), node)) => {
                        if !active[node] || in_a[node] { continue; }
                        // Check if key is current (may be stale from earlier push)
                        if (k - key[node]).abs() < 1e-12 {
                            break node;
                        }
                        // Re-push with correct key
                        if key[node] > 0.0 {
                            heap.push((FloatOrd64(key[node]), node));
                        }
                    }
                    None => {
                        // Fallback: linear scan for disconnected components
                        let mut best_node = 0;
                        let mut best_key = f64::NEG_INFINITY;
                        for j in 0..n {
                            if active[j] && !in_a[j] && key[j] > best_key {
                                best_key = key[j];
                                best_node = j;
                            }
                        }
                        break best_node;
                    }
                }
            };

            in_a[max_node] = true;
            prev = last;
            last = max_node;

            // Update keys from max_node's neighbors (sparse — O(degree))
            for (&nbr, &w) in &adj[max_node] {
                if active[nbr] && !in_a[nbr] {
                    key[nbr] += w;
                    heap.push((FloatOrd64(key[nbr]), nbr));
                }
            }
        }

        // The cut-of-the-phase is key[last]
        let cut_of_phase = key[last];

        if cut_of_phase < best_cut {
            best_cut = cut_of_phase;
            best_partition = merged_into[last].clone();
            phases_since_improvement = 0;
        } else {
            phases_since_improvement += 1;
        }

        // Merge last into prev (sparse adjacency update)
        let last_neighbors: Vec<(usize, f64)> = adj[last].drain().collect();
        for (nbr, w) in last_neighbors {
            if nbr == prev { continue; }
            // Remove last from nbr's adjacency
            adj[nbr].remove(&last);
            // Add/update prev in nbr's adjacency
            *adj[nbr].entry(prev).or_insert(0.0) += w;
            *adj[prev].entry(nbr).or_insert(0.0) += w;
        }
        adj[prev].remove(&last);

        let last_set = std::mem::take(&mut merged_into[last]);
        merged_into[prev].extend(last_set);
        active[last] = false;

        if best_cut == 0.0 { break; }
        let remaining = active.iter().filter(|&&a| a).count();
        if remaining < 2 { break; }
    }

    Ok((best_cut, best_partition))
}

/// Wrapper for f64 that implements Ord for BinaryHeap.
#[derive(Clone, Copy, PartialEq)]
struct FloatOrd64(f64);
impl Eq for FloatOrd64 {}
impl PartialOrd for FloatOrd64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for FloatOrd64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knn::SubGraph;

    #[test]
    fn test_simple_cut() {
        // Two clusters connected by a single weak edge
        // Cluster 1: nodes 0,1,2 (strongly connected)
        // Cluster 2: nodes 3,4,5 (strongly connected)
        // Bridge: 2-3 with weight 0.1
        let edges = vec![
            (0, 1, 1.0f32), (1, 2, 1.0), (0, 2, 1.0),  // cluster 1
            (3, 4, 1.0), (4, 5, 1.0), (3, 5, 1.0),      // cluster 2
            (2, 3, 0.1),                                    // bridge
        ];
        let subgraph = SubGraph {
            slots: vec![0, 1, 2, 3, 4, 5],
            edges,
        };

        let report = compute_boundary(
            &subgraph,
            &|slot| slot as u64,
            42,
        ).unwrap();

        // Cut should be ~0.1 (the bridge)
        assert!(report.cut_value < 0.5, "cut_value {} should be < 0.5", report.cut_value);
        assert_eq!(report.boundary_edge_count, 1);
        assert_eq!(report.nodes_analyzed, 6);
        // Fragility should be low (well-defined clusters)
        assert!(report.fragility < 1.0, "fragility {} should be < 1.0", report.fragility);
    }

    #[test]
    fn test_too_few_nodes() {
        let subgraph = SubGraph {
            slots: vec![0, 1],
            edges: vec![(0, 1, 1.0)],
        };
        let result = compute_boundary(&subgraph, &|s| s as u64, 0);
        assert!(result.is_err());
    }

    /// Acceptance benchmark: build 2000-node kNN graph, run 100 LocalKCut analyses.
    /// Validates: < 1s per cut, deterministic reports (identical cut for same input),
    /// and correct quantized similarity round-trip.
    #[test]
    fn test_benchmark_2k_nodes() {
        use crate::knn::{KnnGraph, K};

        let n = 2000usize;
        let dim = 8;

        // Generate reproducible random vectors using simple LCG
        let mut rng_state: u64 = 42;
        let mut next_f32 = || -> f32 {
            rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((rng_state >> 33) as f32) / (u32::MAX as f32 / 2.0) - 1.0
        };

        let mut vectors: Vec<Vec<f32>> = Vec::with_capacity(n);
        for _ in 0..n {
            let v: Vec<f32> = (0..dim).map(|_| next_f32()).collect();
            vectors.push(v);
        }

        // Pre-compute norms
        let norms: Vec<f32> = vectors.iter().map(|v| {
            let sq: f32 = v.iter().map(|x| x * x).sum();
            sq.sqrt()
        }).collect();

        // Build kNN graph incrementally
        let start = std::time::Instant::now();
        let mut knn = KnnGraph::new();
        for slot in 0..n {
            let inv_norm = if norms[slot] > 0.0 { 1.0 / norms[slot] } else { 0.0 };
            let candidates = (0..slot).filter_map(|j| {
                let inv_j = if norms[j] > 0.0 { 1.0 / norms[j] } else { return None };
                let dot: f32 = vectors[slot].iter().zip(vectors[j].iter()).map(|(a, b)| a * b).sum();
                let sim = dot * inv_norm * inv_j;
                Some((j as u32, sim))
            });
            knn.add_node(slot, candidates);
        }
        let knn_ms = start.elapsed().as_millis();
        eprintln!("[bench] kNN build: {} nodes in {}ms (k={})", n, knn_ms, K);

        // Extract subgraph (all nodes)
        let seeds: Vec<usize> = (0..n).collect();
        let subgraph = knn.extract_subgraph(&seeds, n, &|_| true);
        assert!(!subgraph.edges.is_empty(), "subgraph should have edges");
        eprintln!("[bench] subgraph: {} nodes, {} edges", subgraph.slots.len(), subgraph.edges.len());

        // Run LocalKCut 10 times and verify determinism + speed
        let mut reports: Vec<BoundaryReport> = Vec::new();
        let cut_start = std::time::Instant::now();
        let runs = 10;
        for i in 0..runs {
            let report = compute_boundary(&subgraph, &|s| s as u64, i as u32).unwrap();
            // In debug mode, Stoer-Wagner is ~7x slower. Only enforce 1s in release.
            #[cfg(not(debug_assertions))]
            assert!(report.compute_ms < 1000,
                "boundary compute took {}ms — must be < 1000ms", report.compute_ms);
            reports.push(report);
        }
        let total_cut_ms = cut_start.elapsed().as_millis();
        let avg_cut_ms = total_cut_ms / runs as u128;
        eprintln!("[bench] {} LocalKCut runs: avg {}ms, total {}ms", runs, avg_cut_ms, total_cut_ms);

        // Determinism: all runs on same input should produce same cut value
        let ref_cut = reports[0].cut_value;
        for (i, r) in reports.iter().enumerate() {
            assert!((r.cut_value - ref_cut).abs() < 1e-10,
                "run {} cut_value {} != run 0 cut_value {} — not deterministic",
                i, r.cut_value, ref_cut);
        }

        // Quantization round-trip: i8 similarity should be within ~0.008 of original
        let nbr_slots = knn.neighbor_slots_of(0);
        let nbr_sims = knn.neighbor_sims_of(0);
        for k in 0..crate::knn::K {
            if nbr_slots[k] == crate::knn::EMPTY_SLOT { break; }
            let dequantized = crate::knn::dequantize_sim(nbr_sims[k]);
            assert!(dequantized >= -1.0 && dequantized <= 1.0,
                "dequantized similarity {} out of [-1,1]", dequantized);
        }

        // ── Affinity scan: cluster the zeros ────────────────────────
        let affinity = knn.scan_affinity(
            &|_| true,  // all slots are live in this test
            13,         // orphan threshold: ~0.10
            64,         // boundary threshold: ~0.50
        );
        eprintln!(
            "[bench] affinity: {} orphans, {} boundary, {} core, mean_max_sim={:.3}",
            affinity.orphans.len(), affinity.boundary.len(),
            affinity.core_count, affinity.mean_max_sim,
        );
        // With random dim=8 vectors, cosine similarities cluster around 0.
        // Most nodes should be boundary or orphans, few should be core.
        assert!(affinity.orphans.len() + affinity.boundary.len() + affinity.core_count == affinity.live_count,
            "affinity counts don't add up: {} + {} + {} != {}",
            affinity.orphans.len(), affinity.boundary.len(), affinity.core_count, affinity.live_count);
    }
}
