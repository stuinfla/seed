//! Bounded kNN graph for structural analysis.
//!
//! Parallel array layout: slot IDs and quantized similarities stored in
//! separate contiguous arrays for cache-friendly access.
//!
//! Memory per node: 16 × 4 (u32 slots) + 16 × 1 (i8 sims) = 80 bytes.
//! At 20k nodes: 1.6 MB (vs 2.56 MB with struct-of-arrays due to padding).
//!
//! The graph operates on slot indices (not vector IDs) for cache locality.
//! Slot-to-ID translation uses the store's `ids` array.

/// Maximum neighbors per node. Strictly enforced.
pub const K: usize = 16;

/// Sentinel value for empty neighbor slots.
pub const EMPTY_SLOT: u32 = u32::MAX;

/// Dequantize i8 similarity back to f32.
#[inline]
pub fn dequantize_sim(q: i8) -> f32 {
    q as f32 / 127.0
}

/// Quantize f32 similarity [-1.0, 1.0] to i8 [-127, 127].
#[inline]
fn quantize_sim(sim: f32) -> i8 {
    (sim.clamp(-1.0, 1.0) * 127.0) as i8
}

/// Bounded kNN graph. Each node has at most K neighbors.
///
/// Parallel array layout eliminates struct padding:
/// - `neighbor_slots[node]` = `[u32; K]` — 64 bytes, cache-line aligned
/// - `neighbor_sims[node]`  = `[i8; K]`  — 16 bytes, no padding
///
/// Scanning just slots (e.g. mark_dirty) touches only the slot array.
/// Scanning just sims (e.g. scan_affinity) touches only the sim array.
pub struct KnnGraph {
    /// neighbor_slots[slot] = [u32; K], sorted descending by similarity.
    /// Invariant: actual neighbors come first, EMPTY_SLOT sentinels pad the tail.
    neighbor_slots: Vec<[u32; K]>,
    /// neighbor_sims[slot] = [i8; K], parallel to neighbor_slots.
    /// Quantized cosine similarity: i8 [-127..127] → [-1.0..1.0].
    neighbor_sims: Vec<[i8; K]>,
    /// Nodes whose neighborhoods may be stale (e.g. after a neighbor was deleted).
    dirty: Vec<bool>,
    /// Number of nodes in the graph.
    len: usize,
}

impl KnnGraph {
    pub fn new() -> Self {
        Self {
            neighbor_slots: Vec::new(),
            neighbor_sims: Vec::new(),
            dirty: Vec::new(),
            len: 0,
        }
    }

    /// Number of nodes in the graph.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Ensure graph has capacity for `n` slots.
    fn ensure_capacity(&mut self, n: usize) {
        if n > self.neighbor_slots.len() {
            self.neighbor_slots.resize(n, [EMPTY_SLOT; K]);
            self.neighbor_sims.resize(n, [i8::MIN; K]);
            self.dirty.resize(n, false);
        }
    }

    /// Add a new node at `slot` with its K nearest neighbors.
    ///
    /// `candidates` is an iterator of (slot, similarity) for all other live nodes.
    /// We keep the top-K by similarity. Similarity is quantized to i8 for storage.
    pub fn add_node(&mut self, slot: usize, candidates: impl Iterator<Item = (u32, f32)>) {
        self.ensure_capacity(slot + 1);

        // Collect top-K neighbors using a partial sort (work with f32, quantize at end)
        let mut best_slots = [EMPTY_SLOT; K];
        let mut best_sims = [f32::NEG_INFINITY; K];
        let mut worst_idx = 0;

        for (cand_slot, sim) in candidates {
            if cand_slot as usize == slot { continue; }
            if sim > best_sims[worst_idx] {
                best_slots[worst_idx] = cand_slot;
                best_sims[worst_idx] = sim;
                // Find new worst
                worst_idx = 0;
                for j in 1..K {
                    if best_sims[j] < best_sims[worst_idx] {
                        worst_idx = j;
                    }
                }
            }
        }

        // Build sorted parallel arrays, sorted descending by similarity.
        // Stack-allocated sort indices — zero heap allocation in hot path.
        let mut order: [u8; K] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        // Insertion sort on K=16 elements — faster than .sort_by for tiny N.
        for i in 1..K {
            let mut j = i;
            while j > 0 && best_sims[order[j - 1] as usize] < best_sims[order[j] as usize] {
                order.swap(j - 1, j);
                j -= 1;
            }
        }

        let mut out_slots = [EMPTY_SLOT; K];
        let mut out_sims = [i8::MIN; K];
        for out_idx in 0..K {
            let src_idx = order[out_idx] as usize;
            if best_slots[src_idx] != EMPTY_SLOT {
                out_slots[out_idx] = best_slots[src_idx];
                out_sims[out_idx] = quantize_sim(best_sims[src_idx]);
            }
        }
        self.neighbor_slots[slot] = out_slots;
        self.neighbor_sims[slot] = out_sims;
        self.dirty[slot] = false;

        // Reverse-insert: add this node as neighbor of its neighbors where it improves them
        for i in 0..K {
            if out_slots[i] == EMPTY_SLOT { break; }
            let other = out_slots[i] as usize;
            if other < self.neighbor_slots.len() {
                self.try_insert_neighbor(other, slot as u32, best_sims[order[i] as usize]);
            }
        }

        if slot >= self.len {
            self.len = slot + 1;
        }
    }

