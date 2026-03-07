//! Reflex rule engine for the cognitum reflex arc (ADR-041).
//!
//! Evaluates trigger conditions against live sensor/boundary data and
//! fires actuator outputs when thresholds are crossed.
//!
//! Safety-first design:
//!   - `check_critical_fragility` runs BEFORE boundary recompute
//!   - Uses cached boundary report, never blocks on computation
//!   - Cooldown prevents rule re-firing within a configurable window
//!
//! Compound triggers:
//!   - `All(vec![...])` — all sub-triggers must be true
//!   - `Any(vec![...])` — at least one sub-trigger must be true

use serde::{Deserialize, Serialize};

use crate::actuator::ActuatorState;

// ── Constants ───────────────────────────────────────────────────────

/// Critical fragility threshold. If fragility drops below this value,
/// the safety relay fires IMMEDIATELY, before any boundary recompute.
const CRITICAL_FRAGILITY_THRESHOLD: f32 = 0.2;

// ── Drift event type ────────────────────────────────────────────────
//
// The drift module does not exist yet. Define a minimal DriftEvent
// here so the reflex engine can compile and evaluate drift triggers.
// When `drift.rs` is added (ADR-041 Phase 2), this type will move
// there and reflex.rs will reference it via `super::drift::DriftEvent`.

/// A drift detection event from one of the online change detectors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftEvent {
    /// Which detector fired.
    pub detector: DriftDetectorType,
    /// Channel index that drifted.
    pub channel: u16,
    /// Monotonic timestamp in milliseconds.
    pub timestamp_ms: u64,
    /// Magnitude of the detected drift (detector-specific units).
    pub magnitude: f64,
}

// ── Trigger types ───────────────────────────────────────────────────

/// Type of online drift detector.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum DriftDetectorType {
    /// Page-Hinkley test — detects sustained mean shifts.
    PageHinkley,
    /// ADWIN — adaptive windowing for concept drift.
    Adwin,
    /// Reservoir-based detector.
    Reservoir,
}

/// Trigger condition for a reflex rule.
///
/// Leaf triggers check a single condition. Compound triggers
/// (`All`, `Any`) compose sub-triggers with boolean logic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ReflexTrigger {
    /// Fires when fragility score drops below the given threshold.
    /// Lower fragility = more structurally vulnerable graph.
    FragilityBelow(f32),
    /// Fires when orphan count exceeds the given threshold.
    OrphansAbove(usize),
    /// Fires when mean affinity drops below the given threshold.
    AffinityBelow(f32),
    /// Fires when a specific drift detector signals on any/specified channel.
    DriftDetected {
        detector: DriftDetectorType,
        channel: u16,
    },
    /// Fires when Hamming distance exceeds the given threshold.
    HdDistanceAbove(u32),
    /// Fires when a CONFIRMED phase boundary is detected with confidence above threshold (ADR-042).
    PhaseBoundary { min_confidence: f32 },
    /// Fires when temporal coherence trend is negative and steeper than threshold (ADR-042).
    CoherenceDegrading { max_trend: f32 },
    /// Fires when temporal coherence drops below threshold (ADR-042).
    TemporalCoherenceBelow(f32),
    /// Fires when detected phase boundary count in the rolling window exceeds a count (ADR-042).
    PhaseInstability { max_boundaries: usize },
    /// Fires when Stoer-Wagner global rupture fragility drops below threshold (ADR-042).
    GlobalRuptureBelow(f32),
    /// Compound: ALL sub-triggers must be true.
    All(Vec<ReflexTrigger>),
    /// Compound: at least ONE sub-trigger must be true.
    Any(Vec<ReflexTrigger>),
}

// ── Reflex action ───────────────────────────────────────────────────

/// Action to take when a reflex rule fires.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflexAction {
    /// Actuator type hint: "relay", "pwm", "uart".
    pub actuator_type: String,
    /// Name of the actuator to control (must match ActuatorConfig.name).
    pub actuator_name: String,
    /// PWM duty cycle (only used for PWM actuators). None = fire/release.
    pub duty: Option<f32>,
}

// ── Reflex rule ─────────────────────────────────────────────────────

/// A single reflex rule: trigger condition + action + cooldown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflexRule {
    /// Human-readable rule name (used in logs and event history).
    pub name: String,
    /// Trigger condition that must be satisfied to fire.
    pub trigger: ReflexTrigger,
    /// Action to perform when the rule fires.
    pub action: ReflexAction,
    /// Minimum time (ms) between consecutive firings of this rule.
    pub cooldown_ms: u64,
    /// Timestamp (ms) of the last firing. 0 = never fired.
    pub last_fired_ms: u64,
    /// Total number of times this rule has fired.
    pub fire_count: u64,
}

impl ReflexRule {
    /// Create a new reflex rule with zero fire history.
    pub fn new(
        name: String,
        trigger: ReflexTrigger,
        action: ReflexAction,
        cooldown_ms: u64,
    ) -> Self {
        Self {
            name,
            trigger,
            action,
            cooldown_ms,
            last_fired_ms: 0,
            fire_count: 0,
        }
    }

