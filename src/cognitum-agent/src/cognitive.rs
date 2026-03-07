//! Cognitive container integration for Cognitum Agent.
//!
//! Wraps `ruvector-cognitive-container` to provide:
//! - Graph-aware cognitive processing alongside the RVF store
//! - Witness chain bridging (RVF XOR/add chain ↔ SipHash-2-4 cognitive chain)
//! - RVF file import with dimension validation
//! - Delta accumulation from kNN graph changes
//!
//! All code is behind `#[cfg(feature = "cognitive-container")]`.

use ruvector_cognitive_container::container::{
    CognitiveContainer, ContainerConfig, ContainerSnapshot, Delta,
};
use ruvector_cognitive_container::epoch::ContainerEpochBudget;
use ruvector_cognitive_container::memory::MemoryConfig;
use ruvector_cognitive_container::witness::{CoherenceDecision, ContainerWitnessReceipt, VerificationResult};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// ── Configuration ────────────────────────────────────────────────────

/// Pi-appropriate defaults for the cognitive container.
/// 512KB slab (vs upstream 4MB) to fit Pi Zero 2 W's 512MB RAM.
const DEFAULT_SLAB_SIZE: usize = 512 * 1024;
const DEFAULT_MAX_RECEIPTS: usize = 1000;
const DEFAULT_TICK_EVERY_N_CYCLES: u32 = 3; // every 30s (3 × 10s optimizer cycles)
const DEFAULT_TOTAL_TICKS: u64 = 5000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CognitiveConfig {
    pub enabled: bool,
    /// Run cognitive tick every N optimizer cycles (default 3 = 30s).
    pub tick_every_n_cycles: u32,
    /// Memory slab size in bytes (default 512KB for Pi).
    pub slab_size: usize,
    /// Maximum witness receipts retained (default 1000).
    pub max_receipts: usize,
    /// Total tick budget per epoch.
    pub total_ticks: u64,
}

impl Default for CognitiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tick_every_n_cycles: DEFAULT_TICK_EVERY_N_CYCLES,
            slab_size: DEFAULT_SLAB_SIZE,
            max_receipts: DEFAULT_MAX_RECEIPTS,
            total_ticks: DEFAULT_TOTAL_TICKS,
        }
    }
}

impl CognitiveConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let data = std::fs::read_to_string(path)
            .map_err(|e| format!("read cognitive config: {e}"))?;
        serde_json::from_str(&data)
            .map_err(|e| format!("parse cognitive config: {e}"))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let data = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize cognitive config: {e}"))?;
        std::fs::write(path, data)
            .map_err(|e| format!("write cognitive config: {e}"))
    }
}

// ── CognitiveState ──────────────────────────────────────────────────

/// Thread-safe cognitive container state, shared across API handlers
/// and the optimizer loop.
pub struct CognitiveState {
    container: Mutex<CognitiveContainer>,
    pub config: Mutex<CognitiveConfig>,
    /// Pending deltas accumulated since the last tick.
    pending_deltas: Mutex<Vec<Delta>>,
    /// Latest tick result cached for API access.
    latest_tick: Mutex<Option<CachedTickResult>>,
    /// Latest snapshot cached for API access.
    latest_snapshot: Mutex<Option<ContainerSnapshot>>,
    /// Cycle counter for tick cadence gating.
    cycle_counter: Mutex<u32>,
    /// Data directory for config persistence.
    data_dir: PathBuf,
}

/// Cached tick result with timestamp.
#[derive(Clone, Serialize)]
pub struct CachedTickResult {
    pub epoch: u64,
    pub partial: bool,
    pub components_completed: u8,
    pub tick_time_us: u64,
    pub receipt_hash: String,
    pub decision: String,
    pub timestamp_us: u64,
}

