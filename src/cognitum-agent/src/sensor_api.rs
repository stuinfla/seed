//! API handlers for the 17 sensor/actuator endpoints (ADR-041).
//!
//! All endpoints are under `/api/v1/sensor/`. Thread-safe access to the
//! sensor subsystem state is via `SensorState` (behind `Arc`).
//!
//! These handlers follow the same pattern as `api.rs`: read from mutex,
//! serialize to JSON, return `Response::json_ok` or `Response::error`.

use crate::http::{Request, Response};
use crate::sensor_config::SensorConfig;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

// ── State types ─────────────────────────────────────────────────────

/// Extended state for the sensor subsystem.
///
/// Created alongside `DeviceState` when sensor mode is enabled.
/// All fields are behind locks for thread-safe handler access.
pub struct SensorState {
    /// Active sensor configuration.
    pub config: Mutex<SensorConfig>,
    /// Latest per-sensor readings (one entry per configured sensor).
    pub latest_readings: Mutex<Vec<LatestReading>>,
    /// Latest embedding produced by the feature pipeline.
    pub latest_embedding: Mutex<Option<LatestEmbedding>>,
    /// Drift detector bank status.
    pub drift_status: Mutex<DriftBankStatus>,
    /// Drift detection history (ring buffer of recent events).
    pub drift_history: Mutex<VecDeque<DriftEvent>>,
    /// Actuator runtime state.
    pub actuator_states: Mutex<Vec<ActuatorRuntimeState>>,
    /// Active reflex rules with runtime cooldown tracking.
    pub reflex_rules: Mutex<Vec<ReflexRuleState>>,
    /// Coprocessor link status.
    pub coprocessor_status: Mutex<CoprocessorRuntimeStatus>,
    /// Coprocessor latest frame.
    pub coprocessor_latest: Mutex<Option<CoprocessorFrame>>,
    /// Overall sensor subsystem health flag.
    pub sensor_healthy: AtomicBool,
}

impl SensorState {
    /// Create a new sensor state from a config, with all runtime
    /// fields initialized to safe defaults.
    pub fn new(config: SensorConfig) -> Self {
        let actuator_states = {
            let mut states = Vec::new();
            for r in &config.actuators.relays {
                states.push(ActuatorRuntimeState {
                    name: r.name.clone(),
                    kind: "relay".into(),
                    current_state: r.default_state,
                    duty: None,
                    fire_count: 0,
                    last_fired_us: 0,
                });
            }
            for p in &config.actuators.pwm {
                states.push(ActuatorRuntimeState {
                    name: p.name.clone(),
                    kind: "pwm".into(),
                    current_state: false,
                    duty: Some(p.default_duty),
                    fire_count: 0,
                    last_fired_us: 0,
                });
            }
            states
        };

        let reflex_rules = config.reflex_rules.iter().map(|r| {
            ReflexRuleState {
                name: r.name.clone(),
                trigger_type: r.trigger_type.clone(),
                threshold: r.threshold,
                action_type: r.action_type.clone(),
                actuator_name: r.actuator_name.clone(),
                cooldown_ms: r.cooldown_ms,
                duty: r.duty,
                fire_count: 0,
                last_fired_us: 0,
                enabled: true,
            }
        }).collect();

        Self {
            config: Mutex::new(config),
            latest_readings: Mutex::new(Vec::new()),
            latest_embedding: Mutex::new(None),
            drift_status: Mutex::new(DriftBankStatus {
                detectors_active: 0,
                detections_total: 0,
                current_drift_score: 0.0,
                last_detection_us: 0,
            }),
            drift_history: Mutex::new(VecDeque::new()),
            actuator_states: Mutex::new(actuator_states),
            reflex_rules: Mutex::new(reflex_rules),
            coprocessor_status: Mutex::new(CoprocessorRuntimeStatus {
                connected: false,
                device: String::new(),
                frames_received: 0,
                frames_dropped: 0,
                last_frame_us: 0,
                error: None,
            }),
            coprocessor_latest: Mutex::new(None),
            sensor_healthy: AtomicBool::new(true),
        }
    }
}

// ── Data types ──────────────────────────────────────────────────────

/// Latest embedding produced by the sensor feature pipeline.
#[derive(Debug, Clone, Serialize)]
pub struct LatestEmbedding {
    /// The embedding vector.
    pub vector: Vec<f32>,
    /// Monotonic timestamp in microseconds.
    pub timestamp_us: u64,
    /// Hamming distance from HD baseline.
    pub hd_distance: u32,
    /// Whether the HD gate passed (distance < threshold).
    pub gate_passed: bool,
}

/// Latest readings from a single sensor.
#[derive(Debug, Clone, Serialize)]
pub struct LatestReading {
    /// Sensor name (matches config).
    pub name: String,
    /// Per-channel readings.
    pub channels: Vec<ChannelReading>,
    /// Monotonic timestamp in microseconds.
    pub timestamp_us: u64,
    /// Whether the sensor is responding normally.
    pub healthy: bool,
}

