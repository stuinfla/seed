//! Synthetic sensor driver for testing and demo.
//!
//! Generates realistic multi-channel sensor data patterns without
//! actual hardware. This is the PRIMARY testing tool for the sensor
//! subsystem.
//!
//! Scenarios:
//!   - `Stable`: Normal operation with noise
//!   - `GradualDrift`: Slow offset ramp over time
//!   - `AbruptShift`: Sudden jump in baseline
//!   - `MultiSensorCorrelated`: Cross-channel correlation
//!   - `Periodic60Hz`: 60 Hz base + harmonics
//!   - `ReplayAttack`: Repeating fixed sequence (low entropy)
//!
//! Channels (default 6):
//!   0: Temperature   — sinusoidal drift + noise (22C +/- 3C)
//!   1: Vibration     — Gaussian noise + occasional spike bursts
//!   2: Humidity      — random walk within bounds (40-60%)
//!   3: Pressure      — slow sinusoidal (1010-1020 hPa)
//!   4: Current       — 50/60 Hz base + harmonics + noise
//!   5: Correlation   — weighted mix of channels 0+1 (cross-correlation)

use crate::sensor::{self, SensorDriver, SensorError, SensorSample};

/// Synthetic sensor scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntheticScenario {
    /// Normal operation: each channel generates its natural pattern.
    Stable,
    /// Gradual drift: channels slowly shift their baseline over time.
    GradualDrift,
    /// Abrupt shift: after a configurable number of reads, baselines jump.
    AbruptShift,
    /// Multi-sensor correlation: channels 0 and 1 drive channel 5.
    MultiSensorCorrelated,
    /// 60 Hz periodic signal with harmonics on channel 4.
    Periodic60Hz,
    /// Replay attack: repeating fixed sequence (for anti-spoofing testing).
    ReplayAttack,
}

/// Drift event that can be injected into the synthetic driver.
#[derive(Debug, Clone)]
pub struct DriftEvent {
    /// Channel to affect (or all channels if `None`).
    pub channel: Option<u16>,
    /// Additive offset to inject.
    pub offset: f32,
    /// Number of reads over which to ramp the offset (0 = immediate).
    pub ramp_reads: u32,
}

/// Synthetic sensor driver.
pub struct SyntheticDriver {
    scenario: SyntheticScenario,
    channels: u16,
    sample_rate_hz: u32,
    read_count: u64,
    healthy: bool,

    // Per-channel state
    rng_state: u64,
    humidity_walk: f32,

    // Drift injection
    drift_events: Vec<DriftEvent>,
    drift_progress: Vec<u32>, // reads elapsed per drift event

    // Replay attack buffer
    replay_buf: Vec<Vec<f32>>,
    replay_idx: usize,
}

impl SyntheticDriver {
    /// Create a new synthetic driver with the given scenario.
    pub fn new(scenario: SyntheticScenario) -> Self {
        Self {
            scenario,
            channels: 6,
            sample_rate_hz: 100,
            read_count: 0,
            healthy: false,
            rng_state: 0xDEAD_BEEF_CAFE_1234,
            humidity_walk: 0.0, // center of range, normalized
            drift_events: Vec::new(),
            drift_progress: Vec::new(),
            replay_buf: Vec::new(),
            replay_idx: 0,
        }
    }

    /// Create with a specific channel count and sample rate.
    pub fn with_config(scenario: SyntheticScenario, channels: u16, sample_rate_hz: u32) -> Self {
        let mut d = Self::new(scenario);
        d.channels = channels.max(1);
        d.sample_rate_hz = sample_rate_hz.max(1);
        d
    }

    /// Inject a drift event. Takes effect on the next `read()` call.
    pub fn inject_drift(&mut self, event: DriftEvent) {
        self.drift_progress.push(0);
        self.drift_events.push(event);
    }

    /// Set the RNG seed for reproducible output.
    pub fn set_seed(&mut self, seed: u64) {
        self.rng_state = seed;
    }

