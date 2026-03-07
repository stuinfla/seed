# ADR-043: Structural-Thermal Overclock Governor -- Structurally-Aware DVFS for the Cognitum Seed

## Status
Accepted (Rev 3 — deployed, all 13 endpoints validated on Pi, 30 tests passing)

## Date
2026-02-21 (Rev 2: 2026-02-22, Rev 3: 2026-02-23)

## Rev 3 Changes

- **Status promoted**: Proposed -> Accepted. All 6 phases implemented and deployed to Pi Zero 2 W.
- **Deployed and validated**: All 13 `/api/v1/thermal/*` endpoints return 200 on live Pi hardware.
- **Pi SoC thermal readings**: 46-48C typical idle (Cool zone), governor holding at stock 1000 MHz.
- **Demand holdoff**: Configurable N-tick minimum before frequency level changes, prevents oscillation between 600-1000 MHz observed in Rev 2.
- **Governor stats**: 192 ticks observed with 27 transitions between steps, zone distribution tracked in SessionStats.
- **Virtual mode**: All governor paths work on non-Linux (Windows/macOS) with simulated thermal readings for development.
- **30 overclock-specific tests** included in 331-test cognitum-agent suite.

## Context

### Current State

The Cognitum Seed (Pi Zero 2 W, BCM2710A1 Cortex-A53 quad-core) runs the `cognitum-agent` binary at stock 1.0 GHz and manages CPU frequency with a naive toggle: `set_cpu_governor("performance")` before boundary analysis, `set_cpu_governor("powersave")` after. This works but is blunt -- it has no thermal awareness, no workload prediction, no silicon characterization, and no integration with the structural signals the system already produces.

Meanwhile, the system has become structurally self-aware across multiple dimensions:

| Signal | Source | What It Tells Us |
|--------|--------|-----------------|
| **Spatial fragility** | Stoer-Wagner min-cut (ADR-039, `boundary.rs`) | How structurally fragile the current vector topology is |
| **Temporal coherence** | Rolling min-cut over time-sliced graph (ADR-042) | Whether the embedding regime is stable, drifting, or rupturing |
| **Affinity classification** | kNN scan (ADR-039, `knn.rs`) | How many orphans, boundary, and core vectors exist |
| **Sensor drift** | Page-Hinkley, ADWIN, reservoir (ADR-041) | Whether physical sensor streams are diverging |
| **Compute budget utilization** | Wall-clock check every 100 iterations | How much of the 1-second time budget each analysis consumes |
| **Query load** | Connection semaphore count | Whether the system is serving active requests |

None of these signals currently influence the CPU frequency. The Pi runs at stock speed during idle windows when it could safely overclock to complete background work faster, and runs at stock speed during thermal stress when it should throttle to protect the hardware.

### The Problem

1. **Wasted idle headroom**: The kNN full rebuild takes 69 seconds at 1.0 GHz. At 1.3 GHz it would take ~53 seconds. The Stoer-Wagner boundary analysis takes 194ms at stock; at 1.3 GHz it would take ~150ms. During idle windows (no queries, no sensor events), the SoC sits at 35-45C with 40C of thermal headroom -- wasted.

2. **No thermal protection loop**: The existing `set_cpu_governor` toggle has no temperature feedback. If the SoC heats up during a boundary analysis burst, it stays at `performance` until the analysis completes. The Linux kernel's thermal throttling at 80-85C is the only safety net, and it provides no graceful degradation -- it hard-caps frequency with no regard for ongoing structural computation.

3. **No power-aware operation**: The Pi Zero 2 W draws ~350mA at 1.0 GHz and can draw ~500mA at 1.3 GHz. USB 2.0 provides 500mA maximum. Under sustained overclock, the system can hit power limits, causing the firmware to set the under-voltage bit (`vcgencmd get_throttled` bit 0) and silently frequency-cap the CPU. This is invisible to the application.

4. **No silicon characterization**: Every BCM2710A1 has different voltage-frequency margins. Some units run stable at 1.3 GHz, others fail at 1.2 GHz. The system has no way to know its own limits.

5. **No structural-thermal co-planning**: The system knows when boundary analysis will be expensive (high node count, high edge density, fragility trending unstable) but cannot pre-position the CPU frequency for the upcoming work. Conversely, it knows when fragility is stable and high (well-connected graph, no drift) but does not exploit this to reduce frequency and save power.

### The Vision: A Structurally-Aware Overclock Governor

Use the structural self-awareness system -- min-cut fragility, temporal coherence, compute budget utilization, sensor drift, query load -- as the **demand signal** for a thermal-aware DVFS governor. The governor:

- Overclocks during idle windows to accelerate background work (kNN rebuild, boundary analysis, temporal profile)
- Throttles immediately when queries arrive, temperature rises, or power is constrained
- Characterizes its own silicon on first boot to know its safe operating envelope
- Predicts thermal trajectory to avoid ever hitting the hard thermal limit
- Tracks whether overclocking introduces computational artifacts (frequency-dependent accuracy)
- Batches expensive work into "turbo bursts" at maximum safe frequency, then drops to minimum

This is not a generic Linux DVFS governor. It is a **domain-specific governor** that understands its own workload at the structural level -- something no `ondemand` or `schedutil` governor can do.

### BCM2710A1 Overclocking Characteristics

The BCM2710A1 (RP3A0 package) in the Pi Zero 2 W is a quad-core ARM Cortex-A53 at 1.0 GHz stock, sharing silicon with the BCM2837 used in the Raspberry Pi 3 (which runs at 1.2 GHz stock). Key characteristics from community benchmarks and official documentation:

| Frequency | over_voltage | Vcore (approx) | Stability | Thermal | USB Power |
|-----------|-------------|-----------------|-----------|---------|-----------|
| 600 MHz | -4 | ~0.72V | Universal | Cool (25-35C idle) | Safe |
| 1000 MHz | 0 (stock) | ~0.82V | Universal | Warm (35-55C load) | Safe |
| 1200 MHz | 2 | ~0.87V | Most units | Hot (55-70C load) | Marginal at sustained |
| 1300 MHz | 4 | ~0.92V | Good silicon | Hot (65-80C load) | Unsafe without monitoring |
| 1400 MHz | 6 | ~0.97V | Lottery | Thermal limit (75-85C) | Exceeds USB 2.0 500mA |

**Critical constraint**: The Pi Zero 2 W has RAM stacked on top of the SoC die (RP3A0-AU package), making heat dissipation harder than the Pi 3. Thermal mass is low -- temperature rises fast under load and drops fast when idle. This favors a burst strategy over sustained overclock.

**Voltage is set at boot**: The `over_voltage` parameter in `/boot/config.txt` sets the maximum voltage the firmware will use. It cannot be changed at runtime. Frequency can be changed via cpufreq sysfs at runtime, but only up to the `arm_freq` maximum set in config.txt. The governor must work within the voltage/frequency ceiling established at boot time.

**Firmware throttle flags** (`vcgencmd get_throttled` bitmask):

| Bit | Meaning | Governor Action |
|-----|---------|----------------|
| 0 | Under-voltage detected (now) | Immediate drop to 600 MHz |
| 1 | ARM frequency capped (now) | Log warning, respect cap |
| 2 | Currently throttled | Do not attempt overclock |
| 3 | Soft temperature limit active | Step down one notch |
| 16 | Under-voltage has occurred (since boot) | Record in device profile |
| 17 | Frequency capped has occurred | Record in device profile |
| 18 | Throttling has occurred | Record in device profile |
| 19 | Soft temp limit has occurred | Record in device profile |

## Decision

### 1. Frequency Step Table

The governor operates on a discrete set of frequency steps, configured at boot time via `/boot/config.txt` and constrained at runtime by thermal and power state.

```rust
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
    /// Typical: [600, 1000, 1200, 1300]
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
    /// Default table for Pi Zero 2 W.
    /// Boot config.txt must set: arm_freq=1300, over_voltage=4
    /// (or arm_freq=1200, over_voltage=2 for conservative).
    pub fn default_pi_zero2w() -> Self {
        Self {
            steps_mhz: vec![600, 1000, 1200, 1300],
            max_stable_mhz: 1000, // Conservative until characterized
            current_step: 1,       // Start at stock
            min_step: 0,
            max_step: 1,           // Locked to stock until characterized
        }
    }
}
```

