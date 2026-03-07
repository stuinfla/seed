//! API handlers for the 5 temporal coherence endpoints (ADR-042).
//!
//! All endpoints are under `/api/v1/coherence/`. Thread-safe access to the
//! temporal subsystem state is via `TemporalState` (behind `Arc`).
//!
//! These handlers follow the same pattern as `sensor_api.rs`: read from mutex,
//! serialize to JSON, return `Response::json_ok` or `Response::error`.
//!
//! ## Integration Notes (DO NOT apply yet -- for Phase 4 integration)
//!
//! ### main.rs
//! Add module declaration:
//!   `mod temporal_api;`
//!
//! Add field to `DeviceState` (in api.rs):
//!   `pub temporal_state: Option<temporal_api::TemporalState>,`
//!
//! ### api.rs dispatch
//! In the `_ =>` fallback arm, after the sensor_api dispatch, add:
//!   ```ignore
//!   if let Some(ref temporal_state) = state.temporal_state {
//!       let paired = state.paired.load(Ordering::Relaxed);
//!       if let Some(resp) = crate::temporal_api::dispatch_temporal(req, path, temporal_state, paired, Some(&state.store)) {
//!           return resp;
//!       }
//!   }
//!   ```
//!
//! ### reflex.rs
//! Add new `ReflexTrigger` variants:
//!   ```ignore
//!   /// Fire when a CONFIRMED phase boundary is detected with confidence above threshold.
//!   PhaseBoundary { min_confidence: f32 },
//!   /// Fire when temporal coherence trend is negative and steeper than threshold.
//!   CoherenceDegrading { max_trend: f32 },
//!   /// Fire when temporal coherence drops below threshold.
//!   TemporalCoherenceBelow(f32),
//!   /// Fire when detected phase boundary count in the rolling window exceeds a count.
//!   PhaseInstability { max_boundaries: usize, window_slices: u32 },
//!   /// Fire when Stoer-Wagner global rupture fragility drops below threshold.
//!   GlobalRuptureBelow(f32),
//!   ```
//!
//! Add evaluation arms in `evaluate_trigger()`:
//!   ```ignore
//!   ReflexTrigger::PhaseBoundary { min_confidence } => {
//!       ctx.confirmed_phase_boundaries.iter().any(|b| b.confidence > *min_confidence)
//!   }
//!   ReflexTrigger::CoherenceDegrading { max_trend } => ctx.coherence_trend < *max_trend,
//!   ReflexTrigger::TemporalCoherenceBelow(threshold) => ctx.temporal_coherence < *threshold,
//!   ReflexTrigger::PhaseInstability { max_boundaries, .. } => {
//!       ctx.confirmed_phase_boundaries.len() > *max_boundaries
//!   }
//!   ReflexTrigger::GlobalRuptureBelow(threshold) => {
//!       ctx.global_rupture_fragility.map_or(false, |f| f < *threshold)
//!   }
//!   ```
//!
//! Add fields to `ReflexContext`:
//!   ```ignore
//!   pub confirmed_phase_boundaries: Vec<PhaseBoundary>,
//!   pub temporal_coherence: f32,
//!   pub coherence_trend: f32,
//!   pub global_rupture_fragility: Option<f32>,
//!   ```

use crate::http::{Request, Response};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

// ── Temporal types (standalone until temporal.rs is created) ─────────

/// Configuration for the temporal coherence subsystem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalConfig {
    /// Whether temporal coherence is enabled.
    pub enabled: bool,
    /// Slicing mode: "fixed_window" or "epoch_range".
    pub slice_mode: String,
    /// Milliseconds per slice (when slice_mode = "fixed_window").
    pub slice_window_ms: u64,
    /// Epochs per slice (when slice_mode = "epoch_range").
    pub epochs_per_slice: u32,
    /// Maximum number of slices in the rolling window.
    pub max_slices: usize,
    /// Number of dirty slices before recompute.
    pub recompute_threshold: u32,
    /// Spatial-temporal balance [0.0 = pure temporal, 1.0 = pure spatial].
    pub alpha: f32,
    /// Temporal decay scale in slices.
    pub tau: f32,
    /// Temporal neighbors per vector (cross-slice).
    pub k_temporal: u32,
    /// Minimum cosine similarity for temporal edges.
    pub sim_gate: f32,
    /// Sigma threshold for phase boundary detection.
    pub phase_confidence_threshold: f32,
    /// Phase boundary must persist across N recomputes to fire reflex.
    pub persistence_threshold: u8,
    /// Minimum slices before first profile (cold start).
    pub cold_start_min_slices: usize,
    /// Maximum hot nodes for temporal graph.
    pub max_hot_nodes: usize,
    /// Minimum edge weight to a window vector to avoid being an orphan.
    pub orphan_threshold: f32,
}