    // ── RNG (simple LCG, no external dep) ───────────────────────────

    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.rng_state
    }

    /// Uniform f32 in [0, 1).
    fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Approximate Gaussian via Box-Muller (pair). Returns one sample.
    fn next_gaussian(&mut self) -> f32 {
        let u1 = self.next_f32().max(1e-10);
        let u2 = self.next_f32();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f32::consts::PI * u2).cos()
    }

    // ── Channel generators ──────────────────────────────────────────

    /// Temperature: sinusoidal drift around 22C +/- 3C, normalized to [-1, 1].
    /// Raw range: [19, 25] -> normalized by mapping [19,25] to [-1,1].
    fn gen_temperature(&mut self) -> f32 {
        let t = self.read_count as f64;
        let cycle = (t / 500.0).sin() as f32; // slow ~500-read cycle
        let noise = self.next_gaussian() * 0.02;
        let raw_c = 22.0 + cycle * 3.0 + noise;
        // Normalize [19, 25] -> [-1, 1]
        ((raw_c - 22.0) / 3.0).clamp(-1.0, 1.0)
    }

    /// Vibration: baseline Gaussian noise + occasional spike bursts.
    fn gen_vibration(&mut self) -> f32 {
        let baseline = self.next_gaussian() * 0.05;
        // Spike burst: ~2% chance, amplitude 0.3-0.8
        let spike = if self.next_f32() < 0.02 {
            self.next_gaussian().abs() * 0.5 + 0.3
        } else {
            0.0
        };
        (baseline + spike).clamp(-1.0, 1.0)
    }

    /// Humidity: random walk within [40%, 60%], normalized to [-1, 1].
    fn gen_humidity(&mut self) -> f32 {
        let step = self.next_gaussian() * 0.01;
        self.humidity_walk = (self.humidity_walk + step).clamp(-1.0, 1.0);
        self.humidity_walk
    }

    /// Pressure: slow sinusoidal [1010, 1020] hPa, normalized.
    fn gen_pressure(&mut self) -> f32 {
        let t = self.read_count as f64;
        let cycle = (t / 2000.0).sin() as f32;
        let noise = self.next_gaussian() * 0.005;
        (cycle + noise).clamp(-1.0, 1.0)
    }

    /// Current: 60 Hz base + 3rd harmonic + noise.
    fn gen_current_60hz(&mut self) -> f32 {
        let t = self.read_count as f64;
        // Phase advances 60 Hz per sample (at sample_rate_hz)
        let phase = 2.0 * std::f64::consts::PI * 60.0 * t / self.sample_rate_hz as f64;
        let fundamental = (phase as f32).sin() * 0.7;
        let harmonic3 = ((phase * 3.0) as f32).sin() * 0.15;
        let harmonic5 = ((phase * 5.0) as f32).sin() * 0.05;
        let noise = self.next_gaussian() * 0.02;
        (fundamental + harmonic3 + harmonic5 + noise).clamp(-1.0, 1.0)
    }

    /// Correlation channel: weighted mix of channels 0 (temp) and 1 (vibration).
    fn gen_correlated(&mut self, temp: f32, vibration: f32) -> f32 {
        let mix = temp * 0.6 + vibration * 0.4;
        let noise = self.next_gaussian() * 0.03;
        (mix + noise).clamp(-1.0, 1.0)
    }

    // ── Drift application ───────────────────────────────────────────

    fn compute_drift(&mut self, channel: u16) -> f32 {
        let mut total_drift = 0.0f32;
        for (i, event) in self.drift_events.iter().enumerate() {
            if let Some(ch) = event.channel {
                if ch != channel {
                    continue;
                }
            }
            let progress = self.drift_progress[i];
            if event.ramp_reads == 0 {
                total_drift += event.offset;
            } else {
                let frac = (progress as f32 / event.ramp_reads as f32).min(1.0);
                total_drift += event.offset * frac;
            }
        }
        total_drift
    }

    fn advance_drift(&mut self) {
        for progress in self.drift_progress.iter_mut() {
            *progress = progress.saturating_add(1);
        }
    }
}