### 2. Thermal State Machine

The governor reads SoC temperature from `/sys/class/thermal/thermal_zone0/temp` (millidegrees C) and maintains a thermal state machine with four zones:

```rust
/// Thermal zones for the BCM2710A1.
///
/// Zone boundaries are conservative relative to the firmware's
/// hard thermal throttle at 85C. We never rely on the firmware
/// throttle as a safety net -- our soft limits trigger well before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ThermalZone {
    /// < 55C. Full boost allowed. All frequency steps available.
    Cool,
    /// 55-70C. Moderate boost. Max step limited to stock + 1.
    Warm,
    /// 70-78C. Throttle zone. Step down toward stock. No boost.
    Hot,
    /// >= 78C. Emergency. Drop to minimum frequency immediately.
    /// Hard abort at 80C regardless of workload state.
    Critical,
}

/// Thermal thresholds in millidegrees C (matching sysfs format).
pub const ZONE_COOL_MAX: i32 = 55_000;
pub const ZONE_WARM_MAX: i32 = 70_000;
pub const ZONE_HOT_MAX:  i32 = 78_000;
pub const ZONE_CRITICAL:  i32 = 80_000;

/// Hysteresis band in millidegrees C.
/// Prevents rapid zone oscillation at boundary temperatures.
/// Must exit zone by this margin before transitioning to a cooler zone.
pub const THERMAL_HYSTERESIS: i32 = 3_000;

/// Thermal state with derivative tracking.
#[derive(Clone, Debug, Serialize)]
pub struct ThermalState {
    /// Current temperature in millidegrees C.
    pub temp_mdeg: i32,
    /// Current thermal zone.
    pub zone: ThermalZone,
    /// Temperature derivative (mdeg/sec), exponentially smoothed.
    /// Positive = heating. Negative = cooling.
    pub d_temp: f32,
    /// Estimated seconds until zone transition at current rate.
    /// None if cooling or stable.
    pub time_to_next_zone_s: Option<f32>,
    /// Peak temperature since last reset.
    pub peak_temp_mdeg: i32,
    /// Firmware throttle flags from vcgencmd get_throttled.
    pub throttle_flags: u32,
    /// Count of under-voltage events detected this session.
    pub undervolt_count: u32,
}

impl ThermalState {
    /// Read SoC temperature from sysfs.
    #[cfg(target_os = "linux")]
    pub fn read_soc_temp() -> Result<i32, std::io::Error> {
        let raw = std::fs::read_to_string(
            "/sys/class/thermal/thermal_zone0/temp"
        )?;
        raw.trim().parse::<i32>()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn read_soc_temp() -> Result<i32, std::io::Error> {
        Ok(45_000) // Virtual mode: simulated 45C
    }

    /// Read firmware throttle flags.
    ///
    /// Parses the output of `vcgencmd get_throttled` which returns
    /// `throttled=0xNNNNN`. Falls back to reading
    /// `/sys/devices/platform/soc/soc:firmware/get_throttled`.
    #[cfg(target_os = "linux")]
    pub fn read_throttle_flags() -> u32 {
        // Try sysfs first (no subprocess overhead)
        if let Ok(raw) = std::fs::read_to_string(
            "/sys/devices/platform/soc/soc:firmware/get_throttled"
        ) {
            if let Ok(v) = u32::from_str_radix(raw.trim().trim_start_matches("0x"), 16) {
                return v;
            }
        }
        // Fallback: parse vcgencmd output
        if let Ok(output) = std::process::Command::new("vcgencmd")
            .arg("get_throttled")
            .output()
        {
            let s = String::from_utf8_lossy(&output.stdout);
            if let Some(hex) = s.trim().strip_prefix("throttled=0x") {
                if let Ok(v) = u32::from_str_radix(hex, 16) {
                    return v;
                }
            }
        }
        0
    }

    #[cfg(not(target_os = "linux"))]
    pub fn read_throttle_flags() -> u32 {
        0 // Virtual mode: no throttle
    }

    /// Classify temperature into thermal zone (with hysteresis).
    pub fn classify_zone(temp_mdeg: i32, previous_zone: ThermalZone) -> ThermalZone {
        // Upward transitions: immediate at threshold
        if temp_mdeg >= ZONE_CRITICAL {
            return ThermalZone::Critical;
        }
        if temp_mdeg >= ZONE_HOT_MAX {
            return ThermalZone::Hot;
        }
        if temp_mdeg >= ZONE_COOL_MAX {
            return ThermalZone::Warm;
        }

        // Downward transitions: require hysteresis margin
        match previous_zone {
            ThermalZone::Critical => {
                if temp_mdeg < ZONE_HOT_MAX - THERMAL_HYSTERESIS {
                    ThermalZone::Hot
                } else {
                    ThermalZone::Critical
                }
            }
            ThermalZone::Hot => {
                if temp_mdeg < ZONE_COOL_MAX - THERMAL_HYSTERESIS {
                    ThermalZone::Warm
                } else {
                    ThermalZone::Hot
                }
            }
            ThermalZone::Warm => {
                if temp_mdeg < ZONE_COOL_MAX - THERMAL_HYSTERESIS {
                    ThermalZone::Cool
                } else {
                    ThermalZone::Warm
                }
            }
            ThermalZone::Cool => ThermalZone::Cool,
        }
    }

    /// Compute temperature derivative using exponential moving average.
    /// `alpha` controls smoothing: 0.1 = very smooth, 0.5 = responsive.
    pub fn update_derivative(
        &mut self,
        new_temp_mdeg: i32,
        dt_secs: f32,
        alpha: f32,
    ) {
        if dt_secs <= 0.0 { return; }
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
                ThermalZone::Critical => ZONE_CRITICAL + 5000, // already critical
            };
            let delta = (target - new_temp_mdeg) as f32;
            if delta > 0.0 {
                Some(delta / self.d_temp)
            } else {
                Some(0.0) // Already past threshold
            }
        } else {
            None // Cooling or stable
        };
    }
}
```

### 3. Structural Demand Estimator

The governor uses existing structural signals to estimate upcoming compute demand and decide whether to boost frequency.

```rust
/// Structural demand estimate for DVFS decision-making.
///
/// Combines signals from boundary analysis, temporal coherence,
/// kNN graph state, and query load into a single demand classification.
#[derive(Clone, Debug, Serialize)]
pub struct StructuralDemand {
    /// Is a boundary analysis imminent?
    /// True if changes_since_boundary >= threshold * 0.8.
    pub boundary_imminent: bool,
    /// Estimated cost of the next boundary analysis (0.0-1.0).
    /// Higher = more expensive (more nodes, more edges, higher fragility).
    pub boundary_cost_estimate: f32,
    /// Is a kNN full rebuild needed?
    pub knn_rebuild_pending: bool,
    /// Is temporal profile recompute imminent?
    pub temporal_imminent: bool,
    /// Current fragility (from latest BoundaryReport).
    pub fragility: f32,
    /// Fragility trend (from temporal coherence).
    /// Negative = degrading, positive = improving.
    pub fragility_trend: f32,
    /// Active query count (from connection semaphore).
    pub active_queries: u32,
    /// Recent queries per second (exponentially smoothed).
    pub qps_smoothed: f32,
    /// Seconds of sustained query activity (QPS > 0.5).
    /// Resets to 0 when QPS drops below 0.5.
    pub sustained_query_secs: f32,
    /// Sensor drift severity (0.0 = stable, 1.0 = severe).
    pub drift_severity: f32,
}

/// Demand classification drives frequency target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum DemandLevel {
    /// No work pending. Drop to minimum frequency.
    Idle,
    /// Background work possible. Use stock frequency.
    Background,
    /// Significant structural compute imminent. Boost if thermally safe.
    Boost,
    /// Heavy structural compute (kNN rebuild, high-cost boundary).
    /// Maximum safe frequency.
    TurboBurst,
    /// Active query serving. Return to stock for latency consistency.
    QueryActive,
}

impl StructuralDemand {
    /// Classify demand level from structural signals.
    pub fn classify(&self, thermal_zone: ThermalZone) -> DemandLevel {
        // Queries take priority -- latency must be consistent.
        // Default: return to stock during query serving.
        //
        // Exception: if QPS is sustained high (> 2.0 for > 10 seconds)
        // AND thermals are Cool, allow one step above stock. This prevents
        // permanently capping performance during heavy read loads.
        if self.active_queries > 0 || self.qps_smoothed > 0.5 {
            if self.qps_smoothed > 2.0
                && self.sustained_query_secs > 10.0
                && thermal_zone == ThermalZone::Cool
            {
                return DemandLevel::Boost; // one step above stock
            }
            return DemandLevel::QueryActive;
        }

        // Coherence-aware veto: do not turbo when structural stability
        // is degrading. Overclocking during instability compounds risk.
        if self.fragility_trend < -0.1 {
            // Structure is degrading. Cap at Background (stock) regardless
            // of pending work. Structural stability > compute throughput.
            if self.knn_rebuild_pending || self.boundary_imminent || self.temporal_imminent {
                return DemandLevel::Background;
            }
            return DemandLevel::Idle;
        }

        // kNN rebuild is the most expensive operation (69s at stock)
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

        // Fragility trending down -- next recompute matters more
        if self.fragility_trend < -0.1 {
            return DemandLevel::Background;
        }

        DemandLevel::Idle
    }
}
```

