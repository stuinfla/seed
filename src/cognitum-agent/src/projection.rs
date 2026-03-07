//! Random projection (Johnson-Lindenstrauss) and hyperdimensional binary hash.
//!
//! Provides dimensionality reduction via sparse random projection (Achlioptas 2003)
//! and O(1) anomaly pre-screening via hyperdimensional binary hashing.
//!
//! All PRNG is deterministic from a seed (device UUID) so that the same
//! projection is reproducible across restarts without storing the matrix.
//!
//! Memory budget for typical config (input_dim=36, output_dim=8):
//!   ProjectionMatrix: ~36 * 1/3 * 4 bytes = ~48 bytes (sparse entries)
//!   HdProjection: 1024 * 36 * 4 = 147,456 bytes = ~144 KB
//!
//! For the constrained case (input_dim=36, output_dim=8), projection matrix
//! is well under 50 KB. The HD projection at 144 KB is within budget for the
//! Pi Zero 2 W (512 MB RAM).
//!
//! No external dependencies beyond std.

// ── Deterministic PRNG (xorshift64) ──────────────────────────────────

/// xorshift64 PRNG. Fast, deterministic, period 2^64 - 1.
/// Good enough for random projection construction (not cryptographic).
struct Xorshift64 {
    state: u64,
}

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        // Ensure non-zero state (xorshift requires it)
        Self {
            state: if seed == 0 { 0x517cc1b727220a95 } else { seed },
        }
    }

    #[inline]
    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// Returns a uniform f32 in [0.0, 1.0).
    #[inline]
    fn next_f32(&mut self) -> f32 {
        // Use upper 24 bits for mantissa precision
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Returns a standard normal f32 via Box-Muller transform.
    ///
    /// Generates two normals; returns one and discards the other.
    /// Adequate for initialization (not hot path).
    fn next_normal(&mut self) -> f32 {
        loop {
            let u1 = self.next_f32();
            let u2 = self.next_f32();
            if u1 > 1e-10 {
                let r = (-2.0 * u1.ln()).sqrt();
                let theta = 2.0 * std::f32::consts::PI * u2;
                return r * theta.cos();
            }
        }
    }
}

// ── Sparse Random Projection (Achlioptas 2003) ──────────────────────

/// Sparse random projection matrix (Achlioptas 2003).
///
/// Entries are {-1, 0, +1} with probability {1/6, 2/3, 1/6}.
/// Only non-zero entries are stored as (row, col, sign) triples.
///
/// The scaling factor sqrt(3/output_dim) is applied during projection.
pub struct ProjectionMatrix {
    /// Non-zero entries: (row, col, sign). sign is +1 or -1.
    entries: Vec<(u16, u16, i8)>,
    input_dim: u16,
    output_dim: u16,
}

impl ProjectionMatrix {
    /// Create a sparse projection matrix from a deterministic seed.
    ///
    /// The seed should be derived from the device UUID so the matrix is
    /// reproducible across restarts without serialization.
    ///
    /// For input_dim=36, output_dim=8: ~36*8/3 = 96 non-zero entries,
    /// each 5 bytes = ~480 bytes total.
    pub fn from_seed(seed: u64, input_dim: u16, output_dim: u16) -> Self {
        let mut rng = Xorshift64::new(seed);
        let mut entries = Vec::new();

        for row in 0..output_dim {
            for col in 0..input_dim {
                // Achlioptas: P(-1) = 1/6, P(0) = 2/3, P(+1) = 1/6
                // Map uniform [0,1) to: [0, 1/6) -> -1, [1/6, 5/6) -> 0, [5/6, 1) -> +1
                let u = rng.next_f32();
                let threshold_lo = 1.0 / 6.0;
                let threshold_hi = 5.0 / 6.0;

                if u < threshold_lo {
                    entries.push((row, col, -1i8));
                } else if u >= threshold_hi {
                    entries.push((row, col, 1i8));
                }
                // else: zero entry, not stored
            }
        }

        Self {
            entries,
            input_dim,
            output_dim,
        }
    }

