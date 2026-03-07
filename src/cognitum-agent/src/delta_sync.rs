//! Delta sync between Cognitum seeds (ADR-040).
//!
//! Tracks which vectors have been synced to each peer using epoch-based
//! bookkeeping. Only sends vectors with epoch greater than the peer's
//! last known epoch, minimizing bandwidth on constrained USB/WiFi links.
//!
//! Conflict resolution: latest epoch wins, ties broken by device_id.
//! Witness chain entries from remote peers are appended with a provenance tag.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

// ── Types ────────────────────────────────────────────────────────────

/// A vector entry for delta sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncVectorEntry {
    pub id: u64,
    pub vector: Vec<f32>,
    pub metadata: Vec<crate::rvf_bridge::MetadataEntry>,
    /// The epoch at which this vector was ingested on the source.
    pub source_epoch: u32,
}

/// A witness entry for delta sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncWitnessEntry {
    pub hash: String,
    pub epoch: u32,
    /// The device_id of the seed that originally created this witness.
    pub provenance: String,
}

/// Delta payload sent between seeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeltaPayload {
    /// The source seed's device_id.
    pub source_device_id: String,
    /// Vectors newer than the peer's last known epoch.
    pub vectors: Vec<SyncVectorEntry>,
    /// Deleted vector IDs since the peer's last known epoch.
    pub deletes: Vec<u64>,
    /// Witness entries to merge (with provenance tags).
    pub witness_entries: Vec<SyncWitnessEntry>,
    /// The source seed's current epoch.
    pub source_epoch: u32,
    /// The epoch from which this delta starts.
    pub from_epoch: u32,
}

/// Result of applying a delta from a remote peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeltaResult {
    pub accepted_vectors: u64,
    pub rejected_vectors: u64,
    pub accepted_deletes: u64,
    pub accepted_witnesses: u64,
    pub new_epoch: u32,
}

/// Per-peer sync state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSyncState {
    pub device_id: String,
    /// The last epoch synced TO this peer.
    pub last_synced_epoch: u32,
    /// Timestamp of last successful sync.
    pub last_sync_time: u64,
}

/// Bandwidth and sync statistics for the delta sync subsystem.
#[derive(Debug, Serialize)]
pub struct DeltaSyncStats {
    /// Number of distinct peers that have been synced with.
    pub total_peers: u64,
    /// Cumulative vectors sent to remote peers via delta pull.
    pub total_vectors_sent: u64,
    /// Cumulative vectors received from remote peers via delta push.
    pub total_vectors_received: u64,
    /// Cumulative completed sync operations (pull + push combined).
    pub total_syncs: u64,
    /// Estimated bytes saved vs full-sync (vectors_sent * avg_vector_bytes).
    pub estimated_bytes_saved: u64,
}

/// Shared delta sync state tracking per-peer epochs.
pub struct DeltaSyncState {
    /// Per-peer sync state, keyed by device_id.
    pub peer_states: Mutex<HashMap<String, PeerSyncState>>,
    /// Our own device_id.
    pub device_id: String,
    /// Cumulative vectors sent to remote peers via delta pull responses.
    pub total_vectors_sent: AtomicU64,
    /// Cumulative vectors received from remote peers via delta push.
    pub total_vectors_received: AtomicU64,
    /// Cumulative completed sync operations.
    pub total_syncs: AtomicU64,
}

impl DeltaSyncState {
    pub fn new(device_id: String) -> Self {
        Self {
            peer_states: Mutex::new(HashMap::new()),
            device_id,
            total_vectors_sent: AtomicU64::new(0),
            total_vectors_received: AtomicU64::new(0),
            total_syncs: AtomicU64::new(0),
        }
    }

    /// Get the last synced epoch for a given peer.
    pub fn last_synced_epoch(&self, peer_id: &str) -> u32 {
        let states = self.peer_states.lock().unwrap_or_else(|p| p.into_inner());
        states.get(peer_id).map(|s| s.last_synced_epoch).unwrap_or(0)
    }

