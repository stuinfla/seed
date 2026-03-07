//! Sensor abstraction layer (ADR-041).
//!
//! Defines the core `SensorDriver` trait, sample types, error types,
//! and the anti-spoofing `ChannelEntropyMonitor`.
//!
//! All sensor values are normalized to [-1.0, 1.0] by the driver.
//! Timestamps are monotonic microseconds from `std::time::Instant`.

use std::fmt;
use std::time::Instant;

// ── Core types ──────────────────────────────────────────────────────

/// A single sensor reading, normalized and timestamped.
#[derive(Debug, Clone)]
pub struct SensorSample {
    /// Monotonic timestamp in microseconds since an epoch (driver-defined).
    pub timestamp_us: u64,
    /// Channel index within the driver.
    pub channel: u16,
    /// Normalized value in [-1.0, 1.0].
    pub value: f32,
    /// Quality flag: 0=valid, 1=saturated, 2=timeout, 3=error.
    pub quality: u8,
}

impl SensorSample {
    /// Quality code for a valid reading.
    pub const QUALITY_VALID: u8 = 0;
    /// Quality code for a saturated reading (clipped at rail).
    pub const QUALITY_SATURATED: u8 = 1;
    /// Quality code for a timeout (no response from hardware).
    pub const QUALITY_TIMEOUT: u8 = 2;
    /// Quality code for a read error.
    #[allow(dead_code)] // Available for drivers to report read errors
    pub const QUALITY_ERROR: u8 = 3;
}

// ── SensorDriver trait ──────────────────────────────────────────────

/// Trait for all sensor drivers.
///
/// Drivers must be `Send + Sync` so they can be held behind an
/// `Arc<Mutex<dyn SensorDriver>>` for multi-threaded access.
///
/// All values returned by `read()` must be normalized to [-1.0, 1.0].
#[allow(dead_code)] // Trait defines full driver interface; some methods used only by hardware drivers
pub trait SensorDriver: Send + Sync {
    /// Human-readable name for this driver instance.
    fn name(&self) -> &str;

    /// Number of channels this driver provides.
    fn channel_count(&self) -> u16;

    /// Target sample rate in Hz. The runtime will attempt to call `read()`
    /// at this rate, but actual rate depends on system load.
    fn target_sample_rate_hz(&self) -> u32;

    /// Read the current values from all channels.
    ///
    /// Returns one `SensorSample` per channel, or an error if the
    /// entire read failed (e.g., bus timeout).
    fn read(&mut self) -> Result<Vec<SensorSample>, SensorError>;

    /// Initialize the driver (open device files, configure hardware).
    fn init(&mut self) -> Result<(), SensorError>;

    /// Shut down the driver (release device files, disable hardware).
    fn shutdown(&mut self) -> Result<(), SensorError>;

    /// Returns `true` if the driver is in a healthy state.
    fn is_healthy(&self) -> bool;
}

// ── SensorError ─────────────────────────────────────────────────────

/// Errors that can occur during sensor operations.
#[derive(Debug)]
#[allow(dead_code)] // Variants defined for complete error taxonomy; some used only by hardware drivers
pub enum SensorError {
    /// I/O error (device read/write failure).
    Io(String),
    /// Device or channel not found.
    NotFound(String),
    /// Value out of expected range.
    OutOfRange {
        channel: u16,
        value: f32,
        expected_min: f32,
        expected_max: f32,
    },
    /// Internal driver error.
    Internal(String),
}

impl fmt::Display for SensorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SensorError::Io(msg) => write!(f, "sensor I/O error: {}", msg),
            SensorError::NotFound(msg) => write!(f, "sensor not found: {}", msg),
            SensorError::OutOfRange { channel, value, expected_min, expected_max } => {
                write!(
                    f,
                    "sensor ch{} value {} out of range [{}, {}]",
                    channel, value, expected_min, expected_max
                )
            }
            SensorError::Internal(msg) => write!(f, "sensor internal error: {}", msg),
        }
    }
}

impl std::error::Error for SensorError {}

// ── SensorQuality (anti-spoofing) ───────────────────────────────────