impl Default for TemporalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            slice_mode: "fixed_window".to_string(),
            slice_window_ms: 1000,
            epochs_per_slice: 10,
            max_slices: 60,
            recompute_threshold: 5,
            alpha: 0.5,
            tau: 3.0,
            k_temporal: 4,
            sim_gate: 0.3,
            phase_confidence_threshold: 2.0,
            persistence_threshold: 2,
            cold_start_min_slices: 3,
            max_hot_nodes: 2000,
            orphan_threshold: 0.1,
        }
    }
}

/// A detected phase boundary -- a time point where the temporal-spatial
/// topology fractures.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseBoundary {
    /// Time slice index where the boundary occurs.
    pub slice_index: u32,
    /// Timestamp of the boundary (microseconds, monotonic).
    pub mono_timestamp_us: u64,
    /// Timestamp of the boundary (microseconds, wall clock). Audit only.
    pub wall_timestamp_us: u64,
    /// Fragility at the boundary (lower = sharper transition).
    pub fragility: f32,
    /// Change in fragility from the previous slice boundary.
    pub delta_fragility: f32,
    /// Number of vectors in the "before" partition.
    pub partition_before_count: usize,
    /// Number of vectors in the "after" partition.
    pub partition_after_count: usize,
    /// Confidence: how much sharper is this boundary than baseline noise.
    pub confidence: f32,
    /// Number of consecutive recomputes this boundary has persisted.
    pub persistence_count: u8,
}

/// Global phase rupture: the weakest structural split in the entire
/// temporal graph, found by Stoer-Wagner regardless of time alignment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalRupture {
    /// Minimum cut value from Stoer-Wagner on the full temporal graph.
    pub cut_value: f64,
    /// Fragility: cut_value / expected_cut for random graph of same density.
    pub fragility: f32,
    /// Number of nodes in the smaller partition.
    pub partition_size: usize,
    /// Computation time in milliseconds.
    pub compute_ms: u64,
}

/// The coherence profile: fragility as a function of time boundaries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoherenceProfile {
    /// Fragility at each time slice boundary.
    pub fragility_profile: Vec<f32>,
    /// Time slice indices corresponding to each fragility value.
    pub slice_indices: Vec<u32>,
    /// Timestamps (microseconds, monotonic) at each slice boundary.
    pub mono_timestamps_us: Vec<u64>,
    /// Timestamps (microseconds, wall clock / UTC) at each slice boundary.
    pub wall_timestamps_us: Vec<u64>,
    /// Detected phase boundaries (confirmed, persistence >= threshold).
    pub phase_boundaries: Vec<PhaseBoundary>,
    /// Candidate phase boundaries not yet confirmed by persistence.
    pub pending_boundaries: Vec<PhaseBoundary>,
    /// Overall temporal coherence score (mean fragility).
    pub temporal_coherence: f32,
    /// Coherence trend (linear regression slope of fragility over time).
    pub coherence_trend: f32,
    /// Global phase rupture from Stoer-Wagner on the full temporal graph.
    pub global_rupture: Option<GlobalRupture>,
    /// Number of slices used.
    pub slice_count: usize,
    /// Whether this is a partial (cold-start) profile.
    pub is_partial: bool,
    /// Computation time in milliseconds.
    pub compute_ms: u64,
    /// Epoch range covered.
    pub epoch_range: (u32, u32),
}

/// API-layer view of the rolling temporal window.
///
/// Wraps the real `temporal::TemporalWindow` when the temporal graph is
/// active, or tracks only slice/max counts when the graph hasn't been
/// initialized yet (e.g., before kNN build completes).
pub struct TemporalWindow {
    /// Number of slices currently in the window.
    pub slice_count: usize,
    /// Maximum slices.
    pub max_slices: usize,
    /// Real temporal window (populated once kNN is built and first slice pushed).
    pub real_window: Option<crate::temporal::TemporalWindow>,
}

impl TemporalWindow {
    /// Create a new empty window.
    pub fn new(max_slices: usize) -> Self {
        Self {
            slice_count: 0,
            max_slices,
            real_window: None,
        }
    }
}

// ── Profile history ring buffer ─────────────────────────────────────

/// Maximum number of profile history entries.
const MAX_PROFILE_HISTORY: usize = 10;

// ── Shared temporal state ───────────────────────────────────────────

/// Shared temporal state for API access.
///
/// Created alongside `DeviceState` when temporal coherence is enabled.
/// All fields are behind locks for thread-safe handler access.
pub struct TemporalState {
    /// Rolling temporal window.
    pub window: Mutex<TemporalWindow>,
    /// Profile history ring buffer (most recent last, max 10 entries).
    pub profile_history: Mutex<Vec<CoherenceProfile>>,
    /// Temporal configuration.
    pub config: Mutex<TemporalConfig>,
    /// Cached temporal orphan IDs (vector IDs, not slot indices).
    /// Updated in the optimizer loop alongside profile recompute.
    pub cached_orphans: Mutex<Vec<u64>>,
}