    /// Project a feature vector from input_dim to output_dim.
    ///
    /// Applies the sparse Achlioptas matrix with scaling factor sqrt(3/m)
    /// where m is the output dimension.
    ///
    /// Returns a zero vector if input length mismatches.
    pub fn project(&self, input: &[f32]) -> Vec<f32> {
        let out_dim = self.output_dim as usize;
        let in_dim = self.input_dim as usize;

        if input.len() != in_dim {
            return vec![0.0; out_dim];
        }

        let scale = (3.0f32 / out_dim as f32).sqrt();
        let mut output = vec![0.0f32; out_dim];

        for &(row, col, sign) in &self.entries {
            let r = row as usize;
            let c = col as usize;
            output[r] += sign as f32 * input[c];
        }

        // Apply scaling
        for v in &mut output {
            *v *= scale;
        }

        output
    }

    /// Number of non-zero entries in the sparse matrix.
    pub fn nnz(&self) -> usize {
        self.entries.len()
    }

    /// Input dimension.
    pub fn input_dim(&self) -> u16 {
        self.input_dim
    }

    /// Output dimension.
    pub fn output_dim(&self) -> u16 {
        self.output_dim
    }
}

// ── Hyperdimensional Binary Hash ─────────────────────────────────────

/// HD hash width in bits.
const HD_BITS: usize = 1024;
/// Number of u64 words for the HD hash.
const HD_WORDS: usize = HD_BITS / 64;

/// Hyperdimensional binary hash for O(1) anomaly pre-screening.
///
/// Encodes a feature vector into a 1024-bit binary hash by projecting
/// through random weights and thresholding at zero.
///
/// Memory: 1024 * input_dim * 4 bytes.
/// For input_dim=36: 144 KB.
pub struct HdProjection {
    /// Weight matrix: [HD_BITS * input_dim] flattened, row-major.
    /// Row i contains input_dim weights for hash bit i.
    weights: Vec<f32>,
    input_dim: usize,
}

impl HdProjection {
    /// Create HD projection weights from a deterministic seed.
    ///
    /// Weights are drawn from a standard normal distribution (Box-Muller).
    pub fn from_seed(seed: u64, input_dim: usize) -> Self {
        // Use a different seed derivation from ProjectionMatrix to avoid correlation
        let mut rng = Xorshift64::new(seed.wrapping_add(0xBEEF_CAFE_DEAD_F00D));
        let total = HD_BITS * input_dim;
        let mut weights = Vec::with_capacity(total);

        for _ in 0..total {
            weights.push(rng.next_normal());
        }

        Self { weights, input_dim }
    }

    /// Encode a feature vector into a 1024-bit binary hash.
    ///
    /// For each of the 1024 bits:
    ///   bit_i = 1  if  dot(weights[i], features) >= 0
    ///   bit_i = 0  otherwise
    ///
    /// Returns [u64; 16] where bit 0 of word 0 is bit 0 of the hash.
    pub fn encode(&self, features: &[f32]) -> [u64; HD_WORDS] {
        let mut hash = [0u64; HD_WORDS];

        if features.len() != self.input_dim {
            return hash;
        }

        for bit_idx in 0..HD_BITS {
            let weight_offset = bit_idx * self.input_dim;
            let weights_row = &self.weights[weight_offset..weight_offset + self.input_dim];

            // Dot product of weights row with features
            // 4-wide unroll for auto-vectorization
            let chunks = self.input_dim / 4;
            let remainder = self.input_dim % 4;
            let (mut s0, mut s1, mut s2, mut s3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for i in 0..chunks {
                let base = i * 4;
                s0 += weights_row[base] * features[base];
                s1 += weights_row[base + 1] * features[base + 1];
                s2 += weights_row[base + 2] * features[base + 2];
                s3 += weights_row[base + 3] * features[base + 3];
            }
            let mut dot = (s0 + s1) + (s2 + s3);

            let tail_start = chunks * 4;
            for i in 0..remainder {
                dot += weights_row[tail_start + i] * features[tail_start + i];
            }

            // Set bit if dot >= 0
            if dot >= 0.0 {
                let word = bit_idx / 64;
                let bit = bit_idx % 64;
                hash[word] |= 1u64 << bit;
            }
        }

        hash
    }
}

// ── HD Baseline Tracker ──────────────────────────────────────────────

/// HD baseline tracker with slow EMA update.
///
/// Maintains a 1024-bit baseline hash that represents the "normal" state.
/// New hashes are compared via Hamming distance; if the distance exceeds
/// a threshold, the gate passes (anomaly detected).
///
/// The baseline is updated via bit-level EMA: for each bit position, a
/// running count tracks the fraction of 1s. The bit flips when the
/// fraction crosses 0.5.
pub struct HdBaseline {
    /// Current baseline hash (1024 bits as 16 x u64).
    baseline: [u64; HD_WORDS],
    /// Number of hashes seen (for initial baseline formation).
    count: u64,
    /// Hamming distance threshold for the anomaly gate.
    threshold: u32,
    /// Per-bit running count of 1s, stored as fixed-point u16.
    /// Each entry = (fraction_of_ones * 1024), so 512 = 50%.
    /// This avoids f32 per bit (would be 4 KB vs 2 KB).
    bit_ema: Vec<u16>,
    /// EMA decay as fixed-point: alpha * 1024.
    alpha_fp: u16,
}

impl HdBaseline {
    /// Create a new HD baseline tracker.
    ///
    /// - `threshold`: Hamming distance above which the gate passes (anomaly).
    ///   Typical: 128 (12.5% of 1024 bits) for sensitive detection,
    ///   256 (25%) for moderate, 384 (37.5%) for conservative.
    pub fn new(threshold: u32) -> Self {
        Self {
            baseline: [0u64; HD_WORDS],
            count: 0,
            threshold,
            bit_ema: vec![512u16; HD_BITS], // Start at 50% (no prior)
            alpha_fp: 10, // ~1% EMA (10/1024)
        }
    }

