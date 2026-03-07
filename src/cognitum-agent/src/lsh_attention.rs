//! Locality-Sensitive Hashing for sublinear kNN queries (ADR-053 Tier 1).
//!
//! Replaces O(n) brute-force scan with O(n/B) bucket scan when the store
//! exceeds a configurable threshold. Uses random hyperplane LSH for cosine
//! similarity — the same metric as the existing query path.
//!
//! Design for Pi Zero 2 W (512 MB, Cortex-A53):
//! - 4 hash tables × 7 bits = 128 buckets each
//! - ~32 KB RAM overhead at 20k vectors
//! - Hash tables built lazily, invalidated on any mutation
//! - Multi-probe: check bucket + 1-bit neighbors for recall > 90%
//! - Falls back to brute-force if best bucket > 50% of total vectors

use rand::Rng;

/// Number of independent hash tables. More tables = better recall, more RAM.
const NUM_TABLES: usize = 4;

/// Number of hash bits per table. 2^BITS = number of buckets per table.
/// 7 bits = 128 buckets. At 20k vectors, avg bucket = ~156 vectors.
const HASH_BITS: usize = 7;

/// Number of buckets per table.
const NUM_BUCKETS: usize = 1 << HASH_BITS; // 128

/// Minimum store size to use LSH instead of brute-force.
/// Below this, brute-force with cache-line contiguous flat buffer wins.
pub const LSH_THRESHOLD: usize = 5_000;

/// Maximum fraction of total vectors in a single bucket before falling back
/// to brute-force (degenerate hash detection).
const DEGENERATE_RATIO: f32 = 0.50;

/// LSH index for approximate nearest neighbor queries.
///
/// Each table stores a set of random hyperplanes and maps vectors to buckets
/// based on the sign of their dot product with each hyperplane.
pub struct LshIndex {
    tables: Vec<HashTable>,
    dim: usize,
    /// Number of vectors indexed. Used for degenerate bucket detection.
    indexed_count: usize,
    /// Whether the index needs rebuilding (dirty after mutation).
    dirty: bool,
}

/// A single hash table with `HASH_BITS` random hyperplanes.
struct HashTable {
    /// Random hyperplane normals: `HASH_BITS` vectors of `dim` floats.
    /// Stored as flat array: hyperplanes[bit * dim .. (bit+1) * dim].
    hyperplanes: Vec<f32>,
    /// Bucket contents: bucket[hash] = list of slot indices.
    buckets: Vec<Vec<u32>>,
}

/// Query result from LSH: candidate slot indices to score exactly.
pub struct LshCandidates {
    /// Deduplicated slot indices from all matching buckets.
    pub slots: Vec<u32>,
    /// Number of tables that contributed candidates.
    pub tables_hit: u32,
    /// Whether fallback to brute-force was triggered.
    pub fell_back: bool,
}

/// Statistics about the LSH index.
#[derive(Debug, Clone)]
pub struct LshStats {
    pub num_tables: usize,
    pub hash_bits: usize,
    pub buckets_per_table: usize,
    pub indexed_count: usize,
    pub dirty: bool,
    pub avg_bucket_size: f32,
    pub max_bucket_size: usize,
    pub empty_buckets: usize,
}

impl LshIndex {
    /// Create a new LSH index for vectors of the given dimension.
    pub fn new(dim: usize) -> Self {
        let mut rng = rand::thread_rng();
        let tables = (0..NUM_TABLES)
            .map(|_| HashTable::new(dim, &mut rng))
            .collect();
        Self {
            tables,
            dim,
            indexed_count: 0,
            dirty: true,
        }
    }

    /// Mark the index as dirty (needs rebuild before next query).
    /// Called after any store mutation (ingest, delete, compact).
    #[inline]
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Returns true if the index is dirty and needs rebuilding.
    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Rebuild the index from the store's flat vector buffer.
    ///
    /// `data`: flat f32 buffer, `n * dim` elements.
    /// `deleted`: set of slot indices that are deleted (skip them).
    /// `n`: number of vectors (including deleted).
    pub fn rebuild(&mut self, data: &[f32], n: usize, deleted_slots: &[bool]) {
        let dim = self.dim;
        debug_assert!(data.len() >= n * dim);

        // Clear all buckets
        for table in &mut self.tables {
            for bucket in &mut table.buckets {
                bucket.clear();
            }
        }

        let mut count = 0usize;
        for slot in 0..n {
            if slot < deleted_slots.len() && deleted_slots[slot] {
                continue;
            }
            let v = &data[slot * dim..(slot + 1) * dim];

            for table in &mut self.tables {
                let hash = table.hash(v);
                table.buckets[hash].push(slot as u32);
            }
            count += 1;
        }

        self.indexed_count = count;
        self.dirty = false;
    }

