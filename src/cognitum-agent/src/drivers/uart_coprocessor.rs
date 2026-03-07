//! UART co-processor frame parser driver (ADR-041).
//!
//! Receives pre-processed sensor data from an external co-processor
//! (e.g., STM32, ATSAMD) over UART in a binary frame format.
//!
//! Frame format:
//!   [2B magic: 0xCF01]
//!   [1B flags]
//!   [1B channel_count]
//!   [2B window_ms]
//!   [2B sample_count]
//!   [4B sequence]
//!   [8B timestamp_us]
//!   [channel_count * 4B features (f32)]
//!   [2B CRC-16/CCITT]
//!
//! CRC-16/CCITT (poly 0x1021, init 0xFFFF) covers all bytes from
//! magic through features (inclusive).
//!
//! On Linux: reads from `/dev/ttyAMA0` (Pi UART).
//! On non-Linux: synthetic frame generator.

use crate::sensor::{self, SensorDriver, SensorError, SensorSample};

/// Frame magic bytes.
const FRAME_MAGIC: [u8; 2] = [0xCF, 0x01];

/// Minimum frame size: magic(2) + flags(1) + ch_count(1) + window_ms(2)
///   + sample_count(2) + sequence(4) + timestamp(8) + crc(2) = 22 bytes
/// Plus at least 1 channel * 4 bytes = 26 bytes minimum.
const MIN_FRAME_SIZE: usize = 26;

/// Maximum frame size (32 channels * 4 bytes + 22 header/footer = 150 bytes).
const MAX_FRAME_SIZE: usize = 256;

/// UART co-processor driver.
pub struct UartCoprocessorDriver {
    name: String,
    uart_path: String,
    baud_rate: u32,
    expected_channels: u16,
    healthy: bool,
    last_sequence: u32,

    /// Read buffer for frame assembly.
    buf: Vec<u8>,

    /// File descriptor (Linux only).
    #[cfg(target_os = "linux")]
    fd: Option<i32>,

    // Synthetic state
    rng_state: u64,
    read_count: u64,
    synth_sequence: u32,
}

impl UartCoprocessorDriver {
    /// Create a new UART co-processor driver.
    pub fn new(channels: u16) -> Self {
        Self {
            name: "uart-coprocessor".to_string(),
            uart_path: "/dev/ttyAMA0".to_string(),
            baud_rate: 115200,
            expected_channels: channels.max(1),
            healthy: false,
            last_sequence: 0,
            buf: Vec::with_capacity(MAX_FRAME_SIZE),
            #[cfg(target_os = "linux")]
            fd: None,
            rng_state: 0xABC0_DEAD_BEEF_1234,
            read_count: 0,
            synth_sequence: 0,
        }
    }

    /// Create with default 4 channels.
    pub fn default_config() -> Self {
        Self::new(4)
    }

    /// Configure UART device path.
    pub fn with_uart_path(mut self, path: &str) -> Self {
        self.uart_path = path.to_string();
        self
    }

    /// Configure baud rate.
    pub fn with_baud_rate(mut self, baud: u32) -> Self {
        self.baud_rate = baud;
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

    // ── Frame parsing ───────────────────────────────────────────────

    /// Parse a complete frame from the buffer.
    ///
    /// Returns parsed samples if valid, or an error describing the issue.
    fn parse_frame(data: &[u8]) -> Result<ParsedFrame, SensorError> {
        if data.len() < MIN_FRAME_SIZE {
            return Err(SensorError::Internal(format!(
                "frame too short: {} < {}", data.len(), MIN_FRAME_SIZE
            )));
        }

        // Verify magic
        if data[0] != FRAME_MAGIC[0] || data[1] != FRAME_MAGIC[1] {
            return Err(SensorError::Internal(format!(
                "bad magic: 0x{:02x}{:02x}", data[0], data[1]
            )));
        }

        let flags = data[2];
        let channel_count = data[3] as u16;
        let window_ms = u16::from_le_bytes([data[4], data[5]]);
        let sample_count = u16::from_le_bytes([data[6], data[7]]);
        let sequence = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        let timestamp_us = u64::from_le_bytes([
            data[12], data[13], data[14], data[15],
            data[16], data[17], data[18], data[19],
        ]);

        let features_start = 20;
        let features_size = channel_count as usize * 4;
        let crc_offset = features_start + features_size;
        let total_size = crc_offset + 2;

        if data.len() < total_size {
            return Err(SensorError::Internal(format!(
                "frame truncated: {} < {}", data.len(), total_size
            )));
        }

        // CRC-16/CCITT over everything before CRC
        let expected_crc = u16::from_le_bytes([data[crc_offset], data[crc_offset + 1]]);
        let computed_crc = crc16_ccitt(&data[..crc_offset]);
        if expected_crc != computed_crc {
            return Err(SensorError::Internal(format!(
                "CRC mismatch: expected 0x{:04x}, computed 0x{:04x}",
                expected_crc, computed_crc
            )));
        }

        // Parse feature values (f32 per channel)
        let mut features = Vec::with_capacity(channel_count as usize);
        for ch in 0..channel_count as usize {
            let offset = features_start + ch * 4;
            let bytes = [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]];
            let value = f32::from_le_bytes(bytes);
            features.push(value.clamp(-1.0, 1.0));
        }

        Ok(ParsedFrame {
            flags,
            channel_count,
            window_ms,
            sample_count,
            sequence,
            timestamp_us,
            features,
            frame_size: total_size,
        })
    }

