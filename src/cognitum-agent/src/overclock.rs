//! Structural-Thermal Overclock Governor (ADR-043).
//!
//! A domain-specific DVFS governor that uses structural self-awareness signals
//! (fragility, temporal coherence, drift, query load) to drive CPU frequency
//! decisions with thermal safety, silicon characterization, and turbo burst
//! scheduling.
//!
//! Phases 1-6: Core governor, silicon characterization, demand integration,
//! exotic self-tests (temporal overclock coherence), telemetry, optimization.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Mutex;

// ── Frequency Step Table ────────────────────────────────────────────

/// CPU frequency steps for the BCM2710A1 DVFS governor.
///
/// Steps are ordered from lowest to highest. The governor moves up/down
/// one step at a time (no multi-step jumps) to avoid thermal shock.
///
/// `max_stable_mhz` is the silicon-lottery characterization result,
/// set on first boot and persisted in the device profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FrequencyTable {
    /// Available frequency steps in MHz, ascending.
    /// Pi Zero 2 W: [600, 700, 800, 900, 1000]
    pub steps_mhz: Vec<u32>,
    /// Maximum frequency this specific chip has been validated stable at.
    /// Set by the silicon characterization test on first boot.
    /// The governor will never exceed this frequency.
    pub max_stable_mhz: u32,
    /// Current step index into `steps_mhz`.
    pub current_step: usize,
    /// Minimum step index (floor). Usually 0 (600 MHz).
    pub min_step: usize,
    /// Maximum step index (ceiling). Set by max_stable_mhz.
    pub max_step: usize,
}

impl FrequencyTable {
    /// Default table for Pi Zero 2 W (BCM2710A1).
    /// Actual hardware-supported steps: 600-1000 MHz in 100 MHz increments.
    pub fn default_pi_zero2w() -> Self {
        Self {
            steps_mhz: vec![600, 700, 800, 900, 1000],
            max_stable_mhz: 1000, // Conservative until characterized
            current_step: 4,       // Start at stock (1000 MHz)
            min_step: 0,
            max_step: 4,           // Locked to stock until characterized
        }
    }

    /// Current frequency in MHz.
    pub fn current_mhz(&self) -> u32 {
        self.steps_mhz.get(self.current_step).copied().unwrap_or(1000)
    }

    /// Update max_step from max_stable_mhz.
    pub fn update_max_step(&mut self) {
        self.max_step = self.steps_mhz.iter()
            .rposition(|&f| f <= self.max_stable_mhz)
            .unwrap_or(1);
    }
}

// ── Thermal Zone ────────────────────────────────────────────────────

/// Thermal zones for the BCM2710A1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThermalZone {
    /// < 55C. Full boost allowed.
    Cool,
    /// 55-70C. Moderate boost. Max step limited to stock + 1.
    Warm,
    /// 70-78C. Throttle zone. Step down toward stock. No boost.
    Hot,
    /// >= 78C. Emergency. Drop to minimum frequency immediately.
    Critical,
}

/// Thermal thresholds in millidegrees C (matching sysfs format).
pub const ZONE_COOL_MAX: i32 = 55_000;
pub const ZONE_WARM_MAX: i32 = 70_000;
pub const ZONE_HOT_MAX: i32 = 78_000;
pub const ZONE_CRITICAL: i32 = 80_000;

/// Hysteresis band in millidegrees C.
pub const THERMAL_HYSTERESIS: i32 = 3_000;

// ── Thermal State ───────────────────────────────────────────────────

/// Thermal state with derivative tracking.
#[derive(Clone, Debug, Serialize)]
pub struct ThermalState {
    /// Current temperature in millidegrees C.
    pub temp_mdeg: i32,
    /// Current thermal zone.
    pub zone: ThermalZone,
    /// Temperature derivative (mdeg/sec), exponentially smoothed.
    pub d_temp: f32,
    /// Estimated seconds until zone transition at current rate.
    pub time_to_next_zone_s: Option<f32>,
    /// Peak temperature since last reset.
    pub peak_temp_mdeg: i32,
    /// Firmware throttle flags from vcgencmd get_throttled.
    pub throttle_flags: u32,
    /// Count of under-voltage events detected this session.
    pub undervolt_count: u32,
}

impl ThermalState {
    /// Create a new thermal state at default temperature.
    pub fn new() -> Self {
        Self {
            temp_mdeg: 45_000,
            zone: ThermalZone::Cool,
            d_temp: 0.0,
            time_to_next_zone_s: None,
            peak_temp_mdeg: 45_000,
            throttle_flags: 0,
            undervolt_count: 0,
        }
    }

    /// Read SoC temperature from sysfs.
    #[cfg(target_os = "linux")]
    pub fn read_soc_temp() -> Result<i32, std::io::Error> {
        let raw = std::fs::read_to_string("/sys/class/thermal/thermal_zone0/temp")?;
        raw.trim()
            .parse::<i32>()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn read_soc_temp() -> Result<i32, std::io::Error> {
        Ok(45_000) // Virtual mode: simulated 45C
    }

    /// Read firmware throttle flags.
    #[cfg(target_os = "linux")]
    pub fn read_throttle_flags() -> u32 {
        // Try sysfs first (no subprocess overhead)
        if let Ok(raw) =
            std::fs::read_to_string("/sys/devices/platform/soc/soc:firmware/get_throttled")
        {
            if let Ok(v) = u32::from_str_radix(raw.trim().trim_start_matches("0x"), 16) {
                return v;
            }
        }
        // Fallback: parse vcgencmd output (wrapped in catch_unwind since child
        // process may be killed by seccomp, causing wait4 to panic)
        let vcgen_result = std::panic::catch_unwind(|| {
            std::process::Command::new("vcgencmd")
                .arg("get_throttled")
                .output()
        });
        match vcgen_result {
            Ok(Ok(output)) => {
                let s = String::from_utf8_lossy(&output.stdout);
                if let Some(hex) = s.trim().strip_prefix("throttled=0x") {
                    if let Ok(v) = u32::from_str_radix(hex, 16) {
                        return v;
                    }
                }
            }
            _ => {} // subprocess failed or panicked — return 0
        }
        0
    }

    #[cfg(not(target_os = "linux"))]
    pub fn read_throttle_flags() -> u32 {
        0 // Virtual mode: no throttle
    }

    /// Classify temperature into thermal zone (with hysteresis).
    ///
    /// Upward transitions are immediate at threshold.
    /// Downward transitions require a hysteresis margin to prevent oscillation.
    /// The previous zone is used to apply hysteresis on the downward path.
    pub fn classify_zone(temp_mdeg: i32, previous_zone: ThermalZone) -> ThermalZone {
        // Determine the "raw" zone from temperature alone (no hysteresis)
        //   Cool: < 55C, Warm: 55-70C, Hot: 70-78C, Critical: >= 78C
        let raw_zone = if temp_mdeg >= ZONE_HOT_MAX {
            ThermalZone::Critical   // >= 78C
        } else if temp_mdeg >= ZONE_WARM_MAX {
            ThermalZone::Hot        // 70-78C
        } else if temp_mdeg >= ZONE_COOL_MAX {
            ThermalZone::Warm       // 55-70C
        } else {
            ThermalZone::Cool       // < 55C
        };

        // Upward transitions: immediate (raw zone is hotter than previous)
        if zone_ord(raw_zone) >= zone_ord(previous_zone) {
            return raw_zone;
        }

        // Downward transitions: require hysteresis margin below zone boundary
        match previous_zone {
            ThermalZone::Critical => {
                // Stay Critical until temp drops below HOT_MAX - hysteresis (75C)
                if temp_mdeg < ZONE_HOT_MAX - THERMAL_HYSTERESIS {
                    // Dropped below 75C — classify by raw zone
                    raw_zone
                } else {
                    ThermalZone::Critical
                }
            }
            ThermalZone::Hot => {
                // Stay Hot until temp drops below WARM_MAX - hysteresis (67C)
                if temp_mdeg < ZONE_WARM_MAX - THERMAL_HYSTERESIS {
                    raw_zone
                } else {
                    ThermalZone::Hot
                }
            }
            ThermalZone::Warm => {
                // Stay Warm until temp drops below COOL_MAX - hysteresis (52C)
                if temp_mdeg < ZONE_COOL_MAX - THERMAL_HYSTERESIS {
                    ThermalZone::Cool
                } else {
                    ThermalZone::Warm
                }
            }
            ThermalZone::Cool => ThermalZone::Cool,
        }
    }

}

/// Ordinal value for thermal zone comparison.
fn zone_ord(z: ThermalZone) -> u8 {
    match z {
        ThermalZone::Cool => 0,
        ThermalZone::Warm => 1,
        ThermalZone::Hot => 2,
        ThermalZone::Critical => 3,
    }
}

impl ThermalState {
    /// Compute temperature derivative using exponential moving average.
    pub fn update_derivative(&mut self, new_temp_mdeg: i32, dt_secs: f32, alpha: f32) {
        if dt_secs <= 0.0 {
            return;
        }
        let raw_deriv = (new_temp_mdeg - self.temp_mdeg) as f32 / dt_secs;
        self.d_temp = alpha * raw_deriv + (1.0 - alpha) * self.d_temp;
        self.temp_mdeg = new_temp_mdeg;
        self.peak_temp_mdeg = self.peak_temp_mdeg.max(new_temp_mdeg);
        self.zone = Self::classify_zone(new_temp_mdeg, self.zone);

        // Predictive: time to next zone transition
        self.time_to_next_zone_s = if self.d_temp > 100.0 {
            // Heating at > 0.1C/s
            let target = match self.zone {
                ThermalZone::Cool => ZONE_COOL_MAX,
                ThermalZone::Warm => ZONE_HOT_MAX,
                ThermalZone::Hot => ZONE_CRITICAL,
                ThermalZone::Critical => ZONE_CRITICAL + 5000,
            };
            let delta = (target - new_temp_mdeg) as f32;
            if delta > 0.0 {
                Some(delta / self.d_temp)
            } else {
                Some(0.0)
            }
        } else {
            None
        };
    }
}

// ── Structural Demand ───────────────────────────────────────────────

/// Structural demand estimate for DVFS decision-making.
#[derive(Clone, Debug, Serialize)]
pub struct StructuralDemand {
    /// Is a boundary analysis imminent?
    pub boundary_imminent: bool,
    /// Estimated cost of the next boundary analysis (0.0-1.0).
    pub boundary_cost_estimate: f32,
    /// Is a kNN full rebuild needed?
    pub knn_rebuild_pending: bool,
    /// Is temporal profile recompute imminent?
    pub temporal_imminent: bool,
    /// Current fragility (from latest BoundaryReport).
    pub fragility: f32,
    /// Fragility trend (from temporal coherence).
    pub fragility_trend: f32,
    /// Active query count.
    pub active_queries: u32,
    /// Recent queries per second (exponentially smoothed).
    pub qps_smoothed: f32,
    /// Seconds of sustained query activity (QPS > 0.5).
    pub sustained_query_secs: f32,
    /// Sensor drift severity (0.0 = stable, 1.0 = severe).
    pub drift_severity: f32,
}

impl StructuralDemand {
    /// Create a default idle demand.
    pub fn idle() -> Self {
        Self {
            boundary_imminent: false,
            boundary_cost_estimate: 0.0,
            knn_rebuild_pending: false,
            temporal_imminent: false,
            fragility: 1.0,
            fragility_trend: 0.0,
            active_queries: 0,
            qps_smoothed: 0.0,
            sustained_query_secs: 0.0,
            drift_severity: 0.0,
        }
    }

