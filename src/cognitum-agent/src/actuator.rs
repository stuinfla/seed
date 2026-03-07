//! GPIO-controlled actuator outputs for the reflex arc (ADR-041).
//!
//! On Linux: drives GPIO sysfs for relay/PWM outputs.
//! On non-Linux: updates internal state and logs (no actual GPIO writes).
//!
//! Actuator types:
//!   - Relay: on/off GPIO pin (active-high or active-low)
//!   - PWM: duty-cycle controlled output
//!   - UartCommand: raw bytes sent over UART (logged only in current impl)
//!
//! Firing history is kept in a fixed-size ring buffer (last 100 events).

use serde::{Deserialize, Serialize};

// ── Types ───────────────────────────────────────────────────────────

/// Channel type for an actuator output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ActuatorChannel {
    /// GPIO relay output.
    Relay {
        /// GPIO pin number (BCM numbering on Raspberry Pi).
        pin: u8,
        /// If true, pin HIGH = actuator ON. If false, pin LOW = actuator ON.
        active_high: bool,
    },
    /// PWM output channel.
    Pwm {
        /// PWM channel index (e.g., 0 or 1 on Pi).
        channel: u8,
        /// Initial duty cycle [0.0, 1.0].
        duty: f32,
        /// PWM frequency in Hz.
        frequency_hz: u32,
    },
    /// Raw UART command bytes.
    UartCommand(Vec<u8>),
}

/// Configuration for a single actuator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActuatorConfig {
    /// Human-readable name (used as lookup key).
    pub name: String,
    /// Channel type and hardware parameters.
    pub channel: ActuatorChannel,
    /// Default state at init (true = active/on).
    pub default_state: bool,
}

/// Runtime state of a single actuator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActuatorOutput {
    /// Actuator name (matches config).
    pub name: String,
    /// Whether the actuator is currently active.
    pub active: bool,
    /// Current duty cycle [0.0, 1.0] (only meaningful for PWM).
    pub duty: f32,
    /// Monotonic timestamp (microseconds) of last state change.
    pub last_changed_us: u64,
}

/// A recorded actuator firing event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActuatorEvent {
    /// Actuator name.
    pub name: String,
    /// Action type: "fire", "release", "pwm_set".
    pub action: String,
    /// Monotonic timestamp in microseconds.
    pub timestamp_us: u64,
    /// Name of the reflex rule that triggered this event.
    pub trigger: String,
}

/// Maximum events retained in the ring buffer.
const HISTORY_CAP: usize = 100;

// ── ActuatorState ───────────────────────────────────────────────────

/// Manages all actuator outputs and their firing history.
pub struct ActuatorState {
    configs: Vec<ActuatorConfig>,
    /// Current state of each actuator (parallel to configs).
    states: Vec<ActuatorOutput>,
    /// Ring buffer of recent firing events.
    history: Vec<ActuatorEvent>,
    /// Write cursor into the ring buffer.
    history_cursor: usize,
    /// Total events ever recorded (may exceed HISTORY_CAP).
    history_total: usize,
}

impl ActuatorState {
    /// Create a new actuator state from a list of configurations.
    ///
    /// Each actuator starts in its configured default state.
    /// On Linux, GPIO pins are exported and directions set.
    pub fn new(configs: Vec<ActuatorConfig>) -> Self {
        let now = crate::sensor::now_us();
        let states: Vec<ActuatorOutput> = configs
            .iter()
            .map(|cfg| {
                // Initialize GPIO on Linux
                #[cfg(target_os = "linux")]
                {
                    init_gpio_for_config(cfg);
                }

                // Apply default state
                if cfg.default_state {
                    gpio_write(cfg, true);
                }

                ActuatorOutput {
                    name: cfg.name.clone(),
                    active: cfg.default_state,
                    duty: match &cfg.channel {
                        ActuatorChannel::Pwm { duty, .. } => *duty,
                        _ => if cfg.default_state { 1.0 } else { 0.0 },
                    },
                    last_changed_us: now,
                }
            })
            .collect();

        Self {
            configs,
            states,
            history: Vec::with_capacity(HISTORY_CAP),
            history_cursor: 0,
            history_total: 0,
        }
    }

