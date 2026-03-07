//! BME280 I2C environmental sensor driver (ADR-041).
//!
//! On Linux: reads from `/dev/i2c-1` at address 0x76.
//! On non-Linux: synthetic with realistic environmental data.
//!
//! Channels:
//!   0: Temperature (20-25C) -> normalized [-1, 1] over [15, 30]
//!   1: Humidity    (40-60%) -> normalized [-1, 1] over [20, 80]
//!   2: Pressure    (1010-1020 hPa) -> normalized [-1, 1] over [990, 1030]

use crate::sensor::{self, SensorDriver, SensorError, SensorSample};

/// BME280 I2C address.
const DEFAULT_ADDRESS: u8 = 0x76;

/// Compensation parameters (from BME280 datasheet).
/// On real hardware, read from device registers 0x88-0xA1 and 0xE1-0xF0.
#[derive(Debug, Clone)]
struct CalibrationData {
    // Temperature
    dig_t1: u16,
    dig_t2: i16,
    dig_t3: i16,
    // Pressure
    dig_p1: u16,
    dig_p2: i16,
    dig_p3: i16,
    dig_p4: i16,
    dig_p5: i16,
    dig_p6: i16,
    dig_p7: i16,
    dig_p8: i16,
    dig_p9: i16,
    // Humidity
    dig_h1: u8,
    dig_h2: i16,
    dig_h3: u8,
    dig_h4: i16,
    dig_h5: i16,
    dig_h6: i8,
}

impl Default for CalibrationData {
    fn default() -> Self {
        // Typical calibration values from real BME280 chips
        Self {
            dig_t1: 27504, dig_t2: 26435, dig_t3: -1000,
            dig_p1: 36477, dig_p2: -10685, dig_p3: 3024,
            dig_p4: 2855, dig_p5: 140, dig_p6: -7,
            dig_p7: 15500, dig_p8: -14600, dig_p9: 6000,
            dig_h1: 75, dig_h2: 370, dig_h3: 0,
            dig_h4: 313, dig_h5: 50, dig_h6: 30,
        }
    }
}

/// BME280 environmental sensor driver.
pub struct Bme280Driver {
    name: String,
    bus_path: String,
    address: u8,
    healthy: bool,
    #[cfg(target_os = "linux")]
    fd: Option<i32>,
    #[allow(dead_code)]
    calib: CalibrationData,
    // Synthetic state
    rng_state: u64,
    read_count: u64,
    synth_temp: f32,
    synth_humidity: f32,
    synth_pressure: f32,
}

impl Bme280Driver {
    /// Create a new BME280 driver with default I2C configuration.
    pub fn new() -> Self {
        Self {
            name: "bme280".to_string(),
            bus_path: "/dev/i2c-1".to_string(),
            address: DEFAULT_ADDRESS,
            healthy: false,
            #[cfg(target_os = "linux")]
            fd: None,
            calib: CalibrationData::default(),
            rng_state: 0xB0E2_80CF_DEAD_BEEF,
            read_count: 0,
            synth_temp: 22.5,
            synth_humidity: 50.0,
            synth_pressure: 1015.0,
        }
    }

    /// Configure I2C address (default: 0x76, alternate: 0x77).
    pub fn with_address(mut self, address: u8) -> Self {
        self.address = address;
        self
    }

