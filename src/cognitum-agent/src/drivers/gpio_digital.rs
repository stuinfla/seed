//! GPIO digital sensor driver (ADR-041).
//!
//! On Linux: reads digital GPIO pins via sysfs (`/sys/class/gpio/`).
//! On non-Linux: synthetic fallback generating realistic patterns:
//!   - Reed switch: random on/off with configurable frequency
//!   - PIR motion: occasional detections with debounce
//!   - Vibration: random event bursts

use crate::sensor::{self, SensorDriver, SensorError, SensorSample};

/// GPIO pin configuration.
#[derive(Debug, Clone)]
pub struct GpioPin {
    /// Linux GPIO number (e.g., 17 for BCM17 on Pi).
    pub gpio_num: u32,
    /// Human-readable label for this pin.
    pub label: String,
    /// Whether the pin is active-low (inverted logic).
    pub active_low: bool,
}

/// GPIO digital sensor driver.
pub struct GpioDigitalDriver {
    name: String,
    pins: Vec<GpioPin>,
    healthy: bool,
    /// Per-pin state for synthetic mode.
    synth_state: Vec<SynthPinState>,
    rng_state: u64,
    read_count: u64,
}

/// Synthetic pin state for non-Linux fallback.
struct SynthPinState {
    value: bool,
    /// Probability of toggling per read (0.0-1.0).
    toggle_prob: f32,
    /// Debounce: minimum reads between toggles.
    debounce_reads: u32,
    /// Reads since last toggle.
    reads_since_toggle: u32,
}

impl GpioDigitalDriver {
    /// Create a new GPIO driver with the specified pins.
    pub fn new(name: &str, pins: Vec<GpioPin>) -> Self {
        let synth_state: Vec<SynthPinState> = pins
            .iter()
            .enumerate()
            .map(|(i, _)| {
                // Give each pin a different toggle pattern
                match i % 3 {
                    0 => SynthPinState {
                        // Reed switch: infrequent toggles
                        value: false,
                        toggle_prob: 0.01,
                        debounce_reads: 50,
                        reads_since_toggle: 0,
                    },
                    1 => SynthPinState {
                        // PIR motion: occasional detections
                        value: false,
                        toggle_prob: 0.005,
                        debounce_reads: 100,
                        reads_since_toggle: 0,
                    },
                    _ => SynthPinState {
                        // Vibration: bursty events
                        value: false,
                        toggle_prob: 0.05,
                        debounce_reads: 5,
                        reads_since_toggle: 0,
                    },
                }
            })
            .collect();

        Self {
            name: name.to_string(),
            pins,
            healthy: false,
            synth_state,
            rng_state: 0xBADC_AFE0_1234_5678,
            read_count: 0,
        }
    }

    /// Create a default GPIO driver with 3 pins (reed, PIR, vibration).
    pub fn default_pins() -> Self {
        Self::new(
            "gpio-digital",
            vec![
                GpioPin { gpio_num: 17, label: "reed-switch".into(), active_low: false },
                GpioPin { gpio_num: 27, label: "pir-motion".into(), active_low: false },
                GpioPin { gpio_num: 22, label: "vibration".into(), active_low: false },
            ],
        )
    }

    fn next_f32(&mut self) -> f32 {
        self.rng_state = self.rng_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.rng_state >> 40) as f32 / (1u64 << 24) as f32
    }

    // ── Linux sysfs GPIO ────────────────────────────────────────────

    /// Export a GPIO pin via sysfs.
    #[cfg(target_os = "linux")]
    fn export_pin(gpio_num: u32) -> Result<(), SensorError> {
        let export_path = "/sys/class/gpio/export";
        let pin_dir = format!("/sys/class/gpio/gpio{}", gpio_num);

        // Already exported?
        if std::path::Path::new(&pin_dir).exists() {
            return Ok(());
        }

        std::fs::write(export_path, gpio_num.to_string())
            .map_err(|e| SensorError::Io(format!("export gpio{}: {}", gpio_num, e)))?;

        // Wait for sysfs to create the directory (up to 100ms)
        for _ in 0..10 {
            if std::path::Path::new(&pin_dir).exists() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        Err(SensorError::Io(format!("gpio{} export timed out", gpio_num)))
    }

    /// Set a GPIO pin direction to "in".
    #[cfg(target_os = "linux")]
    fn set_direction_in(gpio_num: u32) -> Result<(), SensorError> {
        let path = format!("/sys/class/gpio/gpio{}/direction", gpio_num);
        std::fs::write(&path, "in")
            .map_err(|e| SensorError::Io(format!("set direction gpio{}: {}", gpio_num, e)))
    }

    /// Read the current value of a GPIO pin (0 or 1).
    #[cfg(target_os = "linux")]
    fn read_pin(gpio_num: u32) -> Result<bool, SensorError> {
        let path = format!("/sys/class/gpio/gpio{}/value", gpio_num);
        let val = std::fs::read_to_string(&path)
            .map_err(|e| SensorError::Io(format!("read gpio{}: {}", gpio_num, e)))?;
        Ok(val.trim() == "1")
    }

    /// Unexport a GPIO pin.
    #[cfg(target_os = "linux")]
    fn unexport_pin(gpio_num: u32) -> Result<(), SensorError> {
        let unexport_path = "/sys/class/gpio/unexport";
        std::fs::write(unexport_path, gpio_num.to_string())
            .map_err(|e| SensorError::Io(format!("unexport gpio{}: {}", gpio_num, e)))
    }
}