    /// Try to insert `new_slot` as a neighbor of `node_slot`.
    /// Only succeeds if `new_slot` is closer than the current worst neighbor.
    fn try_insert_neighbor(&mut self, node_slot: usize, new_slot: u32, sim: f32) {
        let slots = &mut self.neighbor_slots[node_slot];
        let sims = &mut self.neighbor_sims[node_slot];
        // Check if already present
        for &s in slots.iter() {
            if s == new_slot { return; }
        }
        // Find worst neighbor (quantized comparison)
        let mut worst_idx = 0;
        for j in 1..K {
            if sims[j] < sims[worst_idx] {
                worst_idx = j;
            }
        }
        let sim_q = quantize_sim(sim);
        if sim_q > sims[worst_idx] {
            slots[worst_idx] = new_slot;
            sims[worst_idx] = sim_q;
        }
    }

    /// Mark a node as dirty (its neighborhood may reference deleted nodes).
    pub fn mark_dirty(&mut self, slot: usize) {
        if slot < self.dirty.len() {
            self.dirty[slot] = true;
            // Also mark all nodes that have `slot` as a neighbor.
            // Only touches the slot array — sim array stays cold.
            let target = slot as u32;
            for i in 0..self.len {
                for &s in &self.neighbor_slots[i] {
                    if s == target {
                        self.dirty[i] = true;
                        break;
                    }
                }
            }
        }
    }

    /// Get neighbor slots of a node. Returns `[u32; K]` — EMPTY_SLOT sentinels pad the tail.
    pub fn neighbor_slots_of(&self, slot: usize) -> &[u32; K] {
        if slot < self.neighbor_slots.len() {
            &self.neighbor_slots[slot]
        } else {
            const EMPTY: [u32; K] = [EMPTY_SLOT; K];
            &EMPTY
        }
    }

    /// Get neighbor similarities of a node. Returns `[i8; K]` parallel to `neighbor_slots_of`.
    pub fn neighbor_sims_of(&self, slot: usize) -> &[i8; K] {
        if slot < self.neighbor_sims.len() {
            &self.neighbor_sims[slot]
        } else {
            const EMPTY: [i8; K] = [i8::MIN; K];
            &EMPTY
        }
    }

    /// Get the degree (number of actual neighbors) of a node.
    pub fn degree(&self, slot: usize) -> usize {
        if slot >= self.neighbor_slots.len() { return 0; }
        self.neighbor_slots[slot].iter().filter(|&&s| s != EMPTY_SLOT).count()
    }