    /// Configure I2C bus path.
    pub fn with_bus(mut self, path: &str) -> Self {
        self.bus_path = path.to_string();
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

    /// Normalize temperature from Celsius to [-1, 1] over range [15, 30].
    fn normalize_temp(celsius: f32) -> f32 {
        ((celsius - 22.5) / 7.5).clamp(-1.0, 1.0)
    }

    /// Normalize humidity from %RH to [-1, 1] over range [20, 80].
    fn normalize_humidity(rh: f32) -> f32 {
        ((rh - 50.0) / 30.0).clamp(-1.0, 1.0)
    }

    /// Normalize pressure from hPa to [-1, 1] over range [990, 1030].
    fn normalize_pressure(hpa: f32) -> f32 {
        ((hpa - 1010.0) / 20.0).clamp(-1.0, 1.0)
    }

    // ── Linux I2C ───────────────────────────────────────────────────

    #[cfg(target_os = "linux")]
    fn open_i2c(&mut self) -> Result<(), SensorError> {
        use std::os::unix::io::IntoRawFd;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.bus_path)
            .map_err(|e| SensorError::NotFound(format!("{}: {}", self.bus_path, e)))?;

        let fd = file.into_raw_fd();
        let ret = unsafe { libc::ioctl(fd, 0x0703, self.address as libc::c_ulong) };
        if ret < 0 {
            unsafe { libc::close(fd); }
            return Err(SensorError::Io(format!(
                "ioctl I2C_SLAVE 0x{:02x}: {}",
                self.address,
                std::io::Error::last_os_error()
            )));
        }

        // Verify chip ID (register 0xD0 should be 0x60 for BME280)
        let reg: [u8; 1] = [0xD0];
        let written = unsafe { libc::write(fd, reg.as_ptr() as *const libc::c_void, 1) };
        if written != 1 {
            unsafe { libc::close(fd); }
            return Err(SensorError::Io("failed to write chip ID register".into()));
        }

        let mut chip_id: [u8; 1] = [0];
        let read = unsafe { libc::read(fd, chip_id.as_mut_ptr() as *mut libc::c_void, 1) };
        if read != 1 {
            unsafe { libc::close(fd); }
            return Err(SensorError::Io("failed to read chip ID".into()));
        }

        if chip_id[0] != 0x60 {
            unsafe { libc::close(fd); }
            return Err(SensorError::NotFound(format!(
                "expected BME280 chip ID 0x60, got 0x{:02x}",
                chip_id[0]
            )));
        }

        self.fd = Some(fd);
        Ok(())
    }

    /// Trigger a forced measurement and read all three channels.
    #[cfg(target_os = "linux")]
    fn read_hw(&self) -> Result<(f32, f32, f32), SensorError> {
        let fd = self.fd.ok_or_else(|| SensorError::Internal("I2C not opened".into()))?;

        // Configure: oversampling x1 for all, forced mode
        // ctrl_hum (0xF2) = 0x01 (humidity oversampling x1)
        let hum_cfg: [u8; 2] = [0xF2, 0x01];
        let written = unsafe { libc::write(fd, hum_cfg.as_ptr() as *const libc::c_void, 2) };
        if written != 2 {
            return Err(SensorError::Io("write ctrl_hum failed".into()));
        }

        // ctrl_meas (0xF4) = 0x25 (temp x1, press x1, forced mode)
        let meas_cfg: [u8; 2] = [0xF4, 0x25];
        let written = unsafe { libc::write(fd, meas_cfg.as_ptr() as *const libc::c_void, 2) };
        if written != 2 {
            return Err(SensorError::Io("write ctrl_meas failed".into()));
        }

        // Wait for measurement (~10ms)
        std::thread::sleep(std::time::Duration::from_millis(10));

        // Read data registers 0xF7-0xFE (8 bytes: press[3] + temp[3] + hum[2])
        let reg: [u8; 1] = [0xF7];
        let written = unsafe { libc::write(fd, reg.as_ptr() as *const libc::c_void, 1) };
        if written != 1 {
            return Err(SensorError::Io("write data register failed".into()));
        }

        let mut data: [u8; 8] = [0; 8];
        let read = unsafe { libc::read(fd, data.as_mut_ptr() as *mut libc::c_void, 8) };
        if read != 8 {
            return Err(SensorError::Io("read data registers failed".into()));
        }

        // Parse raw ADC values (20-bit for temp/press, 16-bit for humidity)
        let press_raw = ((data[0] as i32) << 12) | ((data[1] as i32) << 4) | ((data[2] as i32) >> 4);
        let temp_raw = ((data[3] as i32) << 12) | ((data[4] as i32) << 4) | ((data[5] as i32) >> 4);
        let hum_raw = ((data[6] as i32) << 8) | (data[7] as i32);

        // Compensate using calibration data (BME280 datasheet algorithm)
        let (temp_c, t_fine) = self.compensate_temperature(temp_raw);
        let press_hpa = self.compensate_pressure(press_raw, t_fine);
        let hum_rh = self.compensate_humidity(hum_raw, t_fine);

        Ok((temp_c, hum_rh, press_hpa))
    }