/// A single channel reading within a sensor.
#[derive(Debug, Clone, Serialize)]
pub struct ChannelReading {
    /// Channel name.
    pub name: String,
    /// Normalized value [-1.0, 1.0].
    pub value: f32,
    /// Raw pre-normalization value.
    pub raw_value: f32,
    /// Quality flag: 0=valid, 1=saturated, 2=timeout, 3=error.
    pub quality: u8,
}

/// Drift detector bank status.
#[derive(Debug, Clone, Serialize)]
pub struct DriftBankStatus {
    /// Number of active drift detectors.
    pub detectors_active: u32,
    /// Total drift detections since boot.
    pub detections_total: u64,
    /// Current aggregate drift score [0.0 = stable, >1.0 = drifting].
    pub current_drift_score: f64,
    /// Timestamp of most recent detection.
    pub last_detection_us: u64,
}

/// A single drift detection event.
#[derive(Debug, Clone, Serialize)]
pub struct DriftEvent {
    /// Timestamp of detection.
    pub timestamp_us: u64,
    /// Detector type: "page_hinkley", "adwin", "reservoir".
    pub detector: String,
    /// Channel that triggered the detection.
    pub channel_name: String,
    /// Severity score.
    pub severity: f64,
    /// Description.
    pub message: String,
}

/// Runtime state of a single actuator (relay or PWM).
#[derive(Debug, Clone, Serialize)]
pub struct ActuatorRuntimeState {
    pub name: String,
    /// "relay" or "pwm".
    pub kind: String,
    /// Current on/off state (relay) or active state (pwm).
    pub current_state: bool,
    /// Current duty cycle (PWM only).
    pub duty: Option<f32>,
    /// Number of times this actuator has been fired.
    pub fire_count: u64,
    /// Timestamp of last fire.
    pub last_fired_us: u64,
}

/// Runtime state of a reflex rule.
#[derive(Debug, Clone, Serialize)]
pub struct ReflexRuleState {
    pub name: String,
    pub trigger_type: String,
    pub threshold: f64,
    pub action_type: String,
    pub actuator_name: String,
    pub cooldown_ms: u64,
    pub duty: Option<f32>,
    pub fire_count: u64,
    pub last_fired_us: u64,
    pub enabled: bool,
}

/// Coprocessor link runtime status.
#[derive(Debug, Clone, Serialize)]
pub struct CoprocessorRuntimeStatus {
    pub connected: bool,
    pub device: String,
    pub frames_received: u64,
    pub frames_dropped: u64,
    pub last_frame_us: u64,
    pub error: Option<String>,
}

/// A single coprocessor data frame.
#[derive(Debug, Clone, Serialize)]
pub struct CoprocessorFrame {
    pub timestamp_us: u64,
    pub channels: Vec<f32>,
    pub window_ms: u16,
    pub frame_index: u64,
}

// ── Route dispatch ──────────────────────────────────────────────────

/// Dispatch sensor API requests. Called from the main `api::dispatch`
/// for paths under `/api/v1/sensor/`.
///
/// Returns `None` if the path does not match a sensor endpoint,
/// allowing the caller to fall through to 404.
pub fn dispatch_sensor(req: &Request, path: &str, state: &SensorState, paired: bool) -> Option<Response> {
    match (req.method.as_str(), path) {
        // GPIO
        ("GET", "/api/v1/sensor/gpio/pins") => Some(handle_gpio_pins(state)),

        // Sensors
        ("GET", "/api/v1/sensor/list") => Some(handle_sensors_list(state)),
        ("GET", p) if p.starts_with("/api/v1/sensor/latest/") => {
            let name = p.strip_prefix("/api/v1/sensor/latest/")?;
            Some(handle_sensor_latest(name, state))
        }
        ("GET", "/api/v1/sensor/stream") => Some(handle_sensors_stream(state)),
        ("GET", "/api/v1/sensor/store/status") => Some(handle_sensor_store_status(state)),

        // Embedding
        ("GET", "/api/v1/sensor/embedding/latest") => Some(handle_embedding_latest(state)),
        ("GET", "/api/v1/sensor/embedding/config") => Some(handle_embedding_config(state)),
        ("PUT", "/api/v1/sensor/embedding/config") => {
            if !paired { return Some(Response::json(403, &serde_json::json!({"error": "not paired"}))); }
            Some(handle_embedding_config_update(req, state))
        }

        // Drift
        ("GET", "/api/v1/sensor/drift/status") => Some(handle_drift_status(state)),
        ("GET", "/api/v1/sensor/drift/history") => Some(handle_drift_history(state)),

        // Actuators
        ("GET", "/api/v1/sensor/actuators") => Some(handle_actuators_list(state)),
        ("POST", p) if p.starts_with("/api/v1/sensor/actuator/fire/") => {
            if !paired { return Some(Response::json(403, &serde_json::json!({"error": "not paired — actuator control requires pairing"}))); }
            let name = p.strip_prefix("/api/v1/sensor/actuator/fire/")?;
            Some(handle_actuator_fire(name, state))
        }

        // Reflex
        ("GET", "/api/v1/sensor/reflex/rules") => Some(handle_reflex_rules(state)),
        ("PUT", "/api/v1/sensor/reflex/rules") => {
            if !paired { return Some(Response::json(403, &serde_json::json!({"error": "not paired"}))); }
            Some(handle_reflex_rules_update(req, state))
        }

        // Coprocessor
        ("GET", "/api/v1/sensor/coprocessor/status") => Some(handle_coprocessor_status(state)),
        ("GET", "/api/v1/sensor/coprocessor/latest") => Some(handle_coprocessor_latest(state)),

        // Full sensor config
        ("GET", "/api/v1/sensor/config") => Some(handle_sensor_config(state)),

        _ => None,
    }
}