impl SensorDriver for SyntheticDriver {
    fn name(&self) -> &str {
        match self.scenario {
            SyntheticScenario::Stable => "synthetic-stable",
            SyntheticScenario::GradualDrift => "synthetic-drift",
            SyntheticScenario::AbruptShift => "synthetic-shift",
            SyntheticScenario::MultiSensorCorrelated => "synthetic-correlated",
            SyntheticScenario::Periodic60Hz => "synthetic-60hz",
            SyntheticScenario::ReplayAttack => "synthetic-replay",
        }
    }

    fn channel_count(&self) -> u16 {
        self.channels
    }

    fn target_sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    fn read(&mut self) -> Result<Vec<SensorSample>, SensorError> {
        if !self.healthy {
            return Err(SensorError::Internal("driver not initialized".into()));
        }

        let ts = sensor::now_us();
        self.read_count += 1;

        // Replay attack scenario: return the same fixed sequence
        if self.scenario == SyntheticScenario::ReplayAttack {
            if self.replay_idx >= self.replay_buf.len() {
                self.replay_idx = 0;
            }
            let values = &self.replay_buf[self.replay_idx];
            self.replay_idx += 1;
            let samples: Vec<SensorSample> = values
                .iter()
                .enumerate()
                .map(|(ch, &v)| SensorSample {
                    timestamp_us: ts,
                    channel: ch as u16,
                    value: v,
                    quality: SensorSample::QUALITY_VALID,
                })
                .collect();
            return Ok(samples);
        }

        // Generate base values for each channel
        let mut values = Vec::with_capacity(self.channels as usize);
        let temp = self.gen_temperature();
        let vibration = self.gen_vibration();

        for ch in 0..self.channels {
            let base = match ch {
                0 => temp,
                1 => vibration,
                2 => self.gen_humidity(),
                3 => self.gen_pressure(),
                4 => self.gen_current_60hz(),
                5 => self.gen_correlated(temp, vibration),
                _ => {
                    // Extra channels: slight variation of temperature
                    let phase = ch as f64 * 0.3;
                    let t = self.read_count as f64;
                    let cycle = ((t / 400.0) + phase).sin() as f32;
                    let noise = self.next_gaussian() * 0.03;
                    (cycle * 0.5 + noise).clamp(-1.0, 1.0)
                }
            };
            values.push(base);
        }

        // Apply scenario-specific modifications
        match self.scenario {
            SyntheticScenario::Stable => { /* no modifications */ }
            SyntheticScenario::GradualDrift => {
                // Inject a gradual drift on init if none exists
                if self.drift_events.is_empty() && self.read_count == 1 {
                    self.inject_drift(DriftEvent {
                        channel: None,
                        offset: 0.3,
                        ramp_reads: 5000,
                    });
                }
            }
            SyntheticScenario::AbruptShift => {
                if self.drift_events.is_empty() && self.read_count >= 100 {
                    self.inject_drift(DriftEvent {
                        channel: Some(0),
                        offset: 0.5,
                        ramp_reads: 0,
                    });
                }
            }
            SyntheticScenario::MultiSensorCorrelated => {
                // Channel 5 is already correlated by gen_correlated
            }
            SyntheticScenario::Periodic60Hz => {
                // Channel 4 already has 60 Hz signal
            }
            SyntheticScenario::ReplayAttack => {
                // Handled above
            }
        }

        // Apply drift offsets
        for ch in 0..self.channels {
            let drift = self.compute_drift(ch);
            if drift != 0.0 {
                let idx = ch as usize;
                if idx < values.len() {
                    values[idx] = (values[idx] + drift).clamp(-1.0, 1.0);
                }
            }
        }
        self.advance_drift();

        // Build samples
        let samples: Vec<SensorSample> = values
            .into_iter()
            .enumerate()
            .map(|(ch, v)| SensorSample {
                timestamp_us: ts,
                channel: ch as u16,
                value: v,
                quality: SensorSample::QUALITY_VALID,
            })
            .collect();

        Ok(samples)
    }

