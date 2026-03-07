//! Feature extraction and embedding pipeline for sensor data.
//!
//! Converts raw multi-channel sensor samples into fixed-dimension feature
//! vectors suitable for storage in the RVF vector store.
//!
//! Pipeline: SensorWindowBuffer -> feature extraction -> EmaNormalizer -> L2 norm
//!
//! Feature layout per window (C channels):
//!   [rms_0..rms_C, peak_0..peak_C, zc_0..zc_C,            // 3C basic
//!    delta_rms_0..delta_rms_C, delta_peak_0..delta_peak_C,  // 2C temporal
//!    corr_01, corr_02, .., corr_{C-2,C-1}]                  // C*(C-1)/2 cross
//!
//! Total dimension: 5C + C*(C-1)/2

use crate::sensor::SensorSample;

/// Sensor window buffer for collecting samples before feature extraction.
pub struct SensorWindowBuffer {
    /// Per-channel sample buffers.
    channels: Vec<Vec<f32>>,
    /// Window size in samples.
    window_size: usize,
    /// Overlap fraction (0.0-0.9).
    overlap: f32,
    /// Previous window's basic features (for delta computation).
    prev_basic: Option<Vec<f32>>,
}

/// EMA z-score normalizer with physics-informed bounds.
pub struct EmaNormalizer {
    /// Per-channel running mean.
    means: Vec<f64>,
    /// Per-channel running variance.
    variances: Vec<f64>,
    /// EMA alpha (lower = more stable).
    alpha: f64,
    /// Warmup sample count.
    warmup_samples: usize,
    /// Current sample count per channel.
    counts: Vec<usize>,
    /// Optional physical bounds (min, max) per channel.
    physical_bounds: Vec<Option<(f32, f32)>>,
}

impl SensorWindowBuffer {
    /// Create a new window buffer.
    ///
    /// - `channel_count`: number of sensor channels
    /// - `window_size`: samples per window (per channel) for feature extraction
    /// - `overlap`: fraction of window to keep when advancing (0.0-0.9)
    pub fn new(channel_count: usize, window_size: usize, overlap: f32) -> Self {
        let overlap = overlap.clamp(0.0, 0.9);
        Self {
            channels: vec![Vec::with_capacity(window_size); channel_count],
            window_size,
            overlap,
            prev_basic: None,
        }
    }

    /// Push sensor samples into the window buffer.
    ///
    /// Each `SensorSample` carries a single `(channel, value)` pair.
    /// Samples whose channel index exceeds the buffer's channel count are
    /// silently skipped. Only samples with `quality == QUALITY_VALID` (0)
    /// are accepted.
    pub fn push_samples(&mut self, samples: &[SensorSample]) {
        let ch_count = self.channels.len();
        for sample in samples {
            let ch = sample.channel as usize;
            if ch >= ch_count {
                continue;
            }
            if sample.quality != SensorSample::QUALITY_VALID {
                continue;
            }
            self.channels[ch].push(sample.value);
        }
    }

    /// Whether the window has accumulated enough samples for feature extraction.
    ///
    /// All channels must have at least `window_size` samples.
    pub fn is_ready(&self) -> bool {
        !self.channels.is_empty()
            && self.channels.iter().all(|ch| ch.len() >= self.window_size)
    }