    /// Find candidate slots for a query vector using multi-probe LSH.
    ///
    /// Returns deduplicated slot indices from matching buckets across all
    /// tables. Uses 1-bit multi-probe: checks the exact bucket plus
    /// `HASH_BITS` neighboring buckets (flip each bit once).
    pub fn query_candidates(&self, query: &[f32]) -> LshCandidates {
        if self.dirty || self.indexed_count == 0 {
            return LshCandidates { slots: Vec::new(), tables_hit: 0, fell_back: true };
        }

        let degenerate_threshold = (self.indexed_count as f32 * DEGENERATE_RATIO) as usize;

        // Collect candidates from all tables with multi-probe
        // Use a flat boolean array for O(1) dedup — much faster than HashSet
        // for the typical case of 20k vectors.
        let max_slot = self.tables.iter()
            .flat_map(|t| t.buckets.iter())
            .flat_map(|b| b.iter())
            .copied()
            .max()
            .unwrap_or(0) as usize;

        let mut seen = vec![false; max_slot + 1];
        let mut candidates = Vec::new();
        let mut tables_hit = 0u32;

        for table in &self.tables {
            let primary_hash = table.hash(query);

            // Check primary bucket
            let primary = &table.buckets[primary_hash];
            if primary.len() > degenerate_threshold {
                // Degenerate bucket — fall back to brute-force
                return LshCandidates { slots: Vec::new(), tables_hit: 0, fell_back: true };
            }

            let mut contributed = false;
            for &slot in primary {
                let s = slot as usize;
                if s < seen.len() && !seen[s] {
                    seen[s] = true;
                    candidates.push(slot);
                    contributed = true;
                }
            }

            // Multi-probe: flip each bit for neighboring buckets
            for bit in 0..HASH_BITS {
                let neighbor_hash = primary_hash ^ (1 << bit);
                let neighbor = &table.buckets[neighbor_hash];
                for &slot in neighbor {
                    let s = slot as usize;
                    if s < seen.len() && !seen[s] {
                        seen[s] = true;
                        candidates.push(slot);
                        contributed = true;
                    }
                }
            }

            if contributed {
                tables_hit += 1;
            }
        }

        LshCandidates { slots: candidates, tables_hit, fell_back: false }
    }

    /// Return statistics about the current index state.
    pub fn stats(&self) -> LshStats {
        let mut total_entries = 0usize;
        let mut max_bucket = 0usize;
        let mut empty = 0usize;
        let total_buckets = NUM_TABLES * NUM_BUCKETS;

        for table in &self.tables {
            for bucket in &table.buckets {
                let len = bucket.len();
                total_entries += len;
                if len > max_bucket { max_bucket = len; }
                if len == 0 { empty += 1; }
            }
        }

        LshStats {
            num_tables: NUM_TABLES,
            hash_bits: HASH_BITS,
            buckets_per_table: NUM_BUCKETS,
            indexed_count: self.indexed_count,
            dirty: self.dirty,
            avg_bucket_size: if total_buckets > 0 { total_entries as f32 / total_buckets as f32 } else { 0.0 },
            max_bucket_size: max_bucket,
            empty_buckets: empty,
        }
    }
}

impl HashTable {
    fn new(dim: usize, rng: &mut impl Rng) -> Self {
        // Generate random hyperplane normals (unit vectors not required —
        // sign of dot product is scale-invariant)
        let mut hyperplanes = Vec::with_capacity(HASH_BITS * dim);
        for _ in 0..HASH_BITS {
            for _ in 0..dim {
                hyperplanes.push(rng.gen_range(-1.0f32..1.0));
            }
        }

        let buckets = (0..NUM_BUCKETS).map(|_| Vec::new()).collect();

        Self { hyperplanes, buckets }
    }

    /// Compute the LSH hash for a vector: concatenation of sign(dot(v, h_i)).
    #[inline]
    fn hash(&self, v: &[f32]) -> usize {
        let dim = v.len();
        let mut h: usize = 0;
        for bit in 0..HASH_BITS {
            let hp = &self.hyperplanes[bit * dim..(bit + 1) * dim];
            let dot = dot_product_small(v, hp);
            if dot >= 0.0 {
                h |= 1 << bit;
            }
        }
        h
    }
}