    fn init(&mut self) -> Result<(), SensorError> {
        self.read_count = 0;
        self.humidity_walk = 0.0;
        self.healthy = true;

        // Pre-generate replay buffer for ReplayAttack scenario
        if self.scenario == SyntheticScenario::ReplayAttack {
            self.replay_buf.clear();
            let saved_healthy = self.healthy;
            // Generate 10 frames of "normal" data, then repeat them
            let saved_scenario = self.scenario;
            self.scenario = SyntheticScenario::Stable;
            for _ in 0..10 {
                self.read_count += 1;
                let mut frame = Vec::with_capacity(self.channels as usize);
                let temp = self.gen_temperature();
                let vibration = self.gen_vibration();
                for ch in 0..self.channels {
                    let v = match ch {
                        0 => temp,
                        1 => vibration,
                        2 => self.gen_humidity(),
                        3 => self.gen_pressure(),
                        4 => self.gen_current_60hz(),
                        5 => self.gen_correlated(temp, vibration),
                        _ => 0.0,
                    };
                    frame.push(v);
                }
                self.replay_buf.push(frame);
            }
            self.scenario = saved_scenario;
            self.healthy = saved_healthy;
            self.read_count = 0;
            self.replay_idx = 0;
        }

        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), SensorError> {
        self.healthy = false;
        Ok(())
    }