    /// Fire (activate) an actuator by name.
    ///
    /// On Linux: writes to GPIO sysfs. On other platforms: log only.
    /// Records the event in the firing history ring buffer.
    pub fn fire(&mut self, name: &str, trigger: &str) {
        let idx = match self.find_index(name) {
            Some(i) => i,
            None => {
                eprintln!("[actuator] fire: unknown actuator '{}'", name);
                return;
            }
        };

        let now = crate::sensor::now_us();
        gpio_write(&self.configs[idx], true);

        self.states[idx].active = true;
        self.states[idx].duty = 1.0;
        self.states[idx].last_changed_us = now;

        self.push_event(ActuatorEvent {
            name: name.to_string(),
            action: "fire".to_string(),
            timestamp_us: now,
            trigger: trigger.to_string(),
        });

        eprintln!("[actuator] FIRE '{}' (trigger: {})", name, trigger);
    }

    /// Release (deactivate) an actuator by name.
    pub fn release(&mut self, name: &str) {
        let idx = match self.find_index(name) {
            Some(i) => i,
            None => {
                eprintln!("[actuator] release: unknown actuator '{}'", name);
                return;
            }
        };

        let now = crate::sensor::now_us();
        gpio_write(&self.configs[idx], false);

        self.states[idx].active = false;
        self.states[idx].duty = 0.0;
        self.states[idx].last_changed_us = now;

        self.push_event(ActuatorEvent {
            name: name.to_string(),
            action: "release".to_string(),
            timestamp_us: now,
            trigger: String::new(),
        });

        eprintln!("[actuator] RELEASE '{}'", name);
    }

    /// Set PWM duty cycle for an actuator.
    ///
    /// `duty` is clamped to [0.0, 1.0].
    pub fn set_pwm(&mut self, name: &str, duty: f32, trigger: &str) {
        let idx = match self.find_index(name) {
            Some(i) => i,
            None => {
                eprintln!("[actuator] set_pwm: unknown actuator '{}'", name);
                return;
            }
        };

        let clamped = duty.clamp(0.0, 1.0);
        let now = crate::sensor::now_us();

        pwm_write(&self.configs[idx], clamped);

        self.states[idx].active = clamped > 0.0;
        self.states[idx].duty = clamped;
        self.states[idx].last_changed_us = now;

        self.push_event(ActuatorEvent {
            name: name.to_string(),
            action: "pwm_set".to_string(),
            timestamp_us: now,
            trigger: trigger.to_string(),
        });

        eprintln!(
            "[actuator] PWM '{}' duty={:.2} (trigger: {})",
            name, clamped, trigger
        );
    }

    /// Get current state of all actuators.
    pub fn states(&self) -> &[ActuatorOutput] {
        &self.states
    }

    /// Get recent firing events, most recent first.
    ///
    /// Returns up to `limit` events from the ring buffer.
    pub fn recent_events(&self, limit: usize) -> Vec<&ActuatorEvent> {
        if self.history.is_empty() {
            return Vec::new();
        }

        let count = limit.min(self.history.len());
        let mut events: Vec<&ActuatorEvent> = Vec::with_capacity(count);

        // Walk backwards from the most recent entry
        let len = self.history.len();
        let start = if self.history_total >= HISTORY_CAP {
            // Buffer is full; cursor points to the oldest entry.
            // Most recent is at (cursor - 1 + len) % len.
            (self.history_cursor + len - 1) % len
        } else {
            // Buffer not full; most recent is at cursor - 1.
            if self.history_cursor == 0 { len - 1 } else { self.history_cursor - 1 }
        };

        let mut pos = start;
        for _ in 0..count {
            events.push(&self.history[pos]);
            if pos == 0 {
                pos = len - 1;
            } else {
                pos -= 1;
            }
        }

        events
    }

    // ── Private helpers ────────────────────────────────────────────

    /// Find actuator index by name.
    fn find_index(&self, name: &str) -> Option<usize> {
        self.configs.iter().position(|c| c.name == name)
    }

    /// Push an event into the ring buffer.
    fn push_event(&mut self, event: ActuatorEvent) {
        if self.history.len() < HISTORY_CAP {
            self.history.push(event);
        } else {
            self.history[self.history_cursor] = event;
        }
        self.history_cursor = (self.history_cursor + 1) % HISTORY_CAP;
        self.history_total += 1;
    }
}

// ── GPIO sysfs helpers (Linux only) ────────────────────────────────