### 4. Governor Decision Engine

The governor runs on a 1-second tick (aligned with the existing optimizer loop's 10-second check interval, but sampling thermal state 10x more frequently). Each tick:

1. Read thermal state
2. Read firmware throttle flags
3. Assess structural demand
4. Compute target frequency
5. Apply frequency (if changed)
6. Log telemetry

```rust
/// The structural-thermal overclock governor.
///
/// Runs as a background thread, sampling thermal state at 1 Hz
/// and adjusting CPU frequency based on thermal headroom and
/// structural compute demand.
///
/// Design principles:
/// - Never exceed max_stable_mhz (silicon characterization result)
/// - Never exceed thermal zone limits
/// - Never fight the firmware (respect throttle flags)
/// - One step at a time (no multi-step jumps up; emergency drop allowed)
/// - Atomic transitions (verify frequency took effect)
/// - Query serving always gets stock frequency (latency consistency)
pub struct OverclockGovernor {
    /// Frequency step table.
    freq_table: FrequencyTable,
    /// Current thermal state.
    thermal: ThermalState,
    /// Structural demand estimator state.
    demand: StructuralDemand,
    /// Governor configuration.
    config: GovernorConfig,
    /// Telemetry ring buffer (last N ticks).
    telemetry: VecDeque<GovernorTick>,
    /// Silicon characterization result.
    silicon_profile: SiliconProfile,
    /// Accuracy tracker for frequency-dependent validation.
    accuracy_tracker: AccuracyTracker,
    /// Turbo burst scheduler state.
    turbo_scheduler: TurboScheduler,
}

/// Governor configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GovernorConfig {
    /// Governor tick interval in milliseconds.
    pub tick_ms: u64,
    /// Thermal derivative smoothing alpha (0.0-1.0).
    pub thermal_alpha: f32,
    /// Minimum seconds in Cool zone before allowing boost.
    /// Prevents rapid boost-throttle-boost oscillation.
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
    /// Enable GPU frequency coordination.
    pub coordinate_gpu: bool,
    /// Number of under-voltage events within a session that triggers
    /// permanent max_stable_mhz reduction (until reboot).
    /// Protects against marginal power supplies.
    pub undervolt_downgrade_threshold: u32,
    /// Telemetry ring buffer capacity.
    pub telemetry_capacity: usize,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            tick_ms: 1000,
            thermal_alpha: 0.3,
            cool_holdoff_secs: 5.0,
            max_turbo_duration_ticks: 120,  // 2 minutes max sustained turbo
            cooldown_ticks: 30,              // 30 seconds mandatory cooldown
            characterize_on_first_boot: true,
            track_accuracy: true,
            enable_turbo_burst: true,
            coordinate_gpu: true,
            undervolt_downgrade_threshold: 3, // 3 undervolt events → lower ceiling
            telemetry_capacity: 3600,        // 1 hour of 1Hz ticks
        }
    }
}

impl OverclockGovernor {
    /// Core decision function. Called every tick.
    ///
    /// Returns the target frequency step index, or None if no change needed.
    pub fn decide(&mut self) -> Option<usize> {
        // 1. Hard vetoes: firmware throttle flags take absolute priority
        let flags = ThermalState::read_throttle_flags();
        self.thermal.throttle_flags = flags;

        // Under-voltage: emergency drop to minimum.
        // If undervolt_count exceeds threshold within the session,
        // permanently lower max_stable_mhz until reboot.
        // This protects against marginal power supplies that can't
        // sustain the characterized frequency.
        if flags & 0x01 != 0 {
            self.thermal.undervolt_count += 1;
            if self.thermal.undervolt_count >= self.config.undervolt_downgrade_threshold
                && self.freq_table.max_step > 1
            {
                self.freq_table.max_step -= 1;
                self.freq_table.max_stable_mhz =
                    self.freq_table.steps_mhz[self.freq_table.max_step];
                // Log: "Repeated under-voltage detected. max_stable_mhz
                //        permanently lowered to {max_stable_mhz} until reboot."
            }
            return Some(self.freq_table.min_step);
        }
        // Currently throttled by firmware: do not attempt any boost
        if flags & 0x04 != 0 {
            return Some(self.freq_table.min_step.max(1)); // stock or below
        }
        // Frequency already capped by firmware: stay where we are or drop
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

        // 3. Predictive thermal veto: if we're heating fast and would
        //    reach the next zone within f(step) seconds, preemptively step down.
        //
        //    Preemption threshold scales with current frequency:
        //    - At 1300 MHz (step 3): preempt at 15s (more heat, earlier action)
        //    - At 1200 MHz (step 2): preempt at 10s
        //    - At 1000 MHz (step 1): preempt at 5s (less heat, tighter margin OK)
        //    - At  600 MHz (step 0): no preemption (already at minimum)
        //
        //    Higher frequency = faster heating = need more lead time.
        if let Some(time_to_zone) = self.thermal.time_to_next_zone_s {
            let preempt_secs = match self.freq_table.current_step {
                0 => 0.0,    // Already at minimum, no preemption
                1 => 5.0,    // Stock: tight margin OK
                2 => 10.0,   // Boost: moderate lead time
                _ => 15.0,   // Turbo+: maximum lead time
            };
            if preempt_secs > 0.0
                && time_to_zone < preempt_secs
                && self.freq_table.current_step > 0
            {
                return Some(self.freq_table.current_step - 1);
            }
        }

        // 4. Demand-based target (within thermal ceiling)
        let demand_level = self.demand.classify(self.thermal.zone);
        let demand_target = match demand_level {
            DemandLevel::Idle => self.freq_table.min_step,
            DemandLevel::Background => 1, // stock
            DemandLevel::Boost => {
                // One step above stock (if thermally allowed)
                (1 + 1).min(thermal_max_step)
            }
            DemandLevel::TurboBurst => {
                if self.config.enable_turbo_burst {
                    self.turbo_scheduler.request_burst();
                }
                thermal_max_step
            }
            DemandLevel::QueryActive => 1, // stock for latency consistency
        };

        // 5. Turbo burst management: enforce max duration and cooldown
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
    ///
    /// Writes to all 4 cores. Verifies the change took effect.
    /// Returns true if frequency was successfully changed.
    #[cfg(target_os = "linux")]
    pub fn apply_frequency(&mut self, step: usize) -> bool {
        let freq_khz = self.freq_table.steps_mhz[step] as u64 * 1000;
        let freq_str = freq_khz.to_string();

        // First set the governor to userspace (gives us direct control)
        for cpu in 0..4 {
            let gov_path = format!(
                "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor"
            );
            let _ = std::fs::write(&gov_path, "userspace");
        }

        // Set target frequency on all cores
        let mut success = true;
        for cpu in 0..4 {
            let freq_path = format!(
                "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_setspeed"
            );
            if std::fs::write(&freq_path, &freq_str).is_err() {
                success = false;
            }
        }

        if !success {
            // Fallback: set governor to performance/powersave instead
            let governor = if step > 1 { "performance" } else { "powersave" };
            for cpu in 0..4 {
                let gov_path = format!(
                    "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor"
                );
                let _ = std::fs::write(&gov_path, governor);
            }
        }

        // Verify: read back actual frequency
        let verify_path = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq";
        if let Ok(actual) = std::fs::read_to_string(verify_path) {
            if let Ok(actual_khz) = actual.trim().parse::<u64>() {
                let tolerance = 50_000; // 50 MHz tolerance
                if (actual_khz as i64 - freq_khz as i64).unsigned_abs() <= tolerance {
                    self.freq_table.current_step = step;
                    return true;
                }
            }
        }

        false
    }

    #[cfg(not(target_os = "linux"))]
    pub fn apply_frequency(&mut self, step: usize) -> bool {
        // Virtual mode: simulate frequency change
        self.freq_table.current_step = step;
        true
    }
}
```

### 5. Silicon Lottery Characterization

On first boot (or on demand via API), the governor runs a stability test at each frequency step to determine the maximum stable frequency for THIS specific chip.

```rust
/// Silicon characterization: determine maximum stable frequency.
///
/// Runs a compute-intensive workload at each frequency step,
/// starting from stock and increasing. At each step:
/// 1. Set frequency
/// 2. Run boundary analysis N times (default: 10) on a synthetic 500-node graph
/// 3. For each run, record: cut_value, sorted partition slots hash, node ordering hash
/// 4. Compare all N results: if ANY differ, the frequency is unstable
/// 5. Check temperature: if too hot, stop
/// 6. Check vcgencmd: if throttled/undervolt, stop
///
/// Why hash the full partition, not just compare cut_value:
/// Two different partitions can produce identical cut_value.
/// Instability may show up as partition differences before cut_value changes.
/// Hashing sorted partition slots and node ordering gives strictly stronger validation.
///
/// The highest frequency that produces N identical results is
/// the max_stable_mhz for this chip.
///
/// Duration: ~60-120 seconds (runs once per device lifetime).
/// The result is persisted in the device profile.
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
    /// Whether the step passed (all N runs produced identical results).
    pub passed: bool,
    /// Number of runs performed at this frequency.
    pub run_count: u32,
    /// Temperature at start of test.
    pub temp_start_mdeg: i32,
    /// Temperature at end of test.
    pub temp_end_mdeg: i32,
    /// Boundary analysis cut value (from first run — all should match).
    pub cut_value: f64,
    /// SHA-256 hash of sorted partition slot assignments (from first run).
    /// Partition differences can occur even when cut_value is identical.
    pub partition_hash: [u8; 32],
    /// SHA-256 hash of MAO node ordering (from first run).
    pub ordering_hash: [u8; 32],
    /// Whether all N runs produced identical (cut_value, partition_hash, ordering_hash).
    pub all_runs_match: bool,
    /// Number of runs that diverged (if any).
    pub divergent_runs: u32,
    /// Firmware throttle flags during test.
    pub throttle_flags: u32,
    /// Duration of this step in milliseconds.
    pub duration_ms: u64,
}

/// Run silicon characterization.
///
/// SAFETY: This modifies CPU frequency. Must run on the actual Pi hardware.
/// In virtual mode, returns a default profile with stock frequency only.
pub fn characterize_silicon(
    freq_table: &FrequencyTable,
    device_id: &str,
) -> SiliconProfile {
    let mut profile = SiliconProfile {
        max_stable_mhz: freq_table.steps_mhz[0], // Start pessimistic
        step_results: Vec::new(),
        characterized_at: now_secs(),
        device_id: device_id.to_string(),
        peak_temp_mdeg: 0,
        undervolt_detected: false,
    };

    // Build a synthetic 500-node graph for consistent testing.
    // 500 nodes: large enough to exercise FPU thoroughly,
    // small enough to complete quickly at each step.
    let test_graph = build_characterization_graph(500, 8, 42);

    const RUNS_PER_STEP: u32 = 10;

    for (step_idx, &freq_mhz) in freq_table.steps_mhz.iter().enumerate() {
        // Read initial temperature
        let temp_start = ThermalState::read_soc_temp().unwrap_or(50_000);
        if temp_start > ZONE_HOT_MAX {
            // Too hot to test higher frequencies -- stop.
            break;
        }

        // Set frequency
        let freq_khz = freq_mhz as u64 * 1000;
        set_cpu_freq_khz(freq_khz);
        // Wait 100ms for voltage/frequency to stabilize
        std::thread::sleep(std::time::Duration::from_millis(100));

        let start = std::time::Instant::now();

        // Run boundary analysis N times, recording full structural fingerprint.
        // Compare: cut_value, sorted partition hash, node ordering hash.
        let mut reference_cut: Option<f64> = None;
        let mut reference_partition_hash: Option<[u8; 32]> = None;
        let mut reference_ordering_hash: Option<[u8; 32]> = None;
        let mut all_match = true;
        let mut divergent = 0u32;
        let mut any_failed = false;

        for _ in 0..RUNS_PER_STEP {
            let result = boundary::compute_boundary(
                &test_graph, &|slot| slot as u64, step_idx as u32,
            );
            match result {
                Ok(r) => {
                    // Hash sorted partition slots
                    let mut sorted_partitions = r.partitions.clone();
                    sorted_partitions.sort_by_key(|&(id, _)| id);
                    let part_hash = sha256_of_slice(&sorted_partitions);
                    // Hash node ordering
                    let ord_hash = sha256_of_slice(&r.node_ordering);

                    match (&reference_cut, &reference_partition_hash, &reference_ordering_hash) {
                        (None, _, _) => {
                            reference_cut = Some(r.cut_value);
                            reference_partition_hash = Some(part_hash);
                            reference_ordering_hash = Some(ord_hash);
                        }
                        (Some(ref_cut), Some(ref_part), Some(ref_ord)) => {
                            let cut_match = (r.cut_value - ref_cut).abs() < 1e-10;
                            let part_match = part_hash == *ref_part;
                            let ord_match = ord_hash == *ref_ord;
                            if !cut_match || !part_match || !ord_match {
                                all_match = false;
                                divergent += 1;
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                Err(_) => { any_failed = true; all_match = false; divergent += 1; }
            }
        }

        let duration_ms = start.elapsed().as_millis() as u64;
        let temp_end = ThermalState::read_soc_temp().unwrap_or(50_000);
        let throttle = ThermalState::read_throttle_flags();

        profile.peak_temp_mdeg = profile.peak_temp_mdeg.max(temp_end);
        if throttle & 0x01 != 0 { profile.undervolt_detected = true; }

        let passed = all_match && !any_failed && (throttle & 0x07) == 0;

        profile.step_results.push(CharacterizationStep {
            freq_mhz,
            passed,
            run_count: RUNS_PER_STEP,
            temp_start_mdeg: temp_start,
            temp_end_mdeg: temp_end,
            cut_value: reference_cut.unwrap_or(0.0),
            partition_hash: reference_partition_hash.unwrap_or([0u8; 32]),
            ordering_hash: reference_ordering_hash.unwrap_or([0u8; 32]),
            all_runs_match: all_match,
            divergent_runs: divergent,
            throttle_flags: throttle,
            duration_ms,
        });

        if passed {
            profile.max_stable_mhz = freq_mhz;
        } else {
            // First failure: stop ascending. This chip's limit is found.
            break;
        }

        // Cool-down pause between steps (2 seconds)
        set_cpu_freq_khz(600_000); // Drop to minimum
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    // Restore stock frequency
    set_cpu_freq_khz(1_000_000);
    profile
}
```

### 6. Frequency-Dependent Stability Sentinel

The accuracy tracker is a **stability sentinel**, not a scientific integrity detector. On Cortex-A53 at modest over_voltage values, fine-grained IEEE 754 rounding changes from frequency alone are rare. Real instability manifests as:

- Process crashes or kernel panics (caught by watchdog, not this tracker)
- Silent corruption under extreme undervoltage (caught by throttle flag bit 0)
- Marginal silicon producing non-deterministic results under thermal stress
- Brownout events causing transient FPU corruption

The tracker's primary value is detecting **marginal silicon**, **thermal instability**, and **brownout events** — not catching subtle FPU rounding differences. It is a canary, not a metrology instrument.

```rust
/// Stability sentinel: tracks whether boundary analysis results diverge
/// between frequency steps as a proxy for silicon/thermal/power stability.
///
/// Every N boundary analyses, the tracker stores the cut_value and compares
/// it against the baseline (computed at stock frequency). Divergence indicates
/// marginal silicon, thermal instability, or power supply brownout — not
/// necessarily FPU rounding differences.
///
/// This is a continuous self-test: the system monitors its own operational
/// stability as a function of operating frequency.
#[derive(Clone, Debug, Serialize)]
pub struct AccuracyTracker {
    /// Baseline cut values computed at stock frequency (1000 MHz).
    /// Key: epoch at computation time. Value: cut_value.
    baseline_cuts: VecDeque<(u32, f64)>,
    /// Boosted cut values computed at frequencies > stock.
    /// Key: (epoch, freq_mhz). Value: cut_value.
    boosted_cuts: VecDeque<(u32, u32, f64)>,
    /// Number of mismatches detected (same epoch, different cut_value).
    pub mismatches: u64,
    /// Total comparisons made.
    pub comparisons: u64,
    /// Maximum capacity of each ring buffer.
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
            if let Some((_, baseline_cut)) = self.baseline_cuts.iter()
                .find(|(e, _)| *e == epoch)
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
        if self.comparisons == 0 { return 0.0; }
        self.mismatches as f64 / self.comparisons as f64
    }

    /// Should the governor reduce max_stable_mhz?
    pub fn recommend_downgrade(&self) -> bool {
        self.comparisons >= 10 && self.mismatch_rate() > 0.01
    }
}
```

### 7. Turbo Burst Scheduler

Instead of a steady moderate overclock, batch all expensive background work into a single intense burst at maximum safe frequency, then drop to minimum for the rest of the idle window.

```rust
/// Turbo burst scheduler: batch expensive work into short, intense sprints.
///
/// The insight: the Pi Zero 2 W has low thermal mass. At 1.3 GHz under
/// load, temperature rises at ~2C/second. At 600 MHz idle, it drops at
/// ~1C/second. A 30-second burst at 1.3 GHz raises temperature by ~60C
/// relative to ambient -- too much if starting from 35C (would hit 95C).
///
/// But a 10-second burst raises temperature by ~20C. Starting from 35C,
/// that reaches 55C -- still in the Cool zone. Then 20 seconds at 600 MHz
/// drops it back to ~35C.
///
/// The benefit is NOT raw cycle increase. Steady 1 GHz for 30 seconds gives
/// 30B total cycles. A 10-second burst at 1.3 GHz gives only 13B useful
/// cycles -- the remaining 20 seconds at 600 MHz are idle, not doing
/// structural compute.
///
/// The benefit is LATENCY SHAPING and THERMAL SHAPING:
///
/// 1. Latency: boundary analysis completes in 10 seconds instead of 30.
///    The system returns to query-ready state faster.
/// 2. Thermal: short intense bursts stay in the Cool zone. Sustained
///    moderate load can creep into Warm and stay there.
/// 3. Energy: 10 seconds at 500mA + 20 seconds at 100mA idle
///    = 7 Watt-seconds. 30 seconds at 350mA = 10.5 Watt-seconds.
///    Burst-and-sleep is more energy-efficient for our bursty workload.
/// 4. Availability: during the 20-second cool-down, the system is at
///    600 MHz and ready to boost again if a query arrives.
///
/// The turbo burst is optimal for bursty workloads like ours: infrequent
/// expensive analyses followed by long idle windows.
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
    /// Work items queued for next burst.
    pub queued_work: Vec<TurboWorkItem>,
}

/// A work item that should be batched into a turbo burst.
#[derive(Clone, Debug, Serialize)]
pub enum TurboWorkItem {
    /// Full kNN graph rebuild.
    KnnRebuild,
    /// Boundary analysis (with estimated node count).
    BoundaryAnalysis { estimated_nodes: usize },
    /// Temporal profile recompute.
    TemporalProfile,
    /// Compaction.
    Compaction,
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
            queued_work: Vec::new(),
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
                self.queued_work.clear();
            }
        } else if self.cooldown_ticks_remaining > 0 {
            self.cooldown_ticks_remaining -= 1;
        }
    }

    pub fn in_cooldown(&self) -> bool {
        self.cooldown_ticks_remaining > 0
    }
}
```

### 8. GPU Frequency Coordination

The VideoCore IV GPU shares the SoC die. Setting it to minimum at boot frees thermal budget for CPU overclock.

```
# In /boot/config.txt (set at install time):
gpu_freq=250  # Minimum, frees ~0.5W thermal budget for CPU
```

This is boot-time hygiene, not runtime logic. The GPU frequency is not adjustable at runtime on the Pi Zero 2 W. No runtime GPU monitoring is needed — the Cognitum Seed has no display and no GPU workloads. If GPU workloads are added in the future, revisit this section. Until then, keep it simple: set `gpu_freq=250` at install and forget.

### 9. Cooperative Thermal Management with Co-Processor

When an ESP32/RP2040 co-processor is present (ADR-041), the governor can offload sensor sampling during CPU turbo bursts.

```rust
/// Co-processor thermal cooperation (ADR-041 integration).
///
/// During a turbo burst, the Pi's CPU is fully loaded with structural
/// compute (kNN rebuild, boundary analysis). The sensor reflex loop
/// competes for CPU time. If a co-processor is present:
///
/// 1. Before turbo burst: send UART command to co-processor to take
///    over sensor sampling at full rate.
/// 2. During burst: co-processor buffers sensor data, Pi focuses on
///    structural compute.
/// 3. After burst: Pi resumes sensor loop, co-processor sends buffered
///    data for batch embedding.
///
/// This separation ensures sensor coverage is not lost during compute
/// bursts, and compute bursts are not interrupted by sensor I/O.
///
/// Protocol (UART, 115200 baud):
///   Pi -> Co-proc: "BURST_START\n"  (take over sampling)
///   Co-proc -> Pi: "ACK\n"
///   [turbo burst runs on Pi]
///   Pi -> Co-proc: "BURST_END\n"    (return sampling to Pi)
///   Co-proc -> Pi: "BUFFER <count>\n<binary samples>"
pub struct CoprocessorCooperation {
    /// Whether a co-processor is detected and responsive.
    pub coproc_available: bool,
    /// Whether the co-processor is currently in sampling-takeover mode.
    pub coproc_sampling: bool,
    /// Buffered samples received from co-processor after burst.
    pub buffered_samples: u32,
}
```

### 10. Temporal Overclock Coherence (Self-Test)

The temporal profile (ADR-042) can detect if overclocking introduces computational artifacts visible as phase boundaries that only appear at high frequency.

```rust
/// Temporal overclock coherence: self-test for frequency-induced artifacts.
///
/// The temporal coherence profile (ADR-042) detects phase boundaries --
/// structural discontinuities along the time axis. If overclocking introduces
/// computational artifacts (FPU bit-flips from voltage margining), these
/// artifacts appear as spurious phase boundaries that correlate with
/// frequency transitions.
///
/// Detection method:
/// 1. Record frequency at each temporal slice.
/// 2. After profile recompute, check if detected phase boundaries
///    coincide with frequency transitions.
/// 3. Use a permutation test (not a fixed correlation threshold) to
///    estimate the probability that the observed coincidence count
///    would occur by chance under random alignment.
/// 4. If coincidence probability < 0.05 (p-value), the overclock is
///    likely introducing artifacts. Recommend: reduce max_stable_mhz.
///
/// Why permutation test instead of correlation > 0.7:
/// With few boundaries (3-5), a fixed correlation threshold is
/// statistically weak — real regime changes happening near frequency
/// transitions would trigger false accusations of instability.
/// The permutation test estimates expected coincidence under the null
/// hypothesis (random alignment), giving a calibrated p-value.
///
/// This is the most exotic self-test: the system uses its own structural
/// intelligence to validate the integrity of its own computation under
/// varying operating conditions.
pub struct TemporalOverclockCoherence {
    /// Frequency at each temporal slice (MHz).
    freq_at_slice: VecDeque<u32>,
    /// Slice indices where frequency changed.
    freq_change_indices: Vec<usize>,
    /// Phase boundary indices from temporal profile.
    phase_boundary_indices: Vec<usize>,
    /// Observed coincidence count (boundaries near freq transitions).
    pub coincidences: usize,
    /// Expected coincidence count under random alignment (permutation estimate).
    pub expected_coincidences: f32,
    /// p-value from permutation test. < 0.05 = likely artifact.
    pub p_value: f32,
    /// Whether artifacts are suspected (p_value < 0.05).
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
        }
        self.freq_at_slice.push_back(freq_mhz);

        // Detect frequency changes
        let n = self.freq_at_slice.len();
        if n >= 2 {
            let prev = self.freq_at_slice[n - 2];
            let curr = self.freq_at_slice[n - 1];
            if prev != curr {
                self.freq_change_indices.push(n - 1);
            }
        }
    }

    /// Update with phase boundaries from temporal profile.
    /// Run permutation test to estimate probability that boundary/freq-change
    /// coincidences are due to chance alignment.
    pub fn update_boundaries(&mut self, boundaries: &[u32]) {
        self.phase_boundary_indices = boundaries.iter()
            .map(|&b| b as usize)
            .collect();

        if self.freq_change_indices.is_empty() || self.phase_boundary_indices.is_empty() {
            self.coincidences = 0;
            self.expected_coincidences = 0.0;
            self.p_value = 1.0;
            self.artifacts_suspected = false;
            return;
        }

        let window = 2; // boundaries within +/-2 slices of a freq change count
        let n_slices = self.freq_at_slice.len();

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

        // Permutation test: estimate expected coincidences under random alignment.
        // Under null hypothesis (boundaries placed uniformly at random),
        // the probability that a single boundary falls within +/-window
        // of ANY freq change is:
        //   p_hit = 1 - (1 - (2*window+1)/n_slices)^n_freq_changes
        // Expected coincidences = n_boundaries * p_hit
        let n_fc = self.freq_change_indices.len() as f32;
        let n_b = self.phase_boundary_indices.len() as f32;
        let hit_prob_per_change = ((2 * window + 1) as f32 / n_slices as f32).min(1.0);
        let p_hit = 1.0 - (1.0 - hit_prob_per_change).powf(n_fc);
        self.expected_coincidences = n_b * p_hit;

        // p-value: probability of seeing >= observed coincidences
        // under binomial(n_b, p_hit). Use normal approximation for speed.
        let mu = self.expected_coincidences;
        let sigma = (n_b * p_hit * (1.0 - p_hit)).sqrt();
        if sigma > 0.001 {
            let z = (observed as f32 - mu) / sigma;
            // One-sided: P(Z >= z). Approximate using logistic sigmoid.
            self.p_value = 1.0 / (1.0 + (1.7 * z).exp());
        } else {
            self.p_value = if observed as f32 > mu { 0.0 } else { 1.0 };
        }

        self.artifacts_suspected = self.p_value < 0.05
            && self.phase_boundary_indices.len() >= 3;
    }
}
```

### 11. DVFS Profile Learning (Minimum Voltage Discovery)

Over time, the governor learns the minimum voltage at each frequency step that maintains stability. Lower voltage means less heat means longer boost windows.

```rust
/// DVFS profile learning: discover minimum voltage per frequency step.
///
/// The Pi Zero 2 W does not support runtime voltage changes -- over_voltage
/// is set in config.txt at boot. However, the governor can RECOMMEND
/// config.txt changes based on observed stability:
///
/// If max_stable_mhz = 1200 MHz and no under-voltage or mismatches
/// are detected at over_voltage=2, the system recommends trying
/// over_voltage=1 on next reboot. If that remains stable, recommend
/// over_voltage=0.
///
/// This is a multi-reboot optimization: each boot cycle tests a slightly
/// lower voltage. The result is the minimum voltage for each frequency
/// step on THIS specific chip.
///
/// The learned profile is stored in the device identity partition:
///   /var/lib/cognitum/dvfs-profile.json
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvfsProfile {
    /// Learned voltage for each frequency step.
    /// Key: frequency_mhz, Value: minimum stable over_voltage.
    pub voltage_map: Vec<(u32, i32)>,
    /// Current over_voltage setting (from config.txt).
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
            voltage_map: vec![
                (600, -4),    // Minimum voltage for 600 MHz
                (1000, 0),    // Stock voltage for 1 GHz
                (1200, 2),    // Typical for 1.2 GHz
                (1300, 4),    // Typical for 1.3 GHz
            ],
            current_over_voltage: 4,
            recommended_over_voltage: None,
            stable_boots: 0,
            stability_threshold: 10, // 10 clean boots before recommending lower voltage
        }
    }

    /// Check if voltage reduction can be recommended.
    pub fn check_recommendation(&mut self) {
        if self.stable_boots >= self.stability_threshold
            && self.current_over_voltage > 0
        {
            self.recommended_over_voltage = Some(self.current_over_voltage - 1);
        }
    }
}
```

### 12. API Endpoints

```
| Method | Path                              | Description                                      |
|--------|-----------------------------------|--------------------------------------------------|
| GET    | /api/v1/thermal/state             | Current thermal state, zone, derivative, flags   |
| GET    | /api/v1/thermal/governor           | Governor state: current freq, demand, target     |
| GET    | /api/v1/thermal/telemetry          | Telemetry ring buffer (last N ticks)             |
| GET    | /api/v1/thermal/silicon-profile    | Silicon characterization results                 |
| POST   | /api/v1/thermal/characterize       | Trigger silicon characterization (first boot)    |
| GET    | /api/v1/thermal/accuracy           | Frequency-dependent accuracy tracker stats       |
| GET    | /api/v1/thermal/dvfs-profile       | Learned DVFS voltage profile                     |
| GET    | /api/v1/thermal/turbo              | Turbo burst scheduler state                      |
| PUT    | /api/v1/thermal/config             | Update governor configuration                    |
| POST   | /api/v1/thermal/boost              | Manually request a turbo burst                   |
```

### 13. config.txt Boot Configuration

The following must be set in `/boot/config.txt` at install time (by `install.sh`):

```ini
# --- Cognitum DVFS Configuration (ADR-043) ---
# Maximum ARM frequency (governor will modulate below this)
arm_freq=1300
# Voltage headroom for 1.3 GHz (4 = +100mV = ~0.92V)
# WARNING: setting >6 with force_turbo=1 sets the warranty void bit
over_voltage=4
# Minimum ARM frequency for power saving
arm_freq_min=600
# GPU at minimum (frees thermal budget for CPU)
gpu_freq=250
# Do NOT set force_turbo=1 -- we want dynamic frequency scaling
# force_turbo=0 is the default and allows the governor to modulate
# Temperature limit (firmware hard throttle -- our soft limits are lower)
temp_limit=85
# Initial turbo mode off -- governor manages frequency
initial_turbo=0
```

**Critical**: `force_turbo=1` combined with `over_voltage>0` sets a permanent warranty void bit in the SoC OTP. We NEVER set `force_turbo=1`. The governor uses `userspace` cpufreq governor for direct frequency control without the warranty implications.

### 14. Integration with Existing Optimizer Loop

The governor replaces the existing `set_cpu_governor("performance")` / `set_cpu_governor("powersave")` toggle in `run_boundary_analysis()` and integrates with the optimizer loop.

```rust
/// Modified optimizer loop with integrated DVFS governor.
fn optimizer_loop(state: Arc<DeviceState>, shutdown: Arc<AtomicBool>) {
    // Initialize governor
    let mut governor = OverclockGovernor::new(
        GovernorConfig::default(),
        load_silicon_profile(&state.device_id),
    );

    // ... existing optimizer setup ...

    loop {
        // Governor tick (1 Hz even though optimizer checks every 10s)
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if shutdown.load(Ordering::Relaxed) { return; }

            // Update thermal state
            if let Ok(temp) = ThermalState::read_soc_temp() {
                governor.thermal.update_derivative(temp, 1.0, 0.3);
            }

            // Update structural demand
            governor.demand = assess_structural_demand(&state);

            // Governor decision
            if let Some(target_step) = governor.decide() {
                governor.apply_frequency(target_step);
            }

            // Turbo scheduler tick
            governor.turbo_scheduler.tick();

            // Record telemetry
            governor.record_tick();
        }

        // ... existing boundary analysis, temporal profile, compaction ...
        // (remove old set_cpu_governor calls -- governor handles this now)
    }
}

/// Assess structural demand from shared state.
fn assess_structural_demand(state: &DeviceState) -> StructuralDemand {
    let changes = state.changes_since_boundary.load(Ordering::Relaxed);
    let threshold = BOUNDARY_CHANGE_THRESHOLD;

    let boundary_imminent = changes as f32 >= threshold as f32 * 0.8
        || state.boundary_recompute.load(Ordering::Relaxed);

    let fragility = {
        let br = state.boundary_report.lock().unwrap_or_else(|p| p.into_inner());
        br.as_ref().map(|r| r.fragility).unwrap_or(1.0)
    };

    let fragility_trend = state.temporal_state.as_ref()
        .and_then(|ts| ts.latest_profile())
        .map(|p| p.coherence_trend)
        .unwrap_or(0.0);

    let store = state.store.read();
    let knn_rebuild_pending = store.knn.len() == 0 && store.status().total_vectors > 0;
    drop(store);

    // Query load from connection count (approximation)
    let active_queries = 0u32; // TODO: expose semaphore count

    let drift_severity = state.sensor_state.as_ref()
        .map(|ss| {
            let ds = ss.drift_status.lock().unwrap_or_else(|p| p.into_inner());
            ds.current_drift_score as f32
        })
        .unwrap_or(0.0);

    StructuralDemand {
        boundary_imminent,
        boundary_cost_estimate: if boundary_imminent {
            // Estimate based on graph size and fragility
            let n = state.store.read().knn.len() as f32;
            (n / boundary::MAX_SUBGRAPH_NODES as f32).min(1.0) * (2.0 - fragility).max(0.0).min(1.0)
        } else {
            0.0
        },
        knn_rebuild_pending,
        temporal_imminent: false, // TODO: check temporal dirty slices
        fragility,
        fragility_trend,
        active_queries,
        qps_smoothed: 0.0, // TODO: track QPS
        sustained_query_secs: 0.0, // TODO: track sustained QPS duration
        drift_severity,
    }
}
```

### 15. Systemd Integration

The `cognitum-agent.service` needs additional sysfs write permissions for frequency control:

```ini
# ADR-043 additions to systemd unit:
ReadWritePaths=/sys/devices/system/cpu/cpu0/cpufreq
ReadWritePaths=/sys/devices/system/cpu/cpu1/cpufreq
ReadWritePaths=/sys/devices/system/cpu/cpu2/cpufreq
ReadWritePaths=/sys/devices/system/cpu/cpu3/cpufreq
# Note: ProtectKernelTunables=no already set (ADR-038 Rev 5)
```

## Memory Budget

| Component | Size | Notes |
|-----------|------|-------|
| FrequencyTable | 48 bytes | 4 steps, counters |
| ThermalState | 64 bytes | Temperature, derivative, zone, flags |
| StructuralDemand | 48 bytes | Signal snapshot |
| GovernorConfig | 64 bytes | Configuration |
| SiliconProfile | ~512 bytes | Characterization results (persisted, loaded once) |
| AccuracyTracker | ~32 KB | 2 ring buffers of 2000 entries |
| TurboScheduler | 96 bytes | Burst state, work queue |
| TemporalOverclockCoherence | ~16 KB | Frequency-at-slice ring buffer |
| DvfsProfile | 256 bytes | Voltage map (persisted) |
| Telemetry ring | ~144 KB | 3600 ticks at 40 bytes/tick |
| **Total** | **~193 KB** | Well within the 250 MB RSS ceiling |

## Acceptance Test

| # | Test | Pass Criteria |
|---|------|--------------|
| 1 | Cold boot at stock frequency, governor initializes | `GET /api/v1/thermal/state` returns `zone: Cool`, `freq_mhz: 1000` |
| 2 | Silicon characterization completes on first boot | `GET /api/v1/thermal/silicon-profile` shows results for all steps; `max_stable_mhz` >= 1000 |
| 3 | Idle window: governor boosts to max_stable after 5s cool holdoff | Telemetry shows frequency increase after idle period |
| 4 | Query during boost: frequency drops to stock within 1 tick | Query response latency <= stock-frequency baseline + 10% |
| 5 | Temperature reaches Warm zone: frequency capped at stock+1 | No frequency above `steps_mhz[2]` while in Warm zone |
| 6 | Temperature reaches Hot zone: frequency drops to stock | Governor returns step 1 (1000 MHz) within 1 tick |
| 7 | Temperature reaches Critical (78C+): emergency drop to minimum | Governor returns step 0 (600 MHz), logs emergency event |
| 8 | Under-voltage detected (vcgencmd bit 0): immediate drop to 600 | Telemetry shows immediate transition to min_step |
| 9 | kNN full rebuild at turbo frequency completes ~25% faster | Rebuild at 1.3 GHz takes <= 55s (vs 69s at stock) |
| 10 | Boundary analysis at 1.3 GHz produces identical cut_value to 1.0 GHz | AccuracyTracker shows 0 mismatches |
| 11 | Turbo burst: 10 bursts complete without exceeding Hot zone | Peak temperature < 70C across all bursts (with cooling between) |
| 12 | DVFS profile persists across reboots | `/var/lib/cognitum/dvfs-profile.json` survives reboot; silicon profile loaded on startup |
| 13 | Virtual mode: governor simulates all behavior without sysfs | All API endpoints return valid data in `--virtual` mode |
| 14 | Feature flag: `--no-overclock` disables governor, uses stock frequency | Binary with `overclock` feature disabled has no sysfs writes |
| 15 | Stability soak: 100 consecutive boundary analyses at max_stable_mhz in Cool zone | Zero partition hash mismatches. Zero throttle flags. Temperature never exceeds Warm zone. |
| 16 | Query-under-load: sustained 5 QPS with governor active | Frequency returns to stock (or stock+1 if Cool) within 1 tick of first query. Latency <= stock baseline + 10%. |
| 17 | Coherence-trend veto: negative fragility trend blocks turbo burst | With fragility_trend < -0.1, demand level caps at Background. No turbo burst initiated. |

## Design Decisions

### Ship enabled by default or opt-in only?

**Decision: Opt-in only.** The `overclock` feature is disabled by default in production images. It ships enabled only on units where:

1. The power supply is validated (2A+ USB, or hardwired 5V rail)
2. Silicon characterization has completed successfully (max_stable_mhz determined)
3. A 72-hour soak test has passed with zero throttle events, zero accuracy mismatches, and peak temperature < 70C

This means the first production batch ships at stock 1 GHz. After field characterization data from early units confirms stability, the governor can be enabled via config update. No seed is overclocked without evidence it can handle it.

### Should turbo bursts be coherence-aware?

**Decision: Yes.** Turbo bursts are vetoed when `coherence_trend < -0.1` (strongly negative temporal coherence trend). Rationale: injecting heat during structural instability compounds two failure modes — the system is already detecting drift, and overclocking adds computational variability on top. The governor should conserve resources when the structural situation is degrading, not burn through thermal budget.

In the demand classifier, this appears as: if `fragility_trend < -0.1`, the demand level caps at `Background` (stock frequency) regardless of pending work. Structural stability takes priority over compute throughput.

## Alternatives Considered

### A. Use Linux `ondemand` or `schedutil` Governor

The standard Linux cpufreq governors (`ondemand`, `schedutil`, `conservative`) react to CPU utilization. When the boundary analysis saturates a core, they boost frequency. When idle, they drop.

**Rejected**: These governors are reactive, not predictive. They have no awareness of structural signals (fragility, temporal coherence, kNN rebuild schedule). They cannot pre-boost before an expensive analysis starts. They cannot distinguish "idle because no queries" from "idle because the sensor loop is between windows." They fight with our governor if both are active. The `userspace` governor with direct `scaling_setspeed` control gives us complete authority.

### B. Static Overclock (Fixed arm_freq=1200 in config.txt)

Set a fixed overclock in config.txt and let the firmware's thermal throttling handle the rest.

**Rejected**: Wastes power when idle (1.2 GHz draws ~400mA even at idle). No thermal prediction -- relies on the 85C hard throttle. No structural awareness. No silicon characterization. No accuracy tracking. Simple but dumb.

### C. Overclock Only During kNN Rebuild

The kNN rebuild is the most expensive operation (69s). Only overclock during this specific operation.

**Rejected**: Misses the opportunity to accelerate boundary analysis (194ms at stock, ~150ms at 1.3 GHz -- 23% speedup), temporal profile recompute, and compaction. The governor architecture supports this as a special case (`DemandLevel::TurboBurst` for kNN rebuild) while also boosting for other operations.

### D. External Thermal Management (Fan/Heatsink Only, No Software Governor)

Attach a heatsink or small fan, overclock statically, and rely on hardware cooling.

**Rejected**: The Pi Zero 2 W has the RAM die stacked on the SoC. External heatsinks help but cannot eliminate the junction-to-case thermal resistance. A software governor adapts to ANY cooling solution and provides safety even if the heatsink falls off. Hardware cooling + software governor is the optimal combination.

### E. Voltage Scaling at Runtime

Dynamically adjust core voltage along with frequency for optimal efficiency.

**Rejected**: The BCM2710A1 does not support runtime voltage changes on the Pi Zero 2 W. The `over_voltage` parameter in config.txt sets the maximum voltage at boot time. The firmware manages voltage within that ceiling based on the requested frequency. We can only control frequency at runtime.

## Consequences

### Positive

- **25-30% faster background work**: kNN rebuild, boundary analysis, temporal profile all complete faster during turbo bursts
- **Lower average power**: Idle at 600 MHz instead of 1000 MHz when no work is pending. Total energy for a kNN rebuild is similar, but the burst-and-sleep pattern allows deeper idle states
- **Self-characterizing hardware**: Each device knows its own silicon limits. No guessing, no one-size-fits-all overclock
- **Continuous self-validation**: Accuracy tracker detects computation errors before they corrupt the vector store
- **Predictive thermal management**: Temperature derivative tracking prevents ever reaching the firmware's hard throttle limit
- **Power safety**: Under-voltage detection prevents unstable operation on marginal USB power supplies
- **Structural integration**: The governor uses signals (fragility, temporal coherence, drift) that only this system produces -- it is impossible to build this governor as a generic Linux module
- **Zero binary impact when disabled**: The `overclock` feature flag compiles out all governor code
- **Disabled by default**: The `overclock` feature is OFF in production images until hardware validation passes a 72-hour soak test on the target device. Explicit opt-in only.

### Negative

- **Hardware risk**: Overclocking can reduce silicon lifespan. Mitigated by conservative thermal limits (our 78C Critical vs firmware's 85C), silicon characterization, and accuracy tracking
- **Power supply sensitivity**: At 1.3 GHz, some USB ports cannot deliver sufficient current. Mitigated by under-voltage detection and immediate frequency drop
- **Complexity**: The governor adds ~193 KB of state and ~1500 lines of code. Mitigated by feature flag and clear separation from the core store logic
- **First-boot delay**: Silicon characterization takes 30-60 seconds on first boot. Mitigated by running only once and persisting the result
- **config.txt dependency**: `arm_freq` and `over_voltage` must be set at install time. Mitigated by `install.sh` automation

## Risks

| Risk | Likelihood | Impact | Mitigation |
|------|-----------|--------|------------|
| Silicon damage from overclocking | Low | High | Conservative thermal limits (78C Critical vs 85C firmware); silicon characterization validates stability; accuracy tracker detects marginal operation |
| USB power supply brownout at 1.3 GHz | Medium | Medium | Under-voltage bit detection triggers immediate frequency drop; 3+ undervolt events permanently lowers max_stable_mhz until reboot; install documentation specifies 2A+ power supply |
| Silicon/thermal/power instability under overclock | Low | High | Stability sentinel compares boundary results (cut_value + partition hash + ordering hash) at stock vs boosted frequency; temporal overclock coherence uses permutation test (p < 0.05) to detect artifact/transition coincidence |
| Governor fights firmware thermal throttle | Low | Low | Our limits (78C) are well below firmware's (85C); we never set `force_turbo=1`; throttle flag check runs every tick |
| config.txt misconfiguration | Medium | Medium | `install.sh` writes config.txt automatically; governor validates config at startup; safe defaults if config is missing |
| Warranty void from over_voltage | Low | Low | We set `over_voltage=4` (within warranty range of 0-6 without `force_turbo`); no permanent OTP bit set |

## Implementation Plan

### Phase 1: Core Governor (1 day)
- [ ] `src/cognitum-agent/src/overclock.rs` -- FrequencyTable, ThermalState, governor decision engine
- [ ] Integrate with optimizer loop (replace `set_cpu_governor` calls)
- [ ] Thermal zone state machine with hysteresis
- [ ] `overclock` feature flag in `Cargo.toml`
- [ ] API endpoints: `/api/v1/thermal/state`, `/api/v1/thermal/governor`
- [ ] Systemd sysfs permissions for cpufreq

### Phase 2: Silicon Characterization (0.5 day)
- [ ] `SiliconProfile` with automated stability test
- [ ] Persist characterization to `/var/lib/cognitum/dvfs-profile.json`
- [ ] Load on startup, skip characterization if profile exists
- [ ] API endpoint: `/api/v1/thermal/silicon-profile`, `/api/v1/thermal/characterize`

### Phase 3: Structural Demand Integration (0.5 day)
- [ ] `StructuralDemand` assessment from existing signals
- [ ] `DemandLevel` classification
- [ ] Turbo burst scheduler
- [ ] Co-processor cooperation protocol (ADR-041 integration)

### Phase 4: Exotic Self-Tests (1 day)
- [ ] `AccuracyTracker` for frequency-dependent accuracy monitoring
- [ ] `TemporalOverclockCoherence` for artifact detection via temporal profile
- [ ] `DvfsProfile` learning for voltage optimization recommendations
- [ ] GPU frequency coordination

### Phase 5: Telemetry and Polish (0.5 day)
- [ ] Telemetry ring buffer with full tick history
- [ ] All API endpoints implemented
- [ ] `config.txt` generation in `install.sh`
- [ ] Virtual mode simulation for all governor behavior
- [ ] Documentation in ADR (this document)

### Phase 6: Hardware Validation (1 day)
- [ ] Deploy to Pi Zero 2 W and run acceptance test
- [ ] Silicon characterization on physical hardware
- [ ] Thermal stress test: sustained kNN rebuild with temperature monitoring
- [ ] Power supply margining test: 500mA USB 2.0 port under turbo burst
- [ ] Accuracy validation: 100 boundary analyses at stock vs 1.3 GHz
- [ ] Long-duration stability test: 24 hours of turbo bursts

## References

- [Raspberry Pi config.txt overclocking](https://www.raspberrypi.com/documentation/computers/config_txt.html) -- Official documentation for arm_freq, over_voltage, force_turbo, temp_limit
- [Tom's Hardware: Overclock Pi Zero 2 W](https://www.tomshardware.com/how-to/overclock-raspberry-pi-zero-2-w) -- Community benchmark data for Pi Zero 2 W frequency/voltage steps
- [Raspberry Pi Forums: Pi Zero 2 W overclock settings](https://forums.raspberrypi.com/viewtopic.php?t=322734) -- Community reports on max stable frequencies
- [ARM cpufreq DVFS](https://community.arm.com/developer/tools-software/oss-platforms/w/docs/528/cpufreq-dvfs) -- ARM community documentation on cpufreq/DVFS for Cortex-A processors
- [vcgencmd get_throttled bitmask](https://forums.raspberrypi.com/viewtopic.php?t=257569) -- Official bitmask definition for firmware throttle flags
- [DVFS Implementation Challenges on ARM Cortex-A](https://www.systemonchips.com/dvfs-implementation-challenges-in-arm-cortex-a-processors-on-linux/) -- Implementation patterns and challenges for custom DVFS on ARM Linux
- [Raspberry Pi thermal throttle analysis](https://www.sevarg.net/2018/03/11/raspberry-pi-3-thermal-throttling-analysis-moster-heatsink/) -- Thermal behavior characterization of BCM2837 under sustained load
- ADR-038: Cognitum Seed Appliance (Rev 5) -- Base Seed architecture, systemd configuration
- ADR-039: RuVector Feature Integration -- kNN graph, Stoer-Wagner boundary sensor, ComputeBudget
- ADR-041: Cognitum GPIO Sensor & Actuator Integration -- GPIO sensors, reflex arc, co-processor UART protocol
- ADR-042: Temporal Coherence Profile -- Rolling min-cut, phase boundary detection
- `src/cognitum-agent/src/boundary.rs` -- Stoer-Wagner implementation (sparse, early termination)
- `src/cognitum-agent/src/knn.rs` -- Bounded kNN graph (k=16, parallel array layout)
- `src/cognitum-agent/src/main.rs` -- Optimizer loop, `set_cpu_governor()`, boundary analysis, sensor reflex loop