    /// Try to find and parse a frame in the buffer.
    /// On success, removes consumed bytes from the buffer.
    fn try_parse_from_buf(&mut self) -> Option<Result<ParsedFrame, SensorError>> {
        // Scan for magic bytes
        let magic_pos = self.buf.windows(2).position(|w| w == FRAME_MAGIC)?;

        // Discard bytes before magic (re-sync)
        if magic_pos > 0 {
            self.buf.drain(..magic_pos);
        }

        if self.buf.len() < MIN_FRAME_SIZE {
            return None; // Need more data
        }

        // Peek at channel count to determine full frame size
        let channel_count = self.buf[3] as usize;
        if channel_count == 0 || channel_count > 32 {
            // Invalid channel count — skip magic and re-sync
            self.buf.drain(..2);
            return Some(Err(SensorError::Internal(format!(
                "invalid channel_count {} (must be 1..32)", channel_count
            ))));
        }
        let full_size = 20 + channel_count * 4 + 2;
        if self.buf.len() < full_size {
            return None; // Need more data
        }

        let result = Self::parse_frame(&self.buf[..full_size]);
        match &result {
            Ok(frame) => {
                self.buf.drain(..frame.frame_size);
            }
            Err(_) => {
                // Bad frame — skip the magic bytes and try again later
                self.buf.drain(..2);
            }
        }

        Some(result)
    }

    /// Generate a synthetic frame (for non-Linux testing).
    fn generate_synthetic_frame(&mut self) -> Vec<u8> {
        let ch_count = self.expected_channels;
        let features_size = ch_count as usize * 4;
        let frame_size = 20 + features_size + 2;
        let mut frame = Vec::with_capacity(frame_size);

        // Header
        frame.extend_from_slice(&FRAME_MAGIC);
        frame.push(0x00); // flags
        frame.push(ch_count as u8); // channel_count
        frame.extend_from_slice(&10u16.to_le_bytes()); // window_ms = 10
        frame.extend_from_slice(&100u16.to_le_bytes()); // sample_count = 100
        self.synth_sequence += 1;
        frame.extend_from_slice(&self.synth_sequence.to_le_bytes()); // sequence
        let ts = sensor::now_us();
        frame.extend_from_slice(&ts.to_le_bytes()); // timestamp

        // Features (f32 per channel)
        for ch in 0..ch_count {
            let t = self.read_count as f64;
            let phase = ch as f64 * 0.9;
            let base = ((t / 150.0 + phase).sin() * 0.4) as f32;
            let noise = self.next_gaussian() * 0.03;
            let value = (base + noise).clamp(-1.0, 1.0);
            frame.extend_from_slice(&value.to_le_bytes());
        }

        // CRC
        let crc = crc16_ccitt(&frame);
        frame.extend_from_slice(&crc.to_le_bytes());

        frame
    }

    // ── Linux UART ──────────────────────────────────────────────────

    #[cfg(target_os = "linux")]
    fn open_uart(&mut self) -> Result<(), SensorError> {
        use std::os::unix::io::IntoRawFd;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.uart_path)
            .map_err(|e| SensorError::NotFound(format!("{}: {}", self.uart_path, e)))?;

        let fd = file.into_raw_fd();