/// Initialize GPIO pin for a relay config (export + set direction).
#[cfg(target_os = "linux")]
fn init_gpio_for_config(cfg: &ActuatorConfig) {
    match &cfg.channel {
        ActuatorChannel::Relay { pin, .. } => {
            // Export the pin (ignore error if already exported)
            let _ = std::fs::write("/sys/class/gpio/export", format!("{}", pin));
            // Small delay for sysfs to create the directory
            std::thread::sleep(std::time::Duration::from_millis(50));
            // Set direction to output
            let dir_path = format!("/sys/class/gpio/gpio{}/direction", pin);
            let _ = std::fs::write(&dir_path, "out");
        }
        ActuatorChannel::Pwm {
            channel,
            frequency_hz,
            ..
        } => {
            // Export PWM channel
            let _ = std::fs::write("/sys/class/pwm/pwmchip0/export", format!("{}", channel));
            std::thread::sleep(std::time::Duration::from_millis(50));
            // Set period (nanoseconds)
            if *frequency_hz > 0 {
                let period_ns = 1_000_000_000u64 / (*frequency_hz as u64);
                let period_path =
                    format!("/sys/class/pwm/pwmchip0/pwm{}/period", channel);
                let _ = std::fs::write(&period_path, format!("{}", period_ns));
            }
            // Enable
            let enable_path = format!("/sys/class/pwm/pwmchip0/pwm{}/enable", channel);
            let _ = std::fs::write(&enable_path, "1");
        }
        ActuatorChannel::UartCommand(_) => {
            // UART initialization would open /dev/ttyS0 etc.
            // Not implemented yet -- log only.
        }
    }
}