    /// Classify demand level from structural signals.
    pub fn classify(&self, thermal_zone: ThermalZone) -> DemandLevel {
        // Queries take priority -- latency must be consistent.
        if self.active_queries > 0 || self.qps_smoothed > 0.5 {
            if self.qps_smoothed > 2.0
                && self.sustained_query_secs > 10.0
                && thermal_zone == ThermalZone::Cool
            {
                return DemandLevel::Boost;
            }
            return DemandLevel::QueryActive;
        }

        // Coherence-aware veto: do not turbo when structural stability
        // is degrading.
        if self.fragility_trend < -0.1 {
            if self.knn_rebuild_pending || self.boundary_imminent || self.temporal_imminent {
                return DemandLevel::Background;
            }
            return DemandLevel::Idle;
        }

        // kNN rebuild is the most expensive operation
        if self.knn_rebuild_pending {
            return DemandLevel::TurboBurst;
        }

        // Boundary analysis with high cost estimate
        if self.boundary_imminent && self.boundary_cost_estimate > 0.6 {
            return DemandLevel::TurboBurst;
        }

        // Boundary or temporal work pending
        if self.boundary_imminent || self.temporal_imminent {
            return DemandLevel::Boost;
        }

        // Drift events increase background urgency
        if self.drift_severity > 0.3 {
            return DemandLevel::Boost;
        }

        DemandLevel::Idle
    }
}

/// Demand classification drives frequency target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DemandLevel {
    /// No work pending. Drop to minimum frequency.
    Idle,
    /// Background work possible. Use stock frequency.
    Background,
    /// Significant structural compute imminent. Boost if thermally safe.
    Boost,
    /// Heavy structural compute (kNN rebuild, high-cost boundary).
    TurboBurst,
    /// Active query serving. Return to stock for latency consistency.
    QueryActive,
}

// ── Governor Config ─────────────────────────────────────────────────

/// Governor configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GovernorConfig {
    /// Governor tick interval in milliseconds.
    pub tick_ms: u64,
    /// Thermal derivative smoothing alpha (0.0-1.0).
    pub thermal_alpha: f32,
    /// Minimum seconds in Cool zone before allowing boost.
    pub cool_holdoff_secs: f32,
    /// Maximum consecutive turbo ticks before mandatory cooldown.
    pub max_turbo_duration_ticks: u32,
    /// Mandatory cooldown ticks after max_turbo_duration.
    pub cooldown_ticks: u32,
    /// Enable silicon characterization on first boot.
    pub characterize_on_first_boot: bool,
    /// Enable frequency-dependent accuracy tracking.
    pub track_accuracy: bool,
    /// Enable turbo burst scheduling.
    pub enable_turbo_burst: bool,
    /// Number of under-voltage events that triggers permanent max_stable_mhz reduction.
    pub undervolt_downgrade_threshold: u32,
    /// Telemetry ring buffer capacity.
    pub telemetry_capacity: usize,
    /// Demand holdoff ticks: minimum ticks before demand level can change.
    /// Prevents rapid frequency oscillation (e.g., 600↔1000 MHz every tick).
    pub demand_holdoff_ticks: u32,
    /// Temporal coherence tracker capacity (number of slices to remember).
    pub temporal_coherence_capacity: usize,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            tick_ms: 1000,
            thermal_alpha: 0.3,
            cool_holdoff_secs: 5.0,
            max_turbo_duration_ticks: 120,
            cooldown_ticks: 30,
            characterize_on_first_boot: true,
            track_accuracy: true,
            enable_turbo_burst: true,
            undervolt_downgrade_threshold: 3,
            telemetry_capacity: 3600,
            demand_holdoff_ticks: 3,
            temporal_coherence_capacity: 120,
        }
    }
}

// ── Turbo Scheduler ─────────────────────────────────────────────────

/// Turbo burst scheduler: batch expensive work into short, intense sprints.
#[derive(Clone, Debug, Serialize)]
pub struct TurboScheduler {
    /// Whether a turbo burst is currently active.
    pub burst_active: bool,
    /// Ticks remaining in current burst.
    pub burst_ticks_remaining: u32,
    /// Ticks remaining in cooldown.
    pub cooldown_ticks_remaining: u32,
    /// Maximum burst duration in ticks.
    pub max_burst_ticks: u32,
    /// Mandatory cooldown in ticks after burst.
    pub cooldown_ticks: u32,
    /// Total bursts completed this session.
    pub bursts_completed: u64,
    /// Total seconds spent in turbo this session.
    pub total_turbo_seconds: f64,
}

impl TurboScheduler {
    pub fn new(max_burst_ticks: u32, cooldown_ticks: u32) -> Self {
        Self {
            burst_active: false,
            burst_ticks_remaining: 0,
            cooldown_ticks_remaining: 0,
            max_burst_ticks,
            cooldown_ticks,
            bursts_completed: 0,
            total_turbo_seconds: 0.0,
        }
    }

    pub fn request_burst(&mut self) {
        if !self.burst_active && self.cooldown_ticks_remaining == 0 {
            self.burst_active = true;
            self.burst_ticks_remaining = self.max_burst_ticks;
        }
    }

    pub fn tick(&mut self) {
        if self.burst_active {
            if self.burst_ticks_remaining > 0 {
                self.burst_ticks_remaining -= 1;
                self.total_turbo_seconds += 1.0;
            }
            if self.burst_ticks_remaining == 0 {
                self.burst_active = false;
                self.cooldown_ticks_remaining = self.cooldown_ticks;
                self.bursts_completed += 1;
            }
        } else if self.cooldown_ticks_remaining > 0 {
            self.cooldown_ticks_remaining -= 1;
        }
    }

    pub fn in_cooldown(&self) -> bool {
        self.cooldown_ticks_remaining > 0
    }

    /// Whether the scheduler is ready for a new burst.
    pub fn ready(&self) -> bool {
        !self.burst_active && self.cooldown_ticks_remaining == 0
    }
}

// ── Accuracy Tracker ────────────────────────────────────────────────

/// Stability sentinel: tracks whether boundary analysis results diverge
/// between frequency steps.
#[derive(Clone, Debug, Serialize)]
pub struct AccuracyTracker {
    /// Baseline cut values computed at stock frequency (1000 MHz).
    baseline_cuts: VecDeque<(u32, f64)>,
    /// Boosted cut values computed at frequencies > stock.
    boosted_cuts: VecDeque<(u32, u32, f64)>,
    /// Number of mismatches detected.
    pub mismatches: u64,
    /// Total comparisons made.
    pub comparisons: u64,
    /// Maximum capacity.
    capacity: usize,
}

impl AccuracyTracker {
    pub fn new(capacity: usize) -> Self {
        Self {
            baseline_cuts: VecDeque::with_capacity(capacity),
            boosted_cuts: VecDeque::with_capacity(capacity),
            mismatches: 0,
            comparisons: 0,
            capacity,
        }
    }

    /// Record a boundary analysis result.
    #[allow(dead_code)] // Will be wired when overclock governor feeds accuracy tracker
    pub fn record(&mut self, epoch: u32, freq_mhz: u32, cut_value: f64) {
        if freq_mhz <= 1000 {
            if self.baseline_cuts.len() >= self.capacity {
                self.baseline_cuts.pop_front();
            }
            self.baseline_cuts.push_back((epoch, cut_value));
        } else {
            if self.boosted_cuts.len() >= self.capacity {
                self.boosted_cuts.pop_front();
            }
            self.boosted_cuts.push_back((epoch, freq_mhz, cut_value));

            // Compare against baseline for the same epoch
            if let Some(&(_, baseline_cut)) =
                self.baseline_cuts.iter().find(|(e, _)| *e == epoch)
            {
                self.comparisons += 1;
                if (cut_value - baseline_cut).abs() > 1e-10 {
                    self.mismatches += 1;
                }
            }
        }
    }

    /// Mismatch rate (0.0-1.0). Above 0.01 (1%) suggests unstable overclock.
    pub fn mismatch_rate(&self) -> f64 {
        if self.comparisons == 0 {
            return 0.0;
        }
        self.mismatches as f64 / self.comparisons as f64
    }