    /// Extract a feature vector from the current window.
    ///
    /// Feature layout:
    /// 1. Basic features (per channel): RMS, peak, zero-crossings
    /// 2. Temporal features: delta from previous window (first derivative)
    /// 3. Cross-channel features: correlation matrix upper triangle
    /// 4. L2 normalization of final vector
    ///
    /// Returns an empty vector if the window is not ready.
    pub fn extract_features(&self) -> Vec<f32> {
        let ch_count = self.channels.len();
        if !self.is_ready() || ch_count == 0 {
            return Vec::new();
        }

        let n = self.window_size;
        let cross_count = ch_count * (ch_count - 1) / 2;
        let basic_count = 3 * ch_count; // rms, peak, zc per channel
        let delta_count = 2 * ch_count; // delta_rms, delta_peak per channel
        let total_dim = basic_count + delta_count + cross_count;

        let mut features = Vec::with_capacity(total_dim);

        // ── 1. Basic features per channel ────────────────────────────
        let mut rms_values = Vec::with_capacity(ch_count);
        let mut peak_values = Vec::with_capacity(ch_count);

        for ch in 0..ch_count {
            let samples = &self.channels[ch][..n];

            // RMS = sqrt(sum(x_i^2) / N)
            let sum_sq: f32 = samples.iter().map(|x| x * x).sum();
            let rms = (sum_sq / n as f32).sqrt();
            rms_values.push(rms);
            features.push(rms);
        }
        for ch in 0..ch_count {
            let samples = &self.channels[ch][..n];

            // Peak = max(|x_i|)
            let peak = samples.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
            peak_values.push(peak);
            features.push(peak);
        }
        for ch in 0..ch_count {
            let samples = &self.channels[ch][..n];

            // Zero-crossings = count where sign(x_i) != sign(x_{i-1}), normalized
            let zc = if n < 2 {
                0.0
            } else {
                let mut count = 0u32;
                for i in 1..n {
                    // Sign change: positive->negative or negative->positive
                    // Treat zero as positive for determinism
                    if sign_bit(samples[i]) != sign_bit(samples[i - 1]) {
                        count += 1;
                    }
                }
                count as f32 / n as f32
            };
            features.push(zc);
        }

        // ── 2. Temporal features (delta from previous window) ────────
        match &self.prev_basic {
            Some(prev) if prev.len() == basic_count => {
                // Delta RMS: current_rms - prev_rms
                for ch in 0..ch_count {
                    features.push(rms_values[ch] - prev[ch]);
                }
                // Delta Peak: current_peak - prev_peak
                for ch in 0..ch_count {
                    features.push(peak_values[ch] - prev[ch_count + ch]);
                }
            }
            _ => {
                // No previous window — deltas are zero
                for _ in 0..delta_count {
                    features.push(0.0);
                }
            }
        }

        // ── 3. Cross-channel correlation (upper triangle) ────────────
        for i in 0..ch_count {
            for j in (i + 1)..ch_count {
                let corr = pearson_correlation(
                    &self.channels[i][..n],
                    &self.channels[j][..n],
                );
                features.push(corr);
            }
        }

        // ── 4. L2 normalization ──────────────────────────────────────
        l2_normalize_vec(&mut features);

        features
    }

    /// Slide the window forward by `(1 - overlap) * window_size` samples.
    ///
    /// Saves current basic features for delta computation in the next window.
    pub fn advance(&mut self) {
        let ch_count = self.channels.len();
        if ch_count == 0 {
            return;
        }

        // Save basic features for delta computation
        if self.is_ready() {
            let n = self.window_size;
            let mut basic = Vec::with_capacity(3 * ch_count);
            for ch in 0..ch_count {
                let samples = &self.channels[ch][..n];
                let sum_sq: f32 = samples.iter().map(|x| x * x).sum();
                basic.push((sum_sq / n as f32).sqrt()); // rms
            }
            for ch in 0..ch_count {
                let samples = &self.channels[ch][..n];
                basic.push(samples.iter().map(|x| x.abs()).fold(0.0f32, f32::max)); // peak
            }
            for ch in 0..ch_count {
                let samples = &self.channels[ch][..n];
                let zc = if n < 2 {
                    0.0
                } else {
                    let mut count = 0u32;
                    for i in 1..n {
                        if sign_bit(samples[i]) != sign_bit(samples[i - 1]) {
                            count += 1;
                        }
                    }
                    count as f32 / n as f32
                };
                basic.push(zc);
            }
            self.prev_basic = Some(basic);
        }

        // Slide: remove (1 - overlap) * window_size samples from front
        let advance_by = ((1.0 - self.overlap) * self.window_size as f32).ceil() as usize;
        let advance_by = advance_by.max(1); // always advance at least 1
        for ch in &mut self.channels {
            if ch.len() > advance_by {
                ch.drain(..advance_by);
            } else {
                ch.clear();
            }
        }
    }

    /// Number of channels.
    #[allow(dead_code)] // Public API for sensor embedding introspection
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// Compute the output feature dimension for a given channel count.
    ///
    /// Formula: 5C + C*(C-1)/2
    #[allow(dead_code)] // Public API for sensor embedding dimension calculation
    pub fn feature_dim(channel_count: usize) -> usize {
        5 * channel_count + channel_count * channel_count.saturating_sub(1) / 2
    }
}