// ── Handlers ────────────────────────────────────────────────────────

/// GET /api/v1/sensor/gpio/pins
///
/// Returns the configured GPIO pin assignments.
fn handle_gpio_pins(state: &SensorState) -> Response {
    let config = state.config.lock().unwrap_or_else(|p| p.into_inner());
    let pins: Vec<serde_json::Value> = config.gpio_sensors.iter().map(|g| {
        serde_json::json!({
            "name": g.name,
            "pin": g.pin,
            "edge": g.edge,
            "debounce_ms": g.debounce_ms,
            "invert": g.invert,
        })
    }).collect();

    // Include actuator pins
    let relay_pins: Vec<serde_json::Value> = config.actuators.relays.iter().map(|r| {
        serde_json::json!({
            "name": r.name,
            "pin": r.pin,
            "type": "relay",
            "active_high": r.active_high,
        })
    }).collect();

    Response::json_ok(&serde_json::json!({
        "sensor_pins": pins,
        "actuator_pins": relay_pins,
        "total_gpio_pins": pins.len() + relay_pins.len(),
    }))
}

/// GET /api/v1/sensor/list
///
/// Returns a summary of all configured sensors and their channel counts.
fn handle_sensors_list(state: &SensorState) -> Response {
    let config = state.config.lock().unwrap_or_else(|p| p.into_inner());
    let healthy = state.sensor_healthy.load(Ordering::Relaxed);

    let mut sensors: Vec<serde_json::Value> = Vec::new();

    for g in &config.gpio_sensors {
        sensors.push(serde_json::json!({
            "name": g.name,
            "type": "gpio",
            "channels": 1,
            "pin": g.pin,
        }));
    }
    for i in &config.i2c_sensors {
        sensors.push(serde_json::json!({
            "name": i.name,
            "type": "i2c",
            "driver": i.driver,
            "channels": i.channels.len(),
            "bus": i.bus,
            "address": format!("0x{:02x}", i.address),
            "sample_rate": i.sample_rate,
        }));
    }
    for s in &config.spi_sensors {
        sensors.push(serde_json::json!({
            "name": s.name,
            "type": "spi",
            "driver": s.driver,
            "channels": s.channels.len(),
            "bus": s.bus,
            "cs": s.cs,
        }));
    }
    if config.coprocessor.enabled {
        sensors.push(serde_json::json!({
            "name": "coprocessor",
            "type": "coprocessor",
            "channels": config.coprocessor.expected_channels,
            "device": config.coprocessor.device,
        }));
    }

    Response::json_ok(&serde_json::json!({
        "sensors": sensors,
        "total_channels": config.total_channels(),
        "enabled": config.enabled,
        "healthy": healthy,
    }))
}

/// GET /api/v1/sensor/latest/{name}
///
/// Returns the latest readings from a specific sensor by name.
fn handle_sensor_latest(name: &str, state: &SensorState) -> Response {
    let readings = state.latest_readings.lock().unwrap_or_else(|p| p.into_inner());
    match readings.iter().find(|r| r.name == name) {
        Some(reading) => Response::json_ok(&serde_json::json!({
            "name": reading.name,
            "channels": reading.channels,
            "timestamp_us": reading.timestamp_us,
            "healthy": reading.healthy,
        })),
        None => Response::error(404, &format!("sensor '{}' not found", name)),
    }
}

/// GET /api/v1/sensor/stream
///
/// Returns the most recent sensor samples from each channel: raw value,
/// quality code (0=good, 1=saturated, 2=timeout, 3=error), and timestamp.
/// Updated at the driver's sample rate (default 10 Hz).
///
/// This is a polling snapshot endpoint (not SSE). Call repeatedly for
/// continuous monitoring.
fn handle_sensors_stream(state: &SensorState) -> Response {
    let readings = state.latest_readings.lock().unwrap_or_else(|p| p.into_inner());
    let config = state.config.lock().unwrap_or_else(|p| p.into_inner());
    let healthy = state.sensor_healthy.load(Ordering::Relaxed);

    let mut samples: Vec<serde_json::Value> = Vec::new();
    for reading in readings.iter() {
        for ch in &reading.channels {
            samples.push(serde_json::json!({
                "sensor": reading.name,
                "channel": ch.name,
                "value": ch.raw_value,
                "normalized": ch.value,
                "quality": ch.quality,
                "quality_label": match ch.quality {
                    0 => "good",
                    1 => "saturated",
                    2 => "timeout",
                    3 => "error",
                    _ => "unknown",
                },
                "timestamp_us": reading.timestamp_us,
            }));
        }
    }

    Response::json_ok(&serde_json::json!({
        "samples": samples,
        "total_channels": config.total_channels(),
        "sample_count": samples.len(),
        "healthy": healthy,
        "sample_rate_hz": 10,
    }))
}

