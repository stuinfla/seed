//! TOML-like sensor configuration stored as JSON (no toml crate dep).
//!
//! Covers all sensor, actuator, coprocessor, anti-spoofing, normalization,
//! drift detection, and reflex-arc configuration for ADR-041.
//!
//! Config file path:
//!   - Seed mode: `/var/lib/cognitum/sensor-config.json`
//!   - Virtual mode: `./virtual-seed/sensor-config.json`
//!
//! All types are Serialize + Deserialize so we can round-trip through JSON.

use serde::{Deserialize, Serialize};
use std::path::Path;

// ── Top-level config ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorConfig {
    pub enabled: bool,
    /// Sensor window length in milliseconds.
    pub window_ms: u32,
    /// Overlap fraction [0.0, 1.0) between consecutive windows.
    pub window_overlap: f32,
    /// Store dimension: 0 = adaptive (inferred from feature count),
    /// 8 = default, 16 = high fidelity.
    pub store_dimension: u16,
    /// Hyperdimensional hash width in bits.
    pub hd_hash_bits: u32,
    /// Hamming-distance gate threshold for HD anomaly detection.
    pub hd_gate_threshold: u32,
    /// Target reflex-arc evaluation rate in Hz.
    pub reflex_hz: u32,

    pub anti_spoofing: AntiSpoofingConfig,
    pub normalization: NormalizationConfig,
    pub features: FeatureConfig,
    pub drift: DriftConfig,

    pub gpio_sensors: Vec<GpioSensorConfig>,
    pub i2c_sensors: Vec<I2cSensorConfig>,
    pub spi_sensors: Vec<SpiSensorConfig>,
    pub coprocessor: CoprocessorConfig,

    pub actuators: ActuatorSectionConfig,
    pub reflex_rules: Vec<ReflexRuleConfig>,
}