/// Compact dot product for small dimensions (dim <= 64).
/// No SIMD — at dim=8, loop overhead dominates over NEON setup.
#[inline]
fn dot_product_small(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let mut sum = 0.0f32;
    for i in 0..a.len() {
        sum += a[i] * b[i];
    }
    sum
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_index_with_data(n: usize, dim: usize) -> (LshIndex, Vec<f32>) {
        let mut rng = rand::thread_rng();
        let data: Vec<f32> = (0..n * dim).map(|_| rng.gen_range(-1.0..1.0)).collect();
        let deleted = vec![false; n];
        let mut idx = LshIndex::new(dim);
        idx.rebuild(&data, n, &deleted);
        (idx, data)
    }

    #[test]
    fn test_new_index_is_dirty() {
        let idx = LshIndex::new(8);
        assert!(idx.is_dirty());
    }

    #[test]
    fn test_rebuild_clears_dirty() {
        let mut idx = LshIndex::new(8);
        let data = vec![0.0f32; 80]; // 10 vectors of dim 8
        let deleted = vec![false; 10];
        idx.rebuild(&data, 10, &deleted);
        assert!(!idx.is_dirty());
        assert_eq!(idx.indexed_count, 10);
    }

    #[test]
    fn test_invalidate_sets_dirty() {
        let (mut idx, _) = make_index_with_data(100, 8);
        assert!(!idx.is_dirty());
        idx.invalidate();
        assert!(idx.is_dirty());
    }

    #[test]
    fn test_query_dirty_index_falls_back() {
        let idx = LshIndex::new(8);
        let query = vec![1.0f32; 8];
        let result = idx.query_candidates(&query);
        assert!(result.fell_back);
    }

    #[test]
    fn test_query_finds_candidates() {
        let (idx, data) = make_index_with_data(1000, 8);
        // Query with first vector in the data — should find itself
        let query = &data[0..8];
        let result = idx.query_candidates(query);
        assert!(!result.fell_back, "should not fall back with 1000 vectors");
        assert!(!result.slots.is_empty(), "should find at least 1 candidate");
        assert!(result.tables_hit > 0);
    }

    #[test]
    fn test_self_query_recall() {
        // Test that querying a stored vector finds itself in candidates
        let dim = 8;
        let n = 5000;
        let (idx, data) = make_index_with_data(n, dim);

        let mut found_self = 0;
        let trials = 100;
        for i in 0..trials {
            let slot = i * (n / trials);
            let query = &data[slot * dim..(slot + 1) * dim];
            let result = idx.query_candidates(query);
            if !result.fell_back && result.slots.contains(&(slot as u32)) {
                found_self += 1;
            }
        }
        let recall = found_self as f64 / trials as f64;
        assert!(recall > 0.85, "self-recall should be > 85%, got {:.1}%", recall * 100.0);
    }

    #[test]
    fn test_deleted_slots_excluded() {
        let dim = 8;
        let n = 100;
        let mut rng = rand::thread_rng();
        let data: Vec<f32> = (0..n * dim).map(|_| rng.gen_range(-1.0..1.0)).collect();
        let mut deleted = vec![false; n];
        deleted[0] = true; // Delete slot 0

        let mut idx = LshIndex::new(dim);
        idx.rebuild(&data, n, &deleted);

        // Slot 0 should not appear in any bucket
        for table in &idx.tables {
            for bucket in &table.buckets {
                assert!(!bucket.contains(&0), "deleted slot 0 should not be in any bucket");
            }
        }
    }

    #[test]
    fn test_stats() {
        let (idx, _) = make_index_with_data(1000, 8);
        let stats = idx.stats();
        assert_eq!(stats.num_tables, NUM_TABLES);
        assert_eq!(stats.hash_bits, HASH_BITS);
        assert_eq!(stats.buckets_per_table, NUM_BUCKETS);
        assert_eq!(stats.indexed_count, 1000);
        assert!(!stats.dirty);
        assert!(stats.avg_bucket_size > 0.0);
    }

    #[test]
    fn test_candidate_dedup() {
        let (idx, data) = make_index_with_data(500, 8);
        let query = &data[0..8];
        let result = idx.query_candidates(query);
        // Check no duplicates in candidates
        let mut sorted = result.slots.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), result.slots.len(), "candidates should be deduplicated");
    }

    #[test]
    fn test_hash_determinism() {
        let dim = 8;
        let v = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let mut rng = rand::thread_rng();
        let table = HashTable::new(dim, &mut rng);
        let h1 = table.hash(&v);
        let h2 = table.hash(&v);
        assert_eq!(h1, h2, "same vector should produce same hash");
        assert!(h1 < NUM_BUCKETS);
    }

    #[test]
    fn test_similar_vectors_same_bucket() {
        let dim = 8;
        let v1 = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let v2 = vec![0.99f32, 0.01, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let mut rng = rand::thread_rng();

        // With multiple tables, similar vectors should share a bucket in at least one
        let mut shared = 0;
        for _ in 0..20 {
            let table = HashTable::new(dim, &mut rng);
            if table.hash(&v1) == table.hash(&v2) {
                shared += 1;
            }
        }
        assert!(shared > 5, "similar vectors should share buckets frequently, got {}/20", shared);
    }

    #[test]
    fn test_candidate_reduction_ratio() {
        // At 10k vectors, LSH should scan far fewer than all vectors
        let (idx, data) = make_index_with_data(10_000, 8);
        let query = &data[0..8];
        let result = idx.query_candidates(query);
        if !result.fell_back {
            let ratio = result.slots.len() as f64 / 10_000.0;
            assert!(ratio < 0.5, "LSH should scan < 50% of vectors, got {:.1}%", ratio * 100.0);
        }
    }
}
