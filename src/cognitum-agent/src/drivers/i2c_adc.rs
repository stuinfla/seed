//! ADS1115 I2C ADC driver (ADR-041).
//!
//! On Linux: reads from `/dev/i2c-1` via raw ioctl.
//! On non-Linux: synthetic fallback with configurable scale/offset.
//!
//! Specs:
//!   - 4 single-ended channels (AIN0-AIN3)
//!   - 16-bit resolution
//!   - Up to 860 SPS
//!   - I2C address: 0x48 (default, configurable)
//!   - Full-scale range: +/- 4.096V (PGA = 1)
//!
//! Each channel has configurable scale and offset for converting raw
//! ADC values to the physical quantity being measured.

use crate::sensor::{self, SensorDriver, SensorError, SensorSample};

/// Per-channel scale/offset configuration.
///
/// The driver applies: `normalized = (raw_adc * scale + offset).clamp(-1, 1)`
/// where `raw_adc` is in [-1.0, 1.0] (full ADC range).
#[derive(Debug, Clone)]
pub struct ChannelConfig {
    /// Scale factor applied to raw ADC value.
    pub scale: f32,
    /// Offset added after scaling.
    pub offset: f32,
    /// Human-readable label.
    pub label: String,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            scale: 1.0,
            offset: 0.0,
            label: String::new(),
        }
    }
}

/// ADS1115 I2C ADC driver.
pub struct I2cAdcDriver {
    name: String,
    /// I2C bus path (e.g., "/dev/i2c-1").
    bus_path: String,
    /// I2C slave address (default: 0x48).
    address: u8,
    /// Per-channel configuration.
    channels: [ChannelConfig; 4],
    healthy: bool,
    /// File descriptor for the I2C device (Linux only).
    #[cfg(target_os = "linux")]
    fd: Option<i32>,
    /// Synthetic state (non-Linux).
    rng_state: u64,
    read_count: u64,
}

impl I2cAdcDriver {
    /// Create a new ADS1115 driver with default configuration.
    pub fn new() -> Self {
        Self {
            name: "ads1115-adc".to_string(),
            bus_path: "/dev/i2c-1".to_string(),
            address: 0x48,
            channels: [
                ChannelConfig { scale: 1.0, offset: 0.0, label: "ain0".into() },
                ChannelConfig { scale: 1.0, offset: 0.0, label: "ain1".into() },
                ChannelConfig { scale: 1.0, offset: 0.0, label: "ain2".into() },
                ChannelConfig { scale: 1.0, offset: 0.0, label: "ain3".into() },
            ],
            healthy: false,
            #[cfg(target_os = "linux")]
            fd: None,
            rng_state: 0x1234_5678_ABCD_EF01,
            read_count: 0,
        }
    }

    /// Configure I2C address (default: 0x48).
    pub fn with_address(mut self, address: u8) -> Self {
        self.address = address;
        self
    }

    /// Configure I2C bus path (default: "/dev/i2c-1").
    pub fn with_bus(mut self, path: &str) -> Self {
        self.bus_path = path.to_string();
        self
    }

    /// Configure a specific channel's scale and offset.
    pub fn with_channel_config(mut self, channel: usize, config: ChannelConfig) -> Self {
        if channel < 4 {
            self.channels[channel] = config;
        }
        self
    }

    fn next_f32(&mut self) -> f32 {
        self.rng_state = self.rng_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.rng_state >> 40) as f32 / (1u64 << 24) as f32
    }

    fn next_gaussian(&mut self) -> f32 {
        let u1 = self.next_f32().max(1e-10);
        let u2 = self.next_f32();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f32::consts::PI * u2).cos()
    }

    // ── Linux I2C ioctl ─────────────────────────────────────────────

    #[cfg(target_os = "linux")]
    fn open_i2c(&mut self) -> Result<(), SensorError> {
        use std::os::unix::io::IntoRawFd;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.bus_path)
            .map_err(|e| SensorError::NotFound(format!("{}: {}", self.bus_path, e)))?;

        let fd = file.into_raw_fd();

        // Set slave address via ioctl I2C_SLAVE (0x0703)
        let ret = unsafe { libc::ioctl(fd, 0x0703, self.address as libc::c_ulong) };
        if ret < 0 {
            unsafe { libc::close(fd); }
            return Err(SensorError::Io(format!(
                "ioctl I2C_SLAVE 0x{:02x}: {}",
                self.address,
                std::io::Error::last_os_error()
            )));
        }

        self.fd = Some(fd);
        Ok(())
    }

    /// Read a single channel from the ADS1115 via I2C.
    /// Returns raw 16-bit value normalized to [-1.0, 1.0].
    #[cfg(target_os = "linux")]
    fn read_channel_hw(&self, channel: u8) -> Result<f32, SensorError> {
        let fd = self.fd.ok_or_else(|| SensorError::Internal("I2C not opened".into()))?;

        // ADS1115 config register (0x01):
        // [15]    OS=1 (start conversion)
        // [14:12] MUX: single-ended AINx vs GND
        // [11:9]  PGA: +/-4.096V (001)
        // [8]     MODE=1 (single-shot)
        // [7:5]   DR=111 (860 SPS)
        // [4:0]   COMP_QUE=11 (disable comparator)
        let mux = (channel as u16 + 4) << 12;
        let config: u16 = 0x8000 | mux | 0x0200 | 0x0100 | 0x00E0 | 0x0003;

        // Write config register
        let buf: [u8; 3] = [0x01, (config >> 8) as u8, config as u8];
        let written = unsafe {
            libc::write(fd, buf.as_ptr() as *const libc::c_void, 3)
        };
        if written != 3 {
            return Err(SensorError::Io("I2C write config failed".into()));
        }

        // Wait for conversion (860 SPS => ~1.2ms per conversion)
        std::thread::sleep(std::time::Duration::from_millis(2));

        // Read conversion register (0x00)
        let reg: [u8; 1] = [0x00];
        let written = unsafe {
            libc::write(fd, reg.as_ptr() as *const libc::c_void, 1)
        };
        if written != 1 {
            return Err(SensorError::Io("I2C write reg pointer failed".into()));
        }

        let mut result: [u8; 2] = [0; 2];
        let read = unsafe {
            libc::read(fd, result.as_mut_ptr() as *mut libc::c_void, 2)
        };
        if read != 2 {
            return Err(SensorError::Io("I2C read result failed".into()));
        }

        let raw = i16::from_be_bytes(result);
        // Normalize: ADS1115 range is -32768..32767
        Ok(raw as f32 / 32767.0)
    }

    #[cfg(target_os = "linux")]
    fn close_i2c(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe { libc::close(fd); }
        }
    }
}