impl TemporalState {
    /// Create a new temporal state from a config.
    pub fn new(config: TemporalConfig) -> Self {
        let max_slices = config.max_slices;
        Self {
            window: Mutex::new(TemporalWindow::new(max_slices)),
            profile_history: Mutex::new(Vec::new()),
            config: Mutex::new(config),
            cached_orphans: Mutex::new(Vec::new()),
        }
    }

    /// Push a new profile into the history ring buffer.
    /// Evicts the oldest entry if at capacity.
    pub fn push_profile(&self, profile: CoherenceProfile) {
        let mut history = self.profile_history.lock().unwrap_or_else(|p| p.into_inner());
        if history.len() >= MAX_PROFILE_HISTORY {
            history.remove(0);
        }
        history.push(profile);
    }

    /// Get the latest profile (most recently computed), if any.
    ///
    /// Prefers the real TemporalWindow profile (from the temporal graph)
    /// over the profile_history ring buffer. Falls back to the history
    /// if the real window hasn't produced a profile yet.
    pub fn latest_profile(&self) -> Option<CoherenceProfile> {
        // Try real window first
        let window = self.window.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ref rw) = window.real_window {
            if let Some(real_profile) = rw.profile() {
                return Some(convert_real_profile(real_profile));
            }
        }
        drop(window);
        // Fallback to history ring buffer
        let history = self.profile_history.lock().unwrap_or_else(|p| p.into_inner());
        history.last().cloned()
    }
}

// ── Profile conversion ──────────────────────────────────────────────

/// Convert a `temporal::CoherenceProfile` (from the real temporal window)
/// to a `temporal_api::CoherenceProfile` (for API serialization).
///
/// The two types are structurally identical but live in different modules
/// with different Serialize/Deserialize derives. This avoids coupling the
/// temporal engine to the API layer's serde requirements.
fn convert_real_profile(real: &crate::temporal::CoherenceProfile) -> CoherenceProfile {
    CoherenceProfile {
        fragility_profile: real.fragility_profile.clone(),
        slice_indices: real.slice_indices.clone(),
        mono_timestamps_us: real.mono_timestamps_us.clone(),
        wall_timestamps_us: real.wall_timestamps_us.clone(),
        phase_boundaries: real.phase_boundaries.iter().map(|b| PhaseBoundary {
            slice_index: b.slice_index,
            mono_timestamp_us: b.mono_timestamp_us,
            wall_timestamp_us: b.wall_timestamp_us,
            fragility: b.fragility,
            delta_fragility: b.delta_fragility,
            partition_before_count: b.partition_before_count,
            partition_after_count: b.partition_after_count,
            confidence: b.confidence,
            persistence_count: b.persistence_count,
        }).collect(),
        pending_boundaries: real.pending_boundaries.iter().map(|b| PhaseBoundary {
            slice_index: b.slice_index,
            mono_timestamp_us: b.mono_timestamp_us,
            wall_timestamp_us: b.wall_timestamp_us,
            fragility: b.fragility,
            delta_fragility: b.delta_fragility,
            partition_before_count: b.partition_before_count,
            partition_after_count: b.partition_after_count,
            confidence: b.confidence,
            persistence_count: b.persistence_count,
        }).collect(),
        temporal_coherence: real.temporal_coherence,
        coherence_trend: real.coherence_trend,
        global_rupture: real.global_rupture.as_ref().map(|r| GlobalRupture {
            cut_value: r.cut_value,
            fragility: r.fragility,
            partition_size: r.partition_size,
            compute_ms: r.compute_ms,
        }),
        slice_count: real.slice_count,
        is_partial: real.is_partial,
        compute_ms: real.compute_ms,
        epoch_range: real.epoch_range,
    }
}

// ── Route dispatch ──────────────────────────────────────────────────

/// Dispatch temporal API requests. Called from the main `api::dispatch`
/// for paths under `/api/v1/coherence/`.
///
/// Returns `None` if the path does not match a temporal endpoint,
/// allowing the caller to fall through to 404.
pub fn dispatch_temporal(
    req: &Request,
    path: &str,
    state: &TemporalState,
    paired: bool,
    store: Option<&crate::rvf_bridge::SharedStore>,
) -> Option<Response> {
    match (req.method.as_str(), path) {
        ("GET", "/api/v1/coherence/profile") => Some(handle_profile(state)),
        ("GET", "/api/v1/coherence/profile/history") => Some(handle_profile_history(state)),
        ("GET", "/api/v1/coherence/phases") => Some(handle_phases(state)),
        ("GET", "/api/v1/coherence/orphans") => Some(handle_orphans(state, store)),
        ("PUT", "/api/v1/coherence/config") => {
            if !paired {
                return Some(Response::json(
                    403,
                    &serde_json::json!({"error": "not paired -- temporal config update requires pairing"}),
                ));
            }
            Some(handle_config_update(req, state))
        }
        _ => None,
    }
}