/// Write a relay GPIO value via sysfs.
///
/// On Linux: writes "1" or "0" to `/sys/class/gpio/gpioN/value`.
/// On non-Linux: no-op (state tracked internally).
fn gpio_write(cfg: &ActuatorConfig, active: bool) {
    #[cfg(target_os = "linux")]
    {
        if let ActuatorChannel::Relay { pin, active_high } = &cfg.channel {
            let value = if active == *active_high { "1" } else { "0" };
            let path = format!("/sys/class/gpio/gpio{}/value", pin);
            if let Err(e) = std::fs::write(&path, value) {
                eprintln!("[actuator] gpio write {} = {}: {}", path, value, e);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cfg, active); // suppress unused warnings
    }
}

/// Write a PWM duty cycle via sysfs.
///
/// On Linux: writes duty_cycle (nanoseconds) to `/sys/class/pwm/pwmchipN/pwmM/duty_cycle`.
/// On non-Linux: no-op (state tracked internally).
fn pwm_write(cfg: &ActuatorConfig, duty: f32) {
    #[cfg(target_os = "linux")]
    {
        if let ActuatorChannel::Pwm {
            channel,
            frequency_hz,
            ..
        } = &cfg.channel
        {
            if *frequency_hz > 0 {
                let period_ns = 1_000_000_000u64 / (*frequency_hz as u64);
                let duty_ns = (period_ns as f64 * duty as f64) as u64;
                let path = format!("/sys/class/pwm/pwmchip0/pwm{}/duty_cycle", channel);
                if let Err(e) = std::fs::write(&path, format!("{}", duty_ns)) {
                    eprintln!("[actuator] pwm write {} = {}: {}", path, duty_ns, e);
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cfg, duty); // suppress unused warnings
    }
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn test_configs() -> Vec<ActuatorConfig> {
        vec![
            ActuatorConfig {
                name: "alarm_relay".to_string(),
                channel: ActuatorChannel::Relay {
                    pin: 17,
                    active_high: true,
                },
                default_state: false,
            },
            ActuatorConfig {
                name: "indicator_pwm".to_string(),
                channel: ActuatorChannel::Pwm {
                    channel: 0,
                    duty: 0.0,
                    frequency_hz: 1000,
                },
                default_state: false,
            },
            ActuatorConfig {
                name: "uart_cmd".to_string(),
                channel: ActuatorChannel::UartCommand(vec![0x01, 0x02]),
                default_state: false,
            },
        ]
    }

    #[test]
    fn test_new_default_states() {
        let state = ActuatorState::new(test_configs());
        assert_eq!(state.states().len(), 3);
        assert!(!state.states()[0].active);
        assert!(!state.states()[1].active);
        assert!(!state.states()[2].active);
    }

    #[test]
    fn test_fire_and_release() {
        let mut state = ActuatorState::new(test_configs());

        state.fire("alarm_relay", "test_rule");
        assert!(state.states()[0].active);
        assert!((state.states()[0].duty - 1.0).abs() < f32::EPSILON);

        state.release("alarm_relay");
        assert!(!state.states()[0].active);
        assert!((state.states()[0].duty - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_set_pwm() {
        let mut state = ActuatorState::new(test_configs());

        state.set_pwm("indicator_pwm", 0.75, "drift_rule");
        assert!(state.states()[1].active);
        assert!((state.states()[1].duty - 0.75).abs() < f32::EPSILON);

        state.set_pwm("indicator_pwm", 0.0, "drift_rule");
        assert!(!state.states()[1].active);
        assert!((state.states()[1].duty - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_pwm_clamp() {
        let mut state = ActuatorState::new(test_configs());

        state.set_pwm("indicator_pwm", 5.0, "test");
        assert!((state.states()[1].duty - 1.0).abs() < f32::EPSILON);

        state.set_pwm("indicator_pwm", -2.0, "test");
        assert!((state.states()[1].duty - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_unknown_actuator() {
        let mut state = ActuatorState::new(test_configs());
        // Should not panic, just log
        state.fire("nonexistent", "test");
        state.release("nonexistent");
        state.set_pwm("nonexistent", 0.5, "test");
        assert_eq!(state.states().len(), 3);
    }

    #[test]
    fn test_recent_events() {
        let mut state = ActuatorState::new(test_configs());

        state.fire("alarm_relay", "rule_a");
        state.release("alarm_relay");
        state.set_pwm("indicator_pwm", 0.5, "rule_b");

        let events = state.recent_events(10);
        assert_eq!(events.len(), 3);
        // Most recent first
        assert_eq!(events[0].action, "pwm_set");
        assert_eq!(events[1].action, "release");
        assert_eq!(events[2].action, "fire");
    }

    #[test]
    fn test_ring_buffer_overflow() {
        let mut state = ActuatorState::new(test_configs());

        // Fill beyond capacity
        for i in 0..150 {
            state.fire("alarm_relay", &format!("rule_{}", i));
        }

        // Should only retain HISTORY_CAP events
        assert_eq!(state.history.len(), HISTORY_CAP);

        let events = state.recent_events(5);
        assert_eq!(events.len(), 5);
        // Most recent should be rule_149
        assert_eq!(events[0].trigger, "rule_149");
        assert_eq!(events[1].trigger, "rule_148");
    }

    #[test]
    fn test_recent_events_empty() {
        let state = ActuatorState::new(test_configs());
        let events = state.recent_events(10);
        assert!(events.is_empty());
    }

    #[test]
    fn test_recent_events_limit() {
        let mut state = ActuatorState::new(test_configs());
        state.fire("alarm_relay", "r1");
        state.fire("alarm_relay", "r2");
        state.fire("alarm_relay", "r3");

        let events = state.recent_events(2);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].trigger, "r3");
        assert_eq!(events[1].trigger, "r2");
    }

    #[test]
    fn test_default_state_active() {
        let configs = vec![ActuatorConfig {
            name: "always_on".to_string(),
            channel: ActuatorChannel::Relay {
                pin: 22,
                active_high: true,
            },
            default_state: true,
        }];
        let state = ActuatorState::new(configs);
        assert!(state.states()[0].active);
    }

    #[test]
    fn test_serialization_roundtrip() {
        let cfg = ActuatorConfig {
            name: "test_relay".to_string(),
            channel: ActuatorChannel::Relay {
                pin: 17,
                active_high: true,
            },
            default_state: false,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: ActuatorConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "test_relay");

        let output = ActuatorOutput {
            name: "test".to_string(),
            active: true,
            duty: 0.5,
            last_changed_us: 12345,
        };
        let json = serde_json::to_string(&output).unwrap();
        let parsed: ActuatorOutput = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "test");
        assert!(parsed.active);

        let event = ActuatorEvent {
            name: "relay".to_string(),
            action: "fire".to_string(),
            timestamp_us: 99999,
            trigger: "fragility_alarm".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: ActuatorEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.action, "fire");
        assert_eq!(parsed.trigger, "fragility_alarm");
    }

    #[test]
    fn test_channel_variants_serialize() {
        let relay = ActuatorChannel::Relay {
            pin: 5,
            active_high: false,
        };
        let json = serde_json::to_string(&relay).unwrap();
        assert!(json.contains("Relay"));

        let pwm = ActuatorChannel::Pwm {
            channel: 1,
            duty: 0.5,
            frequency_hz: 25000,
        };
        let json = serde_json::to_string(&pwm).unwrap();
        assert!(json.contains("Pwm"));

        let uart = ActuatorChannel::UartCommand(vec![0xAA, 0xBB]);
        let json = serde_json::to_string(&uart).unwrap();
        assert!(json.contains("UartCommand"));
    }
}
