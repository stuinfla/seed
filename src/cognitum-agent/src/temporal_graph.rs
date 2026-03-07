//! Temporal-spatial kNN graph for ADR-042 coherence profile.
//!
//! Extends the spatial kNN graph with temporal edges connecting vectors
//! across adjacent time slices. Edges are weighted by both cosine
//! similarity and temporal proximity.
//!
//! Memory layout:
//!   spatial_edges:  Vec<(usize, usize, f32)> — from the existing kNN graph
//!   temporal_edges: Vec<(usize, usize, f32)> — cross-slice connections
//!   At k_t=4 temporal neighbors per node, 2000 nodes:
//!     2000 * 4 * 12 bytes = 96 KB for temporal edges.

use crate::rvf_bridge::RvfStateStore;
use crate::temporal::{TemporalConfig, TimeSlice};
use serde::Serialize;
use std::collections::HashSet;

/// Temporal-spatial kNN graph: spatial edges (from KnnGraph) + temporal
/// edges (connecting vectors across adjacent time slices).
#[derive(Clone, Serialize)]
pub struct TemporalKnnGraph {
    /// Spatial edges (intra-slice, from the existing kNN graph).
    spatial_edges: Vec<(usize, usize, f32)>,
    /// Temporal edges: (slot_a, slot_b, weight).
    /// These connect spatially similar vectors across adjacent time slices.
    temporal_edges: Vec<(usize, usize, f32)>,
    /// Maximum node index + 1 (for adjacency list sizing).
    node_count: usize,
    /// Total edge weight (cached for fragility normalization).
    total_weight: f64,
}

impl TemporalKnnGraph {
    /// Create a new empty temporal graph.
    pub fn new() -> Self {
        Self {
            spatial_edges: Vec::new(),
            temporal_edges: Vec::new(),
            node_count: 0,
            total_weight: 0.0,
        }
    }

    /// Add intra-slice spatial edges from the existing kNN graph.
    ///
    /// For each pair of vectors within the slice, if they are kNN
    /// neighbors in the store's graph, add the edge.
    pub fn add_intra_edges(&mut self, slice: &TimeSlice, store: &RvfStateStore) {
        let dim = store.dimension() as usize;
        let (data, inv_norms, _dim) = store.data_dim();

        // For each vector in the slice, compute cosine similarity to
        // all other vectors in the same slice. Keep edges with positive weight.
        let slots = &slice.slots;
        for (i, &slot_a) in slots.iter().enumerate() {
            if slot_a * dim + dim > data.len() { continue; }
            let inv_a = inv_norms[slot_a];
            if inv_a == 0.0 || inv_a.is_infinite() { continue; }
            let va = &data[slot_a * dim..(slot_a + 1) * dim];

            for &slot_b in &slots[(i + 1)..] {
                if slot_b * dim + dim > data.len() { continue; }
                let inv_b = inv_norms[slot_b];
                if inv_b == 0.0 || inv_b.is_infinite() { continue; }
                let vb = &data[slot_b * dim..(slot_b + 1) * dim];

                let dot = dot_product_simple(va, vb);
                let sim = dot * inv_a * inv_b;
                let weight = sim.max(0.0);
                if weight > 0.001 {
                    self.spatial_edges.push((slot_a, slot_b, weight));
                    self.total_weight += weight as f64;
                }
            }

            // Update node_count
            if slot_a + 1 > self.node_count {
                self.node_count = slot_a + 1;
            }
        }
        // Ensure node_count covers all slots
        for &slot in slots {
            if slot + 1 > self.node_count {
                self.node_count = slot + 1;
            }
        }
    }

    /// Add temporal edges between two adjacent time slices.
    ///
    /// For each vector in `slice_new`, compute cosine similarity to all
    /// vectors in `slice_prev`, keep the top k_t by temporal-spatial
    /// weight, and add edges.
    pub fn add_cross_edges(
        &mut self,
        slice_new: &TimeSlice,
        slice_prev: &TimeSlice,
        store: &RvfStateStore,
        config: &TemporalConfig,
    ) {
        let dim = store.dimension() as usize;
        let (data, inv_norms, _dim) = store.data_dim();
        let k_t = config.k_temporal;
        let slice_dist = slice_new.index.saturating_sub(slice_prev.index);

        for &slot_new in &slice_new.slots {
            if slot_new * dim + dim > data.len() { continue; }
            let inv_new = inv_norms[slot_new];
            if inv_new == 0.0 || inv_new.is_infinite() { continue; }
            let v_new = &data[slot_new * dim..(slot_new + 1) * dim];

            // Compute similarity to all vectors in prev slice
            let mut candidates: Vec<(usize, f32)> = Vec::with_capacity(slice_prev.slots.len());

            for &slot_prev in &slice_prev.slots {
                if slot_prev * dim + dim > data.len() { continue; }
                let inv_prev = inv_norms[slot_prev];
                if inv_prev == 0.0 || inv_prev.is_infinite() { continue; }
                let v_prev = &data[slot_prev * dim..(slot_prev + 1) * dim];

                let dot = dot_product_simple(v_new, v_prev);
                let cosine_sim = dot * inv_new * inv_prev;

                let weight = temporal_spatial_weight(
                    cosine_sim,
                    slice_dist,
                    config.alpha,
                    config.tau,
                    config.sim_gate,
                );

                if weight > 0.001 {
                    candidates.push((slot_prev, weight));
                }
            }

            // Keep top k_t candidates
            candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
            candidates.truncate(k_t);

            for (slot_prev, weight) in candidates {
                self.temporal_edges.push((slot_new, slot_prev, weight));
                self.total_weight += weight as f64;
            }

            // Update node_count
            if slot_new + 1 > self.node_count {
                self.node_count = slot_new + 1;
            }
        }
        for &slot in &slice_prev.slots {
            if slot + 1 > self.node_count {
                self.node_count = slot + 1;
            }
        }
    }