        // Configure UART: raw mode, no echo, specified baud rate
        unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut termios) != 0 {
                libc::close(fd);
                return Err(SensorError::Io("tcgetattr failed".into()));
            }

            // Raw mode
            libc::cfmakeraw(&mut termios);

            // Set baud rate
            let speed = match self.baud_rate {
                9600 => libc::B9600,
                19200 => libc::B19200,
                38400 => libc::B38400,
                57600 => libc::B57600,
                115200 => libc::B115200,
                230400 => libc::B230400,
                460800 => libc::B460800,
                _ => libc::B115200,
            };
            libc::cfsetispeed(&mut termios, speed);
            libc::cfsetospeed(&mut termios, speed);

            // 8N1
            termios.c_cflag &= !libc::CSIZE;
            termios.c_cflag |= libc::CS8;
            termios.c_cflag &= !libc::PARENB;
            termios.c_cflag &= !libc::CSTOPB;
            termios.c_cflag |= libc::CLOCAL | libc::CREAD;

            // Non-blocking with 100ms timeout
            termios.c_cc[libc::VMIN] = 0;
            termios.c_cc[libc::VTIME] = 1; // 100ms

            if libc::tcsetattr(fd, libc::TCSANOW, &termios) != 0 {
                libc::close(fd);
                return Err(SensorError::Io("tcsetattr failed".into()));
            }

            // Flush any stale data
            libc::tcflush(fd, libc::TCIOFLUSH);
        }

        self.fd = Some(fd);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn read_uart_bytes(&mut self) -> Result<(), SensorError> {
        let fd = self.fd.ok_or_else(|| SensorError::Internal("UART not opened".into()))?;

        let mut tmp = [0u8; MAX_FRAME_SIZE];
        let n = unsafe {
            libc::read(fd, tmp.as_mut_ptr() as *mut libc::c_void, MAX_FRAME_SIZE as libc::size_t)
        };

        if n > 0 {
            self.buf.extend_from_slice(&tmp[..n as usize]);
            // Prevent buffer from growing unbounded
            if self.buf.len() > MAX_FRAME_SIZE * 4 {
                let drain_to = self.buf.len() - MAX_FRAME_SIZE * 2;
                self.buf.drain(..drain_to);
            }
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn close_uart(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe { libc::close(fd); }
        }
    }
}

/// Parsed frame contents.
#[derive(Debug)]
struct ParsedFrame {
    #[allow(dead_code)]
    flags: u8,
    channel_count: u16,
    #[allow(dead_code)]
    window_ms: u16,
    #[allow(dead_code)]
    sample_count: u16,
    sequence: u32,
    timestamp_us: u64,
    features: Vec<f32>,
    frame_size: usize,
}

/// CRC-16/CCITT (polynomial 0x1021, initial value 0xFFFF).
fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

impl SensorDriver for UartCoprocessorDriver {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_count(&self) -> u16 {
        self.expected_channels
    }

    fn target_sample_rate_hz(&self) -> u32 {
        // Frame rate depends on co-processor; typical: 100 Hz
        100
    }

    fn read(&mut self) -> Result<Vec<SensorSample>, SensorError> {
        if !self.healthy {
            return Err(SensorError::Internal("driver not initialized".into()));
        }

        self.read_count += 1;

        // On Linux: read from UART into buffer
        #[cfg(target_os = "linux")]
        {
            self.read_uart_bytes()?;
        }

        // On non-Linux: generate synthetic frame into buffer
        #[cfg(not(target_os = "linux"))]
        {
            let frame = self.generate_synthetic_frame();
            self.buf.extend_from_slice(&frame);
            // Prevent buffer from growing unbounded (same guard as Linux path)
            if self.buf.len() > MAX_FRAME_SIZE * 4 {
                let drain_to = self.buf.len() - MAX_FRAME_SIZE * 2;
                self.buf.drain(..drain_to);
            }
        }

        // Try to parse a frame from the buffer
        match self.try_parse_from_buf() {
            Some(Ok(frame)) => {
                // Check sequence continuity
                if self.last_sequence > 0
                    && frame.sequence != self.last_sequence + 1
                    && frame.sequence != 0
                {
                    // Sequence gap — not fatal, but note it
                    // Could log: "sequence gap: {} -> {}", self.last_sequence, frame.sequence
                }
                self.last_sequence = frame.sequence;

                let samples: Vec<SensorSample> = frame
                    .features
                    .into_iter()
                    .enumerate()
                    .map(|(ch, value)| SensorSample {
                        timestamp_us: frame.timestamp_us,
                        channel: ch as u16,
                        value,
                        quality: SensorSample::QUALITY_VALID,
                    })
                    .collect();

                Ok(samples)
            }
            Some(Err(e)) => Err(e),
            None => {
                // No complete frame yet — return timeout samples
                let ts = sensor::now_us();
                let samples: Vec<SensorSample> = (0..self.expected_channels)
                    .map(|ch| SensorSample {
                        timestamp_us: ts,
                        channel: ch,
                        value: 0.0,
                        quality: SensorSample::QUALITY_TIMEOUT,
                    })
                    .collect();
                Ok(samples)
            }
        }
    }