// ── Handlers ────────────────────────────────────────────────────────

/// GET /api/v1/coherence/profile
///
/// Returns the current (most recent) coherence profile. If no profile
/// has been computed yet, returns a sensible empty response.
fn handle_profile(state: &TemporalState) -> Response {
    match state.latest_profile() {
        Some(profile) => Response::json_ok(&serde_json::json!({
            "temporal_coherence": profile.temporal_coherence,
            "coherence_trend": profile.coherence_trend,
            "epoch_range": profile.epoch_range,
            "compute_ms": profile.compute_ms,
            "slice_count": profile.slice_count,
            "is_partial": profile.is_partial,
            "fragility_profile": profile.fragility_profile,
            "slice_indices": profile.slice_indices,
            "mono_timestamps_us": profile.mono_timestamps_us,
            "wall_timestamps_us": profile.wall_timestamps_us,
            "phase_boundaries": profile.phase_boundaries,
            "pending_boundaries": profile.pending_boundaries,
            "global_rupture": profile.global_rupture,
        })),
        None => {
            let window = state.window.lock().unwrap_or_else(|p| p.into_inner());
            let config = state.config.lock().unwrap_or_else(|p| p.into_inner());
            Response::json_ok(&serde_json::json!({
                "temporal_coherence": null,
                "coherence_trend": null,
                "epoch_range": null,
                "compute_ms": 0,
                "slice_count": window.slice_count,
                "is_partial": true,
                "fragility_profile": [],
                "slice_indices": [],
                "mono_timestamps_us": [],
                "wall_timestamps_us": [],
                "phase_boundaries": [],
                "pending_boundaries": [],
                "global_rupture": null,
                "note": "no temporal profile computed yet",
                "slices_needed": config.cold_start_min_slices,
            }))
        }
    }
}

/// GET /api/v1/coherence/profile/history
///
/// Returns the last 10 coherence profiles (most recent last).
fn handle_profile_history(state: &TemporalState) -> Response {
    let history = state.profile_history.lock().unwrap_or_else(|p| p.into_inner());

    let profiles: Vec<serde_json::Value> = history.iter().map(|p| {
        serde_json::json!({
            "temporal_coherence": p.temporal_coherence,
            "coherence_trend": p.coherence_trend,
            "epoch_range": p.epoch_range,
            "compute_ms": p.compute_ms,
            "slice_count": p.slice_count,
            "is_partial": p.is_partial,
            "phase_boundary_count": p.phase_boundaries.len(),
            "pending_boundary_count": p.pending_boundaries.len(),
            "global_rupture": p.global_rupture,
        })
    }).collect();

    Response::json_ok(&serde_json::json!({
        "profiles": profiles,
        "count": profiles.len(),
        "max_history": MAX_PROFILE_HISTORY,
    }))
}

/// GET /api/v1/coherence/phases
///
/// Returns confirmed phase boundaries only (persistence >= threshold).
fn handle_phases(state: &TemporalState) -> Response {
    match state.latest_profile() {
        Some(profile) => {
            Response::json_ok(&serde_json::json!({
                "phase_boundaries": profile.phase_boundaries,
                "count": profile.phase_boundaries.len(),
                "epoch_range": profile.epoch_range,
                "temporal_coherence": profile.temporal_coherence,
            }))
        }
        None => {
            Response::json_ok(&serde_json::json!({
                "phase_boundaries": [],
                "count": 0,
                "epoch_range": null,
                "temporal_coherence": null,
                "note": "no temporal profile computed yet",
            }))
        }
    }
}

/// GET /api/v1/coherence/orphans
///
/// Returns cached temporal orphan IDs — vectors in the store that have
/// no strong temporal edges to any vector in the current rolling window.
/// The orphan list is recomputed in the optimizer loop alongside profile
/// recompute, so it reflects the state at the last recompute cycle.
fn handle_orphans(state: &TemporalState, _store: Option<&crate::rvf_bridge::SharedStore>) -> Response {
    let window = state.window.lock().unwrap_or_else(|p| p.into_inner());
    let orphans = state.cached_orphans.lock().unwrap_or_else(|p| p.into_inner());
    let config = state.config.lock().unwrap_or_else(|p| p.into_inner());

    Response::json_ok(&serde_json::json!({
        "orphan_ids": *orphans,
        "count": orphans.len(),
        "orphan_threshold": config.orphan_threshold,
        "window_slices": window.slice_count,
        "window_max": window.max_slices,
    }))
}