/// GET /api/v1/sensor/store/status
///
/// Returns the sensor subsystem store status (embedding pipeline state).
fn handle_sensor_store_status(state: &SensorState) -> Response {
    let config = state.config.lock().unwrap_or_else(|p| p.into_inner());
    let embedding = state.latest_embedding.lock().unwrap_or_else(|p| p.into_inner());
    let healthy = state.sensor_healthy.load(Ordering::Relaxed);

    Response::json_ok(&serde_json::json!({
        "enabled": config.enabled,
        "healthy": healthy,
        "total_channels": config.total_channels(),
        "store_dimension": config.store_dimension,
        "window_ms": config.window_ms,
        "window_overlap": config.window_overlap,
        "hd_hash_bits": config.hd_hash_bits,
        "hd_gate_threshold": config.hd_gate_threshold,
        "reflex_hz": config.reflex_hz,
        "has_embedding": embedding.is_some(),
        "last_embedding_us": embedding.as_ref().map(|e| e.timestamp_us).unwrap_or(0),
    }))
}

/// GET /api/v1/sensor/embedding/latest
///
/// Returns the latest embedding vector and HD gate result.
fn handle_embedding_latest(state: &SensorState) -> Response {
    let embedding = state.latest_embedding.lock().unwrap_or_else(|p| p.into_inner());
    match embedding.as_ref() {
        Some(e) => Response::json_ok(&serde_json::json!({
            "vector": e.vector,
            "dimension": e.vector.len(),
            "timestamp_us": e.timestamp_us,
            "hd_distance": e.hd_distance,
            "gate_passed": e.gate_passed,
        })),
        None => Response::json_ok(&serde_json::json!({
            "vector": null,
            "dimension": 0,
            "timestamp_us": 0,
            "hd_distance": 0,
            "gate_passed": false,
            "note": "no embedding produced yet",
        })),
    }
}

/// GET /api/v1/sensor/embedding/config
///
/// Returns the current embedding pipeline configuration.
fn handle_embedding_config(state: &SensorState) -> Response {
    let config = state.config.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "store_dimension": config.store_dimension,
        "window_ms": config.window_ms,
        "window_overlap": config.window_overlap,
        "hd_hash_bits": config.hd_hash_bits,
        "hd_gate_threshold": config.hd_gate_threshold,
        "features": {
            "basic": config.features.basic,
            "spectral": config.features.spectral,
            "temporal": config.features.temporal,
            "cross_channel": config.features.cross_channel,
        },
        "normalization": {
            "method": config.normalization.method,
            "ema_alpha": config.normalization.ema_alpha,
            "warmup_samples": config.normalization.warmup_samples,
        },
        "anti_spoofing": {
            "enabled": config.anti_spoofing.enabled,
            "min_entropy_bits": config.anti_spoofing.min_entropy_bits,
            "streak_threshold": config.anti_spoofing.streak_threshold,
            "action": config.anti_spoofing.action,
        },
    }))
}

/// PUT /api/v1/sensor/embedding/config
///
/// Partial update of embedding pipeline configuration.
/// Only the fields present in the JSON body are updated.
fn handle_embedding_config_update(req: &Request, state: &SensorState) -> Response {
    #[derive(Deserialize)]
    struct EmbeddingConfigUpdate {
        store_dimension: Option<u16>,
        window_ms: Option<u32>,
        window_overlap: Option<f32>,
        hd_hash_bits: Option<u32>,
        hd_gate_threshold: Option<u32>,
    }

    let update: EmbeddingConfigUpdate = match serde_json::from_slice(&req.body) {
        Ok(u) => u,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut config = state.config.lock().unwrap_or_else(|p| p.into_inner());

    if let Some(dim) = update.store_dimension {
        if dim == 0 {
            return Response::error(400, "store_dimension must be > 0");
        }
        config.store_dimension = dim;
    }
    if let Some(ms) = update.window_ms {
        if ms == 0 {
            return Response::error(400, "window_ms must be > 0");
        }
        config.window_ms = ms;
    }
    if let Some(overlap) = update.window_overlap {
        if !(0.0..1.0).contains(&overlap) {
            return Response::error(400, "window_overlap must be in [0.0, 1.0)");
        }
        config.window_overlap = overlap;
    }
    if let Some(bits) = update.hd_hash_bits {
        if bits == 0 {
            return Response::error(400, "hd_hash_bits must be > 0");
        }
        config.hd_hash_bits = bits;
    }
    if let Some(threshold) = update.hd_gate_threshold {
        config.hd_gate_threshold = threshold;
    }

    Response::json_ok(&serde_json::json!({
        "updated": true,
        "store_dimension": config.store_dimension,
        "window_ms": config.window_ms,
        "window_overlap": config.window_overlap,
        "hd_hash_bits": config.hd_hash_bits,
        "hd_gate_threshold": config.hd_gate_threshold,
    }))
}

/// GET /api/v1/sensor/drift/status
///
/// Returns the current drift detection status across all channels.
fn handle_drift_status(state: &SensorState) -> Response {
    let status = state.drift_status.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "detectors_active": status.detectors_active,
        "detections_total": status.detections_total,
        "current_drift_score": status.current_drift_score,
        "last_detection_us": status.last_detection_us,
        "drifting": status.current_drift_score > 1.0,
    }))
}