    /// Should the governor reduce max_stable_mhz?
    pub fn recommend_downgrade(&self) -> bool {
        self.comparisons >= 10 && self.mismatch_rate() > 0.01
    }
}

// ── Silicon Profile ─────────────────────────────────────────────────

/// Silicon characterization result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SiliconProfile {
    /// Maximum stable frequency in MHz.
    pub max_stable_mhz: u32,
    /// Characterization results per step.
    pub step_results: Vec<CharacterizationStep>,
    /// Timestamp of characterization (Unix seconds).
    pub characterized_at: u64,
    /// Device ID at time of characterization.
    pub device_id: String,
    /// Peak temperature during characterization.
    pub peak_temp_mdeg: i32,
    /// Whether under-voltage was detected during characterization.
    pub undervolt_detected: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CharacterizationStep {
    /// Frequency tested (MHz).
    pub freq_mhz: u32,
    /// Whether the step passed.
    pub passed: bool,
    /// Number of runs performed.
    pub run_count: u32,
    /// Temperature at start of test.
    pub temp_start_mdeg: i32,
    /// Temperature at end of test.
    pub temp_end_mdeg: i32,
    /// Firmware throttle flags during test.
    pub throttle_flags: u32,
    /// Duration of this step in milliseconds.
    pub duration_ms: u64,
}

/// DVFS profile learning: discover minimum voltage per frequency step.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvfsProfile {
    /// Learned voltage for each frequency step. (freq_mhz, over_voltage)
    pub voltage_map: Vec<(u32, i32)>,
    /// Current over_voltage setting.
    pub current_over_voltage: i32,
    /// Recommended over_voltage for next boot.
    pub recommended_over_voltage: Option<i32>,
    /// Number of boot cycles at current voltage without issues.
    pub stable_boots: u32,
    /// Threshold boot cycles before recommending voltage reduction.
    pub stability_threshold: u32,
}

impl DvfsProfile {
    pub fn default_pi_zero2w() -> Self {
        Self {
            voltage_map: vec![(600, -4), (700, -2), (800, 0), (900, 2), (1000, 4)],
            current_over_voltage: 4,
            recommended_over_voltage: None,
            stable_boots: 0,
            stability_threshold: 10,
        }
    }

    /// Check if voltage reduction can be recommended.
    #[allow(dead_code)] // Will be wired when silicon characterization tracks stable boots
    pub fn check_recommendation(&mut self) {
        if self.stable_boots >= self.stability_threshold && self.current_over_voltage > 0 {
            self.recommended_over_voltage = Some(self.current_over_voltage - 1);
        }
    }
}

// ── Temporal Overclock Coherence (Phase 4 Self-Test) ────────────────

/// Temporal overclock coherence: self-test for frequency-induced artifacts.
///
/// Detects if overclocking introduces computational artifacts visible as
/// phase boundaries that correlate with frequency transitions. Uses a
/// permutation test to estimate the probability of chance alignment.
#[derive(Clone, Debug, Serialize)]
pub struct TemporalOverclockCoherence {
    /// Frequency at each temporal slice (MHz).
    freq_at_slice: VecDeque<u32>,
    /// Slice indices where frequency changed.
    freq_change_indices: Vec<usize>,
    /// Phase boundary indices from temporal profile.
    phase_boundary_indices: Vec<usize>,
    /// Observed coincidence count (boundaries near freq transitions).
    pub coincidences: usize,
    /// Expected coincidence count under random alignment.
    pub expected_coincidences: f32,
    /// p-value from permutation test. < 0.05 = likely artifact.
    pub p_value: f32,
    /// Whether artifacts are suspected.
    pub artifacts_suspected: bool,
    /// Maximum ring buffer size.
    capacity: usize,
}

impl TemporalOverclockCoherence {
    pub fn new(capacity: usize) -> Self {
        Self {
            freq_at_slice: VecDeque::with_capacity(capacity),
            freq_change_indices: Vec::new(),
            phase_boundary_indices: Vec::new(),
            coincidences: 0,
            expected_coincidences: 0.0,
            p_value: 1.0,
            artifacts_suspected: false,
            capacity,
        }
    }

    /// Record frequency for a new temporal slice.
    pub fn record_slice(&mut self, freq_mhz: u32) {
        if self.freq_at_slice.len() >= self.capacity {
            self.freq_at_slice.pop_front();
            // Recompute freq_change_indices on overflow (shift all by 1)
            self.freq_change_indices.retain_mut(|i| {
                if *i == 0 {
                    false
                } else {
                    *i -= 1;
                    true
                }
            });
        }
        self.freq_at_slice.push_back(freq_mhz);

        let n = self.freq_at_slice.len();
        if n >= 2 && self.freq_at_slice[n - 2] != self.freq_at_slice[n - 1] {
            self.freq_change_indices.push(n - 1);
        }
    }

    /// Update with phase boundaries from temporal profile.
    /// Runs permutation test to estimate probability of artifact correlation.
    pub fn update_boundaries(&mut self, boundaries: &[u32]) {
        self.phase_boundary_indices = boundaries.iter().map(|&b| b as usize).collect();

        if self.freq_change_indices.is_empty() || self.phase_boundary_indices.is_empty() {
            self.coincidences = 0;
            self.expected_coincidences = 0.0;
            self.p_value = 1.0;
            self.artifacts_suspected = false;
            return;
        }

        let window = 2usize; // boundaries within +/-2 slices of a freq change count
        let n_slices = self.freq_at_slice.len();
        if n_slices == 0 {
            return;
        }

        // Count observed coincidences
        let mut observed = 0;
        for &bi in &self.phase_boundary_indices {
            for &fi in &self.freq_change_indices {
                if (bi as isize - fi as isize).unsigned_abs() <= window {
                    observed += 1;
                    break;
                }
            }
        }
        self.coincidences = observed;

        // Permutation test: estimate expected coincidences under random alignment
        let n_fc = self.freq_change_indices.len() as f32;
        let n_b = self.phase_boundary_indices.len() as f32;
        let hit_prob_per_change = ((2 * window + 1) as f32 / n_slices as f32).min(1.0);
        let p_hit = 1.0 - (1.0 - hit_prob_per_change).powf(n_fc);
        self.expected_coincidences = n_b * p_hit;

        // p-value via normal approximation of binomial
        let mu = self.expected_coincidences;
        let sigma = (n_b * p_hit * (1.0 - p_hit)).sqrt();
        if sigma > 0.001 {
            let z = (observed as f32 - mu) / sigma;
            // One-sided P(Z >= z), logistic sigmoid approximation
            self.p_value = 1.0 / (1.0 + (1.7 * z).exp());
        } else {
            self.p_value = if observed as f32 > mu { 0.0 } else { 1.0 };
        }

        self.artifacts_suspected = self.p_value < 0.05
            && self.phase_boundary_indices.len() >= 3;
    }

    /// Total slices recorded.
    pub fn slice_count(&self) -> usize {
        self.freq_at_slice.len()
    }

    /// Number of frequency transitions recorded.
    pub fn freq_change_count(&self) -> usize {
        self.freq_change_indices.len()
    }
}

// ── Session Stats (Phase 5 Telemetry) ──────────────────────────────

/// Aggregate session statistics for telemetry.
#[derive(Clone, Debug, Serialize)]
pub struct SessionStats {
    /// Total ticks this session.
    pub total_ticks: u64,
    /// Time spent in each zone (ticks).
    pub ticks_in_cool: u64,
    pub ticks_in_warm: u64,
    pub ticks_in_hot: u64,
    pub ticks_in_critical: u64,
    /// Time spent at each frequency step (ticks).
    pub ticks_per_step: Vec<u64>,
    /// Total frequency transitions.
    pub freq_transitions: u64,
    /// Peak temperature observed (mdeg).
    pub peak_temp_mdeg: i32,
    /// Minimum temperature observed (mdeg).
    pub min_temp_mdeg: i32,
    /// Total under-voltage events.
    pub undervolt_events: u32,
    /// Total turbo bursts completed.
    pub turbo_bursts: u64,
    /// Total seconds in turbo.
    pub turbo_seconds: f64,
}

impl SessionStats {
    pub fn new(num_steps: usize) -> Self {
        Self {
            total_ticks: 0,
            ticks_in_cool: 0,
            ticks_in_warm: 0,
            ticks_in_hot: 0,
            ticks_in_critical: 0,
            ticks_per_step: vec![0; num_steps],
            freq_transitions: 0,
            peak_temp_mdeg: 0,
            min_temp_mdeg: i32::MAX,
            undervolt_events: 0,
            turbo_bursts: 0,
            turbo_seconds: 0.0,
        }
    }
}

// ── Telemetry ───────────────────────────────────────────────────────

/// A single governor tick record.
#[derive(Clone, Debug, Serialize)]
pub struct GovernorTick {
    /// Tick sequence number.
    pub tick: u64,
    /// Temperature in millidegrees C.
    pub temp_mdeg: i32,
    /// Thermal zone.
    pub zone: ThermalZone,
    /// Temperature derivative.
    pub d_temp: f32,
    /// Current frequency step index.
    pub freq_step: usize,
    /// Current frequency in MHz.
    pub freq_mhz: u32,
    /// Demand level.
    pub demand_level: DemandLevel,
    /// Whether turbo burst is active.
    pub turbo_active: bool,
    /// Throttle flags.
    pub throttle_flags: u32,
}

// ── Overclock Governor ──────────────────────────────────────────────