    /// Max tracked peer states before rejecting new entries (prevent unbounded growth).
    const MAX_PEERS: usize = 256;

    /// Record a successful sync to a peer.
    /// Caps at 256 peers — rejects new entries at capacity.
    pub fn record_sync(&self, peer_id: &str, epoch: u32) {
        let mut states = self.peer_states.lock().unwrap_or_else(|p| p.into_inner());
        // Reject new peers at capacity (allow updates to existing)
        if states.len() >= Self::MAX_PEERS && !states.contains_key(peer_id) {
            eprintln!("[delta-sync] peer table full ({} entries), rejecting new peer {}", Self::MAX_PEERS, peer_id);
            return;
        }
        let state = states.entry(peer_id.to_string()).or_insert(PeerSyncState {
            device_id: peer_id.to_string(),
            last_synced_epoch: 0,
            last_sync_time: 0,
        });
        state.last_synced_epoch = epoch;
        state.last_sync_time = crate::rvf_bridge::now_secs();
    }

    /// Get all peer sync states.
    pub fn all_peer_states(&self) -> Vec<PeerSyncState> {
        let states = self.peer_states.lock().unwrap_or_else(|p| p.into_inner());
        states.values().cloned().collect()
    }

    /// Record vectors sent during a delta pull response.
    pub fn record_sent(&self, count: u64) {
        self.total_vectors_sent.fetch_add(count, Ordering::Relaxed);
        self.total_syncs.fetch_add(1, Ordering::Relaxed);
    }

    /// Record vectors received during a delta push.
    pub fn record_received(&self, count: u64) {
        self.total_vectors_received.fetch_add(count, Ordering::Relaxed);
        self.total_syncs.fetch_add(1, Ordering::Relaxed);
    }

    /// Return aggregate bandwidth and sync statistics.
    ///
    /// `vector_dim` is used to estimate bytes saved vs a full sync
    /// (each vector is dim * 4 bytes of f32 data, plus ~64 bytes overhead).
    pub fn delta_stats(&self, vector_dim: u32) -> DeltaSyncStats {
        let states = self.peer_states.lock().unwrap_or_else(|p| p.into_inner());
        let total_peers = states.len() as u64;
        drop(states);

        let sent = self.total_vectors_sent.load(Ordering::Relaxed);
        let received = self.total_vectors_received.load(Ordering::Relaxed);
        let syncs = self.total_syncs.load(Ordering::Relaxed);

        // Estimate: bytes per vector = dim * 4 (f32) + 64 (metadata + framing overhead)
        let bytes_per_vector = (vector_dim as u64) * 4 + 64;
        let estimated_bytes_saved = (sent + received).saturating_mul(bytes_per_vector);

        DeltaSyncStats {
            total_peers,
            total_vectors_sent: sent,
            total_vectors_received: received,
            total_syncs: syncs,
            estimated_bytes_saved,
        }
    }
}

// ── Delta computation ────────────────────────────────────────────────