/// GET /api/v1/sensor/drift/history
///
/// Returns recent drift detection events (ring buffer, most recent first).
fn handle_drift_history(state: &SensorState) -> Response {
    let history = state.drift_history.lock().unwrap_or_else(|p| p.into_inner());
    // Return most recent first (history is append-order, so reverse)
    let events: Vec<&DriftEvent> = history.iter().rev().collect();
    Response::json_ok(&serde_json::json!({
        "events": events,
        "count": events.len(),
    }))
}

/// GET /api/v1/sensor/actuators
///
/// Returns the runtime state of all configured actuators.
fn handle_actuators_list(state: &SensorState) -> Response {
    let actuators = state.actuator_states.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "actuators": *actuators,
        "count": actuators.len(),
    }))
}

/// POST /api/v1/sensor/actuator/fire/{name}
///
/// Manually fire an actuator by name. For relays this toggles the state;
/// for PWM this sets duty to the configured default or request-specified value.
/// Minimum interval between manual fire commands (microseconds).
/// 500ms prevents relay damage from rapid toggling.
const MANUAL_FIRE_COOLDOWN_US: u64 = 500_000;

fn handle_actuator_fire(name: &str, state: &SensorState) -> Response {
    let mut actuators = state.actuator_states.lock().unwrap_or_else(|p| p.into_inner());
    let now_us = crate::sensor::now_us();

    match actuators.iter_mut().find(|a| a.name == name) {
        Some(actuator) => {
            // Rate-limit manual fire to protect relay hardware
            if actuator.last_fired_us > 0
                && now_us.saturating_sub(actuator.last_fired_us) < MANUAL_FIRE_COOLDOWN_US
            {
                return Response::json(429, &serde_json::json!({
                    "error": "rate limited",
                    "name": actuator.name,
                    "cooldown_ms": MANUAL_FIRE_COOLDOWN_US / 1000,
                    "retry_after_us": MANUAL_FIRE_COOLDOWN_US
                        .saturating_sub(now_us.saturating_sub(actuator.last_fired_us)),
                }));
            }
            match actuator.kind.as_str() {
                "relay" => {
                    actuator.current_state = !actuator.current_state;
                }
                "pwm" => {
                    actuator.current_state = true;
                    // Keep existing duty or set to 1.0
                    if actuator.duty.is_none() {
                        actuator.duty = Some(1.0);
                    }
                }
                _ => {}
            }
            actuator.fire_count += 1;
            actuator.last_fired_us = now_us;

            Response::json_ok(&serde_json::json!({
                "fired": true,
                "name": actuator.name,
                "kind": actuator.kind,
                "current_state": actuator.current_state,
                "duty": actuator.duty,
                "fire_count": actuator.fire_count,
            }))
        }
        None => Response::error(404, &format!("actuator '{}' not found", name)),
    }
}

/// GET /api/v1/sensor/reflex/rules
///
/// Returns all configured reflex rules with runtime state.
fn handle_reflex_rules(state: &SensorState) -> Response {
    let rules = state.reflex_rules.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "rules": *rules,
        "count": rules.len(),
    }))
}