/// Result of entropy-based anti-spoofing check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorQuality {
    /// Normal entropy — sensor readings look genuine.
    Valid,
    /// Suspiciously low entropy — possible replay or injection attack.
    SuspectedInjection,
}

// ── ChannelEntropyMonitor ───────────────────────────────────────────

/// Anti-spoofing monitor that tracks Shannon entropy of sensor values.
///
/// A legitimate sensor produces values with measurable entropy (noise,
/// drift, environmental variation). A replay attack or constant-value
/// injection will produce suspiciously low entropy.
///
/// Usage:
/// ```ignore
/// let mut monitor = ChannelEntropyMonitor::new(0.5, 3);
/// // Feed each sample value:
/// monitor.observe(sample.value);
/// // Periodically check:
/// match monitor.check_and_reset() {
///     SensorQuality::Valid => { /* ok */ }
///     SensorQuality::SuspectedInjection => { /* alert */ }
/// }
/// ```
pub struct ChannelEntropyMonitor {
    /// Histogram bins for value distribution. Values are quantized
    /// from [-1.0, 1.0] into 256 bins.
    bins: [u32; 256],
    /// Total number of observations in the current window.
    count: u32,
    /// Consecutive windows with entropy below threshold.
    low_entropy_streak: u8,
    /// Minimum acceptable Shannon entropy in bits.
    /// Typical sensor: 2-6 bits. Replay attack: <0.5 bits.
    min_entropy_bits: f32,
    /// Number of consecutive low-entropy windows before flagging.
    streak_threshold: u8,
}

impl ChannelEntropyMonitor {
    /// Create a new monitor with the given thresholds.
    ///
    /// - `min_entropy_bits`: minimum acceptable Shannon entropy (default: 0.5).
    /// - `streak_threshold`: how many consecutive low-entropy windows
    ///   before flagging as suspected injection (default: 3).
    pub fn new(min_entropy_bits: f32, streak_threshold: u8) -> Self {
        Self {
            bins: [0u32; 256],
            count: 0,
            low_entropy_streak: 0,
            min_entropy_bits,
            streak_threshold,
        }
    }

    /// Create a monitor with default thresholds (0.5 bits, streak 3).
    #[allow(dead_code)] // Public convenience constructor
    pub fn default_thresholds() -> Self {
        Self::new(0.5, 3)
    }

    /// Observe a normalized sensor value in [-1.0, 1.0].
    ///
    /// Quantizes the value into one of 256 histogram bins and updates
    /// the distribution.
    pub fn observe(&mut self, value: f32) {
        // Map [-1.0, 1.0] -> [0, 255]
        let clamped = value.clamp(-1.0, 1.0);
        let bin = ((clamped + 1.0) * 127.5) as u8;
        self.bins[bin as usize] = self.bins[bin as usize].saturating_add(1);
        self.count = self.count.saturating_add(1);
    }

    /// Check the accumulated entropy and reset the histogram.
    ///
    /// If entropy has been below the threshold for `streak_threshold`
    /// consecutive windows, returns `SuspectedInjection`.
    ///
    /// The histogram is always reset after this call.
    pub fn check_and_reset(&mut self) -> SensorQuality {
        let quality = if self.count < 8 {
            // Not enough samples to judge — assume valid
            SensorQuality::Valid
        } else {
            let entropy = self.shannon_entropy();
            if entropy < self.min_entropy_bits {
                self.low_entropy_streak = self.low_entropy_streak.saturating_add(1);
                if self.low_entropy_streak >= self.streak_threshold {
                    SensorQuality::SuspectedInjection
                } else {
                    SensorQuality::Valid
                }
            } else {
                self.low_entropy_streak = 0;
                SensorQuality::Valid
            }
        };

        // Reset histogram for next window
        self.bins = [0u32; 256];
        self.count = 0;

        quality
    }

    /// Compute Shannon entropy of the current histogram in bits.
    fn shannon_entropy(&self) -> f32 {
        if self.count == 0 {
            return 0.0;
        }
        let total = self.count as f64;
        let mut entropy = 0.0f64;
        for &c in &self.bins {
            if c > 0 {
                let p = c as f64 / total;
                entropy -= p * p.log2();
            }
        }
        entropy as f32
    }

