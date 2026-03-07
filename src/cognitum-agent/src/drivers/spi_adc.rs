//! MCP3008 SPI ADC driver (ADR-041).
//!
//! On Linux: reads from `/dev/spidev0.0` via raw ioctl.
//! On non-Linux: synthetic fallback.
//!
//! Specs:
//!   - 8 single-ended channels (CH0-CH7)
//!   - 10-bit resolution (0-1023)
//!   - ~200 kSPS aggregate, ~650 SPS per channel when reading all 8
//!   - SPI mode 0, max 1.35 MHz clock
//!   - Reference voltage: 3.3V (Pi GPIO)

use crate::sensor::{self, SensorDriver, SensorError, SensorSample};

/// SPI device configuration.
const DEFAULT_SPI_PATH: &str = "/dev/spidev0.0";
/// SPI clock speed in Hz (max 1.35 MHz for MCP3008 at 3.3V).
const SPI_SPEED_HZ: u32 = 1_000_000;

/// MCP3008 SPI ADC driver.
pub struct SpiAdcDriver {
    name: String,
    spi_path: String,
    healthy: bool,
    /// File descriptor for SPI device (Linux only).
    #[cfg(target_os = "linux")]
    fd: Option<i32>,
    // Synthetic state
    rng_state: u64,
    read_count: u64,
    /// Per-channel synthetic base values (slow random walk).
    synth_bases: [f32; 8],
}

impl SpiAdcDriver {
    /// Create a new MCP3008 driver with default SPI path.
    pub fn new() -> Self {
        Self {
            name: "mcp3008-spi".to_string(),
            spi_path: DEFAULT_SPI_PATH.to_string(),
            healthy: false,
            #[cfg(target_os = "linux")]
            fd: None,
            rng_state: 0x5B1_ADC1_2345_6780,
            read_count: 0,
            synth_bases: [0.0; 8],
        }
    }

    /// Configure SPI device path.
    pub fn with_spi_path(mut self, path: &str) -> Self {
        self.spi_path = path.to_string();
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

    // ── Linux SPI ioctl ─────────────────────────────────────────────

    #[cfg(target_os = "linux")]
    fn open_spi(&mut self) -> Result<(), SensorError> {
        use std::os::unix::io::IntoRawFd;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.spi_path)
            .map_err(|e| SensorError::NotFound(format!("{}: {}", self.spi_path, e)))?;

        let fd = file.into_raw_fd();

        // Set SPI mode 0
        let mode: u8 = 0;
        let ret = unsafe { libc::ioctl(fd, 0x40016B01u64 as libc::c_ulong, &mode) };
        if ret < 0 {
            unsafe { libc::close(fd); }
            return Err(SensorError::Io(format!(
                "ioctl SPI_IOC_WR_MODE: {}",
                std::io::Error::last_os_error()
            )));
        }

        // Set SPI speed
        let speed = SPI_SPEED_HZ;
        let ret = unsafe { libc::ioctl(fd, 0x40046B04u64 as libc::c_ulong, &speed) };
        if ret < 0 {
            unsafe { libc::close(fd); }
            return Err(SensorError::Io(format!(
                "ioctl SPI_IOC_WR_MAX_SPEED_HZ: {}",
                std::io::Error::last_os_error()
            )));
        }

        // Set bits per word = 8
        let bits: u8 = 8;
        let ret = unsafe { libc::ioctl(fd, 0x40016B03u64 as libc::c_ulong, &bits) };
        if ret < 0 {
            unsafe { libc::close(fd); }
            return Err(SensorError::Io(format!(
                "ioctl SPI_IOC_WR_BITS_PER_WORD: {}",
                std::io::Error::last_os_error()
            )));
        }

        self.fd = Some(fd);
        Ok(())
    }