/// PUT /api/v1/sensor/reflex/rules
///
/// Replace the entire reflex rule set. Existing runtime counters are
/// preserved for rules with matching names.
fn handle_reflex_rules_update(req: &Request, state: &SensorState) -> Response {
    #[derive(Deserialize)]
    struct RulesUpdate {
        rules: Vec<RuleEntry>,
    }

    #[derive(Deserialize)]
    struct RuleEntry {
        name: String,
        trigger_type: String,
        threshold: f64,
        action_type: String,
        actuator_name: String,
        cooldown_ms: u64,
        #[serde(default)]
        duty: Option<f32>,
        #[serde(default = "default_true")]
        enabled: bool,
    }

    fn default_true() -> bool { true }

    let update: RulesUpdate = match serde_json::from_slice(&req.body) {
        Ok(u) => u,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut rules = state.reflex_rules.lock().unwrap_or_else(|p| p.into_inner());

    // Build new rule set, preserving counters for matching names
    let old_rules: std::collections::HashMap<String, (u64, u64)> = rules.iter()
        .map(|r| (r.name.clone(), (r.fire_count, r.last_fired_us)))
        .collect();

    let mut new_rules: Vec<ReflexRuleState> = Vec::with_capacity(update.rules.len());
    for entry in &update.rules {
        let (fire_count, last_fired_us) = old_rules
            .get(&entry.name)
            .copied()
            .unwrap_or((0, 0));

        new_rules.push(ReflexRuleState {
            name: entry.name.clone(),
            trigger_type: entry.trigger_type.clone(),
            threshold: entry.threshold,
            action_type: entry.action_type.clone(),
            actuator_name: entry.actuator_name.clone(),
            cooldown_ms: entry.cooldown_ms,
            duty: entry.duty,
            fire_count,
            last_fired_us,
            enabled: entry.enabled,
        });
    }

    let count = new_rules.len();
    *rules = new_rules;

    // Also update the config's reflex_rules
    drop(rules);
    let mut config = state.config.lock().unwrap_or_else(|p| p.into_inner());
    config.reflex_rules = update.rules.iter().map(|e| {
        crate::sensor_config::ReflexRuleConfig {
            name: e.name.clone(),
            trigger_type: e.trigger_type.clone(),
            threshold: e.threshold,
            action_type: e.action_type.clone(),
            actuator_name: e.actuator_name.clone(),
            cooldown_ms: e.cooldown_ms,
            duty: e.duty,
        }
    }).collect();

    Response::json_ok(&serde_json::json!({
        "updated": true,
        "count": count,
    }))
}

/// GET /api/v1/sensor/coprocessor/status
///
/// Returns the coprocessor serial link status.
fn handle_coprocessor_status(state: &SensorState) -> Response {
    let status = state.coprocessor_status.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "connected": status.connected,
        "device": status.device,
        "frames_received": status.frames_received,
        "frames_dropped": status.frames_dropped,
        "last_frame_us": status.last_frame_us,
        "error": status.error,
    }))
}

/// GET /api/v1/sensor/coprocessor/latest
///
/// Returns the latest data frame from the coprocessor.
fn handle_coprocessor_latest(state: &SensorState) -> Response {
    let frame = state.coprocessor_latest.lock().unwrap_or_else(|p| p.into_inner());
    match frame.as_ref() {
        Some(f) => Response::json_ok(&serde_json::json!({
            "timestamp_us": f.timestamp_us,
            "channels": f.channels,
            "channel_count": f.channels.len(),
            "window_ms": f.window_ms,
            "frame_index": f.frame_index,
        })),
        None => Response::json_ok(&serde_json::json!({
            "timestamp_us": 0,
            "channels": [],
            "channel_count": 0,
            "window_ms": 0,
            "frame_index": 0,
            "note": "no coprocessor frame received yet",
        })),
    }
}