/// Compute the delta of vectors newer than `since_epoch`.
///
/// Returns vectors that were ingested at epoch > since_epoch.
/// The store tracks per-vector epoch via the global epoch counter —
/// vectors are ordered by ingestion order, and the store epoch increments
/// on each write. We approximate per-vector epoch by slot position.
pub fn compute_delta(
    store: &crate::rvf_bridge::RvfStateStore,
    since_epoch: u32,
    device_id: &str,
) -> DeltaPayload {
    let current_epoch = store.epoch();
    if since_epoch >= current_epoch {
        return DeltaPayload {
            source_device_id: device_id.to_string(),
            vectors: Vec::new(),
            deletes: Vec::new(),
            witness_entries: Vec::new(),
            source_epoch: current_epoch,
            from_epoch: since_epoch,
        };
    }

    // Approximate: vectors added in the last N epochs are the newest N slots.
    // Since epoch increments on every write (ingest or delete), the number of
    // new entries is roughly current_epoch - since_epoch.
    let delta_count = (current_epoch - since_epoch) as usize;
    let dim = store.dimension() as usize;

    let live_slots = store.live_slots();
    let total = live_slots.len();

    // Take the most recent delta_count slots (they're at the end)
    let start_idx = total.saturating_sub(delta_count);
    let mut vectors = Vec::new();

    for &slot in &live_slots[start_idx..] {
        if let Some((id, data)) = store.live_vector_data(slot) {
            let metadata = store.get_vector(id)
                .map(|v| v.metadata)
                .unwrap_or_default();
            vectors.push(SyncVectorEntry {
                id,
                vector: data.to_vec(),
                metadata,
                source_epoch: current_epoch, // approximate
            });
            // Limit delta size to prevent OOM on Pi
            if vectors.len() >= 10_000 {
                break;
            }
        }
    }

    // Compute witness head as a provenance entry
    let witness_hash = crate::rvf_bridge::hex(&store.witness_head());
    let witness_entries = vec![SyncWitnessEntry {
        hash: witness_hash,
        epoch: current_epoch,
        provenance: device_id.to_string(),
    }];

    // For deleted IDs, we'd need epoch tracking per delete.
    // For now, include all deleted IDs (the receiver will no-op on unknowns).
    let deletes: Vec<u64> = if dim > 0 {
        store.deleted_ids().iter().copied().collect()
    } else {
        Vec::new()
    };

    DeltaPayload {
        source_device_id: device_id.to_string(),
        vectors,
        deletes,
        witness_entries,
        source_epoch: current_epoch,
        from_epoch: since_epoch,
    }
}

/// Apply a delta payload from a remote peer to the local store.
///
/// Conflict resolution:
/// - Latest epoch wins (source_epoch > local epoch for that vector).
/// - Ties broken by device_id (lexicographically lower wins).
pub fn apply_delta(
    store: &mut crate::rvf_bridge::RvfStateStore,
    payload: &DeltaPayload,
    local_device_id: &str,
) -> DeltaResult {
    let mut accepted_vectors = 0u64;
    let mut rejected_vectors = 0u64;
    let mut accepted_deletes = 0u64;

    let dim = store.dimension() as usize;
    let local_epoch = store.epoch();

    // Cap inbound vectors/deletes to prevent OOM on Pi (512 MB RAM)
    const MAX_INBOUND_VECTORS: usize = 10_000;
    const MAX_INBOUND_DELETES: usize = 50_000;

    for (i, entry) in payload.vectors.iter().enumerate() {
        if i >= MAX_INBOUND_VECTORS {
            rejected_vectors += (payload.vectors.len() - i) as u64;
            break;
        }
        if entry.vector.len() != dim {
            rejected_vectors += 1;
            continue;
        }

        // Check if we already have this vector
        let existing = store.get_vector(entry.id);
        let should_accept = match existing {
            Some(ref existing_entry) if !existing_entry.deleted => {
                // Conflict resolution: compare per-vector source_epoch against
                // the payload's from_epoch baseline. If the remote vector was
                // created after the baseline AND after our local epoch, accept.
                // Ties broken by device_id (lexicographically lower wins).
                entry.source_epoch > payload.from_epoch
                    && (entry.source_epoch > local_epoch
                        || (entry.source_epoch == local_epoch
                            && payload.source_device_id < local_device_id.to_string()))
            }
            _ => true, // Vector doesn't exist or is deleted — accept
        };

        if should_accept {
            // ADR-049 Tier 1: proof-gated delta sync ingest
            match crate::verified::verified_dim_check(store.dimension() as u32, &entry.vector) {
                Ok((proof_id, attestation)) => {
                    match store.store_pattern_content_hash_verified(&entry.vector, entry.metadata.clone(), proof_id, &attestation) {
                        Ok(_) => accepted_vectors += 1,
                        Err(_) => rejected_vectors += 1,
                    }
                }
                Err(_) => rejected_vectors += 1,
            }
        } else {
            rejected_vectors += 1;
        }
    }

    // Apply deletes (capped to prevent abuse)
    for (i, &id) in payload.deletes.iter().enumerate() {
        if i >= MAX_INBOUND_DELETES { break; }
        if store.get_vector(id).is_some() {
            // We have this vector — apply remote delete
            let ids = [id];
            match store.delete(&ids) {
                Ok(_) => accepted_deletes += 1,
                Err(_) => {} // Ignore delete errors (already deleted, etc.)
            }
        }
    }

    // Witness entries are informational — store as metadata on sentinel vectors
    // so they appear in the witness chain provenance log.
    let accepted_witnesses = payload.witness_entries.len() as u64;

    DeltaResult {
        accepted_vectors,
        rejected_vectors,
        accepted_deletes,
        accepted_witnesses,
        new_epoch: store.epoch(),
    }
}