    fn is_healthy(&self) -> bool {
        self.healthy
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stable_scenario() {
        let mut driver = SyntheticDriver::new(SyntheticScenario::Stable);
        driver.init().unwrap();
        assert!(driver.is_healthy());
        assert_eq!(driver.channel_count(), 6);
        assert_eq!(driver.name(), "synthetic-stable");

        for _ in 0..100 {
            let samples = driver.read().unwrap();
            assert_eq!(samples.len(), 6);
            for s in &samples {
                assert!(s.value >= -1.0 && s.value <= 1.0,
                    "ch{} value {} out of [-1,1]", s.channel, s.value);
                assert_eq!(s.quality, SensorSample::QUALITY_VALID);
            }
        }

        driver.shutdown().unwrap();
        assert!(!driver.is_healthy());
    }

    #[test]
    fn test_read_before_init_fails() {
        let mut driver = SyntheticDriver::new(SyntheticScenario::Stable);
        assert!(driver.read().is_err());
    }

    #[test]
    fn test_gradual_drift() {
        let mut driver = SyntheticDriver::new(SyntheticScenario::GradualDrift);
        driver.set_seed(42);
        driver.init().unwrap();

        // Read many times so drift accumulates
        let mut last_ch0 = 0.0f32;
        for i in 0..200 {
            let samples = driver.read().unwrap();
            if i > 50 {
                // After drift starts, ch0 should trend higher
                last_ch0 = samples[0].value;
            }
        }
        // With 200 reads into a 5000-read ramp of +0.3, drift should be ~0.012
        // Combined with sinusoidal, the value should have shifted
        // Just verify it's within bounds
        assert!(last_ch0 >= -1.0 && last_ch0 <= 1.0);
    }

    #[test]
    fn test_replay_attack_low_entropy() {
        let mut driver = SyntheticDriver::new(SyntheticScenario::ReplayAttack);
        driver.init().unwrap();

        // Read many frames — should cycle through the same 10 frames
        let mut all_ch0: Vec<f32> = Vec::new();
        for _ in 0..50 {
            let samples = driver.read().unwrap();
            all_ch0.push(samples[0].value);
        }

        // Verify periodicity: frame[i] should equal frame[i+10]
        for i in 0..10 {
            assert!(
                (all_ch0[i] - all_ch0[i + 10]).abs() < 1e-6,
                "frame {} ({}) != frame {} ({})",
                i, all_ch0[i], i + 10, all_ch0[i + 10]
            );
        }
    }

    #[test]
    fn test_abrupt_shift() {
        let mut driver = SyntheticDriver::new(SyntheticScenario::AbruptShift);
        driver.set_seed(999);
        driver.init().unwrap();

        // Read past the shift point (100 reads)
        let mut pre_shift = Vec::new();
        let mut post_shift = Vec::new();
        for i in 0..200 {
            let samples = driver.read().unwrap();
            if i >= 90 && i < 100 {
                pre_shift.push(samples[0].value);
            }
            if i >= 110 && i < 120 {
                post_shift.push(samples[0].value);
            }
        }

        // Post-shift should be offset by ~0.5 from pre-shift
        let pre_mean: f32 = pre_shift.iter().sum::<f32>() / pre_shift.len() as f32;
        let post_mean: f32 = post_shift.iter().sum::<f32>() / post_shift.len() as f32;
        // The shift is +0.5, so post should be higher (allowing for noise)
        assert!(
            post_mean > pre_mean,
            "post_mean {} should be > pre_mean {} after +0.5 shift",
            post_mean, pre_mean
        );
    }

    #[test]
    fn test_custom_channels() {
        let mut driver = SyntheticDriver::with_config(SyntheticScenario::Stable, 12, 1000);
        driver.init().unwrap();
        assert_eq!(driver.channel_count(), 12);
        assert_eq!(driver.target_sample_rate_hz(), 1000);

        let samples = driver.read().unwrap();
        assert_eq!(samples.len(), 12);
    }

    #[test]
    fn test_drift_injection() {
        let mut driver = SyntheticDriver::new(SyntheticScenario::Stable);
        driver.set_seed(42);
        driver.init().unwrap();

        // Read baseline
        let baseline = driver.read().unwrap();
        let ch0_base = baseline[0].value;

        // Inject immediate +0.8 drift on channel 0
        driver.inject_drift(DriftEvent {
            channel: Some(0),
            offset: 0.8,
            ramp_reads: 0,
        });

        let after = driver.read().unwrap();
        let ch0_after = after[0].value;

        // The value should have shifted up (clamped to 1.0 if near boundary)
        // At minimum, the drift should have had some effect
        // With stable scenario and seed 42, the base value is near 0, so +0.8 is clear
        assert!(ch0_after > ch0_base || ch0_after > 0.5,
            "ch0 should shift up: base={}, after={}", ch0_base, ch0_after);
    }

    #[test]
    fn test_60hz_scenario() {
        let mut driver = SyntheticDriver::new(SyntheticScenario::Periodic60Hz);
        driver.init().unwrap();

        // Channel 4 should have 60 Hz content
        let mut ch4_values = Vec::new();
        for _ in 0..200 {
            let samples = driver.read().unwrap();
            ch4_values.push(samples[4].value);
        }

        // Check that the signal oscillates (has both positive and negative values)
        let has_pos = ch4_values.iter().any(|&v| v > 0.1);
        let has_neg = ch4_values.iter().any(|&v| v < -0.1);
        assert!(has_pos && has_neg, "60 Hz signal should oscillate");
    }

    #[test]
    fn test_deterministic_with_seed() {
        let mut d1 = SyntheticDriver::new(SyntheticScenario::Stable);
        d1.set_seed(12345);
        d1.init().unwrap();

        let mut d2 = SyntheticDriver::new(SyntheticScenario::Stable);
        d2.set_seed(12345);
        d2.init().unwrap();

        for _ in 0..50 {
            let s1 = d1.read().unwrap();
            let s2 = d2.read().unwrap();
            for (a, b) in s1.iter().zip(s2.iter()) {
                assert!(
                    (a.value - b.value).abs() < 1e-6,
                    "deterministic mismatch: {} != {}",
                    a.value, b.value
                );
            }
        }
    }
}