/// GET /api/v1/sensor/config
///
/// Returns the full sensor subsystem configuration: all sensor definitions,
/// actuator definitions, reflex rules, embedding pipeline settings, and
/// anti-spoofing parameters. This is the read-only companion to the
/// per-section PUT endpoints (embedding/config, reflex/rules).
fn handle_sensor_config(state: &SensorState) -> Response {
    let config = state.config.lock().unwrap_or_else(|p| p.into_inner());

    let gpio_sensors: Vec<serde_json::Value> = config.gpio_sensors.iter().map(|g| {
        serde_json::json!({
            "name": g.name,
            "pin": g.pin,
            "edge": g.edge,
            "debounce_ms": g.debounce_ms,
            "invert": g.invert,
        })
    }).collect();

    let i2c_sensors: Vec<serde_json::Value> = config.i2c_sensors.iter().map(|i| {
        serde_json::json!({
            "name": i.name,
            "driver": i.driver,
            "bus": i.bus,
            "address": format!("0x{:02x}", i.address),
            "channels": i.channels,
            "sample_rate": i.sample_rate,
        })
    }).collect();

    let spi_sensors: Vec<serde_json::Value> = config.spi_sensors.iter().map(|s| {
        serde_json::json!({
            "name": s.name,
            "driver": s.driver,
            "bus": s.bus,
            "cs": s.cs,
            "channels": s.channels,
        })
    }).collect();

    let relays: Vec<serde_json::Value> = config.actuators.relays.iter().map(|r| {
        serde_json::json!({
            "name": r.name,
            "pin": r.pin,
            "active_high": r.active_high,
            "default_state": r.default_state,
        })
    }).collect();

    let pwm: Vec<serde_json::Value> = config.actuators.pwm.iter().map(|p| {
        serde_json::json!({
            "name": p.name,
            "channel": p.channel,
            "frequency_hz": p.frequency_hz,
            "default_duty": p.default_duty,
        })
    }).collect();

    let reflex_rules: Vec<serde_json::Value> = config.reflex_rules.iter().map(|r| {
        serde_json::json!({
            "name": r.name,
            "trigger_type": r.trigger_type,
            "threshold": r.threshold,
            "action_type": r.action_type,
            "actuator_name": r.actuator_name,
            "cooldown_ms": r.cooldown_ms,
            "duty": r.duty,
        })
    }).collect();

    Response::json_ok(&serde_json::json!({
        "enabled": config.enabled,
        "total_channels": config.total_channels(),
        "store_dimension": config.store_dimension,
        "window_ms": config.window_ms,
        "window_overlap": config.window_overlap,
        "hd_hash_bits": config.hd_hash_bits,
        "hd_gate_threshold": config.hd_gate_threshold,
        "reflex_hz": config.reflex_hz,
        "gpio_sensors": gpio_sensors,
        "i2c_sensors": i2c_sensors,
        "spi_sensors": spi_sensors,
        "actuators": {
            "relays": relays,
            "pwm": pwm,
        },
        "reflex_rules": reflex_rules,
        "coprocessor": {
            "enabled": config.coprocessor.enabled,
            "device": config.coprocessor.device,
            "baud_rate": config.coprocessor.baud,
            "expected_channels": config.coprocessor.expected_channels,
        },
        "features": {
            "basic": config.features.basic,
            "spectral": config.features.spectral,
            "temporal": config.features.temporal,
            "cross_channel": config.features.cross_channel,
        },
        "normalization": {
            "method": config.normalization.method,
            "ema_alpha": config.normalization.ema_alpha,
            "warmup_samples": config.normalization.warmup_samples,
        },
        "anti_spoofing": {
            "enabled": config.anti_spoofing.enabled,
            "min_entropy_bits": config.anti_spoofing.min_entropy_bits,
            "streak_threshold": config.anti_spoofing.streak_threshold,
            "action": config.anti_spoofing.action,
        },
    }))
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensor_config::SensorConfig;

    fn make_state() -> SensorState {
        SensorState::new(SensorConfig::default_synthetic())
    }

    #[test]
    fn test_sensor_state_creation() {
        let state = make_state();
        assert!(state.sensor_healthy.load(Ordering::Relaxed));
        let actuators = state.actuator_states.lock().unwrap();
        // 2 relays + 1 PWM = 3
        assert_eq!(actuators.len(), 3);
        assert_eq!(actuators[0].name, "fragility-cutoff");
        assert_eq!(actuators[0].kind, "relay");
        assert_eq!(actuators[2].name, "indicator-brightness");
        assert_eq!(actuators[2].kind, "pwm");
    }

    #[test]
    fn test_reflex_rules_initialization() {
        let state = make_state();
        let rules = state.reflex_rules.lock().unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].name, "fragility_alarm");
        assert!(rules[0].enabled);
        assert_eq!(rules[0].fire_count, 0);
    }

    #[test]
    fn test_gpio_pins_handler() {
        let state = make_state();
        let resp = handle_gpio_pins(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        let sensor_pins = body["sensor_pins"].as_array().unwrap();
        assert_eq!(sensor_pins.len(), 3);
        let actuator_pins = body["actuator_pins"].as_array().unwrap();
        assert_eq!(actuator_pins.len(), 2);
    }

    #[test]
    fn test_sensors_list_handler() {
        let state = make_state();
        let resp = handle_sensors_list(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["total_channels"].as_u64().unwrap(), 10);
        assert!(body["enabled"].as_bool().unwrap());
        assert!(body["healthy"].as_bool().unwrap());
    }

    #[test]
    fn test_sensor_latest_not_found() {
        let state = make_state();
        let resp = handle_sensor_latest("nonexistent", &state);
        assert_eq!(resp.status, 404);
    }

    #[test]
    fn test_sensor_latest_found() {
        let state = make_state();
        {
            let mut readings = state.latest_readings.lock().unwrap();
            readings.push(LatestReading {
                name: "reed-switch".into(),
                channels: vec![ChannelReading {
                    name: "reed".into(),
                    value: 0.5,
                    raw_value: 1.0,
                    quality: 0,
                }],
                timestamp_us: 12345,
                healthy: true,
            });
        }
        let resp = handle_sensor_latest("reed-switch", &state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["name"].as_str().unwrap(), "reed-switch");
        assert_eq!(body["timestamp_us"].as_u64().unwrap(), 12345);
    }

    #[test]
    fn test_sensors_stream_returns_samples() {
        let state = make_state();
        let resp = handle_sensors_stream(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["samples"].is_array());
        assert!(body["healthy"].is_boolean());
        assert_eq!(body["sample_rate_hz"].as_u64().unwrap(), 10);
    }

    #[test]
    fn test_embedding_latest_none() {
        let state = make_state();
        let resp = handle_embedding_latest(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["vector"].is_null());
    }

    #[test]
    fn test_embedding_latest_some() {
        let state = make_state();
        {
            let mut emb = state.latest_embedding.lock().unwrap();
            *emb = Some(LatestEmbedding {
                vector: vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
                timestamp_us: 99999,
                hd_distance: 42,
                gate_passed: true,
            });
        }
        let resp = handle_embedding_latest(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["dimension"].as_u64().unwrap(), 8);
        assert_eq!(body["hd_distance"].as_u64().unwrap(), 42);
        assert!(body["gate_passed"].as_bool().unwrap());
    }

    #[test]
    fn test_drift_status_handler() {
        let state = make_state();
        let resp = handle_drift_status(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(!body["drifting"].as_bool().unwrap());
    }

    #[test]
    fn test_drift_history_handler() {
        let state = make_state();
        {
            let mut history = state.drift_history.lock().unwrap();
            history.push_back(DriftEvent {
                timestamp_us: 1000,
                detector: "page_hinkley".into(),
                channel_name: "current-sense".into(),
                severity: 1.5,
                message: "drift detected".into(),
            });
        }
        let resp = handle_drift_history(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 1);
    }

    #[test]
    fn test_actuators_list_handler() {
        let state = make_state();
        let resp = handle_actuators_list(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 3);
    }

    #[test]
    fn test_actuator_fire_relay() {
        let state = make_state();
        // Initially off
        {
            let actuators = state.actuator_states.lock().unwrap();
            assert!(!actuators[0].current_state);
        }
        // Fire it
        let resp = handle_actuator_fire("fragility-cutoff", &state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["fired"].as_bool().unwrap());
        assert!(body["current_state"].as_bool().unwrap()); // toggled on
        assert_eq!(body["fire_count"].as_u64().unwrap(), 1);

        // Immediate second fire should be rate-limited (429)
        let resp2 = handle_actuator_fire("fragility-cutoff", &state);
        assert_eq!(resp2.status, 429);
        let body2: serde_json::Value = serde_json::from_slice(&resp2.body).unwrap();
        assert_eq!(body2["error"].as_str().unwrap(), "rate limited");
    }

    #[test]
    fn test_actuator_fire_not_found() {
        let state = make_state();
        let resp = handle_actuator_fire("nonexistent", &state);
        assert_eq!(resp.status, 404);
    }

    #[test]
    fn test_reflex_rules_handler() {
        let state = make_state();
        let resp = handle_reflex_rules(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 3);
    }

    #[test]
    fn test_coprocessor_status_handler() {
        let state = make_state();
        let resp = handle_coprocessor_status(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(!body["connected"].as_bool().unwrap());
    }

    #[test]
    fn test_coprocessor_latest_none() {
        let state = make_state();
        let resp = handle_coprocessor_latest(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["channel_count"].as_u64().unwrap(), 0);
    }

    #[test]
    fn test_coprocessor_latest_some() {
        let state = make_state();
        {
            let mut frame = state.coprocessor_latest.lock().unwrap();
            *frame = Some(CoprocessorFrame {
                timestamp_us: 55555,
                channels: vec![0.1, 0.2, 0.3],
                window_ms: 100,
                frame_index: 7,
            });
        }
        let resp = handle_coprocessor_latest(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["channel_count"].as_u64().unwrap(), 3);
        assert_eq!(body["frame_index"].as_u64().unwrap(), 7);
    }

    #[test]
    fn test_embedding_config_handler() {
        let state = make_state();
        let resp = handle_embedding_config(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["store_dimension"].as_u64().unwrap(), 8);
        assert_eq!(body["window_ms"].as_u64().unwrap(), 100);
    }

    #[test]
    fn test_sensor_store_status_handler() {
        let state = make_state();
        let resp = handle_sensor_store_status(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["enabled"].as_bool().unwrap());
        assert_eq!(body["total_channels"].as_u64().unwrap(), 10);
    }

    #[test]
    fn test_sensor_config_handler() {
        let state = make_state();
        let resp = handle_sensor_config(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["enabled"].as_bool().unwrap());
        assert_eq!(body["total_channels"].as_u64().unwrap(), 10);
        assert_eq!(body["store_dimension"].as_u64().unwrap(), 8);
        // Verify nested sections exist
        assert!(body["gpio_sensors"].is_array());
        assert!(body["i2c_sensors"].is_array());
        assert!(body["spi_sensors"].is_array());
        assert!(body["actuators"].is_object());
        assert!(body["actuators"]["relays"].is_array());
        assert!(body["actuators"]["pwm"].is_array());
        assert!(body["reflex_rules"].is_array());
        assert!(body["coprocessor"].is_object());
        assert!(body["features"].is_object());
        assert!(body["normalization"].is_object());
        assert!(body["anti_spoofing"].is_object());
        // Check sensor counts from default_synthetic config
        assert_eq!(body["gpio_sensors"].as_array().unwrap().len(), 3);
        assert_eq!(body["i2c_sensors"].as_array().unwrap().len(), 2);
        assert_eq!(body["reflex_rules"].as_array().unwrap().len(), 3);
    }
}