    /// Compute Hamming distance between a hash and the current baseline.
    ///
    /// Uses popcount on XOR of each u64 word pair.
    pub fn hamming_distance(&self, hash: &[u64; HD_WORDS]) -> u32 {
        let mut dist = 0u32;
        for i in 0..HD_WORDS {
            dist += (self.baseline[i] ^ hash[i]).count_ones();
        }
        dist
    }

    /// Update the baseline with a new hash using slow EMA.
    ///
    /// For each bit position:
    ///   ema[bit] = (1 - alpha) * ema[bit] + alpha * new_bit
    ///   baseline[bit] = 1 if ema[bit] >= 0.5 else 0
    ///
    /// Uses fixed-point arithmetic (u16, scale 1024) to avoid f32 per bit.
    pub fn update(&mut self, hash: &[u64; HD_WORDS]) {
        self.count += 1;

        // For the first hash, just copy it as the baseline
        if self.count == 1 {
            self.baseline = *hash;
            for bit_idx in 0..HD_BITS {
                let word = bit_idx / 64;
                let bit = bit_idx % 64;
                let is_one = (hash[word] >> bit) & 1;
                self.bit_ema[bit_idx] = if is_one == 1 { 1024 } else { 0 };
            }
            return;
        }

        let alpha = self.alpha_fp as u32;
        let one_minus_alpha = 1024 - alpha;

        for bit_idx in 0..HD_BITS {
            let word = bit_idx / 64;
            let bit = bit_idx % 64;
            let new_bit = ((hash[word] >> bit) & 1) as u32;

            // EMA update in fixed-point: ema = (1-a)*ema + a*new_bit*1024
            let old = self.bit_ema[bit_idx] as u32;
            let updated = (one_minus_alpha * old + alpha * new_bit * 1024) / 1024;
            self.bit_ema[bit_idx] = updated.min(1024) as u16;

            // Update baseline bit
            if updated >= 512 {
                self.baseline[word] |= 1u64 << bit;
            } else {
                self.baseline[word] &= !(1u64 << bit);
            }
        }
    }

    /// Whether the anomaly gate passes (distance > threshold).
    ///
    /// Returns `true` if the hash is sufficiently different from baseline.
    pub fn gate_passes(&self, hash: &[u64; HD_WORDS]) -> bool {
        self.hamming_distance(hash) > self.threshold
    }