    /// Get the current low-entropy streak count (for diagnostics).
    #[allow(dead_code)] // Public API for sensor quality diagnostics
    pub fn streak(&self) -> u8 {
        self.low_entropy_streak
    }

    /// Get the total observations in the current window.
    #[allow(dead_code)] // Public API for sensor quality diagnostics
    pub fn observation_count(&self) -> u32 {
        self.count
    }
}

// ── Timestamp helper ────────────────────────────────────────────────

/// Global epoch for converting `Instant` to microsecond timestamps.
///
/// Drivers use this to produce monotonic `timestamp_us` values.
static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Get the global sensor epoch. Lazily initialized on first call.
pub fn epoch() -> &'static Instant {
    EPOCH.get_or_init(Instant::now)
}

/// Get the current monotonic timestamp in microseconds since the sensor epoch.
pub fn now_us() -> u64 {
    epoch().elapsed().as_micros() as u64
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entropy_monitor_constant_value() {
        let mut monitor = ChannelEntropyMonitor::new(0.5, 2);
        // Feed constant value — entropy should be 0
        for _ in 0..100 {
            monitor.observe(0.5);
        }
        // First check: streak=1, not yet flagged
        assert_eq!(monitor.check_and_reset(), SensorQuality::Valid);

        // Second window of constant values
        for _ in 0..100 {
            monitor.observe(0.5);
        }
        // Now streak=2 >= threshold=2 -> flagged
        assert_eq!(monitor.check_and_reset(), SensorQuality::SuspectedInjection);
    }

    #[test]
    fn test_entropy_monitor_random_values() {
        let mut monitor = ChannelEntropyMonitor::new(0.5, 3);
        // Feed spread-out values — high entropy
        for i in 0..256 {
            let v = (i as f32 / 128.0) - 1.0;
            monitor.observe(v);
        }
        assert_eq!(monitor.check_and_reset(), SensorQuality::Valid);
        assert_eq!(monitor.streak(), 0);
    }

    #[test]
    fn test_entropy_monitor_reset_streak() {
        let mut monitor = ChannelEntropyMonitor::new(0.5, 3);

        // Two low-entropy windows
        for _ in 0..2 {
            for _ in 0..100 {
                monitor.observe(0.0);
            }
            monitor.check_and_reset();
        }
        assert_eq!(monitor.streak(), 2);

        // One high-entropy window resets the streak
        for i in 0..256 {
            let v = (i as f32 / 128.0) - 1.0;
            monitor.observe(v);
        }
        monitor.check_and_reset();
        assert_eq!(monitor.streak(), 0);
    }

    #[test]
    fn test_entropy_monitor_too_few_samples() {
        let mut monitor = ChannelEntropyMonitor::new(0.5, 1);
        // Only 5 samples — below minimum of 8
        for _ in 0..5 {
            monitor.observe(0.0);
        }
        // Should not flag with too few samples
        assert_eq!(monitor.check_and_reset(), SensorQuality::Valid);
    }

    #[test]
    fn test_sensor_sample_quality_codes() {
        assert_eq!(SensorSample::QUALITY_VALID, 0);
        assert_eq!(SensorSample::QUALITY_SATURATED, 1);
        assert_eq!(SensorSample::QUALITY_TIMEOUT, 2);
        assert_eq!(SensorSample::QUALITY_ERROR, 3);
    }

    #[test]
    fn test_sensor_error_display() {
        let err = SensorError::Io("bus timeout".into());
        assert!(err.to_string().contains("bus timeout"));

        let err = SensorError::NotFound("/dev/i2c-1".into());
        assert!(err.to_string().contains("/dev/i2c-1"));

        let err = SensorError::OutOfRange {
            channel: 3,
            value: 5.0,
            expected_min: -1.0,
            expected_max: 1.0,
        };
        let s = err.to_string();
        assert!(s.contains("ch3"));
        assert!(s.contains("5"));

        let err = SensorError::Internal("oops".into());
        assert!(err.to_string().contains("oops"));
    }

    #[test]
    fn test_now_us_monotonic() {
        let t1 = now_us();
        // Spin briefly to ensure time advances
        for _ in 0..10_000 { std::hint::black_box(0); }
        let t2 = now_us();
        assert!(t2 >= t1);
    }
}