    /// Check if the rule should fire given the current context.
    ///
    /// Returns true if:
    ///   1. The trigger condition is satisfied, AND
    ///   2. The cooldown period has elapsed since last firing.
    pub fn should_fire(&self, ctx: &ReflexContext) -> bool {
        if !self.cooldown_elapsed(ctx.timestamp_ms) {
            return false;
        }
        evaluate_trigger(&self.trigger, ctx)
    }

    /// Record that this rule has fired at the given timestamp.
    pub fn record_firing(&mut self, timestamp_ms: u64) {
        self.last_fired_ms = timestamp_ms;
        self.fire_count += 1;
    }

    /// Check if enough time has elapsed since the last firing.
    pub fn cooldown_elapsed(&self, now_ms: u64) -> bool {
        if self.last_fired_ms == 0 {
            return true; // Never fired
        }
        now_ms.saturating_sub(self.last_fired_ms) >= self.cooldown_ms
    }
}

// ── Reflex context ──────────────────────────────────────────────────

/// Snapshot of system state passed to reflex evaluation.
///
/// Populated from the cached boundary report + sensor data + temporal profile.
/// The reflex loop never blocks on computation -- it only reads
/// the most recent cached values.
pub struct ReflexContext {
    /// Fragility score from boundary analysis [0.0, ...].
    /// Lower = more vulnerable. 0.0 = disconnected graph.
    pub fragility: f32,
    /// Number of structurally orphaned vectors.
    pub orphan_count: usize,
    /// Mean of max-neighbor-similarity across all live nodes.
    pub mean_affinity: f32,
    /// Recent drift events from online change detectors.
    pub drift_events: Vec<DriftEvent>,
    /// Hamming distance metric (e.g., from hyperdimensional encoder).
    pub hd_distance: u32,
    /// Current monotonic timestamp in milliseconds.
    pub timestamp_ms: u64,
    // ── Temporal coherence fields (ADR-042) ──────────────────────────
    /// Confirmed phase boundaries from the latest temporal profile.
    pub confirmed_phase_boundaries: usize,
    /// Maximum confidence among confirmed phase boundaries.
    pub max_phase_confidence: f32,
    /// Temporal coherence score (mean fragility across time boundaries).
    pub temporal_coherence: f32,
    /// Coherence trend (linear regression slope; negative = degrading).
    pub coherence_trend: f32,
    /// Global rupture fragility from Stoer-Wagner on temporal graph.
    pub global_rupture_fragility: Option<f32>,
}

// ── Trigger evaluation ──────────────────────────────────────────────

/// Maximum nesting depth for compound triggers (prevents stack overflow).
const MAX_TRIGGER_DEPTH: usize = 8;

/// Recursively evaluate a trigger condition against the current context.
fn evaluate_trigger(trigger: &ReflexTrigger, ctx: &ReflexContext) -> bool {
    evaluate_trigger_bounded(trigger, ctx, 0)
}

/// Depth-bounded recursive trigger evaluation.
///
/// Compound triggers (`All`/`Any`) recurse with `depth + 1`. If `depth`
/// exceeds `MAX_TRIGGER_DEPTH`, the trigger evaluates to `false` (fail-safe).
fn evaluate_trigger_bounded(trigger: &ReflexTrigger, ctx: &ReflexContext, depth: usize) -> bool {
    if depth > MAX_TRIGGER_DEPTH {
        eprintln!("[reflex] WARN: trigger nesting depth {} exceeds limit {}", depth, MAX_TRIGGER_DEPTH);
        return false; // fail-safe: do not fire
    }

    match trigger {
        ReflexTrigger::FragilityBelow(threshold) => ctx.fragility < *threshold,

        ReflexTrigger::OrphansAbove(threshold) => ctx.orphan_count > *threshold,

        ReflexTrigger::AffinityBelow(threshold) => ctx.mean_affinity < *threshold,

        ReflexTrigger::DriftDetected { detector, channel } => {
            ctx.drift_events.iter().any(|e| {
                e.detector == *detector && (*channel == u16::MAX || e.channel == *channel)
            })
        }

        ReflexTrigger::HdDistanceAbove(threshold) => ctx.hd_distance > *threshold,

        ReflexTrigger::PhaseBoundary { min_confidence } => {
            ctx.confirmed_phase_boundaries > 0 && ctx.max_phase_confidence > *min_confidence
        }

        ReflexTrigger::CoherenceDegrading { max_trend } => ctx.coherence_trend < *max_trend,

        ReflexTrigger::TemporalCoherenceBelow(threshold) => ctx.temporal_coherence < *threshold,

        ReflexTrigger::PhaseInstability { max_boundaries } => {
            ctx.confirmed_phase_boundaries > *max_boundaries
        }

        ReflexTrigger::GlobalRuptureBelow(threshold) => {
            ctx.global_rupture_fragility.map_or(false, |f| f < *threshold)
        }

        ReflexTrigger::All(sub_triggers) => {
            sub_triggers.iter().all(|t| evaluate_trigger_bounded(t, ctx, depth + 1))
        }

        ReflexTrigger::Any(sub_triggers) => {
            sub_triggers.iter().any(|t| evaluate_trigger_bounded(t, ctx, depth + 1))
        }
    }
}

// ── Public API ──────────────────────────────────────────────────────