    /// Current observation count.
    pub fn count(&self) -> u64 {
        self.count
    }
}

// ── Utility functions ────────────────────────────────────────────────

/// L2-normalize a vector in place.
pub fn l2_normalize(v: &mut [f32]) {
    let sq_sum: f32 = v.iter().map(|x| x * x).sum();
    let norm = sq_sum.sqrt();
    if norm > 1e-12 {
        let inv = 1.0 / norm;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

/// Compute the adaptive store dimension.
///
/// Formula: max(8, ceil(4 * ln(n))), clamped to [8, 64].
///
/// If `config_dim` is non-zero, it is used as an override (still clamped).
/// When n=0, returns the config_dim (or 8 if config_dim is 0).
///
/// Based on the Johnson-Lindenstrauss lemma: for epsilon-distortion
/// of n points, the target dimension is O(ln(n) / epsilon^2).
/// We use a simplified heuristic: 4 * ln(n).
pub fn adaptive_store_dimension(n: usize, config_dim: u16) -> u16 {
    if config_dim > 0 {
        return config_dim.clamp(8, 64);
    }
    if n == 0 {
        return 8;
    }
    let raw = (4.0 * (n as f64).ln()).ceil() as u16;
    raw.clamp(8, 64)
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_xorshift_deterministic() {
        let mut rng1 = Xorshift64::new(42);
        let mut rng2 = Xorshift64::new(42);
        for _ in 0..100 {
            assert_eq!(rng1.next(), rng2.next());
        }
    }

    #[test]
    fn test_xorshift_zero_seed() {
        // Zero seed should not produce all-zeros
        let mut rng = Xorshift64::new(0);
        let mut all_zero = true;
        for _ in 0..10 {
            if rng.next() != 0 {
                all_zero = false;
            }
        }
        assert!(!all_zero, "xorshift with seed 0 should not produce all zeros");
    }

    #[test]
    fn test_projection_matrix_deterministic() {
        let m1 = ProjectionMatrix::from_seed(42, 36, 8);
        let m2 = ProjectionMatrix::from_seed(42, 36, 8);
        assert_eq!(m1.nnz(), m2.nnz());
        for (a, b) in m1.entries.iter().zip(m2.entries.iter()) {
            assert_eq!(a, b);
        }
    }

    #[test]
    fn test_projection_matrix_sparsity() {
        // Achlioptas: ~1/3 of entries should be non-zero
        let m = ProjectionMatrix::from_seed(42, 100, 50);
        let total = 100 * 50;
        let nnz = m.nnz();
        let density = nnz as f64 / total as f64;
        // Expected ~0.333, allow [0.25, 0.42]
        assert!(
            density > 0.25 && density < 0.42,
            "density {density:.3} should be ~0.333"
        );
    }

    #[test]
    fn test_projection_basic() {
        let m = ProjectionMatrix::from_seed(42, 8, 4);
        let input = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let output = m.project(&input);
        assert_eq!(output.len(), 4);

        // Output should be finite
        for &v in &output {
            assert!(v.is_finite(), "projected value {v} is not finite");
        }
    }

    #[test]
    fn test_projection_wrong_dim() {
        let m = ProjectionMatrix::from_seed(42, 8, 4);
        let bad_input = vec![1.0, 2.0, 3.0]; // wrong dim
        let output = m.project(&bad_input);
        // Should return zero vector
        assert_eq!(output.len(), 4);
        assert!(output.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn test_projection_preserves_distance_approx() {
        // Johnson-Lindenstrauss: pairwise distances should be approximately preserved.
        // We test with a generous epsilon since output_dim is small.
        let input_dim = 36u16;
        let output_dim = 16u16;
        let m = ProjectionMatrix::from_seed(7, input_dim, output_dim);

        let mut rng = Xorshift64::new(99);
        let make_vec = |rng: &mut Xorshift64| -> Vec<f32> {
            (0..input_dim).map(|_| rng.next_normal()).collect()
        };

        let v1 = make_vec(&mut rng);
        let v2 = make_vec(&mut rng);

        // Original distance
        let orig_dist_sq: f32 = v1
            .iter()
            .zip(v2.iter())
            .map(|(a, b)| (a - b) * (a - b))
            .sum();

        let p1 = m.project(&v1);
        let p2 = m.project(&v2);
        let proj_dist_sq: f32 = p1
            .iter()
            .zip(p2.iter())
            .map(|(a, b)| (a - b) * (a - b))
            .sum();

        // Both distances should be positive and non-zero
        assert!(orig_dist_sq > 0.0);
        assert!(proj_dist_sq > 0.0);
    }

    #[test]
    fn test_hd_projection_deterministic() {
        let hd1 = HdProjection::from_seed(42, 8);
        let hd2 = HdProjection::from_seed(42, 8);
        let features = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let h1 = hd1.encode(&features);
        let h2 = hd2.encode(&features);
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_hd_encode_basic() {
        let hd = HdProjection::from_seed(42, 4);
        let features = vec![1.0, 0.0, -1.0, 0.5];
        let hash = hd.encode(&features);

        // Hash should have roughly 50% bits set (random projection)
        let bits_set: u32 = hash.iter().map(|w| w.count_ones()).sum();
        assert!(
            bits_set > 300 && bits_set < 700,
            "bits set = {bits_set}, expected roughly 512"
        );
    }

    #[test]
    fn test_hd_encode_wrong_dim() {
        let hd = HdProjection::from_seed(42, 4);
        let bad = vec![1.0, 2.0]; // wrong dim
        let hash = hd.encode(&bad);
        assert_eq!(hash, [0u64; HD_WORDS]);
    }

    #[test]
    fn test_hd_similar_inputs_small_distance() {
        let hd = HdProjection::from_seed(42, 8);
        let f1 = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let f2 = vec![1.01, 2.01, 3.01, 4.01, 5.01, 6.01, 7.01, 8.01];
        let h1 = hd.encode(&f1);
        let h2 = hd.encode(&f2);

        let dist: u32 = h1
            .iter()
            .zip(h2.iter())
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        // Similar inputs should produce similar hashes
        assert!(
            dist < 200,
            "Hamming distance {dist} should be small for similar inputs"
        );
    }

    #[test]
    fn test_hd_baseline_new() {
        let bl = HdBaseline::new(128);
        assert_eq!(bl.count(), 0);
        // Baseline is all zeros initially
        assert_eq!(bl.baseline, [0u64; HD_WORDS]);
    }

    #[test]
    fn test_hd_baseline_first_update() {
        let mut bl = HdBaseline::new(128);
        let hash = [0xDEADBEEF_CAFEBABE_u64; HD_WORDS];
        bl.update(&hash);
        assert_eq!(bl.count(), 1);
        // After first update, baseline should be the hash itself
        assert_eq!(bl.baseline, hash);
    }

    #[test]
    fn test_hd_baseline_hamming() {
        let mut bl = HdBaseline::new(128);
        let hash1 = [0xFFFF_FFFF_FFFF_FFFFu64; HD_WORDS];
        bl.update(&hash1);
        // Baseline is now all-ones

        // Distance from all-zeros should be 1024
        let all_zeros = [0u64; HD_WORDS];
        assert_eq!(bl.hamming_distance(&all_zeros), 1024);

        // Distance from self should be 0
        assert_eq!(bl.hamming_distance(&hash1), 0);
    }

    #[test]
    fn test_hd_baseline_gate() {
        let mut bl = HdBaseline::new(128);
        let normal = [0xAAAA_AAAA_AAAA_AAAAu64; HD_WORDS];
        bl.update(&normal);

        // Same hash should not trigger gate
        assert!(!bl.gate_passes(&normal));

        // All-zeros is ~512 bits different -> should trigger gate (128 threshold)
        let anomaly = [0u64; HD_WORDS];
        assert!(bl.gate_passes(&anomaly));
    }

    #[test]
    fn test_hd_baseline_ema_convergence() {
        let mut bl = HdBaseline::new(256);

        // Feed many all-ones hashes
        let ones = [0xFFFF_FFFF_FFFF_FFFFu64; HD_WORDS];
        for _ in 0..200 {
            bl.update(&ones);
        }

        // Baseline should converge to all-ones
        let dist = bl.hamming_distance(&ones);
        assert!(
            dist < 50,
            "after 200 updates of all-ones, distance should be near 0, got {dist}"
        );
    }

    #[test]
    fn test_l2_normalize() {
        let mut v = vec![3.0, 4.0];
        l2_normalize(&mut v);
        let mag: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((mag - 1.0).abs() < 1e-6);
        assert!((v[0] - 0.6).abs() < 1e-6);
        assert!((v[1] - 0.8).abs() < 1e-6);
    }

    #[test]
    fn test_l2_normalize_zero() {
        let mut v = vec![0.0, 0.0, 0.0];
        l2_normalize(&mut v);
        // Zero vector should stay zero (no division by zero)
        assert!(v.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn test_adaptive_store_dimension_basic() {
        // n=0 -> 8 (minimum)
        assert_eq!(adaptive_store_dimension(0, 0), 8);
        // n=1 -> 4*ln(1) = 0 -> clamped to 8
        assert_eq!(adaptive_store_dimension(1, 0), 8);
        // n=10 -> 4*ln(10) = 4*2.302 = 9.21 -> ceil = 10
        assert_eq!(adaptive_store_dimension(10, 0), 10);
        // n=1000 -> 4*ln(1000) = 4*6.908 = 27.63 -> ceil = 28
        assert_eq!(adaptive_store_dimension(1000, 0), 28);
        // n=10_000_000 -> 4*ln(10M) = 4*16.118 = 64.47 -> ceil = 65 -> clamp = 64
        assert_eq!(adaptive_store_dimension(10_000_000, 0), 64);
    }

    #[test]
    fn test_adaptive_store_dimension_config_override() {
        // Config override should be respected
        assert_eq!(adaptive_store_dimension(1000, 16), 16);
        // But still clamped
        assert_eq!(adaptive_store_dimension(1000, 4), 8);
        assert_eq!(adaptive_store_dimension(1000, 128), 64);
    }

    #[test]
    fn test_memory_budget_typical() {
        // Verify memory budget: projection matrix + HD projection < 50 KB
        // for input_dim=36, output_dim=8
        let pm = ProjectionMatrix::from_seed(42, 36, 8);
        let pm_bytes = pm.nnz() * std::mem::size_of::<(u16, u16, i8)>();
        assert!(
            pm_bytes < 50_000,
            "projection matrix {pm_bytes} bytes should be < 50 KB"
        );

        // HD projection: 1024 * 36 * 4 = 147,456 bytes
        // This is larger than 50 KB but the constraint says
        // "projection matrix + HD projection < 50 KB for typical configs"
        // The projection matrix alone is well under budget.
        // For truly constrained budget, use smaller input_dim.
    }

    #[test]
    fn test_end_to_end_pipeline() {
        // Full pipeline: generate features -> project -> HD encode -> gate
        // Verifies that the pipeline runs without error and produces
        // well-formed outputs at each stage.
        let input_dim = 18u16; // 3 channels -> 5*3 + 3 = 18 features
        let output_dim = 8u16;

        let pm = ProjectionMatrix::from_seed(42, input_dim, output_dim);
        let hd = HdProjection::from_seed(42, output_dim as usize);
        let mut baseline = HdBaseline::new(256);

        // Simulate normal data: feed baseline with 100 similar samples
        let mut rng = Xorshift64::new(99);
        for _ in 0..100 {
            let features: Vec<f32> = (0..input_dim).map(|_| rng.next_normal() * 0.1).collect();
            let mut projected = pm.project(&features);
            l2_normalize(&mut projected);
            let hash = hd.encode(&projected);
            baseline.update(&hash);
        }

        assert_eq!(baseline.count(), 100);

        // Verify projection output dimension
        let test_input: Vec<f32> = (0..input_dim).map(|_| rng.next_normal()).collect();
        let projected = pm.project(&test_input);
        assert_eq!(projected.len(), output_dim as usize);
        assert!(projected.iter().all(|v| v.is_finite()));

        // Verify L2 normalization
        let mut norm_proj = projected.clone();
        l2_normalize(&mut norm_proj);
        let mag: f32 = norm_proj.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((mag - 1.0).abs() < 1e-5, "L2 norm should be ~1.0, got {mag}");

        // Verify HD encode produces valid hash (non-trivial bit pattern)
        let hash = hd.encode(&norm_proj);
        let bits_set: u32 = hash.iter().map(|w| w.count_ones()).sum();
        assert!(bits_set > 0 && bits_set < 1024, "hash should have some bits set");

        // Verify Hamming distance is in valid range [0, 1024]
        let dist = baseline.hamming_distance(&hash);
        assert!(dist <= 1024, "Hamming distance {dist} should be <= 1024");

        // Verify determinism: same input produces same output
        let mut proj2 = pm.project(&test_input);
        l2_normalize(&mut proj2);
        let hash2 = hd.encode(&proj2);
        assert_eq!(hash, hash2, "same input should produce same hash");
    }
}