    /// Remove all edges involving vectors from an evicted time slice.
    pub fn remove_slice(&mut self, slice: &TimeSlice) {
        let evicted: HashSet<usize> = slice.slots.iter().copied().collect();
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

    /// Number of nodes (max slot index + 1).
    pub fn node_count(&self) -> usize {
        self.node_count
    }

    /// Total edge weight (spatial + temporal).
    pub fn total_edge_weight(&self) -> f64 {
        self.total_weight
    }

    /// Iterator over all edges (spatial + temporal) for prefix accumulation.
    pub fn all_edges(&self) -> impl Iterator<Item = &(usize, usize, f32)> {
        self.spatial_edges.iter().chain(self.temporal_edges.iter())
    }

    /// Convert to adjacency list format for Stoer-Wagner (global rupture).
    ///
    /// Returns a Vec indexed by local node ID (0..active_nodes), where
    /// each entry is a list of (neighbor_local, weight) pairs.
    /// Also returns the mapping from local to global slot IDs.
    #[allow(dead_code)] // Will be used by Stoer-Wagner global rupture detection
    pub fn to_adjacency_list(&self) -> Vec<Vec<(usize, f64)>> {
        let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); self.node_count];
        for &(a, b, w) in self.all_edges() {
            if a < self.node_count && b < self.node_count {
                adj[a].push((b, w as f64));
                adj[b].push((a, w as f64));
            }
        }
        adj
    }

    /// Recompute total weight from scratch after edge removal.
    fn recompute_total_weight(&mut self) {
        self.total_weight = self.spatial_edges.iter().map(|(_, _, w)| *w as f64).sum::<f64>()
            + self.temporal_edges.iter().map(|(_, _, w)| *w as f64).sum::<f64>();
    }

    /// Set node_count explicitly (for test construction).
    #[cfg(test)]
    pub fn set_node_count(&mut self, n: usize) {
        self.node_count = n;
    }

    /// Push a spatial edge directly (for test construction).
    #[cfg(test)]
    pub fn push_spatial_edge(&mut self, a: usize, b: usize, w: f32) {
        self.spatial_edges.push((a, b, w));
        self.total_weight += w as f64;
        if a + 1 > self.node_count { self.node_count = a + 1; }
        if b + 1 > self.node_count { self.node_count = b + 1; }
    }

    /// Push a temporal edge directly (for test construction).
    #[cfg(test)]
    pub fn push_temporal_edge(&mut self, a: usize, b: usize, w: f32) {
        self.temporal_edges.push((a, b, w));
        self.total_weight += w as f64;
        if a + 1 > self.node_count { self.node_count = a + 1; }
        if b + 1 > self.node_count { self.node_count = b + 1; }
    }
}

/// Compute temporal-spatial edge weight with similarity gate.
///
/// w(a, b) = alpha * cosine_sim(a, b) + (1 - alpha) * temporal_proximity * gate
///
/// where temporal_proximity = exp(-|slice_distance| / tau)
///       gate = 1 if cosine_sim >= sim_gate, 0 otherwise
///
/// The similarity gate prevents temporal edges from connecting
/// spatially unrelated vectors. Without it, temporal proximity
/// alone can create false continuity.
pub fn temporal_spatial_weight(
    cosine_sim: f32,
    slice_distance: u32,
    alpha: f32,
    tau: f32,
    sim_gate: f32,
) -> f32 {
    let spatial = cosine_sim.max(0.0);
    // Gate: no temporal boost if spatial similarity is below threshold.
    if cosine_sim < sim_gate {
        return alpha * spatial;
    }
    let temporal = (-1.0 * slice_distance as f32 / tau).exp();
    alpha * spatial + (1.0 - alpha) * temporal
}