/// Safety-first critical fragility check.
///
/// Runs BEFORE boundary recompute, using the cached fragility value.
/// If fragility is below `CRITICAL_FRAGILITY_THRESHOLD` (0.2), fires
/// any matching relay rules immediately -- no waiting for fresh data.
///
/// Only fires rules whose trigger is `FragilityBelow` and whose
/// cooldown has elapsed.
pub fn check_critical_fragility(
    fragility: f32,
    rules: &mut [ReflexRule],
    actuators: &mut ActuatorState,
    now_ms: u64,
) {
    if fragility >= CRITICAL_FRAGILITY_THRESHOLD {
        return;
    }

    eprintln!(
        "[reflex] CRITICAL fragility {:.3} < {:.3} — checking safety rules",
        fragility, CRITICAL_FRAGILITY_THRESHOLD
    );

    for rule in rules.iter_mut() {
        // Only check rules that have a FragilityBelow trigger at the top level
        // or nested inside Any/All. We use a simplified check: if the rule's
        // trigger would fire with the given fragility and worst-case other values.
        let critical_ctx = ReflexContext {
            fragility,
            orphan_count: usize::MAX, // worst case
            mean_affinity: 0.0,       // worst case
            drift_events: Vec::new(),
            hd_distance: u32::MAX,    // worst case
            timestamp_ms: now_ms,
            confirmed_phase_boundaries: 0,
            max_phase_confidence: 0.0,
            temporal_coherence: 1.0,  // assume stable for critical check
            coherence_trend: 0.0,
            global_rupture_fragility: None,
        };

        if !rule.cooldown_elapsed(now_ms) {
            continue;
        }

        if !has_fragility_trigger(&rule.trigger) {
            continue;
        }

        if evaluate_trigger(&rule.trigger, &critical_ctx) {
            fire_rule(rule, actuators, now_ms);
        }
    }
}

/// Check if a trigger tree contains any `FragilityBelow` leaf.
fn has_fragility_trigger(trigger: &ReflexTrigger) -> bool {
    match trigger {
        ReflexTrigger::FragilityBelow(_) => true,
        ReflexTrigger::All(subs) | ReflexTrigger::Any(subs) => {
            subs.iter().any(has_fragility_trigger)
        }
        _ => false,
    }
}

/// Evaluate all non-critical reflex rules against the current context.
///
/// For each rule whose trigger condition is met and whose cooldown has
/// elapsed, the corresponding actuator action is executed.
pub fn evaluate_rules(
    rules: &mut [ReflexRule],
    ctx: &ReflexContext,
    actuators: &mut ActuatorState,
) {
    for rule in rules.iter_mut() {
        if rule.should_fire(ctx) {
            fire_rule(rule, actuators, ctx.timestamp_ms);
        }
    }
}

/// Execute a rule's action on the actuator state.
fn fire_rule(rule: &mut ReflexRule, actuators: &mut ActuatorState, now_ms: u64) {
    eprintln!(
        "[reflex] FIRE rule '{}' (count: {}, cooldown: {}ms)",
        rule.name,
        rule.fire_count + 1,
        rule.cooldown_ms,
    );

    match rule.action.duty {
        Some(duty) => {
            actuators.set_pwm(&rule.action.actuator_name, duty, &rule.name);
        }
        None => {
            actuators.fire(&rule.action.actuator_name, &rule.name);
        }
    }

    rule.record_firing(now_ms);
}

// ── Default rules ───────────────────────────────────────────────────