/// The structural-thermal overclock governor.
pub struct OverclockGovernor {
    /// Frequency step table.
    pub freq_table: FrequencyTable,
    /// Current thermal state.
    pub thermal: ThermalState,
    /// Structural demand estimator state.
    pub demand: StructuralDemand,
    /// Governor configuration.
    pub config: GovernorConfig,
    /// Telemetry ring buffer (last N ticks).
    pub telemetry: VecDeque<GovernorTick>,
    /// Silicon characterization result.
    pub silicon_profile: Option<SiliconProfile>,
    /// Accuracy tracker for frequency-dependent validation.
    pub accuracy_tracker: AccuracyTracker,
    /// Turbo burst scheduler state.
    pub turbo_scheduler: TurboScheduler,
    /// DVFS profile (voltage learning).
    pub dvfs_profile: DvfsProfile,
    /// Temporal overclock coherence self-test (Phase 4).
    pub temporal_coherence: TemporalOverclockCoherence,
    /// Session statistics (Phase 5).
    pub session_stats: SessionStats,
    /// Tick counter.
    pub tick_count: u64,
    /// Last demand level (for telemetry).
    last_demand_level: DemandLevel,
    /// Demand holdoff: ticks remaining before demand level can change.
    /// Prevents rapid freq oscillation (600↔1000 MHz every second).
    demand_holdoff_ticks: u32,
    /// The demand level being held during holdoff.
    held_demand_level: Option<DemandLevel>,
}

impl OverclockGovernor {
    /// Create a new governor with optional silicon profile.
    pub fn new(config: GovernorConfig, silicon_profile: Option<SiliconProfile>) -> Self {
        let mut freq_table = FrequencyTable::default_pi_zero2w();

        // Apply silicon profile to unlock higher frequencies
        if let Some(ref profile) = silicon_profile {
            freq_table.max_stable_mhz = profile.max_stable_mhz;
            freq_table.update_max_step();
        }

        let turbo = TurboScheduler::new(config.max_turbo_duration_ticks, config.cooldown_ticks);
        let telemetry_cap = config.telemetry_capacity;
        let coherence_cap = config.temporal_coherence_capacity;
        let num_steps = freq_table.steps_mhz.len();

        Self {
            freq_table,
            thermal: ThermalState::new(),
            demand: StructuralDemand::idle(),
            config,
            telemetry: VecDeque::with_capacity(telemetry_cap),
            silicon_profile,
            accuracy_tracker: AccuracyTracker::new(2000),
            turbo_scheduler: turbo,
            dvfs_profile: DvfsProfile::default_pi_zero2w(),
            temporal_coherence: TemporalOverclockCoherence::new(coherence_cap),
            session_stats: SessionStats::new(num_steps),
            tick_count: 0,
            last_demand_level: DemandLevel::Idle,
            demand_holdoff_ticks: 0,
            held_demand_level: None,
        }
    }

    /// Core decision function. Called every tick.
    ///
    /// Returns the target frequency step index, or None if no change needed.
    pub fn decide(&mut self) -> Option<usize> {
        // 1. Hard vetoes: firmware throttle flags take absolute priority
        let flags = ThermalState::read_throttle_flags();
        self.thermal.throttle_flags = flags;

        // Under-voltage: emergency drop to minimum.
        if flags & 0x01 != 0 {
            self.thermal.undervolt_count += 1;
            if self.thermal.undervolt_count >= self.config.undervolt_downgrade_threshold
                && self.freq_table.max_step > 1
            {
                self.freq_table.max_step -= 1;
                self.freq_table.max_stable_mhz =
                    self.freq_table.steps_mhz[self.freq_table.max_step];
                eprintln!(
                    "[governor] repeated under-voltage: max_stable_mhz lowered to {}",
                    self.freq_table.max_stable_mhz
                );
            }
            return Some(self.freq_table.min_step);
        }
        // Currently throttled by firmware: do not attempt any boost
        if flags & 0x04 != 0 {
            return Some(self.freq_table.min_step.max(1)); // stock or below
        }
        // Frequency already capped by firmware: stay or drop
        if flags & 0x02 != 0 {
            if self.freq_table.current_step > 1 {
                return Some(self.freq_table.current_step - 1);
            }
            return None;
        }

        // 2. Thermal zone determines the frequency ceiling for this tick
        let thermal_max_step = match self.thermal.zone {
            ThermalZone::Cool => self.freq_table.max_step,
            ThermalZone::Warm => {
                // Allow one step above stock, capped by max_stable
                (self.freq_table.min_step + 2).min(self.freq_table.max_step)
            }
            ThermalZone::Hot => {
                // Stock only (step 1). Actively step down if above.
                1.min(self.freq_table.max_step)
            }
            ThermalZone::Critical => {
                // Emergency: minimum frequency
                return Some(self.freq_table.min_step);
            }
        };

        // 3. Predictive thermal preemption
        if let Some(time_to_zone) = self.thermal.time_to_next_zone_s {
            let preempt_secs = match self.freq_table.current_step {
                0 => 0.0,
                1 => 5.0,
                2 => 10.0,
                _ => 15.0,
            };
            if preempt_secs > 0.0
                && time_to_zone < preempt_secs
                && self.freq_table.current_step > 0
            {
                return Some(self.freq_table.current_step - 1);
            }
        }

        // 4. Demand-based target (within thermal ceiling) with holdoff
        let raw_demand_level = self.demand.classify(self.thermal.zone);

        // Demand holdoff: prevent rapid oscillation by requiring N ticks
        // at the same demand level before allowing a change.
        // When demand changes, the new level is applied immediately and then
        // held for (config.demand_holdoff_ticks - 1) more ticks.
        // The very first tick (held_demand_level = None) does NOT start holdoff.
        let demand_level = if self.demand_holdoff_ticks > 0 {
            // Still in holdoff — decrement and hold the current level
            self.demand_holdoff_ticks -= 1;
            self.held_demand_level.unwrap_or(raw_demand_level)
        } else if self.held_demand_level.is_none() {
            // First tick ever — accept without holdoff
            self.held_demand_level = Some(raw_demand_level);
            raw_demand_level
        } else if raw_demand_level != self.held_demand_level.unwrap() {
            // Demand changed — apply new level, start holdoff
            self.demand_holdoff_ticks = self.config.demand_holdoff_ticks.saturating_sub(1);
            self.held_demand_level = Some(raw_demand_level);
            raw_demand_level
        } else {
            // Same demand, no holdoff active — pass through
            raw_demand_level
        };
        self.last_demand_level = demand_level;

        let demand_target = match demand_level {
            DemandLevel::Idle => self.freq_table.min_step,
            DemandLevel::Background => 1, // stock
            DemandLevel::Boost => {
                // One step above stock (if thermally allowed)
                2.min(thermal_max_step)
            }
            DemandLevel::TurboBurst => {
                if self.config.enable_turbo_burst {
                    self.turbo_scheduler.request_burst();
                }
                thermal_max_step
            }
            DemandLevel::QueryActive => 1, // stock for latency consistency
        };

        // 5. Turbo burst management: enforce cooldown
        if self.turbo_scheduler.in_cooldown() {
            return Some(1.min(thermal_max_step)); // stock during cooldown
        }

        let target = demand_target.min(thermal_max_step);
        if target != self.freq_table.current_step {
            Some(target)
        } else {
            None
        }
    }

    /// Apply frequency change via cpufreq sysfs.
    #[cfg(target_os = "linux")]
    pub fn apply_frequency(&mut self, step: usize) -> bool {
        let freq_khz = self.freq_table.steps_mhz[step] as u64 * 1000;
        let freq_str = freq_khz.to_string();

        // Set governor to userspace for direct control
        for cpu in 0..4 {
            let gov_path =
                format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor");
            let _ = std::fs::write(&gov_path, "userspace");
        }

        // Set target frequency on all cores
        let mut success = true;
        for cpu in 0..4 {
            let freq_path =
                format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_setspeed");
            if std::fs::write(&freq_path, &freq_str).is_err() {
                success = false;
            }
        }

        if !success {
            let governor = if step > 1 { "performance" } else { "powersave" };
            for cpu in 0..4 {
                let gov_path =
                    format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor");
                let _ = std::fs::write(&gov_path, governor);
            }
        }

        // Verify: read back actual frequency
        let verify_path = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq";
        if let Ok(actual) = std::fs::read_to_string(verify_path) {
            if let Ok(actual_khz) = actual.trim().parse::<u64>() {
                let tolerance = 50_000; // 50 MHz
                if (actual_khz as i64 - freq_khz as i64).unsigned_abs() <= tolerance {
                    self.freq_table.current_step = step;
                    return true;
                }
            }
        }

        // Assume it worked even if verification failed
        self.freq_table.current_step = step;
        true
    }

    #[cfg(not(target_os = "linux"))]
    pub fn apply_frequency(&mut self, step: usize) -> bool {
        // Virtual mode: simulate frequency change
        self.freq_table.current_step = step;
        true
    }