    #[cfg(target_os = "linux")]
    fn compensate_temperature(&self, raw: i32) -> (f32, i32) {
        let c = &self.calib;
        let var1 = ((raw >> 3) - ((c.dig_t1 as i32) << 1)) * (c.dig_t2 as i32) >> 11;
        let var2 = (((((raw >> 4) - (c.dig_t1 as i32)) * ((raw >> 4) - (c.dig_t1 as i32))) >> 12) * (c.dig_t3 as i32)) >> 14;
        let t_fine = var1 + var2;
        let temp = ((t_fine * 5 + 128) >> 8) as f32 / 100.0;
        (temp, t_fine)
    }

    #[cfg(target_os = "linux")]
    fn compensate_pressure(&self, raw: i32, t_fine: i32) -> f32 {
        let c = &self.calib;
        let mut var1 = t_fine as i64 - 128000;
        let mut var2 = var1 * var1 * c.dig_p6 as i64;
        var2 += (var1 * c.dig_p5 as i64) << 17;
        var2 += (c.dig_p4 as i64) << 35;
        var1 = ((var1 * var1 * c.dig_p3 as i64) >> 8) + ((var1 * c.dig_p2 as i64) << 12);
        var1 = (((1i64 << 47) + var1) * c.dig_p1 as i64) >> 33;
        if var1 == 0 { return 0.0; }
        let mut p = 1048576i64 - raw as i64;
        p = (((p << 31) - var2) * 3125) / var1;
        var1 = ((c.dig_p9 as i64) * (p >> 13) * (p >> 13)) >> 25;
        var2 = ((c.dig_p8 as i64) * p) >> 19;
        p = ((p + var1 + var2) >> 8) + ((c.dig_p7 as i64) << 4);
        (p as f32) / 25600.0
    }

    #[cfg(target_os = "linux")]
    fn compensate_humidity(&self, raw: i32, t_fine: i32) -> f32 {
        let c = &self.calib;
        let mut var = t_fine - 76800i32;
        if var == 0 { return 0.0; }
        var = ((((raw << 14) - ((c.dig_h4 as i32) << 20) - ((c.dig_h5 as i32) * var))
            + 16384) >> 15)
            * (((((((var * (c.dig_h6 as i32)) >> 10)
                * (((var * (c.dig_h3 as i32)) >> 11) + 32768)) >> 10) + 2097152)
                * (c.dig_h2 as i32) + 8192) >> 14);
        var -= ((((var >> 15) * (var >> 15)) >> 7) * (c.dig_h1 as i32)) >> 4;
        var = var.max(0).min(419430400);
        (var >> 12) as f32 / 1024.0
    }

    #[cfg(target_os = "linux")]
    fn close_i2c(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe { libc::close(fd); }
        }
    }
}

impl SensorDriver for Bme280Driver {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_count(&self) -> u16 {
        3
    }

    fn target_sample_rate_hz(&self) -> u32 {
        // BME280 forced mode: ~100ms per measurement = ~10 Hz
        10
    }