impl CognitiveState {
    pub fn new(config: CognitiveConfig, device_id: &str, data_dir: &Path) -> Result<Self, String> {
        // Derive instance_id from device_id
        let instance_id = {
            let hash = Sha256::digest(device_id.as_bytes());
            u64::from_le_bytes([hash[0], hash[1], hash[2], hash[3], hash[4], hash[5], hash[6], hash[7]])
        };

        // Build Pi-appropriate memory config: split slab evenly across budgets
        let slab = config.slab_size;
        let graph_budget = slab * 30 / 100;
        let feature_budget = slab * 20 / 100;
        let solver_budget = slab * 20 / 100;
        let witness_budget = slab * 15 / 100;
        let evidence_budget = slab - graph_budget - feature_budget - solver_budget - witness_budget;

        let mem_config = MemoryConfig {
            slab_size: slab,
            graph_budget,
            feature_budget,
            solver_budget,
            witness_budget,
            evidence_budget,
        };

        // Per-epoch tick budget — Pi-friendly
        let per_tick = config.total_ticks / 5;
        let epoch_budget = ContainerEpochBudget {
            total: config.total_ticks,
            ingest: per_tick,
            mincut: per_tick,
            spectral: per_tick,
            evidence: per_tick,
            witness: config.total_ticks - (per_tick * 4),
        };

        let container_config = ContainerConfig {
            memory: mem_config,
            epoch_budget,
            instance_id,
            max_receipts: config.max_receipts,
        };

        let container = CognitiveContainer::new(container_config)
            .map_err(|e| format!("init cognitive container: {e}"))?;

        Ok(Self {
            container: Mutex::new(container),
            config: Mutex::new(config),
            pending_deltas: Mutex::new(Vec::new()),
            latest_tick: Mutex::new(None),
            latest_snapshot: Mutex::new(None),
            cycle_counter: Mutex::new(0),
            data_dir: data_dir.to_path_buf(),
        })
    }

    /// Accumulate a delta for the next cognitive tick.
    /// Capped at 10k to prevent unbounded memory growth.
    pub fn record_delta(&self, delta: Delta) {
        let mut deltas = self.pending_deltas.lock().unwrap_or_else(|p| p.into_inner());
        if deltas.len() < 10_000 {
            deltas.push(delta);
        }
    }

    /// Accumulate edge deltas from kNN graph changes.
    #[allow(dead_code)] // Will be wired when cognitive container consumes kNN edge events
    pub fn record_edge_delta(&self, u: usize, v: usize, weight: f64) {
        self.record_delta(Delta::EdgeAdd { u, v, weight });
    }

    /// Accumulate an observation delta (e.g., from sensor ingest).
    pub fn record_observation(&self, node: usize, value: f64) {
        self.record_delta(Delta::Observation { node, value });
    }

    /// Run a cognitive tick: drain pending deltas, call container.tick(),
    /// cache the result and snapshot.
    pub fn run_tick(&self) -> Result<CachedTickResult, String> {
        let deltas: Vec<Delta> = {
            let mut pending = self.pending_deltas.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *pending)
        };

        let (result, snapshot) = {
            let mut container = self.container.lock().unwrap_or_else(|p| p.into_inner());
            let result = container.tick(&deltas)
                .map_err(|e| format!("cognitive tick: {e}"))?;
            let snapshot = container.snapshot();
            (result, snapshot)
        };

        let cached = CachedTickResult {
            epoch: snapshot.epoch,
            partial: result.partial,
            components_completed: result.components_completed,
            tick_time_us: result.tick_time_us,
            receipt_hash: format_receipt_hash(&result.receipt),
            decision: format_decision(&result.receipt.decision),
            timestamp_us: now_us(),
        };

        {
            let mut lt = self.latest_tick.lock().unwrap_or_else(|p| p.into_inner());
            *lt = Some(cached.clone());
        }
        {
            let mut ls = self.latest_snapshot.lock().unwrap_or_else(|p| p.into_inner());
            *ls = Some(snapshot);
        }