impl EmaNormalizer {
    /// Create a new EMA z-score normalizer.
    ///
    /// - `channel_count`: number of feature channels to normalize
    /// - `alpha`: EMA decay factor (lower = more stable, typically 0.01-0.1)
    /// - `warmup`: minimum sample count before normalization engages
    /// - `bounds`: optional physical bounds (min, max) per channel for clamping
    pub fn new(
        channel_count: usize,
        alpha: f64,
        warmup: usize,
        bounds: Vec<Option<(f32, f32)>>,
    ) -> Self {
        let mut physical_bounds = bounds;
        physical_bounds.resize(channel_count, None);
        Self {
            means: vec![0.0; channel_count],
            variances: vec![1.0; channel_count],
            alpha: alpha.clamp(0.001, 1.0),
            warmup_samples: warmup,
            counts: vec![0; channel_count],
            physical_bounds,
        }
    }

    /// Normalize a feature vector using running EMA z-score statistics.
    ///
    /// During warmup, uses simple accumulation. After warmup, applies:
    ///   z_i = (x_i - mean_i) / sqrt(var_i + epsilon)
    ///
    /// If physical bounds are set for a channel, the output is clamped.
    ///
    /// Updates running statistics as a side effect.
    pub fn normalize(&mut self, features: &[f32]) -> Vec<f32> {
        let n = self.means.len();
        let mut out = Vec::with_capacity(features.len());
        let eps = 1e-8;

        for (i, &val) in features.iter().enumerate() {
            if i >= n {
                // More features than expected -- pass through unnormalized
                out.push(val);
                continue;
            }

            let x = val as f64;
            self.counts[i] += 1;

            if self.counts[i] <= self.warmup_samples {
                // Warmup: simple running mean and variance
                let c = self.counts[i] as f64;
                let old_mean = self.means[i];
                self.means[i] += (x - old_mean) / c;
                self.variances[i] += (x - old_mean) * (x - self.means[i]);

                if self.counts[i] == self.warmup_samples && self.warmup_samples > 1 {
                    // Finalize variance
                    self.variances[i] /= (self.warmup_samples - 1) as f64;
                }

                // During warmup, output unnormalized (or partially normalized)
                out.push(val);
            } else {
                // EMA update
                let diff = x - self.means[i];
                self.means[i] += self.alpha * diff;
                self.variances[i] = (1.0 - self.alpha) * self.variances[i]
                    + self.alpha * diff * (x - self.means[i]);

                // Z-score normalization
                let std_dev = (self.variances[i] + eps).sqrt();
                let mut z = ((x - self.means[i]) / std_dev) as f32;

                // Apply physical bounds if set
                if let Some((lo, hi)) = self.physical_bounds[i] {
                    z = z.clamp(lo, hi);
                }

                out.push(z);
            }
        }

        out
    }

    /// Whether all channels have completed warmup.
    #[allow(dead_code)] // Public API for normalizer readiness check
    pub fn is_warmed_up(&self) -> bool {
        self.counts.iter().all(|&c| c >= self.warmup_samples)
    }
}

// ── Internal helpers ──────────────────────────────────────────────────

/// Classify a float's sign as a boolean (true = negative, false = non-negative).
#[inline]
fn sign_bit(x: f32) -> bool {
    x.is_sign_negative() && x != 0.0
}

/// Pearson correlation coefficient between two equal-length slices.
///
/// Returns 0.0 if either slice has zero variance (constant signal).
fn pearson_correlation(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let n = a.len() as f32;
    if n < 2.0 {
        return 0.0;
    }

    let sum_a: f32 = a.iter().sum();
    let sum_b: f32 = b.iter().sum();
    let mean_a = sum_a / n;
    let mean_b = sum_b / n;

    let mut cov = 0.0f32;
    let mut var_a = 0.0f32;
    let mut var_b = 0.0f32;

    for i in 0..a.len() {
        let da = a[i] - mean_a;
        let db = b[i] - mean_b;
        cov += da * db;
        var_a += da * da;
        var_b += db * db;
    }

    let denom = (var_a * var_b).sqrt();
    if denom < 1e-12 {
        0.0
    } else {
        (cov / denom).clamp(-1.0, 1.0)
    }
}