// ── Sub-configs ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntiSpoofingConfig {
    pub enabled: bool,
    /// Minimum Shannon entropy in bits per window.
    pub min_entropy_bits: f32,
    /// Consecutive low-entropy windows before action.
    pub streak_threshold: u8,
    /// Action on detection: "suppress", "warn", "alarm".
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizationConfig {
    /// Method: "none", "minmax", "ema_zscore".
    pub method: String,
    /// EMA smoothing factor (only for ema_zscore).
    pub ema_alpha: f64,
    /// Samples before normalization engages.
    pub warmup_samples: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureConfig {
    /// Basic features: RMS, peak-to-peak, zero-crossing rate.
    pub basic: bool,
    /// Spectral features: FFT magnitude bins.
    pub spectral: bool,
    /// Temporal features: first-order deltas.
    pub temporal: bool,
    /// Cross-channel correlation matrix (upper triangle).
    pub cross_channel: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftConfig {
    /// Page-Hinkley lambda (sensitivity).
    pub page_hinkley_lambda: f64,
    /// Page-Hinkley delta (minimum detectable change).
    pub page_hinkley_delta: f64,
    /// ADWIN confidence level.
    pub adwin_confidence: f64,
    /// Echo-state network reservoir size.
    pub reservoir_size: usize,
    /// Reservoir spectral radius.
    pub reservoir_spectral_radius: f32,
    /// Reservoir RLS forgetting factor.
    pub reservoir_rls_lambda: f32,
}

// ── Sensor configs ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpioSensorConfig {
    pub name: String,
    pub pin: u8,
    /// Edge trigger: "rising", "falling", "both".
    pub edge: String,
    /// Debounce interval in milliseconds.
    pub debounce_ms: u32,
    /// Invert the logic level.
    pub invert: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct I2cSensorConfig {
    pub name: String,
    /// Driver identifier: "ads1115", "bme280", etc.
    pub driver: String,
    pub bus: u8,
    /// 7-bit I2C address (decimal).
    pub address: u8,
    pub channels: Vec<I2cChannelConfig>,
    /// Target sample rate in Hz.
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct I2cChannelConfig {
    /// Channel index on the device.
    pub ch: u8,
    /// Human-readable channel name.
    pub name: String,
    /// Scale factor applied after raw read.
    pub scale: f64,
    /// Offset applied after scaling.
    pub offset: f64,
    /// Unit label for display.
    pub unit: String,
    /// Physical minimum (for normalization bounds).
    pub physical_min: Option<f32>,
    /// Physical maximum (for normalization bounds).
    pub physical_max: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpiSensorConfig {
    pub name: String,
    /// Driver identifier: "mcp3008", etc.
    pub driver: String,
    pub bus: u8,
    /// Chip-select pin.
    pub cs: u8,
    /// Active channel indices.
    pub channels: Vec<u8>,
    /// SPI clock frequency in Hz.
    pub clock_hz: u32,
}

// ── Coprocessor config ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoprocessorConfig {
    pub enabled: bool,
    /// Serial device path (e.g. "/dev/ttyACM0").
    pub device: String,
    /// Baud rate.
    pub baud: u32,
    /// Frame timeout in milliseconds.
    pub frame_timeout_ms: u32,
    /// Expected number of channels from coprocessor.
    pub expected_channels: u8,
    /// Expected window length in milliseconds.
    pub expected_window_ms: u16,
}

// ── Actuator configs ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActuatorSectionConfig {
    pub enabled: bool,
    pub relays: Vec<RelayConfig>,
    pub pwm: Vec<PwmConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayConfig {
    pub name: String,
    pub pin: u8,
    /// true = GPIO HIGH activates relay.
    pub active_high: bool,
    /// Initial state on boot.
    pub default_state: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PwmConfig {
    pub name: String,
    /// Hardware PWM channel index.
    pub channel: u8,
    /// PWM frequency in Hz.
    pub frequency_hz: u32,
    /// Default duty cycle [0.0, 1.0].
    pub default_duty: f32,
}

// ── Reflex rule config ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflexRuleConfig {
    pub name: String,
    /// Trigger source: "fragility", "drift", "hd_distance", "entropy".
    pub trigger_type: String,
    /// Trigger threshold (meaning depends on trigger_type).
    pub threshold: f64,
    /// Action type: "relay", "pwm", "suppress".
    pub action_type: String,
    /// Name of actuator to fire (must match a relay or pwm name).
    pub actuator_name: String,
    /// Minimum interval between firings in milliseconds.
    pub cooldown_ms: u64,
    /// PWM duty cycle override (only for action_type="pwm").
    pub duty: Option<f32>,
}

// ── Implementation ──────────────────────────────────────────────────

impl SensorConfig {
    /// Load config from a JSON file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let data = std::fs::read(path)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        serde_json::from_slice(&data)
            .map_err(|e| format!("parse {}: {e}", path.display()))
    }

    /// Save config to a JSON file (pretty-printed for human editing).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("serialize: {e}"))?;
        std::fs::write(path, &json)
            .map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// Total number of sensor channels across all configured sensors.
    pub fn total_channels(&self) -> usize {
        let gpio = self.gpio_sensors.len();
        let i2c: usize = self.i2c_sensors.iter()
            .map(|s| s.channels.len())
            .sum();
        let spi: usize = self.spi_sensors.iter()
            .map(|s| s.channels.len())
            .sum();
        let coproc = if self.coprocessor.enabled {
            self.coprocessor.expected_channels as usize
        } else {
            0
        };
        gpio + i2c + spi + coproc
    }

    /// Default config for synthetic/demo mode.
    ///
    /// Sets up:
    /// - 3 synthetic GPIO sensors (reed switch, PIR, vibration)
    /// - 1 synthetic I2C ADS1115 ADC (4 channels)
    /// - 1 synthetic BME280 (3 channels: temp, humidity, pressure)
    /// - 2 relay actuators (fragility-cutoff, alarm)
    /// - 1 PWM actuator (indicator brightness)
    /// - 3 reflex rules
    pub fn default_synthetic() -> Self {
        Self {
            enabled: true,
            window_ms: 100,
            window_overlap: 0.5,
            store_dimension: 8,
            hd_hash_bits: 1024,
            hd_gate_threshold: 128,
            reflex_hz: 10,

            anti_spoofing: AntiSpoofingConfig {
                enabled: true,
                min_entropy_bits: 0.5,
                streak_threshold: 3,
                action: "warn".into(),
            },

            normalization: NormalizationConfig {
                method: "ema_zscore".into(),
                ema_alpha: 0.1,
                warmup_samples: 50,
            },

            features: FeatureConfig {
                basic: true,
                spectral: false,
                temporal: true,
                cross_channel: false,
            },

            drift: DriftConfig {
                page_hinkley_lambda: 50.0,
                page_hinkley_delta: 0.005,
                adwin_confidence: 0.002,
                reservoir_size: 100,
                reservoir_spectral_radius: 0.9,
                reservoir_rls_lambda: 0.999,
            },

            gpio_sensors: vec![
                GpioSensorConfig {
                    name: "reed-switch".into(),
                    pin: 5,
                    edge: "both".into(),
                    debounce_ms: 50,
                    invert: false,
                },
                GpioSensorConfig {
                    name: "pir-motion".into(),
                    pin: 6,
                    edge: "rising".into(),
                    debounce_ms: 200,
                    invert: false,
                },
                GpioSensorConfig {
                    name: "vibration".into(),
                    pin: 13,
                    edge: "both".into(),
                    debounce_ms: 10,
                    invert: false,
                },
            ],

            i2c_sensors: vec![
                I2cSensorConfig {
                    name: "adc-main".into(),
                    driver: "ads1115".into(),
                    bus: 1,
                    address: 0x48,
                    channels: vec![
                        I2cChannelConfig {
                            ch: 0,
                            name: "current-sense".into(),
                            scale: 0.0001875,
                            offset: 0.0,
                            unit: "A".into(),
                            physical_min: Some(-5.0),
                            physical_max: Some(5.0),
                        },
                        I2cChannelConfig {
                            ch: 1,
                            name: "voltage-monitor".into(),
                            scale: 0.0001875,
                            offset: 0.0,
                            unit: "V".into(),
                            physical_min: Some(0.0),
                            physical_max: Some(5.0),
                        },
                        I2cChannelConfig {
                            ch: 2,
                            name: "light-level".into(),
                            scale: 0.0001875,
                            offset: 0.0,
                            unit: "lux".into(),
                            physical_min: Some(0.0),
                            physical_max: Some(10000.0),
                        },
                        I2cChannelConfig {
                            ch: 3,
                            name: "soil-moisture".into(),
                            scale: 0.0001875,
                            offset: 0.0,
                            unit: "%".into(),
                            physical_min: Some(0.0),
                            physical_max: Some(100.0),
                        },
                    ],
                    sample_rate: 128,
                },
                I2cSensorConfig {
                    name: "env-sensor".into(),
                    driver: "bme280".into(),
                    bus: 1,
                    address: 0x76,
                    channels: vec![
                        I2cChannelConfig {
                            ch: 0,
                            name: "temperature".into(),
                            scale: 0.01,
                            offset: 0.0,
                            unit: "C".into(),
                            physical_min: Some(-40.0),
                            physical_max: Some(85.0),
                        },
                        I2cChannelConfig {
                            ch: 1,
                            name: "humidity".into(),
                            scale: 0.01,
                            offset: 0.0,
                            unit: "%RH".into(),
                            physical_min: Some(0.0),
                            physical_max: Some(100.0),
                        },
                        I2cChannelConfig {
                            ch: 2,
                            name: "pressure".into(),
                            scale: 0.01,
                            offset: 0.0,
                            unit: "hPa".into(),
                            physical_min: Some(300.0),
                            physical_max: Some(1100.0),
                        },
                    ],
                    sample_rate: 10,
                },
            ],

            spi_sensors: Vec::new(),

            coprocessor: CoprocessorConfig {
                enabled: false,
                device: "/dev/ttyACM0".into(),
                baud: 115200,
                frame_timeout_ms: 100,
                expected_channels: 0,
                expected_window_ms: 100,
            },

            actuators: ActuatorSectionConfig {
                enabled: true,
                relays: vec![
                    RelayConfig {
                        name: "fragility-cutoff".into(),
                        pin: 17,
                        active_high: true,
                        default_state: false,
                    },
                    RelayConfig {
                        name: "alarm".into(),
                        pin: 27,
                        active_high: true,
                        default_state: false,
                    },
                ],
                pwm: vec![
                    PwmConfig {
                        name: "indicator-brightness".into(),
                        channel: 0,
                        frequency_hz: 1000,
                        default_duty: 0.0,
                    },
                ],
            },

            reflex_rules: vec![
                ReflexRuleConfig {
                    name: "fragility_alarm".into(),
                    trigger_type: "fragility".into(),
                    threshold: 0.3,
                    action_type: "relay".into(),
                    actuator_name: "alarm".into(),
                    cooldown_ms: 5000,
                    duty: None,
                },
                ReflexRuleConfig {
                    name: "drift_cutoff".into(),
                    trigger_type: "drift".into(),
                    threshold: 1.0,
                    action_type: "relay".into(),
                    actuator_name: "fragility-cutoff".into(),
                    cooldown_ms: 10000,
                    duty: None,
                },
                ReflexRuleConfig {
                    name: "hd_anomaly_indicator".into(),
                    trigger_type: "hd_distance".into(),
                    threshold: 200.0,
                    action_type: "pwm".into(),
                    actuator_name: "indicator-brightness".into(),
                    cooldown_ms: 1000,
                    duty: Some(0.8),
                },
            ],
        }
    }

    /// Default config for a standard Pi GPIO deployment.
    ///
    /// Same sensors as synthetic but with spectral features enabled
    /// and coprocessor ready for external ADC boards.
    #[allow(dead_code)] // Used when deploying with real GPIO sensor hardware
    pub fn default_gpio() -> Self {
        let mut cfg = Self::default_synthetic();
        cfg.features.spectral = true;
        cfg.features.cross_channel = true;
        cfg.store_dimension = 16;
        cfg.anti_spoofing.action = "alarm".into();
        cfg.coprocessor.enabled = false;
        cfg
    }
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self::default_synthetic()
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_synthetic_roundtrip() {
        let config = SensorConfig::default_synthetic();
        let json = serde_json::to_vec_pretty(&config).unwrap();
        let parsed: SensorConfig = serde_json::from_slice(&json).unwrap();
        assert_eq!(parsed.enabled, true);
        assert_eq!(parsed.window_ms, 100);
        assert_eq!(parsed.window_overlap, 0.5);
        assert_eq!(parsed.store_dimension, 8);
        assert_eq!(parsed.hd_hash_bits, 1024);
        assert_eq!(parsed.hd_gate_threshold, 128);
        assert_eq!(parsed.reflex_hz, 10);
    }

    #[test]
    fn test_total_channels() {
        let config = SensorConfig::default_synthetic();
        // 3 GPIO + 4 ADS1115 channels + 3 BME280 channels + 0 SPI + 0 coproc = 10
        assert_eq!(config.total_channels(), 10);
    }

    #[test]
    fn test_total_channels_with_coprocessor() {
        let mut config = SensorConfig::default_synthetic();
        config.coprocessor.enabled = true;
        config.coprocessor.expected_channels = 6;
        // 10 + 6 = 16
        assert_eq!(config.total_channels(), 16);
    }

    #[test]
    fn test_gpio_sensors() {
        let config = SensorConfig::default_synthetic();
        assert_eq!(config.gpio_sensors.len(), 3);
        assert_eq!(config.gpio_sensors[0].name, "reed-switch");
        assert_eq!(config.gpio_sensors[0].pin, 5);
        assert_eq!(config.gpio_sensors[1].name, "pir-motion");
        assert_eq!(config.gpio_sensors[2].name, "vibration");
    }

    #[test]
    fn test_i2c_sensors() {
        let config = SensorConfig::default_synthetic();
        assert_eq!(config.i2c_sensors.len(), 2);
        assert_eq!(config.i2c_sensors[0].name, "adc-main");
        assert_eq!(config.i2c_sensors[0].driver, "ads1115");
        assert_eq!(config.i2c_sensors[0].channels.len(), 4);
        assert_eq!(config.i2c_sensors[1].name, "env-sensor");
        assert_eq!(config.i2c_sensors[1].driver, "bme280");
        assert_eq!(config.i2c_sensors[1].channels.len(), 3);
    }

    #[test]
    fn test_actuators() {
        let config = SensorConfig::default_synthetic();
        assert!(config.actuators.enabled);
        assert_eq!(config.actuators.relays.len(), 2);
        assert_eq!(config.actuators.relays[0].name, "fragility-cutoff");
        assert_eq!(config.actuators.relays[0].pin, 17);
        assert_eq!(config.actuators.relays[1].name, "alarm");
        assert_eq!(config.actuators.relays[1].pin, 27);
        assert_eq!(config.actuators.pwm.len(), 1);
        assert_eq!(config.actuators.pwm[0].name, "indicator-brightness");
    }

    #[test]
    fn test_reflex_rules() {
        let config = SensorConfig::default_synthetic();
        assert_eq!(config.reflex_rules.len(), 3);
        assert_eq!(config.reflex_rules[0].name, "fragility_alarm");
        assert_eq!(config.reflex_rules[0].trigger_type, "fragility");
        assert_eq!(config.reflex_rules[1].name, "drift_cutoff");
        assert_eq!(config.reflex_rules[2].name, "hd_anomaly_indicator");
        assert_eq!(config.reflex_rules[2].duty, Some(0.8));
    }

    #[test]
    fn test_anti_spoofing_config() {
        let config = SensorConfig::default_synthetic();
        assert!(config.anti_spoofing.enabled);
        assert_eq!(config.anti_spoofing.min_entropy_bits, 0.5);
        assert_eq!(config.anti_spoofing.streak_threshold, 3);
        assert_eq!(config.anti_spoofing.action, "warn");
    }

    #[test]
    fn test_drift_config() {
        let config = SensorConfig::default_synthetic();
        assert_eq!(config.drift.page_hinkley_lambda, 50.0);
        assert_eq!(config.drift.reservoir_size, 100);
        assert_eq!(config.drift.reservoir_spectral_radius, 0.9);
    }

    #[test]
    fn test_default_gpio_differs() {
        let gpio = SensorConfig::default_gpio();
        assert!(gpio.features.spectral);
        assert!(gpio.features.cross_channel);
        assert_eq!(gpio.store_dimension, 16);
        assert_eq!(gpio.anti_spoofing.action, "alarm");
    }

    #[test]
    fn test_save_and_load() {
        let config = SensorConfig::default_synthetic();
        let dir = std::env::temp_dir().join("cognitum-sensor-config-test");
        let path = dir.join("sensor-config.json");
        config.save(&path).unwrap();
        let loaded = SensorConfig::load(&path).unwrap();
        assert_eq!(loaded.window_ms, config.window_ms);
        assert_eq!(loaded.gpio_sensors.len(), config.gpio_sensors.len());
        assert_eq!(loaded.reflex_rules.len(), config.reflex_rules.len());
        // Cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_nonexistent_file() {
        let result = SensorConfig::load(std::path::Path::new("/tmp/nonexistent-sensor-config.json"));
        assert!(result.is_err());
    }

    #[test]
    fn test_empty_config_channels() {
        let config = SensorConfig {
            enabled: false,
            window_ms: 100,
            window_overlap: 0.5,
            store_dimension: 8,
            hd_hash_bits: 1024,
            hd_gate_threshold: 128,
            reflex_hz: 10,
            anti_spoofing: AntiSpoofingConfig {
                enabled: false,
                min_entropy_bits: 0.5,
                streak_threshold: 3,
                action: "suppress".into(),
            },
            normalization: NormalizationConfig {
                method: "none".into(),
                ema_alpha: 0.1,
                warmup_samples: 0,
            },
            features: FeatureConfig {
                basic: true,
                spectral: false,
                temporal: false,
                cross_channel: false,
            },
            drift: DriftConfig {
                page_hinkley_lambda: 50.0,
                page_hinkley_delta: 0.005,
                adwin_confidence: 0.002,
                reservoir_size: 50,
                reservoir_spectral_radius: 0.9,
                reservoir_rls_lambda: 0.999,
            },
            gpio_sensors: Vec::new(),
            i2c_sensors: Vec::new(),
            spi_sensors: Vec::new(),
            coprocessor: CoprocessorConfig {
                enabled: false,
                device: String::new(),
                baud: 0,
                frame_timeout_ms: 0,
                expected_channels: 0,
                expected_window_ms: 0,
            },
            actuators: ActuatorSectionConfig {
                enabled: false,
                relays: Vec::new(),
                pwm: Vec::new(),
            },
            reflex_rules: Vec::new(),
        };
        assert_eq!(config.total_channels(), 0);
    }
}