/// Default reflex rules for a standard sensor deployment.
///
/// Provides three baseline rules:
///   1. `fragility_alarm`: fires relay when fragility < 0.3
///   2. `drift_cutoff`: fires relay on Page-Hinkley drift on any channel
///   3. `hd_anomaly_indicator`: sets PWM indicator when HD distance > 256
pub fn default_rules() -> Vec<ReflexRule> {
    vec![
        // Rule 1: Fragility alarm
        // When the graph becomes structurally fragile, fire the safety relay.
        ReflexRule::new(
            "fragility_alarm".to_string(),
            ReflexTrigger::FragilityBelow(0.3),
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "alarm_relay".to_string(),
                duty: None,
            },
            5000, // 5 second cooldown
        ),
        // Rule 2: Drift cutoff
        // When Page-Hinkley detects drift on any channel, fire the cutoff relay.
        // channel = u16::MAX means "any channel".
        ReflexRule::new(
            "drift_cutoff".to_string(),
            ReflexTrigger::DriftDetected {
                detector: DriftDetectorType::PageHinkley,
                channel: u16::MAX,
            },
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "drift_relay".to_string(),
                duty: None,
            },
            10000, // 10 second cooldown
        ),
        // Rule 3: HD anomaly indicator
        // When hyperdimensional distance exceeds 256, set the PWM indicator
        // to 75% duty cycle as a visual/audible warning.
        ReflexRule::new(
            "hd_anomaly_indicator".to_string(),
            ReflexTrigger::HdDistanceAbove(256),
            ReflexAction {
                actuator_type: "pwm".to_string(),
                actuator_name: "anomaly_pwm".to_string(),
                duty: Some(0.75),
            },
            3000, // 3 second cooldown
        ),
    ]
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actuator::{ActuatorChannel, ActuatorConfig};

    fn test_actuator_configs() -> Vec<ActuatorConfig> {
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
                name: "drift_relay".to_string(),
                channel: ActuatorChannel::Relay {
                    pin: 27,
                    active_high: true,
                },
                default_state: false,
            },
            ActuatorConfig {
                name: "anomaly_pwm".to_string(),
                channel: ActuatorChannel::Pwm {
                    channel: 0,
                    duty: 0.0,
                    frequency_hz: 1000,
                },
                default_state: false,
            },
        ]
    }

    fn make_context(fragility: f32, orphans: usize, affinity: f32, hd: u32, ts: u64) -> ReflexContext {
        ReflexContext {
            fragility,
            orphan_count: orphans,
            mean_affinity: affinity,
            drift_events: Vec::new(),
            hd_distance: hd,
            timestamp_ms: ts,
            confirmed_phase_boundaries: 0,
            max_phase_confidence: 0.0,
            temporal_coherence: 1.0,
            coherence_trend: 0.0,
            global_rupture_fragility: None,
        }
    }

    // ── ReflexRule tests ───────────────────────────────────────────

    #[test]
    fn test_rule_new() {
        let rule = ReflexRule::new(
            "test".to_string(),
            ReflexTrigger::FragilityBelow(0.5),
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "test_relay".to_string(),
                duty: None,
            },
            1000,
        );
        assert_eq!(rule.name, "test");
        assert_eq!(rule.last_fired_ms, 0);
        assert_eq!(rule.fire_count, 0);
        assert_eq!(rule.cooldown_ms, 1000);
    }

    #[test]
    fn test_cooldown_never_fired() {
        let rule = ReflexRule::new(
            "test".to_string(),
            ReflexTrigger::FragilityBelow(0.5),
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "r".to_string(),
                duty: None,
            },
            1000,
        );
        assert!(rule.cooldown_elapsed(0));
        assert!(rule.cooldown_elapsed(500));
        assert!(rule.cooldown_elapsed(99999));
    }

    #[test]
    fn test_cooldown_respects_window() {
        let mut rule = ReflexRule::new(
            "test".to_string(),
            ReflexTrigger::FragilityBelow(0.5),
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "r".to_string(),
                duty: None,
            },
            1000,
        );
        rule.record_firing(5000);
        assert!(!rule.cooldown_elapsed(5500)); // 500ms < 1000ms
        assert!(!rule.cooldown_elapsed(5999)); // 999ms < 1000ms
        assert!(rule.cooldown_elapsed(6000));  // 1000ms >= 1000ms
        assert!(rule.cooldown_elapsed(9999));  // well past cooldown
    }

    #[test]
    fn test_record_firing() {
        let mut rule = ReflexRule::new(
            "test".to_string(),
            ReflexTrigger::FragilityBelow(0.5),
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "r".to_string(),
                duty: None,
            },
            1000,
        );
        rule.record_firing(100);
        assert_eq!(rule.last_fired_ms, 100);
        assert_eq!(rule.fire_count, 1);

        rule.record_firing(200);
        assert_eq!(rule.last_fired_ms, 200);
        assert_eq!(rule.fire_count, 2);
    }

    // ── Trigger evaluation tests ───────────────────────────────────

    #[test]
    fn test_fragility_below() {
        let ctx = make_context(0.15, 0, 1.0, 0, 1000);
        assert!(evaluate_trigger(&ReflexTrigger::FragilityBelow(0.3), &ctx));

        let ctx = make_context(0.5, 0, 1.0, 0, 1000);
        assert!(!evaluate_trigger(&ReflexTrigger::FragilityBelow(0.3), &ctx));

        // Exact threshold: not below
        let ctx = make_context(0.3, 0, 1.0, 0, 1000);
        assert!(!evaluate_trigger(&ReflexTrigger::FragilityBelow(0.3), &ctx));
    }

    #[test]
    fn test_orphans_above() {
        let ctx = make_context(1.0, 50, 1.0, 0, 1000);
        assert!(evaluate_trigger(&ReflexTrigger::OrphansAbove(10), &ctx));

        let ctx = make_context(1.0, 5, 1.0, 0, 1000);
        assert!(!evaluate_trigger(&ReflexTrigger::OrphansAbove(10), &ctx));

        // Exact threshold: not above
        let ctx = make_context(1.0, 10, 1.0, 0, 1000);
        assert!(!evaluate_trigger(&ReflexTrigger::OrphansAbove(10), &ctx));
    }

    #[test]
    fn test_affinity_below() {
        let ctx = make_context(1.0, 0, 0.1, 0, 1000);
        assert!(evaluate_trigger(&ReflexTrigger::AffinityBelow(0.5), &ctx));

        let ctx = make_context(1.0, 0, 0.8, 0, 1000);
        assert!(!evaluate_trigger(&ReflexTrigger::AffinityBelow(0.5), &ctx));
    }

    #[test]
    fn test_hd_distance_above() {
        let ctx = make_context(1.0, 0, 1.0, 512, 1000);
        assert!(evaluate_trigger(&ReflexTrigger::HdDistanceAbove(256), &ctx));

        let ctx = make_context(1.0, 0, 1.0, 100, 1000);
        assert!(!evaluate_trigger(&ReflexTrigger::HdDistanceAbove(256), &ctx));
    }

    #[test]
    fn test_drift_detected() {
        let mut ctx = make_context(1.0, 0, 1.0, 0, 1000);
        ctx.drift_events.push(DriftEvent {
            detector: DriftDetectorType::PageHinkley,
            channel: 3,
            timestamp_ms: 999,
            magnitude: 1.5,
        });

        // Specific channel match
        assert!(evaluate_trigger(
            &ReflexTrigger::DriftDetected {
                detector: DriftDetectorType::PageHinkley,
                channel: 3,
            },
            &ctx,
        ));

        // Wildcard channel (u16::MAX)
        assert!(evaluate_trigger(
            &ReflexTrigger::DriftDetected {
                detector: DriftDetectorType::PageHinkley,
                channel: u16::MAX,
            },
            &ctx,
        ));

        // Wrong detector type
        assert!(!evaluate_trigger(
            &ReflexTrigger::DriftDetected {
                detector: DriftDetectorType::Adwin,
                channel: 3,
            },
            &ctx,
        ));

        // Wrong channel
        assert!(!evaluate_trigger(
            &ReflexTrigger::DriftDetected {
                detector: DriftDetectorType::PageHinkley,
                channel: 7,
            },
            &ctx,
        ));
    }

    #[test]
    fn test_drift_no_events() {
        let ctx = make_context(1.0, 0, 1.0, 0, 1000);
        assert!(!evaluate_trigger(
            &ReflexTrigger::DriftDetected {
                detector: DriftDetectorType::PageHinkley,
                channel: u16::MAX,
            },
            &ctx,
        ));
    }

    // ── Compound trigger tests ─────────────────────────────────────

    #[test]
    fn test_all_compound_all_true() {
        let ctx = make_context(0.1, 50, 0.2, 500, 1000);
        let trigger = ReflexTrigger::All(vec![
            ReflexTrigger::FragilityBelow(0.3),
            ReflexTrigger::OrphansAbove(10),
            ReflexTrigger::HdDistanceAbove(256),
        ]);
        assert!(evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_all_compound_one_false() {
        let ctx = make_context(0.5, 50, 0.2, 500, 1000);
        let trigger = ReflexTrigger::All(vec![
            ReflexTrigger::FragilityBelow(0.3), // false: 0.5 >= 0.3
            ReflexTrigger::OrphansAbove(10),     // true
        ]);
        assert!(!evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_any_compound_one_true() {
        let ctx = make_context(0.5, 50, 0.8, 100, 1000);
        let trigger = ReflexTrigger::Any(vec![
            ReflexTrigger::FragilityBelow(0.3), // false
            ReflexTrigger::OrphansAbove(10),     // true
        ]);
        assert!(evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_any_compound_all_false() {
        let ctx = make_context(0.5, 5, 0.8, 100, 1000);
        let trigger = ReflexTrigger::Any(vec![
            ReflexTrigger::FragilityBelow(0.3),  // false
            ReflexTrigger::OrphansAbove(10),      // false
        ]);
        assert!(!evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_nested_compound() {
        let ctx = make_context(0.1, 50, 0.2, 500, 1000);
        let trigger = ReflexTrigger::Any(vec![
            ReflexTrigger::All(vec![
                ReflexTrigger::FragilityBelow(0.3),
                ReflexTrigger::OrphansAbove(100), // false: 50 <= 100
            ]),
            ReflexTrigger::HdDistanceAbove(256), // true
        ]);
        assert!(evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_empty_all_is_true() {
        let ctx = make_context(1.0, 0, 1.0, 0, 1000);
        // All with no sub-triggers: vacuously true
        assert!(evaluate_trigger(&ReflexTrigger::All(vec![]), &ctx));
    }

    #[test]
    fn test_empty_any_is_false() {
        let ctx = make_context(1.0, 0, 1.0, 0, 1000);
        // Any with no sub-triggers: vacuously false
        assert!(!evaluate_trigger(&ReflexTrigger::Any(vec![]), &ctx));
    }

    // ── should_fire tests ──────────────────────────────────────────

    #[test]
    fn test_should_fire_respects_cooldown() {
        let mut rule = ReflexRule::new(
            "test".to_string(),
            ReflexTrigger::FragilityBelow(0.5),
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "r".to_string(),
                duty: None,
            },
            1000,
        );
        let ctx = make_context(0.1, 0, 1.0, 0, 1000);
        assert!(rule.should_fire(&ctx));

        rule.record_firing(1000);
        let ctx = make_context(0.1, 0, 1.0, 0, 1500);
        assert!(!rule.should_fire(&ctx)); // still in cooldown

        let ctx = make_context(0.1, 0, 1.0, 0, 2000);
        assert!(rule.should_fire(&ctx)); // cooldown elapsed
    }

    // ── check_critical_fragility tests ─────────────────────────────

    #[test]
    fn test_critical_fragility_fires_below_threshold() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();

        // Fragility at 0.15 < 0.2 (critical threshold) and < 0.3 (rule threshold)
        check_critical_fragility(0.15, &mut rules, &mut actuators, 1000);

        // alarm_relay should have been fired
        assert!(actuators.states()[0].active); // alarm_relay
        assert_eq!(rules[0].fire_count, 1);
    }

    #[test]
    fn test_critical_fragility_no_fire_above_threshold() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();

        // Fragility at 0.25 >= 0.2 (critical threshold) -> no critical check
        check_critical_fragility(0.25, &mut rules, &mut actuators, 1000);

        assert!(!actuators.states()[0].active); // alarm_relay not fired
        assert_eq!(rules[0].fire_count, 0);
    }

    #[test]
    fn test_critical_fragility_respects_cooldown() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();

        // Fire once
        check_critical_fragility(0.1, &mut rules, &mut actuators, 1000);
        assert_eq!(rules[0].fire_count, 1);

        // Release the relay manually for test clarity
        actuators.release("alarm_relay");

        // Try again within cooldown
        check_critical_fragility(0.1, &mut rules, &mut actuators, 2000);
        assert_eq!(rules[0].fire_count, 1); // did not fire again

        // After cooldown
        check_critical_fragility(0.1, &mut rules, &mut actuators, 7000);
        assert_eq!(rules[0].fire_count, 2);
    }

    // ── evaluate_rules tests ───────────────────────────────────────

    #[test]
    fn test_evaluate_rules_fragility() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();
        let ctx = make_context(0.2, 0, 0.8, 100, 1000);

        evaluate_rules(&mut rules, &ctx, &mut actuators);

        // fragility_alarm: 0.2 < 0.3 -> fires
        assert!(actuators.states()[0].active);
        assert_eq!(rules[0].fire_count, 1);

        // drift_cutoff: no drift events -> does not fire
        assert!(!actuators.states()[1].active);
        assert_eq!(rules[1].fire_count, 0);

        // hd_anomaly_indicator: 100 <= 256 -> does not fire
        assert!(!actuators.states()[2].active);
        assert_eq!(rules[2].fire_count, 0);
    }

    #[test]
    fn test_evaluate_rules_drift() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();
        let mut ctx = make_context(0.8, 0, 0.9, 100, 1000);
        ctx.drift_events.push(DriftEvent {
            detector: DriftDetectorType::PageHinkley,
            channel: 5,
            timestamp_ms: 999,
            magnitude: 2.0,
        });

        evaluate_rules(&mut rules, &ctx, &mut actuators);

        // drift_cutoff fires (PH drift on channel 5, rule uses u16::MAX wildcard)
        assert!(actuators.states()[1].active);
        assert_eq!(rules[1].fire_count, 1);
    }

    #[test]
    fn test_evaluate_rules_hd_anomaly() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();
        let ctx = make_context(0.8, 0, 0.9, 512, 1000);

        evaluate_rules(&mut rules, &ctx, &mut actuators);

        // hd_anomaly_indicator: 512 > 256 -> fires PWM at 0.75
        assert!(actuators.states()[2].active);
        assert!((actuators.states()[2].duty - 0.75).abs() < f32::EPSILON);
        assert_eq!(rules[2].fire_count, 1);
    }

    #[test]
    fn test_evaluate_rules_multiple_fire() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();
        let mut ctx = make_context(0.1, 50, 0.2, 512, 1000);
        ctx.drift_events.push(DriftEvent {
            detector: DriftDetectorType::PageHinkley,
            channel: 0,
            timestamp_ms: 999,
            magnitude: 3.0,
        });

        evaluate_rules(&mut rules, &ctx, &mut actuators);

        // All three rules should fire
        assert_eq!(rules[0].fire_count, 1); // fragility_alarm
        assert_eq!(rules[1].fire_count, 1); // drift_cutoff
        assert_eq!(rules[2].fire_count, 1); // hd_anomaly_indicator
    }

    #[test]
    fn test_evaluate_rules_none_fire() {
        let mut actuators = ActuatorState::new(test_actuator_configs());
        let mut rules = default_rules();
        let ctx = make_context(0.8, 0, 0.9, 100, 1000);

        evaluate_rules(&mut rules, &ctx, &mut actuators);

        // No rules should fire
        assert_eq!(rules[0].fire_count, 0);
        assert_eq!(rules[1].fire_count, 0);
        assert_eq!(rules[2].fire_count, 0);
    }

    // ── default_rules tests ────────────────────────────────────────

    #[test]
    fn test_default_rules_count() {
        let rules = default_rules();
        assert_eq!(rules.len(), 3);
    }

    #[test]
    fn test_default_rules_names() {
        let rules = default_rules();
        assert_eq!(rules[0].name, "fragility_alarm");
        assert_eq!(rules[1].name, "drift_cutoff");
        assert_eq!(rules[2].name, "hd_anomaly_indicator");
    }

    #[test]
    fn test_default_rules_cooldowns() {
        let rules = default_rules();
        assert_eq!(rules[0].cooldown_ms, 5000);
        assert_eq!(rules[1].cooldown_ms, 10000);
        assert_eq!(rules[2].cooldown_ms, 3000);
    }

    // ── has_fragility_trigger tests ────────────────────────────────

    #[test]
    fn test_has_fragility_trigger_direct() {
        assert!(has_fragility_trigger(&ReflexTrigger::FragilityBelow(0.5)));
    }

    #[test]
    fn test_has_fragility_trigger_nested() {
        let trigger = ReflexTrigger::Any(vec![
            ReflexTrigger::HdDistanceAbove(100),
            ReflexTrigger::All(vec![
                ReflexTrigger::FragilityBelow(0.3),
                ReflexTrigger::OrphansAbove(5),
            ]),
        ]);
        assert!(has_fragility_trigger(&trigger));
    }

    #[test]
    fn test_has_fragility_trigger_absent() {
        let trigger = ReflexTrigger::Any(vec![
            ReflexTrigger::HdDistanceAbove(100),
            ReflexTrigger::OrphansAbove(5),
        ]);
        assert!(!has_fragility_trigger(&trigger));
    }

    // ── Serialization roundtrip tests ──────────────────────────────

    #[test]
    fn test_rule_serialization() {
        let rule = ReflexRule::new(
            "test_rule".to_string(),
            ReflexTrigger::All(vec![
                ReflexTrigger::FragilityBelow(0.3),
                ReflexTrigger::OrphansAbove(10),
            ]),
            ReflexAction {
                actuator_type: "relay".to_string(),
                actuator_name: "alarm_relay".to_string(),
                duty: None,
            },
            5000,
        );
        let json = serde_json::to_string(&rule).unwrap();
        let parsed: ReflexRule = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "test_rule");
        assert_eq!(parsed.cooldown_ms, 5000);
    }

    #[test]
    fn test_drift_event_serialization() {
        let event = DriftEvent {
            detector: DriftDetectorType::PageHinkley,
            channel: 7,
            timestamp_ms: 12345,
            magnitude: 3.14,
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: DriftEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.detector, DriftDetectorType::PageHinkley);
        assert_eq!(parsed.channel, 7);
    }

    // ── Temporal trigger tests (ADR-042) ─────────────────────────────

    fn make_temporal_context(
        phase_boundaries: usize,
        max_confidence: f32,
        coherence: f32,
        trend: f32,
        rupture: Option<f32>,
    ) -> ReflexContext {
        ReflexContext {
            fragility: 1.0,
            orphan_count: 0,
            mean_affinity: 1.0,
            drift_events: Vec::new(),
            hd_distance: 0,
            timestamp_ms: 1000,
            confirmed_phase_boundaries: phase_boundaries,
            max_phase_confidence: max_confidence,
            temporal_coherence: coherence,
            coherence_trend: trend,
            global_rupture_fragility: rupture,
        }
    }

    #[test]
    fn test_phase_boundary_fires_above_confidence() {
        let ctx = make_temporal_context(2, 0.85, 1.0, 0.0, None);
        assert!(evaluate_trigger(
            &ReflexTrigger::PhaseBoundary { min_confidence: 0.7 },
            &ctx,
        ));
    }

    #[test]
    fn test_phase_boundary_no_fire_below_confidence() {
        let ctx = make_temporal_context(2, 0.5, 1.0, 0.0, None);
        assert!(!evaluate_trigger(
            &ReflexTrigger::PhaseBoundary { min_confidence: 0.7 },
            &ctx,
        ));
    }

    #[test]
    fn test_phase_boundary_no_fire_zero_boundaries() {
        // High confidence but zero boundaries -> should NOT fire
        let ctx = make_temporal_context(0, 0.95, 1.0, 0.0, None);
        assert!(!evaluate_trigger(
            &ReflexTrigger::PhaseBoundary { min_confidence: 0.7 },
            &ctx,
        ));
    }

    #[test]
    fn test_coherence_degrading_fires() {
        let ctx = make_temporal_context(0, 0.0, 0.5, -0.15, None);
        assert!(evaluate_trigger(
            &ReflexTrigger::CoherenceDegrading { max_trend: -0.1 },
            &ctx,
        ));
    }

    #[test]
    fn test_coherence_degrading_no_fire_positive_trend() {
        let ctx = make_temporal_context(0, 0.0, 0.5, 0.05, None);
        assert!(!evaluate_trigger(
            &ReflexTrigger::CoherenceDegrading { max_trend: -0.1 },
            &ctx,
        ));
    }

    #[test]
    fn test_temporal_coherence_below() {
        let ctx = make_temporal_context(0, 0.0, 0.3, 0.0, None);
        assert!(evaluate_trigger(
            &ReflexTrigger::TemporalCoherenceBelow(0.5),
            &ctx,
        ));

        let ctx = make_temporal_context(0, 0.0, 0.8, 0.0, None);
        assert!(!evaluate_trigger(
            &ReflexTrigger::TemporalCoherenceBelow(0.5),
            &ctx,
        ));
    }

    #[test]
    fn test_phase_instability_fires() {
        let ctx = make_temporal_context(5, 0.9, 0.5, -0.1, None);
        assert!(evaluate_trigger(
            &ReflexTrigger::PhaseInstability { max_boundaries: 3 },
            &ctx,
        ));
    }

    #[test]
    fn test_phase_instability_no_fire_within_limit() {
        let ctx = make_temporal_context(2, 0.9, 0.5, -0.1, None);
        assert!(!evaluate_trigger(
            &ReflexTrigger::PhaseInstability { max_boundaries: 3 },
            &ctx,
        ));
    }

    #[test]
    fn test_global_rupture_below_fires() {
        let ctx = make_temporal_context(0, 0.0, 1.0, 0.0, Some(0.15));
        assert!(evaluate_trigger(
            &ReflexTrigger::GlobalRuptureBelow(0.3),
            &ctx,
        ));
    }

    #[test]
    fn test_global_rupture_below_no_fire_above_threshold() {
        let ctx = make_temporal_context(0, 0.0, 1.0, 0.0, Some(0.5));
        assert!(!evaluate_trigger(
            &ReflexTrigger::GlobalRuptureBelow(0.3),
            &ctx,
        ));
    }

    #[test]
    fn test_global_rupture_below_no_fire_when_none() {
        let ctx = make_temporal_context(0, 0.0, 1.0, 0.0, None);
        assert!(!evaluate_trigger(
            &ReflexTrigger::GlobalRuptureBelow(0.3),
            &ctx,
        ));
    }

    #[test]
    fn test_compound_temporal_and_spatial() {
        // Compound: coherence degrading AND fragility below
        let mut ctx = make_temporal_context(1, 0.8, 0.3, -0.2, Some(0.1));
        ctx.fragility = 0.15;

        let trigger = ReflexTrigger::All(vec![
            ReflexTrigger::FragilityBelow(0.3),
            ReflexTrigger::CoherenceDegrading { max_trend: -0.1 },
            ReflexTrigger::GlobalRuptureBelow(0.3),
        ]);
        assert!(evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_any_temporal_trigger() {
        let ctx = make_temporal_context(0, 0.0, 0.8, 0.05, Some(0.5));

        let trigger = ReflexTrigger::Any(vec![
            ReflexTrigger::PhaseBoundary { min_confidence: 0.7 },  // false (0 boundaries)
            ReflexTrigger::CoherenceDegrading { max_trend: -0.1 }, // false (positive trend)
            ReflexTrigger::GlobalRuptureBelow(0.3),                // false (0.5 >= 0.3)
        ]);
        assert!(!evaluate_trigger(&trigger, &ctx));

        // Now one is true
        let ctx = make_temporal_context(0, 0.0, 0.2, 0.05, Some(0.5));
        let trigger = ReflexTrigger::Any(vec![
            ReflexTrigger::TemporalCoherenceBelow(0.5), // true (0.2 < 0.5)
            ReflexTrigger::GlobalRuptureBelow(0.3),      // false
        ]);
        assert!(evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_temporal_trigger_serialization() {
        let triggers = vec![
            ReflexTrigger::PhaseBoundary { min_confidence: 0.8 },
            ReflexTrigger::CoherenceDegrading { max_trend: -0.15 },
            ReflexTrigger::TemporalCoherenceBelow(0.4),
            ReflexTrigger::PhaseInstability { max_boundaries: 5 },
            ReflexTrigger::GlobalRuptureBelow(0.2),
        ];
        for trigger in &triggers {
            let json = serde_json::to_string(trigger).unwrap();
            let parsed: ReflexTrigger = serde_json::from_str(&json).unwrap();
            let json2 = serde_json::to_string(&parsed).unwrap();
            assert_eq!(json, json2);
        }
    }

    // ── Depth-limit tests ────────────────────────────────────────────

    #[test]
    fn test_depth_limit_prevents_deep_nesting() {
        let ctx = make_context(0.1, 0, 1.0, 0, 1000);

        // Build a trigger nested 10 levels deep (exceeds MAX_TRIGGER_DEPTH=8)
        let mut trigger = ReflexTrigger::FragilityBelow(0.3);
        for _ in 0..10 {
            trigger = ReflexTrigger::All(vec![trigger]);
        }

        // Should return false due to depth limit, even though the leaf would fire
        assert!(!evaluate_trigger(&trigger, &ctx));
    }

    #[test]
    fn test_depth_within_limit_still_works() {
        let ctx = make_context(0.1, 0, 1.0, 0, 1000);

        // Build a trigger nested 7 levels deep (within MAX_TRIGGER_DEPTH=8)
        let mut trigger = ReflexTrigger::FragilityBelow(0.3);
        for _ in 0..7 {
            trigger = ReflexTrigger::All(vec![trigger]);
        }

        // Should still evaluate correctly
        assert!(evaluate_trigger(&trigger, &ctx));
    }

    // ── Serialization roundtrip tests ──────────────────────────────

    #[test]
    fn test_trigger_serialization_variants() {
        let triggers = vec![
            ReflexTrigger::FragilityBelow(0.5),
            ReflexTrigger::OrphansAbove(100),
            ReflexTrigger::AffinityBelow(0.3),
            ReflexTrigger::DriftDetected {
                detector: DriftDetectorType::Adwin,
                channel: 0,
            },
            ReflexTrigger::HdDistanceAbove(512),
            ReflexTrigger::All(vec![
                ReflexTrigger::FragilityBelow(0.2),
                ReflexTrigger::OrphansAbove(50),
            ]),
            ReflexTrigger::Any(vec![
                ReflexTrigger::HdDistanceAbove(128),
            ]),
        ];

        for trigger in &triggers {
            let json = serde_json::to_string(trigger).unwrap();
            let _parsed: ReflexTrigger = serde_json::from_str(&json).unwrap();
        }
    }
}