    fn read(&mut self) -> Result<Vec<SensorSample>, SensorError> {
        if !self.healthy {
            return Err(SensorError::Internal("driver not initialized".into()));
        }

        let ts = sensor::now_us();
        self.read_count += 1;

        let (temp_c, humidity_rh, pressure_hpa): (f32, f32, f32);

        #[cfg(target_os = "linux")]
        {
            let (t, h, p) = self.read_hw()?;
            temp_c = t;
            humidity_rh = h;
            pressure_hpa = p;
        }

        #[cfg(not(target_os = "linux"))]
        {
            // Synthetic: slow drift + Gaussian noise
            let t = self.read_count as f64;

            // Temperature: 22.5C +/- 2.5C with slow sinusoidal + noise
            let temp_drift = (t / 1000.0).sin() as f32 * 2.5;
            self.synth_temp = 22.5 + temp_drift + self.next_gaussian() * 0.05;
            temp_c = self.synth_temp;

            // Humidity: 50% +/- 10% random walk + noise
            let hum_step = self.next_gaussian() * 0.1;
            self.synth_humidity = (self.synth_humidity + hum_step).clamp(30.0, 70.0);
            humidity_rh = self.synth_humidity;

            // Pressure: 1015 hPa +/- 5 hPa slow sinusoidal
            let press_drift = (t / 3000.0).sin() as f32 * 5.0;
            self.synth_pressure = 1015.0 + press_drift + self.next_gaussian() * 0.1;
            pressure_hpa = self.synth_pressure;
        }

        Ok(vec![
            SensorSample {
                timestamp_us: ts,
                channel: 0,
                value: Self::normalize_temp(temp_c),
                quality: SensorSample::QUALITY_VALID,
            },
            SensorSample {
                timestamp_us: ts,
                channel: 1,
                value: Self::normalize_humidity(humidity_rh),
                quality: SensorSample::QUALITY_VALID,
            },
            SensorSample {
                timestamp_us: ts,
                channel: 2,
                value: Self::normalize_pressure(pressure_hpa),
                quality: SensorSample::QUALITY_VALID,
            },
        ])
    }

    fn init(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            self.open_i2c()?;
            // TODO: Read calibration data from device registers
        }

        self.read_count = 0;
        self.synth_temp = 22.5;
        self.synth_humidity = 50.0;
        self.synth_pressure = 1015.0;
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
        let driver = Bme280Driver::new();
        assert_eq!(driver.channel_count(), 3);
        assert_eq!(driver.name(), "bme280");
        assert_eq!(driver.target_sample_rate_hz(), 10);
    }

    #[test]
    fn test_read_synthetic() {
        let mut driver = Bme280Driver::new();
        driver.init().unwrap();
        assert!(driver.is_healthy());

        for _ in 0..50 {
            let samples = driver.read().unwrap();
            assert_eq!(samples.len(), 3);
            for s in &samples {
                assert!(s.value >= -1.0 && s.value <= 1.0,
                    "ch{} value {} out of [-1,1]", s.channel, s.value);
                assert_eq!(s.quality, SensorSample::QUALITY_VALID);
            }
        }

        driver.shutdown().unwrap();
    }

    #[test]
    fn test_normalization_ranges() {
        // Temperature: 22.5C should map to 0.0
        assert!((Bme280Driver::normalize_temp(22.5) - 0.0).abs() < 0.01);
        // 15C -> -1.0
        assert!((Bme280Driver::normalize_temp(15.0) - (-1.0)).abs() < 0.01);
        // 30C -> 1.0
        assert!((Bme280Driver::normalize_temp(30.0) - 1.0).abs() < 0.01);

        // Humidity: 50% -> 0.0
        assert!((Bme280Driver::normalize_humidity(50.0) - 0.0).abs() < 0.01);

        // Pressure: 1010 hPa -> 0.0
        assert!((Bme280Driver::normalize_pressure(1010.0) - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_builder_pattern() {
        let driver = Bme280Driver::new()
            .with_address(0x77)
            .with_bus("/dev/i2c-2");
        assert_eq!(driver.address, 0x77);
        assert_eq!(driver.bus_path, "/dev/i2c-2");
    }

    #[test]
    fn test_read_before_init() {
        let mut driver = Bme280Driver::new();
        assert!(driver.read().is_err());
    }

    #[test]
    fn test_synthetic_values_reasonable() {
        let mut driver = Bme280Driver::new();
        driver.init().unwrap();

        // Read many times and check that values stay in reasonable range
        for _ in 0..200 {
            let samples = driver.read().unwrap();
            // Temperature (ch0): around 0 (22.5C center)
            assert!(samples[0].value.abs() < 0.8,
                "temp {} should be near center", samples[0].value);
            // Humidity (ch1): around 0 (50% center)
            assert!(samples[1].value.abs() < 0.9,
                "humidity {} should be near center", samples[1].value);
            // Pressure (ch2): around 0 (1015 hPa center, range offset means ~0.25)
            assert!(samples[2].value.abs() < 0.9,
                "pressure {} should be near center", samples[2].value);
        }
    }
}