impl SensorDriver for I2cAdcDriver {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_count(&self) -> u16 {
        4
    }

    fn target_sample_rate_hz(&self) -> u32 {
        // 860 SPS / 4 channels = ~215 reads/sec for all channels
        215
    }

    fn read(&mut self) -> Result<Vec<SensorSample>, SensorError> {
        if !self.healthy {
            return Err(SensorError::Internal("driver not initialized".into()));
        }

        let ts = sensor::now_us();
        self.read_count += 1;
        let mut samples = Vec::with_capacity(4);

        for ch in 0..4u8 {
            let raw: f32;

            #[cfg(target_os = "linux")]
            {
                match self.read_channel_hw(ch) {
                    Ok(v) => raw = v,
                    Err(_) => {
                        samples.push(SensorSample {
                            timestamp_us: ts,
                            channel: ch as u16,
                            value: 0.0,
                            quality: SensorSample::QUALITY_ERROR,
                        });
                        continue;
                    }
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                // Synthetic: slow sinusoidal + noise per channel
                let t = self.read_count as f64;
                let phase = ch as f64 * 1.5;
                let base = ((t / 300.0 + phase).sin() * 0.5) as f32;
                let noise = self.next_gaussian() * 0.02;
                raw = (base + noise).clamp(-1.0, 1.0);
            }

            // Apply channel-specific scale and offset
            let cfg = &self.channels[ch as usize];
            let value = (raw * cfg.scale + cfg.offset).clamp(-1.0, 1.0);

            let quality = if value.abs() > 0.99 {
                SensorSample::QUALITY_SATURATED
            } else {
                SensorSample::QUALITY_VALID
            };

            samples.push(SensorSample {
                timestamp_us: ts,
                channel: ch as u16,
                value,
                quality,
            });
        }

        Ok(samples)
    }

    fn init(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            self.open_i2c()?;
        }

        self.read_count = 0;
        self.healthy = true;
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            self.close_i2c();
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
    fn test_default_config() {
        let driver = I2cAdcDriver::new();
        assert_eq!(driver.channel_count(), 4);
        assert_eq!(driver.name(), "ads1115-adc");
        assert_eq!(driver.target_sample_rate_hz(), 215);
    }

    #[test]
    fn test_read_synthetic() {
        let mut driver = I2cAdcDriver::new();
        driver.init().unwrap();
        assert!(driver.is_healthy());

        for _ in 0..50 {
            let samples = driver.read().unwrap();
            assert_eq!(samples.len(), 4);
            for s in &samples {
                assert!(s.value >= -1.0 && s.value <= 1.0,
                    "ch{} value {} out of [-1,1]", s.channel, s.value);
            }
        }

        driver.shutdown().unwrap();
        assert!(!driver.is_healthy());
    }

    #[test]
    fn test_scale_offset() {
        let mut driver = I2cAdcDriver::new()
            .with_channel_config(0, ChannelConfig {
                scale: 0.5,
                offset: 0.2,
                label: "scaled".into(),
            });
        driver.init().unwrap();

        let samples = driver.read().unwrap();
        // With scale=0.5 and offset=0.2, value = raw * 0.5 + 0.2
        // Should still be in [-1, 1] due to clamp
        assert!(samples[0].value >= -1.0 && samples[0].value <= 1.0);
    }

    #[test]
    fn test_saturation_detection() {
        let mut driver = I2cAdcDriver::new()
            .with_channel_config(0, ChannelConfig {
                scale: 10.0,  // Will push values to saturation
                offset: 0.0,
                label: "saturated".into(),
            });
        driver.init().unwrap();

        // Read many times — some should be saturated
        let mut found_saturated = false;
        for _ in 0..100 {
            let samples = driver.read().unwrap();
            if samples[0].quality == SensorSample::QUALITY_SATURATED {
                found_saturated = true;
                break;
            }
        }
        assert!(found_saturated, "high scale should produce saturation");
    }

    #[test]
    fn test_builder_pattern() {
        let driver = I2cAdcDriver::new()
            .with_address(0x49)
            .with_bus("/dev/i2c-2");

        assert_eq!(driver.address, 0x49);
        assert_eq!(driver.bus_path, "/dev/i2c-2");
    }

    #[test]
    fn test_read_before_init() {
        let mut driver = I2cAdcDriver::new();
        assert!(driver.read().is_err());
    }
}