/// L2-normalize a vector in place.
fn l2_normalize_vec(v: &mut [f32]) {
    let sq_sum: f32 = v.iter().map(|x| x * x).sum();
    let norm = sq_sum.sqrt();
    if norm > 1e-12 {
        let inv = 1.0 / norm;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensor::SensorSample;

    /// Helper: generate `n` sensor samples across `channel_count` channels.
    /// Returns interleaved samples: ch0-sample0, ch1-sample0, ch0-sample1, ...
    fn make_samples(channel_count: usize, n: usize, seed: u64) -> Vec<SensorSample> {
        let mut rng = seed;
        let mut next_f32 = || -> f32 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((rng >> 33) as f32) / (u32::MAX as f32 / 2.0) - 1.0
        };

        let mut samples = Vec::with_capacity(n * channel_count);
        for i in 0..n {
            for ch in 0..channel_count {
                samples.push(SensorSample {
                    timestamp_us: i as u64 * 1000,
                    channel: ch as u16,
                    value: next_f32(),
                    quality: SensorSample::QUALITY_VALID,
                });
            }
        }
        samples
    }

    #[test]
    fn test_window_buffer_basic() {
        let mut buf = SensorWindowBuffer::new(3, 64, 0.5);
        assert!(!buf.is_ready());

        let samples = make_samples(3, 64, 42);
        buf.push_samples(&samples);
        assert!(buf.is_ready());

        let features = buf.extract_features();
        // 3 channels: 5*3 + 3*2/2 = 15 + 3 = 18
        assert_eq!(features.len(), 18);

        // L2-normalized: magnitude should be ~1.0
        let mag: f32 = features.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((mag - 1.0).abs() < 1e-5, "magnitude {mag} should be ~1.0");
    }

    #[test]
    fn test_window_advance_and_delta() {
        let mut buf = SensorWindowBuffer::new(2, 32, 0.5);
        let samples1 = make_samples(2, 32, 42);
        buf.push_samples(&samples1);
        assert!(buf.is_ready());

        let features1 = buf.extract_features();
        buf.advance();
        assert!(!buf.is_ready()); // should need more samples after advance

        let samples2 = make_samples(2, 16, 99);
        buf.push_samples(&samples2);
        assert!(buf.is_ready());

        let features2 = buf.extract_features();
        // 2 channels: 5*2 + 2*1/2 = 10 + 1 = 11
        assert_eq!(features1.len(), 11);
        assert_eq!(features2.len(), 11);

        // Deltas in features2 should be non-zero (prev_basic was set)
        // Just verify dimensionality and normalization
        let mag: f32 = features2.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((mag - 1.0).abs() < 1e-5, "magnitude {mag} should be ~1.0");
    }

    #[test]
    fn test_window_mismatched_channels_skipped() {
        let mut buf = SensorWindowBuffer::new(2, 4, 0.0);
        // Channel 5 is out of range for a 2-channel buffer
        let bad = SensorSample {
            timestamp_us: 0,
            channel: 5,
            value: 1.0,
            quality: SensorSample::QUALITY_VALID,
        };
        buf.push_samples(&[bad]);
        assert!(!buf.is_ready());
    }

    #[test]
    fn test_quality_filter() {
        let mut buf = SensorWindowBuffer::new(1, 2, 0.0);
        let samples = vec![
            SensorSample {
                timestamp_us: 0,
                channel: 0,
                value: 1.0,
                quality: SensorSample::QUALITY_VALID,
            },
            SensorSample {
                timestamp_us: 1,
                channel: 0,
                value: 999.0,
                quality: SensorSample::QUALITY_ERROR, // should be skipped
            },
            SensorSample {
                timestamp_us: 2,
                channel: 0,
                value: 2.0,
                quality: SensorSample::QUALITY_VALID,
            },
        ];
        buf.push_samples(&samples);
        assert!(buf.is_ready());
        // Only 2 valid samples should have been accepted
        assert_eq!(buf.channels[0].len(), 2);
        assert_eq!(buf.channels[0][0], 1.0);
        assert_eq!(buf.channels[0][1], 2.0);
    }

    #[test]
    fn test_feature_dim_formula() {
        assert_eq!(SensorWindowBuffer::feature_dim(1), 5);
        assert_eq!(SensorWindowBuffer::feature_dim(2), 11);
        assert_eq!(SensorWindowBuffer::feature_dim(3), 18);
        assert_eq!(SensorWindowBuffer::feature_dim(4), 26);
        // 6 channels = 5*6 + 6*5/2 = 30 + 15 = 45
        assert_eq!(SensorWindowBuffer::feature_dim(6), 45);
    }

    #[test]
    fn test_ema_normalizer_warmup() {
        let mut norm = EmaNormalizer::new(3, 0.05, 10, vec![]);
        assert!(!norm.is_warmed_up());

        // Feed warmup samples
        for i in 0..10 {
            let features = vec![i as f32 * 0.1, i as f32 * 0.2, i as f32 * 0.3];
            let _out = norm.normalize(&features);
        }
        assert!(norm.is_warmed_up());

        // Post-warmup: should produce z-scores
        let out = norm.normalize(&[0.5, 1.0, 1.5]);
        assert_eq!(out.len(), 3);
        // Values should be finite
        for &v in &out {
            assert!(v.is_finite(), "output {v} is not finite");
        }
    }

    #[test]
    fn test_ema_normalizer_physical_bounds() {
        let bounds = vec![Some((-2.0, 2.0)), None, Some((-1.0, 1.0))];
        let mut norm = EmaNormalizer::new(3, 0.1, 2, bounds);

        // Fill warmup
        norm.normalize(&[0.0, 0.0, 0.0]);
        norm.normalize(&[1.0, 1.0, 1.0]);

        // Post-warmup with extreme value
        let out = norm.normalize(&[100.0, 100.0, 100.0]);
        assert!(out[0] <= 2.0, "ch0 {:.2} should be <= 2.0", out[0]);
        assert!(out[2] <= 1.0, "ch2 {:.2} should be <= 1.0", out[2]);
    }

    #[test]
    fn test_pearson_correlation() {
        // Perfect positive correlation
        let a = [1.0, 2.0, 3.0, 4.0];
        let b = [2.0, 4.0, 6.0, 8.0];
        let r = pearson_correlation(&a, &b);
        assert!((r - 1.0).abs() < 1e-5, "r={r}, expected ~1.0");

        // Perfect negative correlation
        let c = [8.0, 6.0, 4.0, 2.0];
        let r2 = pearson_correlation(&a, &c);
        assert!((r2 + 1.0).abs() < 1e-5, "r={r2}, expected ~-1.0");

        // Zero variance (constant)
        let d = [5.0, 5.0, 5.0, 5.0];
        let r3 = pearson_correlation(&a, &d);
        assert_eq!(r3, 0.0);
    }

    #[test]
    fn test_zero_crossings() {
        let mut buf = SensorWindowBuffer::new(1, 8, 0.0);
        // Alternating sign: maximum zero-crossings
        let samples: Vec<SensorSample> = (0..8)
            .map(|i| SensorSample {
                timestamp_us: i as u64,
                channel: 0,
                value: if i % 2 == 0 { 1.0 } else { -1.0 },
                quality: SensorSample::QUALITY_VALID,
            })
            .collect();
        buf.push_samples(&samples);

        let features = buf.extract_features();
        // For 1 channel: feature_dim = 5*1 + 0 = 5
        // [rms, peak, zc, delta_rms, delta_peak]
        assert_eq!(features.len(), 5);

        // The zero-crossing component should be non-zero
        assert!(features[2].abs() > 0.0, "zero-crossing feature should be non-zero");
    }

    #[test]
    fn test_single_channel_no_cross_correlation() {
        let mut buf = SensorWindowBuffer::new(1, 16, 0.0);
        let samples = make_samples(1, 16, 7);
        buf.push_samples(&samples);
        let features = buf.extract_features();
        // 1 channel: 5*1 + 0 = 5 features (no cross-channel)
        assert_eq!(features.len(), 5);
    }

    #[test]
    fn test_overlap_advance() {
        let mut buf = SensorWindowBuffer::new(1, 100, 0.75);
        let samples = make_samples(1, 100, 1);
        buf.push_samples(&samples);
        assert!(buf.is_ready());

        buf.advance();
        // Advance by ceil(0.25 * 100) = 25 samples, keeping 75
        // Need 100 - 75 = 25 more samples
        assert!(!buf.is_ready());

        let more = make_samples(1, 25, 2);
        buf.push_samples(&more);
        assert!(buf.is_ready());
    }
}