/// PUT /api/v1/coherence/config
///
/// Partial update of temporal coherence configuration. Only the fields
/// present in the JSON body are updated. Requires pairing (403 if !paired).
fn handle_config_update(req: &Request, state: &TemporalState) -> Response {
    #[derive(Deserialize)]
    struct ConfigUpdate {
        enabled: Option<bool>,
        slice_mode: Option<String>,
        slice_window_ms: Option<u64>,
        epochs_per_slice: Option<u32>,
        max_slices: Option<usize>,
        recompute_threshold: Option<u32>,
        alpha: Option<f32>,
        tau: Option<f32>,
        k_temporal: Option<u32>,
        sim_gate: Option<f32>,
        phase_confidence_threshold: Option<f32>,
        persistence_threshold: Option<u8>,
        cold_start_min_slices: Option<usize>,
        max_hot_nodes: Option<usize>,
    }

    let update: ConfigUpdate = match serde_json::from_slice(&req.body) {
        Ok(u) => u,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut config = state.config.lock().unwrap_or_else(|p| p.into_inner());

    if let Some(enabled) = update.enabled {
        config.enabled = enabled;
    }
    if let Some(ref mode) = update.slice_mode {
        if mode != "fixed_window" && mode != "epoch_range" {
            return Response::error(400, "slice_mode must be 'fixed_window' or 'epoch_range'");
        }
        config.slice_mode = mode.clone();
    }
    if let Some(ms) = update.slice_window_ms {
        if ms == 0 {
            return Response::error(400, "slice_window_ms must be > 0");
        }
        config.slice_window_ms = ms;
    }
    if let Some(eps) = update.epochs_per_slice {
        if eps == 0 {
            return Response::error(400, "epochs_per_slice must be > 0");
        }
        config.epochs_per_slice = eps;
    }
    if let Some(max) = update.max_slices {
        if max < 3 {
            return Response::error(400, "max_slices must be >= 3");
        }
        config.max_slices = max;
    }
    if let Some(threshold) = update.recompute_threshold {
        if threshold == 0 {
            return Response::error(400, "recompute_threshold must be > 0");
        }
        config.recompute_threshold = threshold;
    }
    if let Some(alpha) = update.alpha {
        if !(0.0..=1.0).contains(&alpha) {
            return Response::error(400, "alpha must be in [0.0, 1.0]");
        }
        config.alpha = alpha;
    }
    if let Some(tau) = update.tau {
        if tau <= 0.0 {
            return Response::error(400, "tau must be > 0.0");
        }
        config.tau = tau;
    }
    if let Some(kt) = update.k_temporal {
        if kt == 0 {
            return Response::error(400, "k_temporal must be > 0");
        }
        config.k_temporal = kt;
    }
    if let Some(gate) = update.sim_gate {
        if !(0.0..=1.0).contains(&gate) {
            return Response::error(400, "sim_gate must be in [0.0, 1.0]");
        }
        config.sim_gate = gate;
    }
    if let Some(pct) = update.phase_confidence_threshold {
        if pct <= 0.0 {
            return Response::error(400, "phase_confidence_threshold must be > 0.0");
        }
        config.phase_confidence_threshold = pct;
    }
    if let Some(pt) = update.persistence_threshold {
        if pt == 0 {
            return Response::error(400, "persistence_threshold must be > 0");
        }
        config.persistence_threshold = pt;
    }
    if let Some(csms) = update.cold_start_min_slices {
        if csms == 0 {
            return Response::error(400, "cold_start_min_slices must be > 0");
        }
        config.cold_start_min_slices = csms;
    }
    if let Some(mhn) = update.max_hot_nodes {
        if mhn < 10 {
            return Response::error(400, "max_hot_nodes must be >= 10");
        }
        config.max_hot_nodes = mhn;
    }

    Response::json_ok(&serde_json::json!({
        "updated": true,
        "enabled": config.enabled,
        "slice_mode": config.slice_mode,
        "slice_window_ms": config.slice_window_ms,
        "epochs_per_slice": config.epochs_per_slice,
        "max_slices": config.max_slices,
        "recompute_threshold": config.recompute_threshold,
        "alpha": config.alpha,
        "tau": config.tau,
        "k_temporal": config.k_temporal,
        "sim_gate": config.sim_gate,
        "phase_confidence_threshold": config.phase_confidence_threshold,
        "persistence_threshold": config.persistence_threshold,
        "cold_start_min_slices": config.cold_start_min_slices,
        "max_hot_nodes": config.max_hot_nodes,
    }))
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Request;
    use std::collections::HashMap;

    fn make_state() -> TemporalState {
        TemporalState::new(TemporalConfig::default())
    }

    fn make_request(method: &str, path: &str, body: &[u8]) -> Request {
        Request {
            method: method.to_string(),
            path: path.to_string(),
            headers: HashMap::new(),
            body: body.to_vec(),
            peer_addr: None,
            client_cn: None,
        }
    }

    fn make_sample_profile() -> CoherenceProfile {
        CoherenceProfile {
            fragility_profile: vec![0.81, 0.79, 0.74, 0.32, 0.68, 0.71, 0.75],
            slice_indices: vec![0, 1, 2, 3, 4, 5, 6],
            mono_timestamps_us: vec![1000, 2000, 3000, 4000, 5000, 6000, 7000],
            wall_timestamps_us: vec![1000, 2000, 3000, 4000, 5000, 6000, 7000],
            phase_boundaries: vec![PhaseBoundary {
                slice_index: 3,
                mono_timestamp_us: 4000,
                wall_timestamp_us: 4000,
                fragility: 0.32,
                delta_fragility: -0.42,
                partition_before_count: 30,
                partition_after_count: 40,
                confidence: 3.1,
                persistence_count: 3,
            }],
            pending_boundaries: vec![],
            temporal_coherence: 0.686,
            coherence_trend: -0.003,
            global_rupture: Some(GlobalRupture {
                cut_value: 12.4,
                fragility: 0.41,
                partition_size: 210,
                compute_ms: 47,
            }),
            slice_count: 8,
            is_partial: false,
            compute_ms: 4,
            epoch_range: (1200, 1800),
        }
    }

    // ── TemporalState tests ─────────────────────────────────────────

    #[test]
    fn test_temporal_state_creation() {
        let state = make_state();
        let config = state.config.lock().unwrap();
        assert!(config.enabled);
        assert_eq!(config.max_slices, 60);
        assert_eq!(config.alpha, 0.5);
        assert_eq!(config.persistence_threshold, 2);
    }

    #[test]
    fn test_temporal_state_no_profile_initially() {
        let state = make_state();
        assert!(state.latest_profile().is_none());
    }

    #[test]
    fn test_push_profile_and_retrieve() {
        let state = make_state();
        let profile = make_sample_profile();
        state.push_profile(profile.clone());

        let retrieved = state.latest_profile().unwrap();
        assert_eq!(retrieved.temporal_coherence, profile.temporal_coherence);
        assert_eq!(retrieved.slice_count, profile.slice_count);
    }

    #[test]
    fn test_profile_history_ring_buffer() {
        let state = make_state();
        // Push 12 profiles -- only last 10 should be retained
        for i in 0..12 {
            let mut profile = make_sample_profile();
            profile.compute_ms = i;
            state.push_profile(profile);
        }

        let history = state.profile_history.lock().unwrap();
        assert_eq!(history.len(), MAX_PROFILE_HISTORY);
        // Oldest retained should have compute_ms = 2 (first two evicted)
        assert_eq!(history[0].compute_ms, 2);
        // Most recent should have compute_ms = 11
        assert_eq!(history[9].compute_ms, 11);
    }

    // ── dispatch_temporal routing tests ──────────────────────────────

    #[test]
    fn test_dispatch_unknown_path_returns_none() {
        let state = make_state();
        let req = make_request("GET", "/api/v1/unknown", b"");
        assert!(dispatch_temporal(&req, "/api/v1/unknown", &state, true, None).is_none());
    }

    #[test]
    fn test_dispatch_profile_route() {
        let state = make_state();
        let req = make_request("GET", "/api/v1/coherence/profile", b"");
        let resp = dispatch_temporal(&req, "/api/v1/coherence/profile", &state, true, None);
        assert!(resp.is_some());
        assert_eq!(resp.unwrap().status, 200);
    }

    #[test]
    fn test_dispatch_profile_history_route() {
        let state = make_state();
        let req = make_request("GET", "/api/v1/coherence/profile/history", b"");
        let resp = dispatch_temporal(&req, "/api/v1/coherence/profile/history", &state, true, None);
        assert!(resp.is_some());
        assert_eq!(resp.unwrap().status, 200);
    }

    #[test]
    fn test_dispatch_phases_route() {
        let state = make_state();
        let req = make_request("GET", "/api/v1/coherence/phases", b"");
        let resp = dispatch_temporal(&req, "/api/v1/coherence/phases", &state, true, None);
        assert!(resp.is_some());
        assert_eq!(resp.unwrap().status, 200);
    }

    #[test]
    fn test_dispatch_orphans_route() {
        let state = make_state();
        let req = make_request("GET", "/api/v1/coherence/orphans", b"");
        let resp = dispatch_temporal(&req, "/api/v1/coherence/orphans", &state, true, None);
        assert!(resp.is_some());
        assert_eq!(resp.unwrap().status, 200);
    }

    #[test]
    fn test_dispatch_config_update_requires_pairing() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"alpha": 0.7})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = dispatch_temporal(&req, "/api/v1/coherence/config", &state, false, None);
        assert!(resp.is_some());
        let resp = resp.unwrap();
        assert_eq!(resp.status, 403);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("not paired"));
    }

    #[test]
    fn test_dispatch_config_update_when_paired() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"alpha": 0.7})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = dispatch_temporal(&req, "/api/v1/coherence/config", &state, true, None);
        assert!(resp.is_some());
        assert_eq!(resp.unwrap().status, 200);
    }

    // ── handle_profile tests ────────────────────────────────────────

    #[test]
    fn test_profile_no_data() {
        let state = make_state();
        let resp = handle_profile(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["temporal_coherence"].is_null());
        assert_eq!(body["fragility_profile"].as_array().unwrap().len(), 0);
        assert!(body["note"].as_str().unwrap().contains("no temporal profile"));
        assert_eq!(body["slices_needed"].as_u64().unwrap(), 3);
    }

    #[test]
    fn test_profile_with_data() {
        let state = make_state();
        state.push_profile(make_sample_profile());

        let resp = handle_profile(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!((body["temporal_coherence"].as_f64().unwrap() - 0.686).abs() < 0.001);
        assert_eq!(body["slice_count"].as_u64().unwrap(), 8);
        assert!(!body["is_partial"].as_bool().unwrap());
        assert_eq!(body["fragility_profile"].as_array().unwrap().len(), 7);
        assert_eq!(body["phase_boundaries"].as_array().unwrap().len(), 1);
        assert!(body["global_rupture"].is_object());
        assert!((body["global_rupture"]["fragility"].as_f64().unwrap() - 0.41).abs() < 0.01);
    }

    // ── handle_profile_history tests ────────────────────────────────

    #[test]
    fn test_profile_history_empty() {
        let state = make_state();
        let resp = handle_profile_history(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 0);
        assert_eq!(body["max_history"].as_u64().unwrap(), MAX_PROFILE_HISTORY as u64);
        assert_eq!(body["profiles"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_profile_history_with_entries() {
        let state = make_state();
        for i in 0..3 {
            let mut p = make_sample_profile();
            p.compute_ms = i * 10;
            state.push_profile(p);
        }

        let resp = handle_profile_history(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 3);
        let profiles = body["profiles"].as_array().unwrap();
        assert_eq!(profiles[0]["compute_ms"].as_u64().unwrap(), 0);
        assert_eq!(profiles[2]["compute_ms"].as_u64().unwrap(), 20);
        // History entries include summary fields
        assert!(profiles[0]["temporal_coherence"].is_number());
        assert!(profiles[0]["phase_boundary_count"].is_number());
    }

    // ── handle_phases tests ─────────────────────────────────────────

    #[test]
    fn test_phases_no_profile() {
        let state = make_state();
        let resp = handle_phases(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 0);
        assert!(body["note"].as_str().unwrap().contains("no temporal profile"));
    }

    #[test]
    fn test_phases_with_boundaries() {
        let state = make_state();
        state.push_profile(make_sample_profile());

        let resp = handle_phases(&state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 1);
        let boundaries = body["phase_boundaries"].as_array().unwrap();
        assert_eq!(boundaries[0]["slice_index"].as_u64().unwrap(), 3);
        assert!((boundaries[0]["confidence"].as_f64().unwrap() - 3.1).abs() < 0.01);
        assert_eq!(boundaries[0]["persistence_count"].as_u64().unwrap(), 3);
    }

    // ── handle_orphans tests ────────────────────────────────────────

    #[test]
    fn test_orphans_empty_cache() {
        let state = make_state();
        let resp = handle_orphans(&state, None);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 0);
        assert_eq!(body["orphan_ids"].as_array().unwrap().len(), 0);
        assert!((body["orphan_threshold"].as_f64().unwrap() - 0.1).abs() < 0.01);
        assert_eq!(body["window_max"].as_u64().unwrap(), 60);
    }

    #[test]
    fn test_orphans_with_cached_entries() {
        let state = make_state();
        {
            let mut orphans = state.cached_orphans.lock().unwrap();
            orphans.push(42);
            orphans.push(99);
            orphans.push(1001);
        }
        let resp = handle_orphans(&state, None);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["count"].as_u64().unwrap(), 3);
        let ids = body["orphan_ids"].as_array().unwrap();
        assert_eq!(ids[0].as_u64().unwrap(), 42);
        assert_eq!(ids[1].as_u64().unwrap(), 99);
        assert_eq!(ids[2].as_u64().unwrap(), 1001);
    }

    // ── handle_config_update tests ──────────────────────────────────

    #[test]
    fn test_config_update_alpha() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"alpha": 0.8})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["updated"].as_bool().unwrap());
        assert!((body["alpha"].as_f64().unwrap() - 0.8).abs() < 0.001);

        // Verify state was actually updated
        let config = state.config.lock().unwrap();
        assert!((config.alpha - 0.8).abs() < 0.001);
    }

    #[test]
    fn test_config_update_multiple_fields() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({
            "alpha": 0.3,
            "tau": 5.0,
            "max_slices": 120,
            "persistence_threshold": 3,
        })).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!((body["alpha"].as_f64().unwrap() - 0.3).abs() < 0.001);
        assert!((body["tau"].as_f64().unwrap() - 5.0).abs() < 0.001);
        assert_eq!(body["max_slices"].as_u64().unwrap(), 120);
        assert_eq!(body["persistence_threshold"].as_u64().unwrap(), 3);
    }

    #[test]
    fn test_config_update_invalid_json() {
        let state = make_state();
        let req = make_request("PUT", "/api/v1/coherence/config", b"not json");
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 400);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("invalid JSON"));
    }

    #[test]
    fn test_config_update_alpha_out_of_range() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"alpha": 1.5})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 400);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("alpha"));
    }

    #[test]
    fn test_config_update_tau_zero() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"tau": 0.0})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 400);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("tau"));
    }

    #[test]
    fn test_config_update_invalid_slice_mode() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"slice_mode": "bad"})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 400);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("slice_mode"));
    }

    #[test]
    fn test_config_update_max_slices_too_small() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"max_slices": 1})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 400);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("max_slices"));
    }

    #[test]
    fn test_config_update_sim_gate_out_of_range() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"sim_gate": -0.1})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 400);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("sim_gate"));
    }

    #[test]
    fn test_config_update_empty_body() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 200);
        // No fields changed -- should still return updated: true with current values
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["updated"].as_bool().unwrap());
        assert!((body["alpha"].as_f64().unwrap() - 0.5).abs() < 0.001); // default
    }

    #[test]
    fn test_config_update_valid_slice_mode() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"slice_mode": "epoch_range"})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["slice_mode"].as_str().unwrap(), "epoch_range");
    }

    #[test]
    fn test_config_update_max_hot_nodes_too_small() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"max_hot_nodes": 5})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 400);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("max_hot_nodes"));
    }

    #[test]
    fn test_config_update_disable_temporal() {
        let state = make_state();
        let body = serde_json::to_vec(&serde_json::json!({"enabled": false})).unwrap();
        let req = make_request("PUT", "/api/v1/coherence/config", &body);
        let resp = handle_config_update(&req, &state);
        assert_eq!(resp.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(!body["enabled"].as_bool().unwrap());
    }

    // ── Default config tests ────────────────────────────────────────

    #[test]
    fn test_default_config_values() {
        let config = TemporalConfig::default();
        assert!(config.enabled);
        assert_eq!(config.slice_mode, "fixed_window");
        assert_eq!(config.slice_window_ms, 1000);
        assert_eq!(config.epochs_per_slice, 10);
        assert_eq!(config.max_slices, 60);
        assert_eq!(config.recompute_threshold, 5);
        assert!((config.alpha - 0.5).abs() < f32::EPSILON);
        assert!((config.tau - 3.0).abs() < f32::EPSILON);
        assert_eq!(config.k_temporal, 4);
        assert!((config.sim_gate - 0.3).abs() < f32::EPSILON);
        assert!((config.phase_confidence_threshold - 2.0).abs() < f32::EPSILON);
        assert_eq!(config.persistence_threshold, 2);
        assert_eq!(config.cold_start_min_slices, 3);
        assert_eq!(config.max_hot_nodes, 2000);
    }

    // ── Serialization roundtrip tests ───────────────────────────────

    #[test]
    fn test_coherence_profile_serialization() {
        let profile = make_sample_profile();
        let json = serde_json::to_string(&profile).unwrap();
        let parsed: CoherenceProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.slice_count, profile.slice_count);
        assert_eq!(parsed.phase_boundaries.len(), 1);
        assert!(parsed.global_rupture.is_some());
    }

    #[test]
    fn test_phase_boundary_serialization() {
        let boundary = PhaseBoundary {
            slice_index: 5,
            mono_timestamp_us: 5000,
            wall_timestamp_us: 5000,
            fragility: 0.25,
            delta_fragility: -0.30,
            partition_before_count: 50,
            partition_after_count: 30,
            confidence: 2.8,
            persistence_count: 2,
        };
        let json = serde_json::to_string(&boundary).unwrap();
        let parsed: PhaseBoundary = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.slice_index, 5);
        assert!((parsed.confidence - 2.8).abs() < 0.01);
    }

    #[test]
    fn test_global_rupture_serialization() {
        let rupture = GlobalRupture {
            cut_value: 15.7,
            fragility: 0.33,
            partition_size: 180,
            compute_ms: 52,
        };
        let json = serde_json::to_string(&rupture).unwrap();
        let parsed: GlobalRupture = serde_json::from_str(&json).unwrap();
        assert!((parsed.cut_value - 15.7).abs() < 0.01);
        assert_eq!(parsed.partition_size, 180);
    }

    #[test]
    fn test_temporal_config_serialization() {
        let config = TemporalConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        let parsed: TemporalConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.max_slices, config.max_slices);
        assert!((parsed.alpha - config.alpha).abs() < f32::EPSILON);
    }
}