/// Simple dot product (no SIMD dispatch needed for small dims in temporal context).
#[inline]
fn dot_product_simple(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let mut sum = 0.0f32;
    for i in 0..a.len() {
        sum += a[i] * b[i];
    }
    sum
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_temporal_spatial_weight_pure_spatial() {
        // alpha=1.0 means pure spatial
        let w = temporal_spatial_weight(0.8, 1, 1.0, 3.0, 0.3);
        assert!((w - 0.8).abs() < 1e-5);
    }

    #[test]
    fn test_temporal_spatial_weight_balanced() {
        // alpha=0.5, distance=0
        let w = temporal_spatial_weight(0.8, 0, 0.5, 3.0, 0.3);
        // spatial=0.5*0.8=0.4, temporal=0.5*exp(0)=0.5*1.0=0.5
        assert!((w - 0.9).abs() < 1e-5);
    }

    #[test]
    fn test_temporal_spatial_weight_sim_gate_blocks() {
        // cosine_sim=0.1 < sim_gate=0.3 -> no temporal boost
        let w = temporal_spatial_weight(0.1, 1, 0.5, 3.0, 0.3);
        // Only spatial: 0.5 * 0.1 = 0.05
        assert!((w - 0.05).abs() < 1e-5);
    }

    #[test]
    fn test_temporal_spatial_weight_negative_sim() {
        // Negative cosine sim -> spatial clamped to 0, gate blocks temporal
        let w = temporal_spatial_weight(-0.5, 1, 0.5, 3.0, 0.3);
        assert!(w < 0.001);
    }

    #[test]
    fn test_temporal_spatial_weight_decay() {
        let w1 = temporal_spatial_weight(0.8, 1, 0.5, 3.0, 0.3);
        let w5 = temporal_spatial_weight(0.8, 5, 0.5, 3.0, 0.3);
        assert!(w1 > w5, "closer slices should have higher weight");
    }

    #[test]
    fn test_temporal_graph_new() {
        let g = TemporalKnnGraph::new();
        assert_eq!(g.node_count(), 0);
        assert!((g.total_edge_weight() - 0.0).abs() < 1e-10);
    }

    #[test]
    fn test_temporal_graph_remove_slice() {
        let mut g = TemporalKnnGraph::new();
        g.push_spatial_edge(0, 1, 1.0);
        g.push_spatial_edge(2, 3, 1.0);
        g.push_temporal_edge(1, 2, 0.5);

        let slice = TimeSlice {
            index: 0,
            mono_start_us: 0,
            mono_end_us: 100,
            wall_start_us: 0,
            wall_end_us: 100,
            start_epoch: 0,
            end_epoch: 1,
            slots: vec![0, 1],
        };

        g.remove_slice(&slice);
        // Edges involving 0 or 1 should be removed
        let remaining: Vec<_> = g.all_edges().collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0], &(2, 3, 1.0));
    }

    #[test]
    fn test_temporal_graph_neighbors() {
        let mut g = TemporalKnnGraph::new();
        g.push_spatial_edge(0, 1, 1.0);
        g.push_spatial_edge(0, 2, 0.5);
        g.push_temporal_edge(0, 3, 0.8);

        let nbrs: Vec<(usize, f32)> = g.neighbors(0).collect();
        assert_eq!(nbrs.len(), 3);
        // Check all neighbors are present
        let nbr_slots: HashSet<usize> = nbrs.iter().map(|(n, _)| *n).collect();
        assert!(nbr_slots.contains(&1));
        assert!(nbr_slots.contains(&2));
        assert!(nbr_slots.contains(&3));
    }

    #[test]
    fn test_temporal_graph_to_adjacency_list() {
        let mut g = TemporalKnnGraph::new();
        g.push_spatial_edge(0, 1, 1.0);
        g.push_temporal_edge(1, 2, 0.5);
        g.set_node_count(3);

        let adj = g.to_adjacency_list();
        assert_eq!(adj.len(), 3);
        // Node 0: neighbor 1
        assert_eq!(adj[0].len(), 1);
        // Node 1: neighbor 0 (spatial) + neighbor 2 (temporal)
        assert_eq!(adj[1].len(), 2);
        // Node 2: neighbor 1
        assert_eq!(adj[2].len(), 1);
    }

    #[test]
    fn test_temporal_graph_total_weight() {
        let mut g = TemporalKnnGraph::new();
        g.push_spatial_edge(0, 1, 1.0);
        g.push_spatial_edge(2, 3, 2.0);
        g.push_temporal_edge(1, 2, 0.5);
        assert!((g.total_edge_weight() - 3.5).abs() < 1e-10);
    }

    #[test]
    fn test_dot_product_simple() {
        let a = [1.0f32, 2.0, 3.0];
        let b = [4.0f32, 5.0, 6.0];
        let dot = dot_product_simple(&a, &b);
        assert!((dot - 32.0).abs() < 1e-5);
    }

    #[test]
    fn test_dot_product_simple_zero() {
        let a = [1.0f32, 0.0, -1.0];
        let b = [1.0f32, 0.0, 1.0];
        let dot = dot_product_simple(&a, &b);
        assert!((dot - 0.0).abs() < 1e-5);
    }
}