    fn init(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            self.open_uart()?;
        }

        self.buf.clear();
        self.last_sequence = 0;
        self.read_count = 0;
        self.synth_sequence = 0;
        self.healthy = true;
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), SensorError> {
        #[cfg(target_os = "linux")]
        {
            self.close_uart();
        }

        self.buf.clear();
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
    fn test_crc16_ccitt() {
        // Known test vector: "123456789" -> CRC = 0x29B1
        let data = b"123456789";
        let crc = crc16_ccitt(data);
        assert_eq!(crc, 0x29B1, "CRC-16/CCITT of '123456789' should be 0x29B1, got 0x{:04x}", crc);
    }

    #[test]
    fn test_crc16_empty() {
        let crc = crc16_ccitt(&[]);
        assert_eq!(crc, 0xFFFF); // Initial value
    }

    #[test]
    fn test_frame_parse_roundtrip() {
        let mut driver = UartCoprocessorDriver::new(4);
        driver.init().unwrap();

        // Generate a synthetic frame
        let frame_data = driver.generate_synthetic_frame();

        // Parse it
        let parsed = UartCoprocessorDriver::parse_frame(&frame_data).unwrap();
        assert_eq!(parsed.channel_count, 4);
        assert_eq!(parsed.features.len(), 4);
        assert_eq!(parsed.sequence, 1); // First frame (1-based)

        for &v in &parsed.features {
            assert!(v >= -1.0 && v <= 1.0, "feature {} out of [-1,1]", v);
        }
    }

    #[test]
    fn test_frame_bad_magic() {
        let data = vec![0xDE, 0xAD, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00];
        assert!(UartCoprocessorDriver::parse_frame(&data).is_err());
    }

    #[test]
    fn test_frame_bad_crc() {
        let mut driver = UartCoprocessorDriver::new(2);
        driver.init().unwrap();
        let mut frame = driver.generate_synthetic_frame();
        // Corrupt the last byte (CRC)
        let len = frame.len();
        frame[len - 1] ^= 0xFF;
        assert!(UartCoprocessorDriver::parse_frame(&frame).is_err());
    }

    #[test]
    fn test_frame_too_short() {
        let data = vec![0xCF, 0x01, 0x00]; // Way too short
        assert!(UartCoprocessorDriver::parse_frame(&data).is_err());
    }

    #[test]
    fn test_read_synthetic() {
        let mut driver = UartCoprocessorDriver::new(4);
        driver.init().unwrap();
        assert!(driver.is_healthy());

        for _ in 0..20 {
            let samples = driver.read().unwrap();
            assert_eq!(samples.len(), 4);
            for s in &samples {
                assert!(s.value >= -1.0 && s.value <= 1.0,
                    "ch{} value {} out of [-1,1]", s.channel, s.value);
                assert_eq!(s.quality, SensorSample::QUALITY_VALID);
            }
        }

        driver.shutdown().unwrap();
    }

    #[test]
    fn test_sequence_counting() {
        let mut driver = UartCoprocessorDriver::new(2);
        driver.init().unwrap();

        // Read multiple frames and check sequence advances
        for i in 0..5 {
            let _ = driver.read().unwrap();
            assert_eq!(driver.last_sequence, i + 1,
                "sequence should be {}, got {}", i + 1, driver.last_sequence);
        }
    }

    #[test]
    fn test_frame_resync() {
        let mut driver = UartCoprocessorDriver::new(2);
        driver.init().unwrap();

        // Inject garbage before a valid frame
        let garbage = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x01, 0x02];
        driver.buf.extend_from_slice(&garbage);

        // Generate and append a valid frame
        let frame = driver.generate_synthetic_frame();
        driver.buf.extend_from_slice(&frame);

        // Should find and parse the valid frame (skipping garbage)
        let result = driver.try_parse_from_buf();
        assert!(result.is_some());
        assert!(result.unwrap().is_ok());
    }

    #[test]
    fn test_read_before_init() {
        let mut driver = UartCoprocessorDriver::new(4);
        assert!(driver.read().is_err());
    }

    #[test]
    fn test_builder_pattern() {
        let driver = UartCoprocessorDriver::new(8)
            .with_uart_path("/dev/ttyUSB0")
            .with_baud_rate(230400);
        assert_eq!(driver.uart_path, "/dev/ttyUSB0");
        assert_eq!(driver.baud_rate, 230400);
        assert_eq!(driver.expected_channels, 8);
    }
}