        Ok(cached)
    }

    /// Run tick if the cycle counter has reached the configured cadence.
    /// Returns Some(result) if a tick was executed.
    pub fn maybe_tick(&self) -> Option<Result<CachedTickResult, String>> {
        let cadence = {
            let cfg = self.config.lock().unwrap_or_else(|p| p.into_inner());
            cfg.tick_every_n_cycles
        };

        let should_tick = {
            let mut counter = self.cycle_counter.lock().unwrap_or_else(|p| p.into_inner());
            *counter += 1;
            if *counter >= cadence {
                *counter = 0;
                true
            } else {
                false
            }
        };

        if should_tick {
            Some(self.run_tick())
        } else {
            None
        }
    }

    /// Get the latest cached tick result.
    pub fn latest_tick(&self) -> Option<CachedTickResult> {
        self.latest_tick.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Get the latest cached snapshot.
    pub fn latest_snapshot(&self) -> Option<ContainerSnapshot> {
        self.latest_snapshot.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Get current epoch.
    pub fn current_epoch(&self) -> u64 {
        let container = self.container.lock().unwrap_or_else(|p| p.into_inner());
        container.current_epoch()
    }

    /// Get the full receipt chain.
    pub fn receipt_chain(&self) -> Vec<ContainerWitnessReceipt> {
        let container = self.container.lock().unwrap_or_else(|p| p.into_inner());
        container.receipt_chain().to_vec()
    }

    /// Verify the witness chain.
    pub fn verify_chain(&self) -> VerificationResult {
        let container = self.container.lock().unwrap_or_else(|p| p.into_inner());
        container.verify_chain()
    }

    /// Get config.
    pub fn get_config(&self) -> CognitiveConfig {
        self.config.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Update config and persist.
    pub fn update_config(&self, new_config: CognitiveConfig) -> Result<(), String> {
        let config_path = self.data_dir.join("cognitive-config.json");
        new_config.save(&config_path)?;
        let mut cfg = self.config.lock().unwrap_or_else(|p| p.into_inner());
        *cfg = new_config;
        Ok(())
    }

    /// Get the latest receipt hash (for bridging into RVF witness chain).
    #[allow(dead_code)] // Will be wired when RVF witness chain bridges cognitive receipts
    pub fn latest_receipt_hash(&self) -> Option<String> {
        let lt = self.latest_tick.lock().unwrap_or_else(|p| p.into_inner());
        lt.as_ref().map(|t| t.receipt_hash.clone())
    }
}

// ── RVF Import ──────────────────────────────────────────────────────

/// Result of importing an RVF file.
#[derive(Debug, Clone, Serialize)]
pub struct ImportResult {
    pub imported: u64,
    pub rejected: u64,
    pub source_epoch: u32,
    pub source_dimension: u16,
    pub new_epoch: u32,
}

/// Import vectors from an external `.rvf` file into the current store.
///
/// Opens the source file read-only, validates dimension match (409 on mismatch),
/// extracts live vectors, ingests them into the current store, and feeds
/// observation deltas to the cognitive container.
pub fn import_rvf_file(
    store: &crate::rvf_bridge::SharedStore,
    path: &Path,
    cognitive_state: Option<&CognitiveState>,
) -> Result<ImportResult, ImportError> {
    // Open source file read-only
    let source = crate::rvf_bridge::RvfStateStore::open_readonly(path)
        .map_err(|e| ImportError::Io(format!("open source: {e}")))?;

    let source_dim = source.dimension();
    let source_epoch = source.epoch();
    let source_count = source.live_vector_count();

    // Validate dimension match
    let current_dim = {
        let s = store.read();
        s.dimension()
    };
    if source_dim != current_dim {
        return Err(ImportError::DimensionMismatch {
            expected: current_dim,
            got: source_dim,
        });
    }

    if source_count == 0 {
        let new_epoch = store.read().epoch();
        return Ok(ImportResult {
            imported: 0,
            rejected: 0,
            source_epoch,
            source_dimension: source_dim,
            new_epoch,
        });
    }

    // Extract live vectors from source
    let vectors = source.live_vectors();
    let mut imported: u64 = 0;
    let mut rejected: u64 = 0;

    // Ingest into current store in batches
    {
        let mut current = store.write();
        for (_id, vec_data) in &vectors {
            // Use content-hash to avoid duplicates
            match current.store_pattern_content_hash(vec_data, Vec::new()) {
                Ok(new_id) => {
                    imported += 1;
                    // Feed observation to cognitive container
                    if let Some(cog) = cognitive_state {
                        let norm: f64 = vec_data.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>().sqrt();
                        cog.record_observation(new_id as usize, norm);
                    }
                }
                Err(_) => {
                    rejected += 1;
                }
            }
        }
    }

    let new_epoch = store.read().epoch();

    Ok(ImportResult {
        imported,
        rejected,
        source_epoch,
        source_dimension: source_dim,
        new_epoch,
    })
}

/// Export the current store to a new `.rvf` file.
pub fn export_rvf_file(
    store: &crate::rvf_bridge::SharedStore,
    path: &Path,
) -> Result<ExportResult, String> {
    let s = store.read();
    s.export_to_file(path)?;
    let status = s.status();
    Ok(ExportResult {
        vectors: status.total_vectors,
        epoch: status.epoch,
        dimension: status.dimension,
        file_size_bytes: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
    })
}

/// Result of exporting an RVF file.
#[derive(Debug, Clone, Serialize)]
pub struct ExportResult {
    pub vectors: u64,
    pub epoch: u32,
    pub dimension: u16,
    pub file_size_bytes: u64,
}

/// Import errors.
#[derive(Debug)]
pub enum ImportError {
    Io(String),
    DimensionMismatch { expected: u16, got: u16 },
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Io(msg) => write!(f, "import I/O error: {msg}"),
            ImportError::DimensionMismatch { expected, got } =>
                write!(f, "dimension mismatch: store has dim={expected}, source has dim={got}"),
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

fn format_receipt_hash(receipt: &ContainerWitnessReceipt) -> String {
    // receipt_hash is [u8; 32]
    crate::rvf_bridge::hex(&receipt.receipt_hash)
}

fn format_decision(decision: &CoherenceDecision) -> String {
    match decision {
        CoherenceDecision::Pass => "pass".to_string(),
        CoherenceDecision::Fail { severity } => format!("fail(severity={severity})"),
        CoherenceDecision::Inconclusive => "inconclusive".to_string(),
    }
}

fn format_verification(result: &VerificationResult) -> serde_json::Value {
    match result {
        VerificationResult::Valid { chain_length, first_epoch, last_epoch } => {
            serde_json::json!({
                "valid": true,
                "chain_length": chain_length,
                "first_epoch": first_epoch,
                "last_epoch": last_epoch,
            })
        }
        VerificationResult::Empty => {
            serde_json::json!({ "valid": true, "chain_length": 0 })
        }
        VerificationResult::BrokenChain { .. } => {
            serde_json::json!({ "valid": false, "error": "broken_chain" })
        }
        VerificationResult::EpochGap { .. } => {
            serde_json::json!({ "valid": false, "error": "epoch_gap" })
        }
    }
}

pub fn format_verification_json(result: &VerificationResult) -> serde_json::Value {
    format_verification(result)
}

fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cognitive_config_default() {
        let cfg = CognitiveConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.tick_every_n_cycles, 3);
        assert_eq!(cfg.slab_size, 512 * 1024);
        assert_eq!(cfg.max_receipts, 1000);
        assert_eq!(cfg.total_ticks, 5000);
    }

    #[test]
    fn test_cognitive_config_roundtrip() {
        let cfg = CognitiveConfig::default();
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: CognitiveConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.slab_size, cfg.slab_size);
        assert_eq!(parsed.max_receipts, cfg.max_receipts);
    }

    #[test]
    fn test_cognitive_state_new() {
        let tmp = std::env::temp_dir().join("cognitum-test-cognitive");
        let _ = std::fs::create_dir_all(&tmp);
        let cfg = CognitiveConfig::default();
        let state = CognitiveState::new(cfg, "test-device-id", &tmp).unwrap();
        assert_eq!(state.current_epoch(), 0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_cognitive_tick() {
        let tmp = std::env::temp_dir().join("cognitum-test-tick");
        let _ = std::fs::create_dir_all(&tmp);
        let cfg = CognitiveConfig::default();
        let state = CognitiveState::new(cfg, "test-device-id", &tmp).unwrap();

        // Record some deltas
        state.record_edge_delta(0, 1, 0.5);
        state.record_edge_delta(1, 2, 0.8);
        state.record_observation(0, 1.0);

        // Run tick
        let result = state.run_tick().unwrap();
        assert_eq!(result.epoch, 1);
        assert!(!result.receipt_hash.is_empty());

        // Verify chain
        let chain = state.receipt_chain();
        assert_eq!(chain.len(), 1);

        let verification = state.verify_chain();
        match verification {
            VerificationResult::Valid { chain_length, .. } => assert_eq!(chain_length, 1),
            _ => panic!("expected Valid, got {:?}", verification),
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_cognitive_maybe_tick_cadence() {
        let tmp = std::env::temp_dir().join("cognitum-test-cadence");
        let _ = std::fs::create_dir_all(&tmp);
        let mut cfg = CognitiveConfig::default();
        cfg.tick_every_n_cycles = 3;
        let state = CognitiveState::new(cfg, "test-device-id", &tmp).unwrap();

        // First two calls should not tick
        assert!(state.maybe_tick().is_none());
        assert!(state.maybe_tick().is_none());
        // Third call should tick
        assert!(state.maybe_tick().is_some());
        // Next two should not
        assert!(state.maybe_tick().is_none());
        assert!(state.maybe_tick().is_none());
        // Sixth should tick
        assert!(state.maybe_tick().is_some());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_delta_cap() {
        let tmp = std::env::temp_dir().join("cognitum-test-cap");
        let _ = std::fs::create_dir_all(&tmp);
        let cfg = CognitiveConfig::default();
        let state = CognitiveState::new(cfg, "test-device-id", &tmp).unwrap();

        // Push 10001 deltas — should cap at 10000
        for i in 0..10_001 {
            state.record_observation(i, 1.0);
        }
        let deltas = state.pending_deltas.lock().unwrap();
        assert_eq!(deltas.len(), 10_000);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_import_rvf_dimension_mismatch() {
        let tmp = std::env::temp_dir().join("cognitum-test-import-dim");
        let _ = std::fs::create_dir_all(&tmp);

        // Create a store with dim=8
        let store_dir = tmp.join("store");
        let store = crate::rvf_bridge::RvfStateStore::open_or_create(&store_dir, 8).unwrap();
        let shared = crate::rvf_bridge::SharedStore::new(store);

        // Create a source file with dim=4
        let source_dir = tmp.join("source");
        let mut source = crate::rvf_bridge::RvfStateStore::open_or_create(&source_dir, 4).unwrap();
        let _ = source.store_pattern(&[1.0, 2.0, 3.0, 4.0], Vec::new());
        let _ = source.flush();
        drop(source);

        let source_path = source_dir.join("memopt.rvf");
        let result = import_rvf_file(&shared, &source_path, None);
        assert!(matches!(result, Err(ImportError::DimensionMismatch { expected: 8, got: 4 })));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_import_rvf_success() {
        let tmp = std::env::temp_dir().join("cognitum-test-import-ok");
        let _ = std::fs::create_dir_all(&tmp);

        // Create target store with dim=4
        let store_dir = tmp.join("store");
        let store = crate::rvf_bridge::RvfStateStore::open_or_create(&store_dir, 4).unwrap();
        let shared = crate::rvf_bridge::SharedStore::new(store);

        // Create source file with dim=4 and 3 vectors
        let source_dir = tmp.join("source");
        let mut source = crate::rvf_bridge::RvfStateStore::open_or_create(&source_dir, 4).unwrap();
        let _ = source.store_pattern(&[1.0, 0.0, 0.0, 0.0], Vec::new());
        let _ = source.store_pattern(&[0.0, 1.0, 0.0, 0.0], Vec::new());
        let _ = source.store_pattern(&[0.0, 0.0, 1.0, 0.0], Vec::new());
        let _ = source.flush();
        drop(source);

        let source_path = source_dir.join("memopt.rvf");
        let result = import_rvf_file(&shared, &source_path, None).unwrap();
        assert_eq!(result.imported, 3);
        assert_eq!(result.rejected, 0);
        assert_eq!(result.source_dimension, 4);

        // Verify vectors are in the store
        let status = shared.read().status();
        assert_eq!(status.total_vectors, 3);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_format_decision() {
        assert_eq!(format_decision(&CoherenceDecision::Pass), "pass");
        assert_eq!(format_decision(&CoherenceDecision::Fail { severity: 3 }), "fail(severity=3)");
        assert_eq!(format_decision(&CoherenceDecision::Inconclusive), "inconclusive");
    }
}