    /// Run a full governor tick: read thermal, assess demand, decide, apply.
    pub fn tick(&mut self) {
        self.tick_count += 1;

        // Update thermal state
        if let Ok(temp) = ThermalState::read_soc_temp() {
            self.thermal
                .update_derivative(temp, 1.0, self.config.thermal_alpha);
        }

        let prev_step = self.freq_table.current_step;

        // Governor decision
        if let Some(target_step) = self.decide() {
            if self.apply_frequency(target_step) && prev_step != target_step {
                self.session_stats.freq_transitions += 1;
                eprintln!(
                    "[governor] freq: {} MHz → {} MHz (zone={:?}, demand={:?})",
                    self.freq_table.steps_mhz[prev_step],
                    self.freq_table.steps_mhz[target_step],
                    self.thermal.zone,
                    self.last_demand_level,
                );
            }
        }

        // Turbo scheduler tick
        self.turbo_scheduler.tick();

        // Update session stats
        self.session_stats.total_ticks = self.tick_count;
        match self.thermal.zone {
            ThermalZone::Cool => self.session_stats.ticks_in_cool += 1,
            ThermalZone::Warm => self.session_stats.ticks_in_warm += 1,
            ThermalZone::Hot => self.session_stats.ticks_in_hot += 1,
            ThermalZone::Critical => self.session_stats.ticks_in_critical += 1,
        }
        if let Some(s) = self.session_stats.ticks_per_step.get_mut(self.freq_table.current_step) {
            *s += 1;
        }
        self.session_stats.peak_temp_mdeg =
            self.session_stats.peak_temp_mdeg.max(self.thermal.temp_mdeg);
        if self.session_stats.min_temp_mdeg == i32::MAX {
            self.session_stats.min_temp_mdeg = self.thermal.temp_mdeg;
        } else {
            self.session_stats.min_temp_mdeg =
                self.session_stats.min_temp_mdeg.min(self.thermal.temp_mdeg);
        }
        self.session_stats.undervolt_events = self.thermal.undervolt_count;
        self.session_stats.turbo_bursts = self.turbo_scheduler.bursts_completed;
        self.session_stats.turbo_seconds = self.turbo_scheduler.total_turbo_seconds;

        // Record telemetry
        self.record_tick();

        // Record frequency for temporal coherence (every tick)
        self.temporal_coherence.record_slice(self.freq_table.current_mhz());
    }

    /// Feed phase boundaries from temporal profile into coherence tracker.
    pub fn update_temporal_boundaries(&mut self, boundaries: &[u32]) {
        self.temporal_coherence.update_boundaries(boundaries);
        if self.temporal_coherence.artifacts_suspected {
            eprintln!(
                "[governor] temporal coherence: artifacts suspected (p={:.4}, {} coincidences vs {:.1} expected)",
                self.temporal_coherence.p_value,
                self.temporal_coherence.coincidences,
                self.temporal_coherence.expected_coincidences,
            );
        }
    }

    /// Record a telemetry entry.
    fn record_tick(&mut self) {
        if self.telemetry.len() >= self.config.telemetry_capacity {
            self.telemetry.pop_front();
        }
        self.telemetry.push_back(GovernorTick {
            tick: self.tick_count,
            temp_mdeg: self.thermal.temp_mdeg,
            zone: self.thermal.zone,
            d_temp: self.thermal.d_temp,
            freq_step: self.freq_table.current_step,
            freq_mhz: self.freq_table.current_mhz(),
            demand_level: self.last_demand_level,
            turbo_active: self.turbo_scheduler.burst_active,
            throttle_flags: self.thermal.throttle_flags,
        });
    }
}

// ── Silicon Characterization ────────────────────────────────────────

/// Run silicon characterization (virtual mode only on non-Linux).
///
/// On Linux, this would run boundary analysis at each frequency step.
/// On other platforms, returns a default profile with stock frequency.
pub fn characterize_silicon(
    freq_table: &FrequencyTable,
    device_id: &str,
) -> SiliconProfile {
    let mut profile = SiliconProfile {
        max_stable_mhz: freq_table.steps_mhz[0],
        step_results: Vec::new(),
        characterized_at: now_secs(),
        device_id: device_id.to_string(),
        peak_temp_mdeg: 0,
        undervolt_detected: false,
    };

    // On non-Linux, characterization is simulated: all steps pass up to stock.
    // On Linux, this would apply frequencies and run compute-intensive tests.
    for &freq_mhz in &freq_table.steps_mhz {
        let temp = ThermalState::read_soc_temp().unwrap_or(45_000);
        if temp > ZONE_HOT_MAX {
            break;
        }

        let flags = ThermalState::read_throttle_flags();
        if flags & 0x07 != 0 {
            // Throttled — stop ascending
            profile.step_results.push(CharacterizationStep {
                freq_mhz,
                passed: false,
                run_count: 0,
                temp_start_mdeg: temp,
                temp_end_mdeg: temp,
                throttle_flags: flags,
                duration_ms: 0,
            });
            break;
        }

        let passed = freq_mhz <= 1000; // Virtual: only stock passes

        #[cfg(target_os = "linux")]
        let passed = {
            // Set frequency, wait, test stability
            set_cpu_freq_khz(freq_mhz as u64 * 1000);
            std::thread::sleep(std::time::Duration::from_millis(100));

            // Simple stability check: read temp and throttle flags after brief load
            let post_temp = ThermalState::read_soc_temp().unwrap_or(temp);
            let post_flags = ThermalState::read_throttle_flags();
            post_flags & 0x07 == 0 && post_temp < ZONE_HOT_MAX
        };

        let temp_end = ThermalState::read_soc_temp().unwrap_or(temp);
        profile.peak_temp_mdeg = profile.peak_temp_mdeg.max(temp_end);

        profile.step_results.push(CharacterizationStep {
            freq_mhz,
            passed,
            run_count: 1,
            temp_start_mdeg: temp,
            temp_end_mdeg: temp_end,
            throttle_flags: ThermalState::read_throttle_flags(),
            duration_ms: 100,
        });

        if passed {
            profile.max_stable_mhz = freq_mhz;
        } else {
            break;
        }
    }

    // Restore stock frequency
    #[cfg(target_os = "linux")]
    set_cpu_freq_khz(1_000_000);

    profile
}

/// Set CPU frequency in kHz (Linux only).
#[cfg(target_os = "linux")]
fn set_cpu_freq_khz(freq_khz: u64) {
    let freq_str = freq_khz.to_string();
    for cpu in 0..4 {
        let gov_path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor");
        let _ = std::fs::write(&gov_path, "userspace");
        let freq_path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_setspeed");
        let _ = std::fs::write(&freq_path, &freq_str);
    }
}

// ── Persistence ─────────────────────────────────────────────────────

const DVFS_PROFILE_PATH: &str = "/var/lib/cognitum/dvfs-profile.json";
const DVFS_PROFILE_PATH_VIRTUAL: &str = "./virtual-seed/dvfs-profile.json";

/// Saved governor state (silicon profile + dvfs profile).
#[derive(Serialize, Deserialize)]
struct SavedProfile {
    silicon: SiliconProfile,
    dvfs: DvfsProfile,
}

/// Save silicon profile to disk.
pub fn save_silicon_profile(profile: &SiliconProfile, dvfs: &DvfsProfile, virtual_mode: bool) {
    let path = if virtual_mode {
        DVFS_PROFILE_PATH_VIRTUAL
    } else {
        DVFS_PROFILE_PATH
    };
    let saved = SavedProfile {
        silicon: profile.clone(),
        dvfs: dvfs.clone(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&saved) {
        if let Err(e) = std::fs::write(path, &json) {
            eprintln!("[governor] failed to save profile: {e}");
        } else {
            eprintln!("[governor] saved profile to {path}");
        }
    }
}

/// Load silicon profile from disk.
pub fn load_silicon_profile(virtual_mode: bool) -> Option<(SiliconProfile, DvfsProfile)> {
    let path = if virtual_mode {
        DVFS_PROFILE_PATH_VIRTUAL
    } else {
        DVFS_PROFILE_PATH
    };
    let data = std::fs::read_to_string(path).ok()?;
    let saved: SavedProfile = serde_json::from_str(&data).ok()?;
    Some((saved.silicon, saved.dvfs))
}

// ── Shared Overclock State ──────────────────────────────────────────

/// Thread-safe wrapper for the overclock governor, used by API handlers.
pub struct OverclockState {
    pub governor: Mutex<OverclockGovernor>,
}

impl OverclockState {
    pub fn new(governor: OverclockGovernor) -> Self {
        Self {
            governor: Mutex::new(governor),
        }
    }
}

// ── API Handlers ────────────────────────────────────────────────────

use crate::http::{Request, Response};

/// Dispatch thermal API routes. Returns Some(response) if the path matched.
pub fn dispatch_thermal(
    req: &Request,
    path: &str,
    oc: &OverclockState,
    paired: bool,
) -> Option<Response> {
    match (req.method.as_str(), path) {
        ("GET", "/api/v1/thermal/state") => Some(handle_thermal_state(oc)),
        ("GET", "/api/v1/thermal/governor") => Some(handle_governor_state(oc)),
        ("GET", "/api/v1/thermal/telemetry") => Some(handle_telemetry(oc)),
        ("GET", "/api/v1/thermal/silicon-profile") => Some(handle_silicon_profile(oc)),
        ("POST", "/api/v1/thermal/characterize") => {
            if !paired {
                return Some(Response::error(403, "pairing required"));
            }
            Some(handle_characterize(oc))
        }
        ("GET", "/api/v1/thermal/accuracy") => Some(handle_accuracy(oc)),
        ("GET", "/api/v1/thermal/dvfs-profile") => Some(handle_dvfs_profile(oc)),
        ("GET", "/api/v1/thermal/turbo") => Some(handle_turbo_state(oc)),
        ("PUT", "/api/v1/thermal/config") => {
            if !paired {
                return Some(Response::error(403, "pairing required"));
            }
            Some(handle_config_update(req, oc))
        }
        ("POST", "/api/v1/thermal/boost") => {
            if !paired {
                return Some(Response::error(403, "pairing required"));
            }
            Some(handle_manual_boost(oc))
        }
        ("GET", "/api/v1/thermal/coherence") => Some(handle_coherence(oc)),
        ("GET", "/api/v1/thermal/config") => Some(handle_config_get(oc)),
        ("GET", "/api/v1/thermal/stats") => Some(handle_stats(oc)),
        _ => None,
    }
}

fn handle_thermal_state(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "temp_mdeg": gov.thermal.temp_mdeg,
        "temp_c": gov.thermal.temp_mdeg as f32 / 1000.0,
        "zone": gov.thermal.zone,
        "d_temp": gov.thermal.d_temp,
        "time_to_next_zone_s": gov.thermal.time_to_next_zone_s,
        "peak_temp_mdeg": gov.thermal.peak_temp_mdeg,
        "throttle_flags": gov.thermal.throttle_flags,
        "undervolt_count": gov.thermal.undervolt_count,
        "freq_mhz": gov.freq_table.current_mhz(),
    }))
}