impl SensorDriver for GpioDigitalDriver {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_count(&self) -> u16 {
        self.pins.len() as u16
    }

    fn target_sample_rate_hz(&self) -> u32 {
        // GPIO polling: 50 Hz is sufficient for most digital sensors
        50
    }

    fn read(&mut self) -> Result<Vec<SensorSample>, SensorError> {
        if !self.healthy {
            return Err(SensorError::Internal("driver not initialized".into()));
        }

        let ts = sensor::now_us();
        self.read_count += 1;
        let pin_count = self.pins.len();
        let mut samples = Vec::with_capacity(pin_count);

        for i in 0..pin_count {
            let raw_value: bool;

            #[cfg(target_os = "linux")]
            {
                let gpio_num = self.pins[i].gpio_num;
                match Self::read_pin(gpio_num) {
                    Ok(v) => raw_value = v,
                    Err(_) => {
                        samples.push(SensorSample {
                            timestamp_us: ts,
                            channel: i as u16,
                            value: 0.0,
                            quality: SensorSample::QUALITY_ERROR,
                        });
                        continue;
                    }
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                // Synthetic fallback.
                // Generate RNG value before borrowing synth_state to avoid conflict.
                let r = self.next_f32();
                let state = &mut self.synth_state[i];
                state.reads_since_toggle += 1;
                if state.reads_since_toggle >= state.debounce_reads {
                    if r < state.toggle_prob {
                        state.value = !state.value;
                        state.reads_since_toggle = 0;
                    }
                }
                raw_value = state.value;
            }

            let active_low = self.pins[i].active_low;
            let logical = if active_low { !raw_value } else { raw_value };
            // Digital: map false -> -1.0, true -> 1.0
            let value = if logical { 1.0 } else { -1.0 };

            samples.push(SensorSample {
                timestamp_us: ts,
                channel: i as u16,
                value,
                quality: SensorSample::QUALITY_VALID,
            });
        }

        Ok(samples)
    }

    fn init(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            for pin in &self.pins {
                Self::export_pin(pin.gpio_num)?;
                Self::set_direction_in(pin.gpio_num)?;
            }
        }

        self.read_count = 0;
        self.healthy = true;
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            for pin in &self.pins {
                let _ = Self::unexport_pin(pin.gpio_num);
            }
        }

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
    fn test_default_pins() {
        let mut driver = GpioDigitalDriver::default_pins();
        assert_eq!(driver.channel_count(), 3);
        assert_eq!(driver.name(), "gpio-digital");

        driver.init().unwrap();
        assert!(driver.is_healthy());

        let samples = driver.read().unwrap();
        assert_eq!(samples.len(), 3);
        for s in &samples {
            assert!(s.value == -1.0 || s.value == 1.0,
                "digital value should be -1 or 1, got {}", s.value);
            assert_eq!(s.quality, SensorSample::QUALITY_VALID);
        }

        driver.shutdown().unwrap();
        assert!(!driver.is_healthy());
    }

    #[test]
    fn test_read_before_init() {
        let mut driver = GpioDigitalDriver::default_pins();
        assert!(driver.read().is_err());
    }

    #[test]
    fn test_active_low() {
        let mut driver = GpioDigitalDriver::new(
            "test-active-low",
            vec![GpioPin { gpio_num: 1, label: "test".into(), active_low: true }],
        );
        driver.init().unwrap();

        // Synthetic mode: initial value is false, active_low inverts -> true -> 1.0
        let samples = driver.read().unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].value, 1.0, "active_low false should map to 1.0");
    }

    #[test]
    fn test_toggling_over_time() {
        let mut driver = GpioDigitalDriver::default_pins();
        driver.init().unwrap();

        let mut seen_pos = false;
        let mut seen_neg = false;
        // The vibration channel (index 2) has high toggle probability
        for _ in 0..500 {
            let samples = driver.read().unwrap();
            if samples[2].value > 0.0 { seen_pos = true; }
            if samples[2].value < 0.0 { seen_neg = true; }
            if seen_pos && seen_neg { break; }
        }
        // With 500 reads and 5% toggle probability, should see both states
        assert!(seen_pos && seen_neg,
            "vibration channel should toggle: pos={}, neg={}", seen_pos, seen_neg);
    }
}