    /// Extract a subgraph around a set of seed nodes, up to max_nodes.
    /// Returns (subgraph_slots, edges) where edges are (local_idx_a, local_idx_b, weight).
    pub fn extract_subgraph(
        &self,
        seed_slots: &[usize],
        max_nodes: usize,
        live_check: &dyn Fn(usize) -> bool,
    ) -> SubGraph {
        use std::collections::{HashMap, VecDeque};

        let mut visited: HashMap<usize, usize> = HashMap::new(); // slot -> local_idx
        let mut queue: VecDeque<usize> = VecDeque::new();
        let mut slots: Vec<usize> = Vec::new();

        // Seed the BFS
        for &slot in seed_slots {
            if slot < self.len && live_check(slot) && !visited.contains_key(&slot) {
                let idx = slots.len();
                visited.insert(slot, idx);
                slots.push(slot);
                queue.push_back(slot);
                if slots.len() >= max_nodes { break; }
            }
        }

        // BFS expansion — only touches the slot array (sim array stays cold)
        while let Some(current) = queue.pop_front() {
            if slots.len() >= max_nodes { break; }
            let nbr_slots = self.neighbor_slots_of(current);
            for &s in nbr_slots {
                if s == EMPTY_SLOT { break; } // sorted, so rest are empty
                let s = s as usize;
                if s < self.len && live_check(s) && !visited.contains_key(&s) {
                    let idx = slots.len();
                    visited.insert(s, idx);
                    slots.push(s);
                    queue.push_back(s);
                    if slots.len() >= max_nodes { break; }
                }
            }
        }

        // Collect edges (undirected — take max similarity for each pair)
        let mut edges: Vec<(usize, usize, f32)> = Vec::new();
        let mut seen_edges: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();

        for &slot in &slots {
            let local_a = visited[&slot];
            let nbr_slots = self.neighbor_slots_of(slot);
            let nbr_sims = self.neighbor_sims_of(slot);
            for k in 0..K {
                if nbr_slots[k] == EMPTY_SLOT { break; }
                let other = nbr_slots[k] as usize;
                if let Some(&local_b) = visited.get(&other) {
                    let key = if local_a < local_b { (local_a, local_b) } else { (local_b, local_a) };
                    if seen_edges.insert(key) {
                        // Weight = similarity (higher = stronger connection)
                        edges.push((key.0, key.1, dequantize_sim(nbr_sims[k]).max(0.0)));
                    }
                }
            }
        }

        SubGraph { slots, edges }
    }

    /// Scan all live nodes and classify by affinity (max neighbor similarity).
    ///
    /// Returns three groups:
    /// - `orphans`: max sim < low_threshold — structurally isolated ("the zeros")
    /// - `boundary`: max sim between low and high thresholds — weakly attached
    /// - `core`: max sim >= high_threshold — well-connected
    ///
    /// O(n) — one pass over the sim array only (slot array stays cold).
    pub fn scan_affinity(
        &self,
        live_check: &dyn Fn(usize) -> bool,
        low_threshold: i8,
        high_threshold: i8,
    ) -> AffinityReport {
        let mut orphans: Vec<u32> = Vec::new();
        let mut boundary: Vec<u32> = Vec::new();
        let mut core_count: usize = 0;
        let mut total_max_sim: i64 = 0;
        let mut live_count: usize = 0;

        for slot in 0..self.len {
            if !live_check(slot) { continue; }
            live_count += 1;

            let sims = &self.neighbor_sims[slot];
            let slots = &self.neighbor_slots[slot];
            // Best neighbor sim is at index 0 (sorted descending)
            let max_sim = if slots[0] != EMPTY_SLOT { sims[0] } else { i8::MIN };

            total_max_sim += max_sim as i64;

            if max_sim < low_threshold {
                orphans.push(slot as u32);
            } else if max_sim < high_threshold {
                boundary.push(slot as u32);
            } else {
                core_count += 1;
            }
        }

        let mean_max_sim = if live_count > 0 {
            (total_max_sim as f32) / (live_count as f32 * 127.0)
        } else {
            0.0
        };

        AffinityReport {
            orphans,
            boundary,
            core_count,
            mean_max_sim,
            live_count,
        }
    }
}

/// Affinity classification of kNN graph nodes.
pub struct AffinityReport {
    /// Slots with max neighbor similarity below the low threshold.
    /// These are structurally orphaned — they don't belong to any cluster.
    pub orphans: Vec<u32>,
    /// Slots between low and high thresholds — weakly attached to a cluster.
    pub boundary: Vec<u32>,
    /// Count of well-connected nodes (above high threshold).
    pub core_count: usize,
    /// Mean of max-neighbor-similarity across all live nodes.
    pub mean_max_sim: f32,
    /// Total live nodes scanned.
    #[allow(dead_code)] // Included in AffinityScan for diagnostic completeness
    pub live_count: usize,
}

/// A subgraph extracted for boundary analysis.
pub struct SubGraph {
    /// Slot indices of nodes in this subgraph.
    pub slots: Vec<usize>,
    /// Edges: (local_idx_a, local_idx_b, weight).
    pub edges: Vec<(usize, usize, f32)>,
}