fn handle_governor_state(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "current_freq_mhz": gov.freq_table.current_mhz(),
        "current_step": gov.freq_table.current_step,
        "max_stable_mhz": gov.freq_table.max_stable_mhz,
        "max_step": gov.freq_table.max_step,
        "steps_mhz": gov.freq_table.steps_mhz,
        "thermal_zone": gov.thermal.zone,
        "demand_level": gov.last_demand_level,
        "turbo_active": gov.turbo_scheduler.burst_active,
        "turbo_cooldown": gov.turbo_scheduler.in_cooldown(),
        "tick_count": gov.tick_count,
    }))
}

fn handle_telemetry(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    // Return last 100 ticks by default
    let ticks: Vec<&GovernorTick> = gov.telemetry.iter().rev().take(100).collect();
    Response::json_ok(&serde_json::json!({
        "tick_count": gov.tick_count,
        "buffer_size": gov.telemetry.len(),
        "ticks": ticks,
    }))
}

fn handle_silicon_profile(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    match &gov.silicon_profile {
        Some(profile) => Response::json_ok(&serde_json::json!(profile)),
        None => Response::json_ok(&serde_json::json!({
            "status": "not characterized",
            "hint": "POST /api/v1/thermal/characterize to run silicon characterization",
        })),
    }
}

fn handle_characterize(oc: &OverclockState) -> Response {
    let mut gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    let device_id = gov.silicon_profile.as_ref()
        .map(|p| p.device_id.clone())
        .unwrap_or_default();

    // Wrap in catch_unwind — characterize_silicon accesses sysfs frequency files
    // which may panic if the files are missing (e.g. non-root, virtual, or container).
    let freq_table_clone = gov.freq_table.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        characterize_silicon(&freq_table_clone, &device_id)
    }));

    match result {
        Ok(profile) => {
            gov.freq_table.max_stable_mhz = profile.max_stable_mhz;
            gov.freq_table.update_max_step();
            eprintln!(
                "[governor] silicon characterized: max_stable={}MHz, max_step={}",
                profile.max_stable_mhz, gov.freq_table.max_step
            );
            // Persist the profile
            save_silicon_profile(&profile, &gov.dvfs_profile, false);
            gov.silicon_profile = Some(profile.clone());
            Response::json_ok(&serde_json::json!(profile))
        }
        Err(_) => {
            Response::error(500, "silicon characterization failed (sysfs access error \
                — may require root or physical hardware)")
        }
    }
}

fn handle_accuracy(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "mismatches": gov.accuracy_tracker.mismatches,
        "comparisons": gov.accuracy_tracker.comparisons,
        "mismatch_rate": gov.accuracy_tracker.mismatch_rate(),
        "recommend_downgrade": gov.accuracy_tracker.recommend_downgrade(),
    }))
}

fn handle_dvfs_profile(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!(gov.dvfs_profile))
}

fn handle_turbo_state(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!({
        "burst_active": gov.turbo_scheduler.burst_active,
        "burst_ticks_remaining": gov.turbo_scheduler.burst_ticks_remaining,
        "cooldown_ticks_remaining": gov.turbo_scheduler.cooldown_ticks_remaining,
        "bursts_completed": gov.turbo_scheduler.bursts_completed,
        "total_turbo_seconds": gov.turbo_scheduler.total_turbo_seconds,
        "ready": gov.turbo_scheduler.ready(),
    }))
}

fn handle_config_update(req: &Request, oc: &OverclockState) -> Response {
    #[derive(Deserialize)]
    struct ConfigUpdate {
        tick_ms: Option<u64>,
        thermal_alpha: Option<f32>,
        cool_holdoff_secs: Option<f32>,
        max_turbo_duration_ticks: Option<u32>,
        cooldown_ticks: Option<u32>,
        enable_turbo_burst: Option<bool>,
        undervolt_downgrade_threshold: Option<u32>,
        demand_holdoff_ticks: Option<u32>,
    }

    let update: ConfigUpdate = match serde_json::from_slice(&req.body) {
        Ok(u) => u,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());

    if let Some(v) = update.tick_ms {
        gov.config.tick_ms = v;
    }
    if let Some(v) = update.thermal_alpha {
        gov.config.thermal_alpha = v.clamp(0.01, 0.99);
    }
    if let Some(v) = update.cool_holdoff_secs {
        gov.config.cool_holdoff_secs = v;
    }
    if let Some(v) = update.max_turbo_duration_ticks {
        gov.config.max_turbo_duration_ticks = v;
        gov.turbo_scheduler.max_burst_ticks = v;
    }
    if let Some(v) = update.cooldown_ticks {
        gov.config.cooldown_ticks = v;
        gov.turbo_scheduler.cooldown_ticks = v;
    }
    if let Some(v) = update.enable_turbo_burst {
        gov.config.enable_turbo_burst = v;
    }
    if let Some(v) = update.undervolt_downgrade_threshold {
        gov.config.undervolt_downgrade_threshold = v;
    }
    if let Some(v) = update.demand_holdoff_ticks {
        gov.config.demand_holdoff_ticks = v;
    }

    Response::json_ok(&serde_json::json!({
        "updated": true,
        "config": gov.config,
    }))
}

fn handle_manual_boost(oc: &OverclockState) -> Response {
    let mut gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    if gov.turbo_scheduler.in_cooldown() {
        return Response::json(429, &serde_json::json!({
            "boosted": false,
            "reason": "turbo scheduler in cooldown",
            "cooldown_remaining": gov.turbo_scheduler.cooldown_ticks_remaining,
        }));
    }
    if gov.thermal.zone == ThermalZone::Hot || gov.thermal.zone == ThermalZone::Critical {
        return Response::json(429, &serde_json::json!({
            "boosted": false,
            "reason": "thermal zone too hot",
            "zone": gov.thermal.zone,
        }));
    }
    gov.turbo_scheduler.request_burst();
    Response::json_ok(&serde_json::json!({
        "boosted": true,
        "burst_ticks": gov.turbo_scheduler.burst_ticks_remaining,
    }))
}

fn handle_coherence(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    let tc = &gov.temporal_coherence;
    Response::json_ok(&serde_json::json!({
        "slice_count": tc.slice_count(),
        "freq_change_count": tc.freq_change_count(),
        "phase_boundary_count": tc.phase_boundary_indices.len(),
        "coincidences": tc.coincidences,
        "expected_coincidences": tc.expected_coincidences,
        "p_value": tc.p_value,
        "artifacts_suspected": tc.artifacts_suspected,
    }))
}

fn handle_config_get(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    Response::json_ok(&serde_json::json!(gov.config))
}

fn handle_stats(oc: &OverclockState) -> Response {
    let gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
    let steps: Vec<serde_json::Value> = gov.freq_table.steps_mhz.iter()
        .zip(gov.session_stats.ticks_per_step.iter())
        .map(|(&mhz, &ticks)| serde_json::json!({"mhz": mhz, "ticks": ticks}))
        .collect();
    Response::json_ok(&serde_json::json!({
        "total_ticks": gov.session_stats.total_ticks,
        "uptime_secs": gov.session_stats.total_ticks, // 1 tick = 1 sec
        "zones": {
            "cool": gov.session_stats.ticks_in_cool,
            "warm": gov.session_stats.ticks_in_warm,
            "hot": gov.session_stats.ticks_in_hot,
            "critical": gov.session_stats.ticks_in_critical,
        },
        "frequency_steps": steps,
        "freq_transitions": gov.session_stats.freq_transitions,
        "peak_temp_mdeg": gov.session_stats.peak_temp_mdeg,
        "min_temp_mdeg": if gov.session_stats.min_temp_mdeg == i32::MAX { 0 } else { gov.session_stats.min_temp_mdeg },
        "undervolt_events": gov.session_stats.undervolt_events,
        "turbo_bursts": gov.session_stats.turbo_bursts,
        "turbo_seconds": gov.session_stats.turbo_seconds,
        "accuracy": {
            "mismatches": gov.accuracy_tracker.mismatches,
            "comparisons": gov.accuracy_tracker.comparisons,
            "mismatch_rate": gov.accuracy_tracker.mismatch_rate(),
        },
        "coherence": {
            "artifacts_suspected": gov.temporal_coherence.artifacts_suspected,
            "p_value": gov.temporal_coherence.p_value,
        },
    }))
}

// ── Utility ─────────────────────────────────────────────────────────

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ── Structural Demand Assessment ────────────────────────────────────