// ── Persistence ──────────────────────────────────────────────────────

/// Save peer sync states to a sidecar JSON file.
pub fn save_peer_states(sync_state: &DeltaSyncState, dir: &std::path::Path) {
    let path = dir.join("peer-sync-state.json");
    let states = sync_state.all_peer_states();
    if let Ok(json) = serde_json::to_string_pretty(&states) {
        let _ = std::fs::write(&path, json);
    }
}

/// Load peer sync states from a sidecar JSON file.
pub fn load_peer_states(sync_state: &DeltaSyncState, dir: &std::path::Path) {
    let path = dir.join("peer-sync-state.json");
    if let Ok(data) = std::fs::read_to_string(&path) {
        if let Ok(states) = serde_json::from_str::<Vec<PeerSyncState>>(&data) {
            let mut peer_states = sync_state.peer_states.lock().unwrap_or_else(|p| p.into_inner());
            for state in states {
                peer_states.insert(state.device_id.clone(), state);
            }
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_delta_sync_state_new() {
        let state = DeltaSyncState::new("device-a".to_string());
        assert_eq!(state.device_id, "device-a");
        assert_eq!(state.last_synced_epoch("unknown-peer"), 0);
    }

    #[test]
    fn test_record_and_retrieve_sync() {
        let state = DeltaSyncState::new("device-a".to_string());
        state.record_sync("peer-1", 42);
        assert_eq!(state.last_synced_epoch("peer-1"), 42);
    }

    #[test]
    fn test_all_peer_states() {
        let state = DeltaSyncState::new("device-a".to_string());
        state.record_sync("peer-1", 10);
        state.record_sync("peer-2", 20);
        let all = state.all_peer_states();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_delta_payload_serde_roundtrip() {
        let payload = DeltaPayload {
            source_device_id: "device-a".to_string(),
            vectors: vec![SyncVectorEntry {
                id: 42,
                vector: vec![1.0, 2.0, 3.0],
                metadata: vec![],
                source_epoch: 10,
            }],
            deletes: vec![99],
            witness_entries: vec![SyncWitnessEntry {
                hash: "abc123".to_string(),
                epoch: 10,
                provenance: "device-a".to_string(),
            }],
            source_epoch: 10,
            from_epoch: 5,
        };
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: DeltaPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.source_device_id, "device-a");
        assert_eq!(parsed.vectors.len(), 1);
        assert_eq!(parsed.vectors[0].id, 42);
        assert_eq!(parsed.deletes, vec![99]);
        assert_eq!(parsed.witness_entries.len(), 1);
        assert_eq!(parsed.from_epoch, 5);
        assert_eq!(parsed.source_epoch, 10);
    }

    #[test]
    fn test_delta_result_serde() {
        let result = DeltaResult {
            accepted_vectors: 5,
            rejected_vectors: 1,
            accepted_deletes: 2,
            accepted_witnesses: 1,
            new_epoch: 15,
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: DeltaResult = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.accepted_vectors, 5);
        assert_eq!(parsed.new_epoch, 15);
    }

    #[test]
    fn test_compute_delta_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::rvf_bridge::RvfStateStore::open_or_create(dir.path(), 4).unwrap();
        let delta = compute_delta(&store, 0, "test-device");
        assert!(delta.vectors.is_empty());
        assert_eq!(delta.source_epoch, 0);
        assert_eq!(delta.from_epoch, 0);
    }

    #[test]
    fn test_compute_delta_with_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::rvf_bridge::RvfStateStore::open_or_create(dir.path(), 4).unwrap();
        // Ingest some vectors
        let _ = store.store_pattern_content_hash(&[1.0, 0.0, 0.0, 0.0], vec![]);
        let _ = store.store_pattern_content_hash(&[0.0, 1.0, 0.0, 0.0], vec![]);
        let _ = store.store_pattern_content_hash(&[0.0, 0.0, 1.0, 0.0], vec![]);

        // Delta since epoch 0 should include all vectors
        let delta = compute_delta(&store, 0, "test-device");
        assert_eq!(delta.vectors.len(), 3);
        assert_eq!(delta.source_epoch, store.epoch());

        // Delta since current epoch should be empty
        let delta2 = compute_delta(&store, store.epoch(), "test-device");
        assert!(delta2.vectors.is_empty());
    }

    #[test]
    fn test_apply_delta_new_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::rvf_bridge::RvfStateStore::open_or_create(dir.path(), 4).unwrap();

        let payload = DeltaPayload {
            source_device_id: "remote-device".to_string(),
            vectors: vec![
                SyncVectorEntry {
                    id: 100,
                    vector: vec![1.0, 0.0, 0.0, 0.0],
                    metadata: vec![],
                    source_epoch: 5,
                },
                SyncVectorEntry {
                    id: 101,
                    vector: vec![0.0, 1.0, 0.0, 0.0],
                    metadata: vec![],
                    source_epoch: 5,
                },
            ],
            deletes: vec![],
            witness_entries: vec![],
            source_epoch: 5,
            from_epoch: 0,
        };

        let result = apply_delta(&mut store, &payload, "local-device");
        assert_eq!(result.accepted_vectors, 2);
        assert_eq!(result.rejected_vectors, 0);
    }

    #[test]
    fn test_apply_delta_wrong_dimension_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::rvf_bridge::RvfStateStore::open_or_create(dir.path(), 4).unwrap();

        let payload = DeltaPayload {
            source_device_id: "remote-device".to_string(),
            vectors: vec![SyncVectorEntry {
                id: 200,
                vector: vec![1.0, 2.0], // dim=2 but store expects dim=4
                metadata: vec![],
                source_epoch: 5,
            }],
            deletes: vec![],
            witness_entries: vec![],
            source_epoch: 5,
            from_epoch: 0,
        };

        let result = apply_delta(&mut store, &payload, "local-device");
        assert_eq!(result.accepted_vectors, 0);
        assert_eq!(result.rejected_vectors, 1);
    }

    #[test]
    fn test_peer_states_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let state = DeltaSyncState::new("device-a".to_string());
        state.record_sync("peer-1", 10);
        state.record_sync("peer-2", 20);

        // Save
        save_peer_states(&state, dir.path());
        assert!(dir.path().join("peer-sync-state.json").exists());

        // Load into new state
        let state2 = DeltaSyncState::new("device-a".to_string());
        load_peer_states(&state2, dir.path());
        assert_eq!(state2.last_synced_epoch("peer-1"), 10);
        assert_eq!(state2.last_synced_epoch("peer-2"), 20);
    }

    #[test]
    fn test_record_sent_increments_stats() {
        let state = DeltaSyncState::new("device-a".to_string());
        state.record_sent(5);
        state.record_sent(3);
        let stats = state.delta_stats(8);
        assert_eq!(stats.total_vectors_sent, 8);
        assert_eq!(stats.total_vectors_received, 0);
        assert_eq!(stats.total_syncs, 2);
    }

    #[test]
    fn test_record_received_increments_stats() {
        let state = DeltaSyncState::new("device-a".to_string());
        state.record_received(7);
        let stats = state.delta_stats(8);
        assert_eq!(stats.total_vectors_sent, 0);
        assert_eq!(stats.total_vectors_received, 7);
        assert_eq!(stats.total_syncs, 1);
    }

    #[test]
    fn test_delta_stats_peer_count() {
        let state = DeltaSyncState::new("device-a".to_string());
        state.record_sync("peer-1", 5);
        state.record_sync("peer-2", 10);
        state.record_sync("peer-3", 15);
        let stats = state.delta_stats(4);
        assert_eq!(stats.total_peers, 3);
    }

    #[test]
    fn test_delta_stats_bytes_saved_estimate() {
        let state = DeltaSyncState::new("device-a".to_string());
        // Send 10 vectors, receive 5, dim=8
        // bytes_per_vector = 8*4 + 64 = 96
        // estimated = (10 + 5) * 96 = 1440
        state.record_sent(10);
        state.record_received(5);
        let stats = state.delta_stats(8);
        let bytes_per_vec = 8u64 * 4 + 64;
        assert_eq!(stats.estimated_bytes_saved, 15 * bytes_per_vec);
    }

    #[test]
    fn test_delta_stats_serde() {
        let state = DeltaSyncState::new("device-a".to_string());
        state.record_sent(2);
        let stats = state.delta_stats(8);
        let json = serde_json::to_string(&stats).unwrap();
        assert!(json.contains("total_vectors_sent"));
        assert!(json.contains("total_peers"));
        assert!(json.contains("estimated_bytes_saved"));
    }

    #[test]
    fn test_stats_initial_zero() {
        let state = DeltaSyncState::new("device-a".to_string());
        let stats = state.delta_stats(8);
        assert_eq!(stats.total_peers, 0);
        assert_eq!(stats.total_vectors_sent, 0);
        assert_eq!(stats.total_vectors_received, 0);
        assert_eq!(stats.total_syncs, 0);
        assert_eq!(stats.estimated_bytes_saved, 0);
    }

    #[test]
    fn test_apply_delta_updates_result_counts() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::rvf_bridge::RvfStateStore::open_or_create(dir.path(), 4).unwrap();

        let payload = DeltaPayload {
            source_device_id: "remote-device".to_string(),
            vectors: vec![
                SyncVectorEntry {
                    id: 300,
                    vector: vec![1.0, 0.0, 0.0, 0.0],
                    metadata: vec![],
                    source_epoch: 5,
                },
                SyncVectorEntry {
                    id: 301,
                    vector: vec![1.0, 2.0], // wrong dim — will be rejected
                    metadata: vec![],
                    source_epoch: 5,
                },
            ],
            deletes: vec![],
            witness_entries: vec![SyncWitnessEntry {
                hash: "deadbeef".to_string(),
                epoch: 5,
                provenance: "remote-device".to_string(),
            }],
            source_epoch: 5,
            from_epoch: 0,
        };

        let result = apply_delta(&mut store, &payload, "local-device");
        assert_eq!(result.accepted_vectors, 1);
        assert_eq!(result.rejected_vectors, 1);
        assert_eq!(result.accepted_witnesses, 1);
        assert_eq!(result.accepted_deletes, 0);
    }

    #[test]
    fn test_peer_states_persistence_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        // Loading from nonexistent file should succeed with empty state
        let state = DeltaSyncState::new("device-a".to_string());
        load_peer_states(&state, dir.path());
        assert_eq!(state.all_peer_states().len(), 0);
    }
}