    /// Read a single channel from the MCP3008 via SPI.
    /// Returns 10-bit value normalized to [-1.0, 1.0].
    #[cfg(target_os = "linux")]
    fn read_channel_hw(&self, channel: u8) -> Result<f32, SensorError> {
        let fd = self.fd.ok_or_else(|| SensorError::Internal("SPI not opened".into()))?;

        // MCP3008 SPI protocol:
        // TX: [0x01, (0x80 | (channel << 4)), 0x00]
        // RX: [xx,   xx (2 MSB bits),          xx (8 LSB bits)]
        let tx: [u8; 3] = [0x01, 0x80 | ((channel & 0x07) << 4), 0x00];
        let mut rx: [u8; 3] = [0; 3];

        // Use simple read/write (full-duplex requires SPI_IOC_MESSAGE ioctl)
        let written = unsafe {
            libc::write(fd, tx.as_ptr() as *const libc::c_void, 3)
        };
        if written != 3 {
            return Err(SensorError::Io("SPI write failed".into()));
        }

        let read = unsafe {
            libc::read(fd, rx.as_mut_ptr() as *mut libc::c_void, 3)
        };
        if read != 3 {
            return Err(SensorError::Io("SPI read failed".into()));
        }

        // Extract 10-bit value
        let raw = (((rx[1] & 0x03) as u16) << 8) | (rx[2] as u16);
        // Normalize 0-1023 to [-1.0, 1.0]
        Ok((raw as f32 / 511.5) - 1.0)
    }

    #[cfg(target_os = "linux")]
    fn close_spi(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe { libc::close(fd); }
        }
    }
}

impl SensorDriver for SpiAdcDriver {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_count(&self) -> u16 {
        8
    }

    fn target_sample_rate_hz(&self) -> u32 {
        // ~650 SPS per channel when reading all 8 sequentially
        650
    }

    fn read(&mut self) -> Result<Vec<SensorSample>, SensorError> {
        if !self.healthy {
            return Err(SensorError::Internal("driver not initialized".into()));
        }

        let ts = sensor::now_us();
        self.read_count += 1;
        let mut samples = Vec::with_capacity(8);

        for ch in 0..8u8 {
            let value: f32;

            #[cfg(target_os = "linux")]
            {
                match self.read_channel_hw(ch) {
                    Ok(v) => value = v,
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
                // Synthetic: slow random walk + Gaussian noise per channel
                let step = self.next_gaussian() * 0.005;
                self.synth_bases[ch as usize] =
                    (self.synth_bases[ch as usize] + step).clamp(-0.8, 0.8);

                let t = self.read_count as f64;
                let phase = ch as f64 * 0.7;
                let oscillation = ((t / 200.0 + phase).sin() * 0.15) as f32;
                let noise = self.next_gaussian() * 0.01;
                value = (self.synth_bases[ch as usize] + oscillation + noise).clamp(-1.0, 1.0);
            }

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
            self.open_spi()?;
        }

        self.read_count = 0;
        self.synth_bases = [0.0; 8];
        self.healthy = true;
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            self.close_spi();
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
        let driver = SpiAdcDriver::new();
        assert_eq!(driver.channel_count(), 8);
        assert_eq!(driver.name(), "mcp3008-spi");
        assert_eq!(driver.target_sample_rate_hz(), 650);
    }

    #[test]
    fn test_read_synthetic() {
        let mut driver = SpiAdcDriver::new();
        driver.init().unwrap();
        assert!(driver.is_healthy());

        for _ in 0..50 {
            let samples = driver.read().unwrap();
            assert_eq!(samples.len(), 8);
            for s in &samples {
                assert!(s.value >= -1.0 && s.value <= 1.0,
                    "ch{} value {} out of [-1,1]", s.channel, s.value);
            }
        }

        driver.shutdown().unwrap();
    }

    #[test]
    fn test_builder_pattern() {
        let driver = SpiAdcDriver::new()
            .with_spi_path("/dev/spidev1.0");
        assert_eq!(driver.spi_path, "/dev/spidev1.0");
    }

    #[test]
    fn test_read_before_init() {
        let mut driver = SpiAdcDriver::new();
        assert!(driver.read().is_err());
    }

    #[test]
    fn test_values_vary() {
        let mut driver = SpiAdcDriver::new();
        driver.init().unwrap();

        let mut values_ch0: Vec<f32> = Vec::new();
        for _ in 0..100 {
            let samples = driver.read().unwrap();
            values_ch0.push(samples[0].value);
        }

        // Check that values actually vary (not constant)
        let min = values_ch0.iter().cloned().fold(f32::INFINITY, f32::min);
        let max = values_ch0.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        assert!(max - min > 0.001, "values should vary: min={}, max={}", min, max);
    }
}