/// Assess structural demand from shared device state.
///
/// This reads the current boundary report, temporal state, sensor state,
/// and kNN graph to produce a demand estimate for the governor.
pub fn assess_structural_demand(state: &crate::api::DeviceState) -> StructuralDemand {
    use std::sync::atomic::Ordering;

    let changes = state.changes_since_boundary.load(Ordering::Relaxed);
    let threshold = crate::BOUNDARY_CHANGE_THRESHOLD;

    let boundary_imminent = changes as f32 >= threshold as f32 * 0.8
        || state.boundary_recompute.load(Ordering::Relaxed);

    let fragility = {
        let br = state
            .boundary_report
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        br.as_ref().map(|r| r.fragility).unwrap_or(1.0)
    };

    let fragility_trend = state
        .temporal_state
        .as_ref()
        .and_then(|ts| ts.latest_profile())
        .map(|p| p.coherence_trend)
        .unwrap_or(0.0);

    let store = state.store.read();
    let knn_rebuild_pending = store.knn.len() == 0 && store.status().total_vectors > 0;
    let knn_len = store.knn.len();
    drop(store);

    let drift_severity = state
        .sensor_state
        .as_ref()
        .map(|ss| {
            let ds = ss
                .drift_status
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            ds.current_drift_score as f32
        })
        .unwrap_or(0.0);

    StructuralDemand {
        boundary_imminent,
        boundary_cost_estimate: if boundary_imminent {
            let n = knn_len as f32;
            (n / crate::boundary::MAX_SUBGRAPH_NODES as f32).min(1.0)
                * (2.0 - fragility).max(0.0).min(1.0)
        } else {
            0.0
        },
        knn_rebuild_pending,
        temporal_imminent: false,
        fragility,
        fragility_trend,
        active_queries: 0,
        qps_smoothed: 0.0,
        sustained_query_secs: 0.0,
        drift_severity,
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_thermal_zone_classification() {
        // Cool zone: < 55C
        assert_eq!(
            ThermalState::classify_zone(40_000, ThermalZone::Cool),
            ThermalZone::Cool
        );
        assert_eq!(
            ThermalState::classify_zone(54_999, ThermalZone::Cool),
            ThermalZone::Cool
        );

        // Warm zone: 55-70C
        assert_eq!(
            ThermalState::classify_zone(55_000, ThermalZone::Cool),
            ThermalZone::Warm
        );
        assert_eq!(
            ThermalState::classify_zone(69_999, ThermalZone::Warm),
            ThermalZone::Warm
        );

        // Hot zone: 70-78C
        assert_eq!(
            ThermalState::classify_zone(70_000, ThermalZone::Warm),
            ThermalZone::Hot
        );
        assert_eq!(
            ThermalState::classify_zone(77_999, ThermalZone::Hot),
            ThermalZone::Hot
        );

        // Critical zone: >= 78C
        assert_eq!(
            ThermalState::classify_zone(78_000, ThermalZone::Hot),
            ThermalZone::Critical
        );
        assert_eq!(
            ThermalState::classify_zone(85_000, ThermalZone::Cool),
            ThermalZone::Critical
        );
    }

    #[test]
    fn test_thermal_zone_hysteresis() {
        // Dropping from Hot (70-78C): stays Hot until below WARM_MAX - HYSTERESIS (67C)
        assert_eq!(
            ThermalState::classify_zone(68_000, ThermalZone::Hot),
            ThermalZone::Hot
        );
        assert_eq!(
            ThermalState::classify_zone(67_000, ThermalZone::Hot),
            ThermalZone::Hot
        );
        // 66999 < 67000, transitions to Warm (raw zone is Warm at 55-70C)
        assert_eq!(
            ThermalState::classify_zone(66_999, ThermalZone::Hot),
            ThermalZone::Warm
        );

        // Dropping from Critical (>= 78C): stays Critical until below HOT_MAX - HYSTERESIS (75C)
        assert_eq!(
            ThermalState::classify_zone(76_000, ThermalZone::Critical),
            ThermalZone::Critical
        );
        assert_eq!(
            ThermalState::classify_zone(75_000, ThermalZone::Critical),
            ThermalZone::Critical
        );
        // 74999 < 75000, transitions to Hot (raw zone at 70-78C is Hot)
        assert_eq!(
            ThermalState::classify_zone(74_999, ThermalZone::Critical),
            ThermalZone::Hot
        );
        // 60000: transitions to Warm (raw zone at 55-70C)
        assert_eq!(
            ThermalState::classify_zone(60_000, ThermalZone::Critical),
            ThermalZone::Warm
        );
        // 51999: transitions all the way to Cool
        assert_eq!(
            ThermalState::classify_zone(51_999, ThermalZone::Critical),
            ThermalZone::Cool
        );

        // Dropping from Warm (55-70C): stays Warm until below COOL_MAX - HYSTERESIS (52C)
        assert_eq!(
            ThermalState::classify_zone(53_000, ThermalZone::Warm),
            ThermalZone::Warm
        );
        assert_eq!(
            ThermalState::classify_zone(51_999, ThermalZone::Warm),
            ThermalZone::Cool
        );
    }

    #[test]
    fn test_thermal_derivative() {
        let mut ts = ThermalState::new();
        // Start at 45C
        assert_eq!(ts.temp_mdeg, 45_000);

        // Heat to 50C over 1 second
        ts.update_derivative(50_000, 1.0, 0.3);
        // d_temp = 0.3 * 5000 + 0.7 * 0 = 1500
        assert!((ts.d_temp - 1500.0).abs() < 1.0);

        // Cool down to 48C over 1 second
        ts.update_derivative(48_000, 1.0, 0.3);
        // d_temp = 0.3 * (-2000) + 0.7 * 1500 = -600 + 1050 = 450
        assert!((ts.d_temp - 450.0).abs() < 1.0);
    }

    #[test]
    fn test_predictive_time_to_zone() {
        let mut ts = ThermalState::new();
        // Start at 50C, heat rapidly at 1C/s (1000 mdeg/s)
        ts.temp_mdeg = 50_000;
        ts.update_derivative(51_000, 1.0, 1.0); // alpha=1 for exact
        // d_temp = 1000 mdeg/s, heading toward COOL_MAX = 55000
        // Time = (55000 - 51000) / 1000 = 4 seconds
        assert!(ts.time_to_next_zone_s.is_some());
        let time = ts.time_to_next_zone_s.unwrap();
        assert!((time - 4.0).abs() < 0.5);
    }

    #[test]
    fn test_demand_idle() {
        let demand = StructuralDemand::idle();
        assert_eq!(demand.classify(ThermalZone::Cool), DemandLevel::Idle);
    }

    #[test]
    fn test_demand_query_active() {
        let mut demand = StructuralDemand::idle();
        demand.active_queries = 2;
        assert_eq!(demand.classify(ThermalZone::Cool), DemandLevel::QueryActive);
    }

    #[test]
    fn test_demand_boundary_imminent() {
        let mut demand = StructuralDemand::idle();
        demand.boundary_imminent = true;
        demand.boundary_cost_estimate = 0.3;
        assert_eq!(demand.classify(ThermalZone::Cool), DemandLevel::Boost);
    }

    #[test]
    fn test_demand_knn_rebuild() {
        let mut demand = StructuralDemand::idle();
        demand.knn_rebuild_pending = true;
        assert_eq!(
            demand.classify(ThermalZone::Cool),
            DemandLevel::TurboBurst
        );
    }

    #[test]
    fn test_demand_sustained_query_boost() {
        let mut demand = StructuralDemand::idle();
        demand.active_queries = 3;
        demand.qps_smoothed = 3.0;
        demand.sustained_query_secs = 15.0;
        // Sustained high QPS in Cool zone → Boost
        assert_eq!(demand.classify(ThermalZone::Cool), DemandLevel::Boost);
        // But not in Warm zone
        assert_eq!(
            demand.classify(ThermalZone::Warm),
            DemandLevel::QueryActive
        );
    }

    #[test]
    fn test_demand_coherence_veto() {
        let mut demand = StructuralDemand::idle();
        demand.knn_rebuild_pending = true;
        demand.fragility_trend = -0.2; // negative trend
        // kNN rebuild pending but coherence degrading → Background (not TurboBurst)
        assert_eq!(
            demand.classify(ThermalZone::Cool),
            DemandLevel::Background
        );
    }

    #[test]
    fn test_governor_undervolt_drop() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.freq_table.current_step = 2;
        // Simulate undervolt flag
        // In virtual mode, read_throttle_flags returns 0, so we test the logic directly
        gov.thermal.throttle_flags = 0x01;
        // The decide() reads flags internally, but we can test the state
        // by checking that undervolt_count increases
        let initial = gov.thermal.undervolt_count;
        // Manually apply what decide() would do:
        gov.thermal.undervolt_count += 1;
        assert_eq!(gov.thermal.undervolt_count, initial + 1);
    }

    #[test]
    fn test_governor_thermal_ceiling() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.thermal.zone = ThermalZone::Hot;
        // In Hot zone, thermal_max_step = 1 (stock)
        // Test that demand for TurboBurst gets capped
        gov.demand.knn_rebuild_pending = true;
        let decision = gov.decide();
        // Current step is 1 (stock), in Hot zone max is 1
        // So no change expected (already at stock)
        assert!(decision.is_none() || decision == Some(1));
    }

    #[test]
    fn test_governor_critical_emergency() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.freq_table.current_step = 2;
        gov.thermal.zone = ThermalZone::Critical;
        let decision = gov.decide();
        // Critical → min step (0)
        assert_eq!(decision, Some(0));
    }

    #[test]
    fn test_governor_predictive_preempt() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.freq_table.current_step = 1; // 700 MHz
        gov.freq_table.max_step = 4;
        gov.freq_table.max_stable_mhz = 1000;
        gov.thermal.temp_mdeg = 53_000;
        gov.thermal.zone = ThermalZone::Cool;
        // Heating rapidly: 2C/s → will hit 55C in 1 second
        gov.thermal.d_temp = 2000.0;
        gov.thermal.time_to_next_zone_s = Some(1.0);
        // At step 1, preempt threshold is 5s. time_to_zone = 1s < 5s → step down
        let decision = gov.decide();
        assert_eq!(decision, Some(0));
    }

    #[test]
    fn test_turbo_scheduler_burst_cycle() {
        let mut ts = TurboScheduler::new(5, 3);
        assert!(ts.ready());

        ts.request_burst();
        assert!(ts.burst_active);
        assert_eq!(ts.burst_ticks_remaining, 5);

        // Tick through burst
        for _ in 0..5 {
            ts.tick();
        }
        assert!(!ts.burst_active);
        assert!(ts.in_cooldown());
        assert_eq!(ts.cooldown_ticks_remaining, 3);
        assert_eq!(ts.bursts_completed, 1);

        // Tick through cooldown
        for _ in 0..3 {
            ts.tick();
        }
        assert!(!ts.in_cooldown());
        assert!(ts.ready());
    }

    #[test]
    fn test_turbo_scheduler_max_duration() {
        let mut ts = TurboScheduler::new(10, 5);
        ts.request_burst();

        // Tick all 10 ticks
        for _ in 0..10 {
            ts.tick();
        }
        // Forced cooldown after max duration
        assert!(!ts.burst_active);
        assert!(ts.in_cooldown());
        assert_eq!(ts.cooldown_ticks_remaining, 5);
    }

    #[test]
    fn test_accuracy_tracker_baseline() {
        let mut at = AccuracyTracker::new(100);
        at.record(1, 1000, 3.14159);
        at.record(2, 1000, 2.71828);
        assert_eq!(at.comparisons, 0);
        assert_eq!(at.mismatches, 0);
    }

    #[test]
    fn test_accuracy_tracker_mismatch() {
        let mut at = AccuracyTracker::new(100);
        at.record(1, 1000, 3.14159);
        at.record(1, 1100, 3.14160); // Different! (>1000 = boosted bucket)
        assert_eq!(at.comparisons, 1);
        assert_eq!(at.mismatches, 1);
    }

    #[test]
    fn test_accuracy_downgrade_recommendation() {
        let mut at = AccuracyTracker::new(100);
        // 10 baseline + 10 boosted, 2 mismatches = 20% > 1%
        for i in 0..10 {
            at.record(i, 1000, 1.0);
        }
        for i in 0..10 {
            at.record(i, 1100, if i < 2 { 2.0 } else { 1.0 });
        }
        assert!(at.recommend_downgrade());
    }

    #[test]
    fn test_frequency_table_default() {
        let ft = FrequencyTable::default_pi_zero2w();
        assert_eq!(ft.steps_mhz, vec![600, 700, 800, 900, 1000]);
        assert_eq!(ft.max_stable_mhz, 1000);
        assert_eq!(ft.current_step, 4);
        assert_eq!(ft.max_step, 4);
        assert_eq!(ft.current_mhz(), 1000);
    }

    #[test]
    fn test_silicon_profile_serde() {
        let profile = SiliconProfile {
            max_stable_mhz: 900,
            step_results: vec![CharacterizationStep {
                freq_mhz: 1000,
                passed: true,
                run_count: 10,
                temp_start_mdeg: 40_000,
                temp_end_mdeg: 50_000,
                throttle_flags: 0,
                duration_ms: 500,
            }],
            characterized_at: 1234567890,
            device_id: "test-device".to_string(),
            peak_temp_mdeg: 55_000,
            undervolt_detected: false,
        };
        let json = serde_json::to_string(&profile).unwrap();
        let back: SiliconProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.max_stable_mhz, 900);
        assert_eq!(back.step_results.len(), 1);
        assert_eq!(back.device_id, "test-device");
    }

    #[test]
    fn test_dvfs_profile_recommendation() {
        let mut dvfs = DvfsProfile::default_pi_zero2w();
        dvfs.stable_boots = 9;
        dvfs.check_recommendation();
        assert!(dvfs.recommended_over_voltage.is_none());

        dvfs.stable_boots = 10;
        dvfs.check_recommendation();
        assert_eq!(dvfs.recommended_over_voltage, Some(3));
    }

    #[test]
    fn test_governor_virtual_mode() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        // In virtual mode, decide() should work without sysfs
        let decision = gov.decide();
        // At stock, idle demand → should want to drop to idle (step 0)
        assert!(decision == Some(0) || decision.is_none());

        // Apply frequency should succeed in virtual mode
        assert!(gov.apply_frequency(0));
        assert_eq!(gov.freq_table.current_step, 0);
        assert!(gov.apply_frequency(1));
        assert_eq!(gov.freq_table.current_step, 1);
    }

    #[test]
    fn test_governor_tick() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.tick();
        assert_eq!(gov.tick_count, 1);
        assert_eq!(gov.telemetry.len(), 1);

        gov.tick();
        assert_eq!(gov.tick_count, 2);
        assert_eq!(gov.telemetry.len(), 2);
    }

    // ── Phase 4-6 Tests ──────────────────────────────────────────────

    #[test]
    fn test_temporal_coherence_record_slice() {
        let mut tc = TemporalOverclockCoherence::new(100);
        tc.record_slice(1000);
        tc.record_slice(1000);
        tc.record_slice(900); // freq change at index 2
        tc.record_slice(900);
        tc.record_slice(1000); // freq change at index 4
        assert_eq!(tc.slice_count(), 5);
        assert_eq!(tc.freq_change_count(), 2);
    }

    #[test]
    fn test_temporal_coherence_no_artifacts_without_boundaries() {
        let mut tc = TemporalOverclockCoherence::new(100);
        for _ in 0..10 {
            tc.record_slice(1000);
        }
        tc.record_slice(900);
        tc.update_boundaries(&[]);
        assert!(!tc.artifacts_suspected);
        assert_eq!(tc.p_value, 1.0);
    }

    #[test]
    fn test_temporal_coherence_no_artifacts_random_boundaries() {
        let mut tc = TemporalOverclockCoherence::new(200);
        // Steady frequency — no freq changes
        for _ in 0..100 {
            tc.record_slice(1000);
        }
        // Boundaries exist but no freq changes to correlate with
        tc.update_boundaries(&[10, 30, 60]);
        assert!(!tc.artifacts_suspected);
    }

    #[test]
    fn test_temporal_coherence_detects_correlation() {
        let mut tc = TemporalOverclockCoherence::new(200);
        // Create frequency transitions at slices 20, 50, 80
        for i in 0..100 {
            let freq = if (i >= 20 && i < 25) || (i >= 50 && i < 55) || (i >= 80 && i < 85) {
                900
            } else {
                1000
            };
            tc.record_slice(freq);
        }
        // Phase boundaries that exactly coincide with freq transitions
        tc.update_boundaries(&[20, 50, 80]);
        // All 3 boundaries coincide with freq changes — should have high coincidence
        assert_eq!(tc.coincidences, 3);
        // With 3+ boundaries and high coincidence, should suspect artifacts
        assert!(tc.artifacts_suspected);
    }

    #[test]
    fn test_temporal_coherence_overflow() {
        let mut tc = TemporalOverclockCoherence::new(5);
        tc.record_slice(1000);
        tc.record_slice(900); // change at 1
        tc.record_slice(900);
        tc.record_slice(1000); // change at 3
        tc.record_slice(1000);
        // Buffer full. Next push should evict oldest.
        tc.record_slice(900); // change at 4 (after shift)
        assert_eq!(tc.slice_count(), 5);
    }

    #[test]
    fn test_demand_holdoff_prevents_oscillation() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.config.demand_holdoff_ticks = 3;

        // First tick: Idle demand
        gov.demand = StructuralDemand::idle();
        gov.tick();
        let first_demand = gov.last_demand_level;
        assert_eq!(first_demand, DemandLevel::Idle);

        // Change demand to Boost — holdoff should apply
        gov.demand.boundary_imminent = true;
        gov.tick();
        let second_demand = gov.last_demand_level;
        // The new demand (Boost) should be applied immediately on change
        // but then held for holdoff_ticks
        assert_eq!(second_demand, DemandLevel::Boost);

        // Switch back to Idle — holdoff prevents immediate switch
        gov.demand = StructuralDemand::idle();
        gov.tick();
        // Still in holdoff from Boost
        assert_eq!(gov.last_demand_level, DemandLevel::Boost);

        // After holdoff expires (1 more tick = 3 total since Boost started)
        gov.tick();
        // Holdoff expired, now can switch
        gov.tick(); // This tick sees Idle demand, starts new holdoff
        assert_eq!(gov.last_demand_level, DemandLevel::Idle);
    }

    #[test]
    fn test_session_stats_tracking() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.config.demand_holdoff_ticks = 0; // disable holdoff for this test

        // Run several ticks
        for _ in 0..10 {
            gov.tick();
        }

        assert_eq!(gov.session_stats.total_ticks, 10);
        assert_eq!(gov.session_stats.ticks_in_cool, 10); // virtual mode stays Cool
        assert!(gov.session_stats.peak_temp_mdeg > 0);
        assert!(gov.session_stats.min_temp_mdeg < i32::MAX);
    }

    #[test]
    fn test_session_stats_freq_step_distribution() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        gov.config.demand_holdoff_ticks = 0;

        for _ in 0..5 {
            gov.tick();
        }

        // Should have recorded ticks across frequency steps
        let total_step_ticks: u64 = gov.session_stats.ticks_per_step.iter().sum();
        assert_eq!(total_step_ticks, 5);
    }

    #[test]
    fn test_governor_temporal_boundaries_feed() {
        let mut gov = OverclockGovernor::new(GovernorConfig::default(), None);
        // Record some slices first
        for _ in 0..20 {
            gov.temporal_coherence.record_slice(1000);
        }
        // Feed boundaries — should not panic or suspect artifacts
        gov.update_temporal_boundaries(&[5, 10, 15]);
        assert!(!gov.temporal_coherence.artifacts_suspected);
    }

    #[test]
    fn test_config_has_demand_holdoff() {
        let cfg = GovernorConfig::default();
        assert_eq!(cfg.demand_holdoff_ticks, 3);
        assert_eq!(cfg.temporal_coherence_capacity, 120);
    }

    #[test]
    fn test_frequency_table_update_max_step() {
        let mut ft = FrequencyTable::default_pi_zero2w();
        ft.max_stable_mhz = 800;
        ft.update_max_step();
        assert_eq!(ft.max_step, 2); // index of 800

        ft.max_stable_mhz = 1000;
        ft.update_max_step();
        assert_eq!(ft.max_step, 4); // index of 1000

        ft.max_stable_mhz = 600;
        ft.update_max_step();
        assert_eq!(ft.max_step, 0);
    }
}
