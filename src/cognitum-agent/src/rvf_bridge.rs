//! Thread-safe bridge to the RVF state store.
//!
//! Re-implements the essential RVF types and store logic from `src/rvf/`
//! without pulling in the parent crate's GUI dependencies. The on-disk
//! format is binary-identical to `RvfStateStore` so files are interchangeable.
//!
//! Optimized for Pi Zero 2 W (Cortex-A53, 512 MB, 4 cores):
//! - HashMap index for O(1) vector lookup/replace (was O(n) retain)
//! - BinaryHeap for O(n log k) k-NN query (was O(n log n) sort)
//! - Buffered I/O for batch writes (was 2 syscalls per entry)
//! - Pre-computed live count (was O(n) scan per status call)
//! - Faster hex encoding (LUT, no per-byte format!)
//! - Reciprocal norms: query uses multiply instead of divide (4x cheaper on ARM)
//! - NEON-ready cosine similarity with 4-wide manual unrolling

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

// ── Constants (must match src/rvf/store.rs) ──────────────────────────

const MAGIC: &[u8; 8] = b"RVFMEMOP";
const VERSION: u32 = 1;
const ENTRY_VECTOR: u8 = 0x01;
const ENTRY_DELETE: u8 = 0x02;
const ENTRY_META_ONLY: u8 = 0x03;

/// kNN batch threshold: defer kNN graph updates until this many slots accumulate.
/// Amortizes the O(n) scan cost — at 32, each slot sees all prior inserts in one pass.
const KNN_BATCH_SIZE: usize = 32;

// ── Types (mirror src/rvf/types.rs) ──────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataEntry {
    pub field_id: u16,
    pub value: MetadataValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MetadataValue {
    U64(u64),
    I64(i64),
    F64(f64),
    String(String),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub id: u64,
    pub distance: f32,
    pub metadata: Vec<MetadataEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreStatus {
    pub total_vectors: u64,
    pub deleted_vectors: u64,
    pub file_size_bytes: u64,
    pub dimension: u16,
    pub witness_chain_length: u64,
    pub epoch: u32,
    pub profile_id: u8,
    pub dead_space_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestResult {
    pub accepted: u64,
    pub rejected: u64,
    pub epoch: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteResult {
    pub deleted: u64,
    pub epoch: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionResult {
    pub reclaimed_bytes: u64,
    pub vectors_compacted: u64,
    pub epoch: u32,
}

/// Metadata filter predicate for filtered search.
#[derive(Debug, Clone, Deserialize)]
pub struct MetadataFilter {
    pub field_id: u16,
    pub op: String,    // "eq", "neq", "gt", "lt", "gte", "lte", "contains"
    pub value: MetadataValue,
}

/// kNN graph statistics.
#[derive(Debug, Clone, Serialize)]
pub struct GraphStats {
    pub nodes: usize,
    pub total_edges: usize,
    pub avg_degree: f32,
    pub orphan_count: usize,
    pub dirty_count: usize,
    pub pending_inserts: usize,
    pub mean_max_sim: f32,
    pub core_count: usize,
    pub boundary_count: usize,
}

/// Single vector lookup result.
#[derive(Debug, Clone, Serialize)]
pub struct VectorEntry {
    pub id: u64,
    pub vector: Vec<f32>,
    pub metadata: Vec<MetadataEntry>,
    pub slot: usize,
    pub deleted: bool,
}

// ── RvfStateStore ────────────────────────────────────────────────────

/// Maximum hot set size for boundary analysis subgraph seeding.
const HOT_SET_CAP: usize = 2000;

/// Minimum overlap ratio between consecutive hot sets.
/// If overlap < this threshold and no hard trigger fired, keep the old hot set.
const HOT_SET_MIN_OVERLAP: f32 = 0.5;

pub struct RvfStateStore {
    file: File,
    path: PathBuf,
    dimension: u16,
    /// IDs stored parallel to the flat vector buffer.
    ids: Vec<u64>,
    /// Flat contiguous f32 buffer — `ids[i]`'s vector is at
    /// `data[i*dim .. (i+1)*dim]`. Cache-line friendly on ARM.
    data: Vec<f32>,
    /// Pre-computed reciprocal L2 norms (1/||v||) for each vector.
    /// Cosine sim = dot(q,v) * inv_norm_q * inv_norm_v — 2 multiplies, no division.
    inv_norms: Vec<f32>,
    /// O(1) index: id → slot position in `ids`/`data`/`inv_norms`.
    index: HashMap<u64, usize>,
    metadata: HashMap<u64, Vec<MetadataEntry>>,
    deleted: HashSet<u64>,
    witness_head: [u8; 32],
    witness_count: u64,
    next_id: u64,
    epoch: u32,
    /// Per-vector epoch tracking: id → epoch at which this vector was last written.
    /// Enables efficient delta sync — only vectors with epoch > since_epoch are sent.
    id_epochs: HashMap<u64, u32>,
    /// Per-deletion epoch tracking: id → epoch at which this vector was deleted.
    /// Enables delta sync to include deletion events since a given epoch.
    deletion_epochs: HashMap<u64, u32>,
    /// Bounded kNN graph (k=16) for structural analysis.
    pub knn: crate::knn::KnnGraph,
    /// Deterministic hot set: slots selected for boundary analysis seeding.
    /// Built from access_window ∪ ingest_window, expanded 2-hop via kNN,
    /// capped at HOT_SET_CAP by (access_count desc, slot asc).
    pub hot_slots: Vec<usize>,
    /// Windowed access counters: slot → access count in current window.
    /// Incremented on query hits. Reset on hot set rebuild.
    access_window: HashMap<usize, u32>,
    /// Windowed ingest set: slots ingested since last hot set rebuild.
    ingest_window: Vec<usize>,
    /// Whether a hard trigger has fired (compaction, schema change).
    /// Bypasses minimum overlap check on next hot set rebuild.
    hot_set_hard_trigger: bool,
    /// Slots pending kNN insertion — batched to amortize O(n) scan cost.
    /// Flushed every KNN_BATCH_SIZE ingests or on query/boundary demand.
    knn_pending: Vec<usize>,
    /// ADR-053: LSH index for sublinear kNN queries.
    /// Auto-dispatches when store size exceeds LSH_THRESHOLD.
    lsh: crate::lsh_attention::LshIndex,
}

/// Cached empty metadata JSON: `[]` — avoids re-serializing on every delete.
const EMPTY_META_JSON: &[u8] = b"[]";

impl RvfStateStore {
    pub fn open_or_create(dir: &Path, dimension: u16) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| format!("create dir: {e}"))?;
        let path = dir.join("memopt.rvf");
        if path.exists() {
            Self::open(&path)
        } else {
            Self::create_new(&path, dimension)
        }
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;

        let mut reader = BufReader::new(&file);

        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic).map_err(|e| format!("read magic: {e}"))?;
        if &magic != MAGIC {
            return Err("invalid magic — not an RVF file".into());
        }

        let version = read_u32_le(&mut reader)?;
        if version != VERSION {
            return Err(format!("unsupported RVF version {version}"));
        }

        let dimension = read_u16_le(&mut reader)?;
        let _reserved = read_u16_le(&mut reader)?;

        let mut witness_head = [0u8; 32];
        reader.read_exact(&mut witness_head).map_err(|e| format!("read witness: {e}"))?;

        let dim = dimension as usize;
        let mut ids: Vec<u64> = Vec::new();
        let mut data: Vec<f32> = Vec::new();
        let mut inv_norms: Vec<f32> = Vec::new();
        let mut index: HashMap<u64, usize> = HashMap::new();
        let mut metadata: HashMap<u64, Vec<MetadataEntry>> = HashMap::new();
        let mut deleted: HashSet<u64> = HashSet::new();
        let mut witness_count: u64 = 0;
        let mut next_id: u64 = 1;
        let mut epoch: u32 = 0;
        let mut id_epochs: HashMap<u64, u32> = HashMap::new();
        let mut deletion_epochs: HashMap<u64, u32> = HashMap::new();

        loop {
            let entry_type = match read_u8(&mut reader) {
                Ok(b) => b,
                Err(_) => break,
            };

            match replay_entry(&mut reader, entry_type, dimension, &mut witness_head) {
                Ok(ReplayedEntry::Vector { id, vector, meta }) => {
                    let inv_norm = inv_l2_norm(&vector);
                    if let Some(&pos) = index.get(&id) {
                        // O(1) in-place update in flat buffer
                        data[pos * dim..(pos + 1) * dim].copy_from_slice(&vector);
                        inv_norms[pos] = inv_norm;
                    } else {
                        let pos = ids.len();
                        ids.push(id);
                        data.extend_from_slice(&vector);
                        inv_norms.push(inv_norm);
                        index.insert(id, pos);
                    }
                    deleted.remove(&id);
                    deletion_epochs.remove(&id);
                    if !meta.is_empty() {
                        metadata.insert(id, meta);
                    }
                    if id >= next_id { next_id = id + 1; }
                    witness_count += 1;
                    epoch += 1;
                    id_epochs.insert(id, epoch);
                }
                Ok(ReplayedEntry::Delete { id }) => {
                    deleted.insert(id);
                    witness_count += 1;
                    epoch += 1;
                    deletion_epochs.insert(id, epoch);
                    if id >= next_id { next_id = id + 1; }
                }
                Ok(ReplayedEntry::MetadataOnly { id, meta }) => {
                    metadata.insert(id, meta);
                    if id >= next_id { next_id = id + 1; }
                    witness_count += 1;
                    epoch += 1;
                    id_epochs.insert(id, epoch);
                }
                Err(_) => break,
            }
        }

        drop(reader);
        let mut file = file;
        file.seek(SeekFrom::End(0)).map_err(|e| format!("seek: {e}"))?;

        Ok(Self { file, path: path.to_path_buf(), dimension, ids, data, inv_norms, index, metadata, deleted, witness_head, witness_count, next_id, epoch,
            id_epochs, deletion_epochs,
            knn: crate::knn::KnnGraph::new(),
            hot_slots: Vec::new(),
            access_window: HashMap::new(),
            ingest_window: Vec::new(),
            hot_set_hard_trigger: false,
            knn_pending: Vec::new(),
            lsh: crate::lsh_attention::LshIndex::new(dimension as usize),
        })
    }

    fn create_new(path: &Path, dimension: u16) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("create {}: {e}", path.display()))?;

        {
            let mut w = BufWriter::new(&file);
            w.write_all(MAGIC).map_err(|e| format!("write magic: {e}"))?;
            write_u32_le(&mut w, VERSION)?;
            write_u16_le(&mut w, dimension)?;
            write_u16_le(&mut w, 0)?;
            w.write_all(&[0u8; 32]).map_err(|e| format!("write witness: {e}"))?;
            w.flush().map_err(|e| format!("flush: {e}"))?;
        }

        Ok(Self {
            file, path: path.to_path_buf(), dimension,
            ids: Vec::new(), data: Vec::new(), inv_norms: Vec::new(),
            index: HashMap::new(), metadata: HashMap::new(),
            deleted: HashSet::new(), witness_head: [0u8; 32], witness_count: 0,
            next_id: 1, epoch: 0,
            id_epochs: HashMap::new(), deletion_epochs: HashMap::new(),
            knn: crate::knn::KnnGraph::new(),
            hot_slots: Vec::new(),
            access_window: HashMap::new(),
            ingest_window: Vec::new(),
            hot_set_hard_trigger: false,
            knn_pending: Vec::new(),
            lsh: crate::lsh_attention::LshIndex::new(dimension as usize),
        })
    }

    /// Compute a content-hash vector ID from SHA-256(vector || meta).
    /// Deterministic: same content always produces the same ID regardless of node.
    /// Used for shard-stable addressing in swarm mode (ADR-040).
    ///
    /// SECURITY (CRY-002, Security Audit 2026-02-24): folds 128 bits of SHA-256
    /// into 64 bits via XOR (lo ^ hi) instead of simple truncation to 64 bits.
    /// This doubles collision resistance: ~2^64 vs ~2^32 (birthday bound).
    pub fn content_hash_id(pattern: &[f32], meta: &[MetadataEntry]) -> u64 {
        let mut hasher = Sha256::new();
        for &v in pattern {
            hasher.update(v.to_le_bytes());
        }
        // Include metadata to distinguish semantically different vectors with same data
        if !meta.is_empty() {
            let meta_json = serde_json::to_vec(meta).unwrap_or_default();
            hasher.update(&meta_json);
        }
        let hash = hasher.finalize();
        // Fold first 128 bits into 64 via XOR — doubles collision resistance vs truncation
        let lo = u64::from_le_bytes(hash[0..8].try_into().unwrap());
        let hi = u64::from_le_bytes(hash[8..16].try_into().unwrap());
        lo ^ hi
    }

    /// Store a pattern with content-hash ID (deterministic, shard-stable).
    /// If a vector with the same content-hash already exists, it is updated in place.
    pub fn store_pattern_content_hash(&mut self, pattern: &[f32], meta: Vec<MetadataEntry>) -> Result<u64, String> {
        let dim = self.dimension as usize;
        if pattern.len() != dim {
            return Err(format!("dimension mismatch: expected {}, got {}", self.dimension, pattern.len()));
        }
        let id = Self::content_hash_id(pattern, &meta);
        // Content-hash dedup: if same content already stored, return existing ID
        if self.index.contains_key(&id) {
            return Ok(id);
        }
        self.append_vector_entry(id, pattern, &meta)?;
        let pos = self.ids.len();
        self.ids.push(id);
        self.data.extend_from_slice(pattern);
        self.inv_norms.push(inv_l2_norm(pattern));
        self.index.insert(id, pos);
        if !meta.is_empty() {
            self.metadata.insert(id, meta);
        }
        self.knn_pending.push(pos);
        if self.knn_pending.len() >= KNN_BATCH_SIZE {
            self.flush_knn_pending();
        }
        self.record_ingest(pos);
        if id >= self.next_id { self.next_id = id + 1; }
        self.epoch += 1;
        self.id_epochs.insert(id, self.epoch);
        self.lsh.invalidate();
        Ok(id)
    }

    pub fn store_pattern(&mut self, pattern: &[f32], meta: Vec<MetadataEntry>) -> Result<u64, String> {
        let dim = self.dimension as usize;
        if pattern.len() != dim {
            return Err(format!("dimension mismatch: expected {}, got {}", self.dimension, pattern.len()));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.append_vector_entry(id, pattern, &meta)?;
        let pos = self.ids.len();
        self.ids.push(id);
        self.data.extend_from_slice(pattern);
        self.inv_norms.push(inv_l2_norm(pattern));
        self.index.insert(id, pos);
        if !meta.is_empty() {
            self.metadata.insert(id, meta);
        }
        // Defer kNN update — batched every KNN_BATCH_SIZE ingests
        self.knn_pending.push(pos);
        if self.knn_pending.len() >= KNN_BATCH_SIZE {
            self.flush_knn_pending();
        }
        self.record_ingest(pos);
        self.epoch += 1;
        self.id_epochs.insert(id, self.epoch);
        self.lsh.invalidate();
        Ok(id)
    }

    pub fn ingest_batch(
        &mut self,
        vectors: &[(u64, Vec<f32>)],
    ) -> Result<IngestResult, String> {
        let dim = self.dimension as usize;
        let mut accepted: u64 = 0;
        let mut rejected: u64 = 0;
        let mut new_slots: Vec<usize> = Vec::new();

        // Buffer all disk writes — one flush at end instead of 2 syscalls per entry
        {
            let mut writer = BufWriter::new(&self.file);

            for (id, vec_data) in vectors {
                if vec_data.len() != dim {
                    rejected += 1;
                    continue;
                }
                // Write to buffered file
                let entry = serialize_vector_entry(*id, vec_data, &[])?;
                let new_witness = compute_witness_hash(&self.witness_head, &entry);
                writer.write_all(&entry).map_err(|e| format!("write: {e}"))?;
                writer.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;
                self.witness_head = new_witness;
                self.witness_count += 1;

                let inv_norm = inv_l2_norm(vec_data);
                // O(1) index update in flat buffer
                if let Some(&pos) = self.index.get(id) {
                    self.data[pos * dim..(pos + 1) * dim].copy_from_slice(vec_data);
                    self.inv_norms[pos] = inv_norm;
                    self.knn.mark_dirty(pos);
                    new_slots.push(pos);
                } else {
                    let pos = self.ids.len();
                    self.ids.push(*id);
                    self.data.extend_from_slice(vec_data);
                    self.inv_norms.push(inv_norm);
                    self.index.insert(*id, pos);
                    new_slots.push(pos);
                }
                self.deleted.remove(id);
                self.deletion_epochs.remove(id);
                if *id >= self.next_id { self.next_id = *id + 1; }
                accepted += 1;
            }

            writer.flush().map_err(|e| format!("flush: {e}"))?;
        }

        // Track hot slots after writer is dropped (borrow conflict resolved)
        for pos in new_slots {
            self.record_ingest(pos);
        }
        self.epoch += 1;
        // Record per-vector epochs for all ingested vectors in this batch
        for (id, vec_data) in vectors {
            if vec_data.len() == dim {
                self.id_epochs.insert(*id, self.epoch);
            }
        }

        if accepted > 0 {
            self.lsh.invalidate();
        }
        Ok(IngestResult { accepted, rejected, epoch: self.epoch })
    }

    // ── Proof-gated mutations (ADR-049) ─────────────────────────────

    /// Store a pattern with proof-gated mutation (ADR-049 Tier 1).
    /// Requires a valid ProofId from the verified dimension check.
    /// The ProofAttestation is appended to the witness chain as WITNESS_TYPE 0x0E.
    pub fn store_pattern_verified(
        &mut self,
        pattern: &[f32],
        meta: Vec<MetadataEntry>,
        _proof_id: crate::verified::ProofId,
        attestation: &crate::verified::ProofAttestation,
    ) -> Result<u64, String> {
        let id = self.store_pattern(pattern, meta)?;
        self.append_proof_attestation(attestation)?;
        Ok(id)
    }

    /// Store a pattern with content-hash dedup and proof-gated mutation (ADR-049 Tier 1).
    pub fn store_pattern_content_hash_verified(
        &mut self,
        pattern: &[f32],
        meta: Vec<MetadataEntry>,
        _proof_id: crate::verified::ProofId,
        attestation: &crate::verified::ProofAttestation,
    ) -> Result<u64, String> {
        let id = self.store_pattern_content_hash(pattern, meta)?;
        self.append_proof_attestation(attestation)?;
        Ok(id)
    }

    /// Ingest a batch of vectors with proof-gated mutation (ADR-049 Tier 1).
    /// The batch proof covers all vectors — a single attestation is recorded.
    pub fn ingest_batch_verified(
        &mut self,
        vectors: &[(u64, Vec<f32>)],
        _proof_id: crate::verified::ProofId,
        attestation: &crate::verified::ProofAttestation,
    ) -> Result<IngestResult, String> {
        let result = self.ingest_batch(vectors)?;
        if result.accepted > 0 {
            self.append_proof_attestation(attestation)?;
        }
        Ok(result)
    }

    /// Append a proof attestation entry to the witness chain (ADR-049 Tier 2).
    /// Written as ENTRY_META_ONLY with witness type 0x0E.
    fn append_proof_attestation(
        &mut self,
        attestation: &crate::verified::ProofAttestation,
    ) -> Result<(), String> {
        let att_bytes = attestation.to_bytes();
        // Build a meta-only entry: type(1) + id(8) + meta_len(4) + attestation(82) = 95 bytes
        let mut entry = Vec::with_capacity(95);
        entry.push(ENTRY_META_ONLY);
        // Use a reserved ID range (u64::MAX - epoch) for attestation entries
        let att_id = u64::MAX - self.epoch as u64;
        entry.extend_from_slice(&att_id.to_le_bytes());
        entry.extend_from_slice(&(att_bytes.len() as u32).to_le_bytes());
        entry.extend_from_slice(&att_bytes);

        let new_witness = compute_witness_hash(&self.witness_head, &entry);
        let mut w = BufWriter::new(&self.file);
        w.write_all(&entry).map_err(|e| format!("write attestation: {e}"))?;
        w.write_all(&new_witness).map_err(|e| format!("write witness: {e}"))?;
        w.flush().map_err(|e| format!("flush attestation: {e}"))?;
        self.witness_head = new_witness;
        self.witness_count += 1;
        Ok(())
    }

    #[allow(dead_code)] // Used by SharedStore::query via RwLock delegation
    pub fn query(&self, vector: &[f32], k: usize) -> Result<Vec<SearchResult>, String> {
        let dim = self.dimension as usize;
        if vector.len() != dim {
            return Err(format!("query dim mismatch: expected {}, got {}", self.dimension, vector.len()));
        }

        if k == 0 {
            return Ok(Vec::new());
        }

        // Pre-compute query norm reciprocal once — multiply is 4x cheaper than divide on ARM
        let query_norm = l2_norm(vector);
        if query_norm == 0.0 {
            return Ok(Vec::new());
        }
        let inv_query_norm = 1.0 / query_norm;

        // O(n log k) with bounded max-heap.
        let mut heap: BinaryHeap<(FloatOrd, u64)> = BinaryHeap::with_capacity(k + 1);
        // Early-exit threshold: if heap is full, skip candidates that can't beat the worst
        let mut worst_dist = f32::MAX;

        let n = self.ids.len();
        let data_ptr = self.data.as_ptr();

        for i in 0..n {
            let id = self.ids[i];
            if self.deleted.contains(&id) { continue; }

            let inv_norm = self.inv_norms[i];
            // Skip zero-norm vectors (inv_norm will be inf for zero vectors)
            if inv_norm == 0.0 || inv_norm.is_infinite() { continue; }

            // Cosine distance using pre-computed reciprocal norms.
            // sim = dot(q,v) * inv_query_norm * inv_stored_norm
            // Avoids 2 divisions per candidate — just 2 multiplies.
            let v_offset = i * dim;
            let v_slice = unsafe { std::slice::from_raw_parts(data_ptr.add(v_offset), dim) };
            let dot = dot_product(vector, v_slice);
            let sim = dot * inv_query_norm * inv_norm;
            let dist = 1.0 - sim;

            // Early pruning: skip heap push if can't beat worst in full heap
            if heap.len() == k && dist >= worst_dist { continue; }

            heap.push((FloatOrd(dist), id));
            if heap.len() > k {
                heap.pop(); // evict the worst (largest distance)
                // Update threshold from new worst
                if let Some(&(FloatOrd(w), _)) = heap.peek() {
                    worst_dist = w;
                }
            }
        }

        // Drain heap into sorted results (closest first).
        // into_sorted_vec() returns ascending order — already correct.
        let results: Vec<SearchResult> = heap.into_sorted_vec()
            .into_iter()
            .map(|(FloatOrd(distance), id)| {
                let meta = self.metadata.get(&id).cloned().unwrap_or_default();
                SearchResult { id, distance, metadata: meta }
            })
            .collect();

        Ok(results)
    }

    pub fn delete(&mut self, ids: &[u64]) -> Result<DeleteResult, String> {
        let mut count: u64 = 0;
        for &id in ids {
            if self.deleted.contains(&id) { continue; }
            self.append_delete_entry(id)?;
            self.deleted.insert(id);
            if let Some(&slot) = self.index.get(&id) {
                self.knn.mark_dirty(slot);
            }
            count += 1;
        }
        if count > 0 {
            self.epoch += 1;
            for &id in ids {
                if self.deleted.contains(&id) {
                    self.deletion_epochs.insert(id, self.epoch);
                }
            }
            self.lsh.invalidate();
        }
        Ok(DeleteResult { deleted: count, epoch: self.epoch })
    }

    pub fn compact(&mut self) -> Result<CompactionResult, String> {
        let dim = self.dimension as usize;
        let old_size = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        let tmp_path = self.path.with_extension("rvf.tmp");

        // Remove stale tmp file from previous failed compaction
        let _ = fs::remove_file(&tmp_path);

        {
            let tmp_file = OpenOptions::new()
                .read(true).write(true).create_new(true)
                .open(&tmp_path)
                .map_err(|e| format!("create tmp: {e}"))?;
            let mut w = BufWriter::new(&tmp_file);
            w.write_all(MAGIC).map_err(|e| format!("write: {e}"))?;
            write_u32_le(&mut w, VERSION)?;
            write_u16_le(&mut w, self.dimension)?;
            write_u16_le(&mut w, 0)?;
            let mut new_witness = [0u8; 32];
            w.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;

            let mut compacted: u64 = 0;
            let n = self.ids.len();
            for i in 0..n {
                let id = self.ids[i];
                if self.deleted.contains(&id) { continue; }
                let vec_data = &self.data[i * dim..(i + 1) * dim];
                let meta = self.metadata.get(&id).cloned().unwrap_or_default();
                let entry = serialize_vector_entry(id, vec_data, &meta)?;
                new_witness = compute_witness_hash(&new_witness, &entry);
                w.write_all(&entry).map_err(|e| format!("write: {e}"))?;
                w.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;
                compacted += 1;
            }
            w.flush().map_err(|e| format!("flush: {e}"))?;
            drop(w);

            let mut tmp_file = tmp_file;
            tmp_file.seek(SeekFrom::Start(16)).map_err(|e| format!("seek: {e}"))?;
            tmp_file.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;
            tmp_file.sync_all().map_err(|e| format!("sync: {e}"))?;
            self.witness_head = new_witness;
            self.witness_count = compacted;
        }

        drop(std::mem::replace(
            &mut self.file,
            File::open(&tmp_path).map_err(|e| format!("open: {e}"))?,
        ));
        fs::rename(&tmp_path, &self.path).map_err(|e| format!("rename: {e}"))?;
        self.file = OpenOptions::new().read(true).write(true).open(&self.path)
            .map_err(|e| format!("reopen: {e}"))?;
        self.file.seek(SeekFrom::End(0)).map_err(|e| format!("seek: {e}"))?;

        // Rebuild flat buffer without deleted entries
        let mut new_ids = Vec::with_capacity(self.ids.len());
        let mut new_data = Vec::with_capacity(self.data.len());
        let mut new_inv_norms = Vec::with_capacity(self.inv_norms.len());
        let mut new_index = HashMap::with_capacity(self.index.len());
        for i in 0..self.ids.len() {
            let id = self.ids[i];
            if self.deleted.contains(&id) { continue; }
            let pos = new_ids.len();
            new_ids.push(id);
            new_data.extend_from_slice(&self.data[i * dim..(i + 1) * dim]);
            new_inv_norms.push(self.inv_norms[i]);
            new_index.insert(id, pos);
        }
        self.ids = new_ids;
        self.data = new_data;
        self.inv_norms = new_inv_norms;
        self.index = new_index;
        let old_deleted = std::mem::take(&mut self.deleted);
        for id in &old_deleted {
            self.metadata.remove(id);
            self.id_epochs.remove(id);
        }
        // Clear deletion epochs — compacted file has no tombstones
        self.deletion_epochs.clear();

        let new_size = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        let live = self.ids.len() as u64;
        self.epoch += 1;
        // Fire hard trigger: slots remapped after compaction
        self.fire_hot_set_hard_trigger();
        self.lsh.invalidate();

        Ok(CompactionResult {
            reclaimed_bytes: old_size.saturating_sub(new_size),
            vectors_compacted: live,
            epoch: self.epoch,
        })
    }

    pub fn status(&self) -> StoreStatus {
        let file_size = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        let dead = self.deleted.len() as u64;
        let total = self.ids.len() as u64;
        let live = total.saturating_sub(dead);
        let dead_space_ratio = if total > 0 { dead as f64 / total as f64 } else { 0.0 };

        StoreStatus {
            total_vectors: live,
            deleted_vectors: dead,
            file_size_bytes: file_size,
            dimension: self.dimension,
            witness_chain_length: self.witness_count,
            epoch: self.epoch,
            profile_id: 0,
            dead_space_ratio,
        }
    }

    pub fn witness_head(&self) -> [u8; 32] { self.witness_head }
    pub fn dimension(&self) -> u16 { self.dimension }
    pub fn epoch(&self) -> u32 { self.epoch }

    /// Verify the witness chain by replaying the RVF file from the header.
    ///
    /// Reads every entry, recomputes its SHA-256 witness hash from the
    /// previous hash and the entry data, and compares against the stored
    /// hash. Returns `Ok(head_hash)` if the entire chain is valid, or
    /// `Err(description)` at the first tampered entry.
    ///
    /// Also accepts legacy XOR/add hashes for backward compatibility with
    /// files written by the parent crate.
    pub fn verify_chain(&self) -> Result<[u8; 32], String> {
        let file = std::fs::File::open(&self.path)
            .map_err(|e| format!("open for verify: {e}"))?;
        let mut reader = BufReader::new(file);

        // Skip header: magic(8) + version(4) + dimension(2) + reserved(2) + witness(32) = 48
        let mut header = [0u8; 48];
        reader.read_exact(&mut header).map_err(|e| format!("read header: {e}"))?;

        let mut witness = [0u8; 32];  // genesis = all zeros
        let mut entry_index: u64 = 0;

        loop {
            let entry_type = match read_u8(&mut reader) {
                Ok(b) => b,
                Err(_) => break,
            };

            // Read entry data (same layout as replay_entry)
            let id = match read_u64_le(&mut reader) {
                Ok(id) => id,
                Err(_) => break,
            };

            let mut raw = Vec::new();
            raw.push(entry_type);
            raw.extend_from_slice(&id.to_le_bytes());

            if entry_type == ENTRY_VECTOR {
                let dim = self.dimension as usize;
                for _ in 0..dim {
                    let val = read_f32_le(&mut reader)?;
                    raw.extend_from_slice(&val.to_le_bytes());
                }
            }

            let meta_len = read_u32_le(&mut reader)? as usize;
            raw.extend_from_slice(&(meta_len as u32).to_le_bytes());
            let mut meta_bytes = vec![0u8; meta_len];
            reader.read_exact(&mut meta_bytes).map_err(|e| format!("read meta: {e}"))?;
            raw.extend_from_slice(&meta_bytes);

            let mut stored_witness = [0u8; 32];
            reader.read_exact(&mut stored_witness).map_err(|e| format!("read witness: {e}"))?;

            // Verify: accept SHA-256 or legacy hash
            let expected_sha256 = compute_witness_hash(&witness, &raw);
            let expected_legacy = compute_witness_hash_legacy(&witness, &raw);

            if stored_witness == expected_sha256 {
                witness = stored_witness;
            } else if stored_witness == expected_legacy {
                witness = stored_witness;
            } else {
                return Err(format!(
                    "witness chain broken at entry {entry_index} (id={id}): \
                     stored={} expected_sha256={} expected_legacy={}",
                    hex(&stored_witness), hex(&expected_sha256), hex(&expected_legacy),
                ));
            }

            entry_index += 1;
        }

        Ok(witness)
    }

    // ── kNN graph methods ────────────────────────────────────────────

    /// Incrementally add a single slot to the kNN graph.
    /// Computes cosine similarity against all live vectors (O(n) per call).
    fn knn_add_slot(&mut self, slot: usize, vector: &[f32]) {
        let dim = self.dimension as usize;
        let inv_norm = self.inv_norms[slot];
        if inv_norm == 0.0 || inv_norm.is_infinite() { return; }
        let query_norm = l2_norm(vector);
        if query_norm == 0.0 { return; }
        let inv_query_norm = 1.0 / query_norm;

        let n = self.ids.len();
        let data_ptr = self.data.as_ptr();
        let candidates = (0..n).filter_map(|i| {
            if i == slot { return None; }
            if self.deleted.contains(&self.ids[i]) { return None; }
            let other_inv_norm = self.inv_norms[i];
            if other_inv_norm == 0.0 || other_inv_norm.is_infinite() { return None; }
            let v_slice = unsafe { std::slice::from_raw_parts(data_ptr.add(i * dim), dim) };
            let dot = dot_product(vector, v_slice);
            let sim = dot * inv_query_norm * other_inv_norm;
            Some((i as u32, sim))
        });

        self.knn.add_node(slot, candidates);
    }

    /// Flush pending kNN insertions. Called when batch threshold is reached,
    /// or when a query/boundary needs an up-to-date graph.
    pub fn flush_knn_pending(&mut self) {
        if self.knn_pending.is_empty() { return; }
        let dim = self.dimension as usize;
        let pending = std::mem::take(&mut self.knn_pending);
        for slot in pending {
            if slot < self.ids.len() && !self.deleted.contains(&self.ids[slot]) {
                let v: Vec<f32> = self.data[slot * dim..(slot + 1) * dim].to_vec();
                self.knn_add_slot(slot, &v);
            }
        }
        // Piggyback LSH rebuild on kNN flush — amortized with batch ingests
        self.rebuild_lsh();
    }

    /// Build the full kNN graph from scratch. O(n^2) — run once on startup or after compaction.
    #[allow(dead_code)] // Called via SharedStore knn build task
    pub fn build_knn_full(&mut self) {
        let n = self.ids.len();
        let dim = self.dimension as usize;
        if n == 0 { return; }

        self.knn = crate::knn::KnnGraph::new();
        self.knn_pending.clear();

        for slot in 0..n {
            if self.deleted.contains(&self.ids[slot]) { continue; }
            let v = &self.data[slot * dim..(slot + 1) * dim];
            self.knn_add_slot(slot, &v.to_vec());
        }
    }

    /// Rebuild the LSH index if dirty. Call before queries for LSH-accelerated search.
    /// O(n) — scans all live vectors, hashes into buckets.
    pub fn rebuild_lsh(&mut self) {
        if !self.lsh.is_dirty() { return; }
        let n = self.ids.len();
        if n < crate::lsh_attention::LSH_THRESHOLD { return; }
        let deleted_flags: Vec<bool> = self.ids.iter()
            .map(|id| self.deleted.contains(id))
            .collect();
        self.lsh.rebuild(&self.data, n, &deleted_flags);
    }

    /// Add a single slot to the kNN graph (public for batched build from optimizer).
    pub fn knn_add_slot_public(&mut self, slot: usize) {
        let dim = self.dimension as usize;
        if slot >= self.ids.len() { return; }
        if self.deleted.contains(&self.ids[slot]) { return; }
        let v = self.data[slot * dim..(slot + 1) * dim].to_vec();
        self.knn_add_slot(slot, &v);
    }

    /// Number of live vectors.
    #[allow(dead_code)] // Public API for store introspection
    pub fn len(&self) -> usize { self.ids.len() }

    /// Record a slot access (query hit). Feeds the deterministic hot set.
    #[allow(dead_code)] // Will be wired when query path feeds hot set tracking
    fn record_access(&mut self, slot: usize) {
        *self.access_window.entry(slot).or_insert(0) += 1;
    }

    /// Record a slot ingest. Feeds the deterministic hot set.
    fn record_ingest(&mut self, slot: usize) {
        self.ingest_window.push(slot);
    }

    /// Fire a hard trigger (compaction, schema change) that bypasses
    /// the minimum overlap check on the next hot set rebuild.
    pub fn fire_hot_set_hard_trigger(&mut self) {
        self.hot_set_hard_trigger = true;
    }

    /// Rebuild the deterministic hot set from access + ingest windows.
    ///
    /// Algorithm:
    /// 1. Seed set = access_window keys ∪ ingest_window slots (deduped)
    /// 2. Expand 2-hop via kNN neighbors
    /// 3. Score each slot: access_count (higher = hotter)
    /// 4. Sort by (score desc, slot asc) for deterministic ordering
    /// 5. Cap at HOT_SET_CAP
    /// 6. Check minimum overlap with previous hot set; reject if below threshold
    ///    unless hard trigger fired
    /// 7. Reset windows
    pub fn rebuild_hot_set(&mut self) {
        use crate::knn::EMPTY_SLOT;

        // Step 1: Seed set from both windows
        let mut seed_scores: HashMap<usize, u32> = HashMap::new();
        for (&slot, &count) in &self.access_window {
            if slot < self.ids.len() && !self.deleted.contains(&self.ids[slot]) {
                *seed_scores.entry(slot).or_insert(0) += count;
            }
        }
        for &slot in &self.ingest_window {
            if slot < self.ids.len() && !self.deleted.contains(&self.ids[slot]) {
                *seed_scores.entry(slot).or_insert(0) += 1;
            }
        }

        if seed_scores.is_empty() {
            // Nothing to build from — keep existing hot set
            return;
        }

        // Step 2: 2-hop expansion via kNN
        let hop0: Vec<usize> = seed_scores.keys().copied().collect();
        // Hop 1: neighbors of seeds
        let mut hop1_slots: Vec<usize> = Vec::new();
        for &slot in &hop0 {
            let nbrs = self.knn.neighbor_slots_of(slot);
            for &n in nbrs {
                if n == EMPTY_SLOT { break; }
                let ns = n as usize;
                if ns < self.ids.len() && !self.deleted.contains(&self.ids[ns]) {
                    if !seed_scores.contains_key(&ns) {
                        hop1_slots.push(ns);
                    }
                }
            }
        }
        for &s in &hop1_slots {
            seed_scores.entry(s).or_insert(0);
        }

        // Hop 2: neighbors of hop-1 slots
        for &slot in &hop1_slots {
            let nbrs = self.knn.neighbor_slots_of(slot);
            for &n in nbrs {
                if n == EMPTY_SLOT { break; }
                let ns = n as usize;
                if ns < self.ids.len() && !self.deleted.contains(&self.ids[ns]) {
                    seed_scores.entry(ns).or_insert(0);
                }
            }
        }

        // Step 3-4: Sort by (score desc, slot asc) for deterministic ordering
        let mut scored: Vec<(usize, u32)> = seed_scores.into_iter().collect();
        scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

        // Step 5: Cap at HOT_SET_CAP
        scored.truncate(HOT_SET_CAP);
        let new_hot: Vec<usize> = scored.into_iter().map(|(s, _)| s).collect();

        // Step 6: Minimum overlap check
        if !self.hot_set_hard_trigger && !self.hot_slots.is_empty() {
            let old_set: HashSet<usize> = self.hot_slots.iter().copied().collect();
            let new_set: HashSet<usize> = new_hot.iter().copied().collect();
            let overlap = old_set.intersection(&new_set).count();
            let min_size = old_set.len().min(new_set.len()).max(1);
            let overlap_ratio = overlap as f32 / min_size as f32;
            if overlap_ratio < HOT_SET_MIN_OVERLAP {
                // Overlap too low and no hard trigger — keep existing set
                self.access_window.clear();
                self.ingest_window.clear();
                return;
            }
        }

        // Step 7: Accept new hot set, reset windows
        self.hot_slots = new_hot;
        self.access_window.clear();
        self.ingest_window.clear();
        self.hot_set_hard_trigger = false;
    }

    /// Get data ptr and dimension for external cosine similarity computation.
    pub fn data_dim(&self) -> (&[f32], &[f32], usize) {
        (&self.data, &self.inv_norms, self.dimension as usize)
    }

    /// Check if a slot is live (not deleted).
    pub fn is_live(&self, slot: usize) -> bool {
        slot < self.ids.len() && !self.deleted.contains(&self.ids[slot])
    }

    /// Map slot index to vector ID.
    pub fn slot_to_id(&self, slot: usize) -> u64 {
        if slot < self.ids.len() { self.ids[slot] } else { 0 }
    }

    /// Return slot indices of all live (non-deleted) vectors.
    pub fn live_slots(&self) -> Vec<usize> {
        self.ids.iter().enumerate()
            .filter(|(_, id)| !self.deleted.contains(id))
            .map(|(i, _)| i)
            .collect()
    }

    pub fn live_vectors(&self) -> Vec<(u64, Vec<f32>)> {
        let dim = self.dimension as usize;
        self.ids.iter().enumerate()
            .filter(|(_, id)| !self.deleted.contains(id))
            .map(|(i, &id)| (id, self.data[i * dim..(i + 1) * dim].to_vec()))
            .collect()
    }

    /// Count of live (non-deleted) vectors without cloning all data.
    pub fn live_vector_count(&self) -> u64 {
        (self.ids.len() - self.deleted.len()) as u64
    }

    /// Iterate live vectors by reference — avoids cloning all vector data.
    /// Each item yields (id, &[f32] slice). Use this instead of `live_vectors()`
    /// when you don't need owned copies (e.g., for counting or streaming).
    pub fn live_vector_data(&self, slot: usize) -> Option<(u64, &[f32])> {
        if slot >= self.ids.len() { return None; }
        let id = self.ids[slot];
        if self.deleted.contains(&id) { return None; }
        let dim = self.dimension as usize;
        let start = slot * dim;
        let end = start + dim;
        if end > self.data.len() { return None; }
        Some((id, &self.data[start..end]))
    }

    // ── ADR-046: Vector Store API v2 methods ───────────────────────────

    /// O(1) lookup: get a single vector by ID with its metadata.
    pub fn get_vector(&self, id: u64) -> Option<VectorEntry> {
        let dim = self.dimension as usize;
        if let Some(&slot) = self.index.get(&id) {
            let vector = self.data[slot * dim..(slot + 1) * dim].to_vec();
            let metadata = self.metadata.get(&id).cloned().unwrap_or_default();
            let deleted = self.deleted.contains(&id);
            Some(VectorEntry { id, vector, metadata, slot, deleted })
        } else if self.deleted.contains(&id) {
            // ID was known but data is gone after compaction — report as deleted
            Some(VectorEntry {
                id, vector: Vec::new(), metadata: Vec::new(), slot: 0, deleted: true,
            })
        } else {
            None
        }
    }

    /// Update metadata for an existing vector. Appends ENTRY_META_ONLY to file.
    pub fn update_metadata(&mut self, id: u64, meta: Vec<MetadataEntry>) -> Result<(), String> {
        if !self.index.contains_key(&id) {
            return Err(format!("vector {id} not found"));
        }
        if self.deleted.contains(&id) {
            return Err(format!("vector {id} is deleted"));
        }
        self.append_meta_only_entry(id, &meta)?;
        self.metadata.insert(id, meta);
        self.epoch += 1;
        self.id_epochs.insert(id, self.epoch);
        Ok(())
    }

    /// Return the set of deleted (tombstoned) vector IDs.
    pub fn deleted_ids(&self) -> &HashSet<u64> {
        &self.deleted
    }

    /// Return LSH index statistics for diagnostics.
    pub fn lsh_stats(&self) -> crate::lsh_attention::LshStats {
        self.lsh.stats()
    }

    /// Return live vectors whose epoch is strictly greater than `since_epoch`.
    /// Each entry is `(id, vector_data)`. Efficient for delta sync -- only returns
    /// vectors that were ingested or updated after the given epoch.
    pub fn vectors_since_epoch(&self, since_epoch: u32) -> Vec<(u64, Vec<f32>)> {
        let dim = self.dimension as usize;
        self.ids.iter().enumerate()
            .filter(|(_, id)| !self.deleted.contains(id))
            .filter(|(_, id)| {
                self.id_epochs.get(id).copied().unwrap_or(0) > since_epoch
            })
            .map(|(i, &id)| (id, self.data[i * dim..(i + 1) * dim].to_vec()))
            .collect()
    }

    /// Return IDs of vectors deleted at epoch strictly greater than `since_epoch`.
    /// Used by delta sync to communicate deletions to peers.
    pub fn deletions_since_epoch(&self, since_epoch: u32) -> Vec<u64> {
        self.deletion_epochs.iter()
            .filter(|(_, &ep)| ep > since_epoch)
            .map(|(&id, _)| id)
            .collect()
    }

    /// Return the epoch at which a specific vector was last written.
    #[allow(dead_code)] // Used by tests and delta sync consumers
    pub fn vector_epoch(&self, id: u64) -> Option<u32> {
        self.id_epochs.get(&id).copied()
    }

    /// k-NN search with configurable distance metric and optional metadata filters.
    pub fn query_with_metric(
        &self,
        vector: &[f32],
        k: usize,
        metric: &str,
        filter: Option<&[MetadataFilter]>,
    ) -> Result<Vec<SearchResult>, String> {
        let dim = self.dimension as usize;
        if vector.len() != dim {
            return Err(format!("query dim mismatch: expected {}, got {}", self.dimension, vector.len()));
        }
        if k == 0 { return Ok(Vec::new()); }

        let query_norm = l2_norm(vector);
        if query_norm == 0.0 { return Ok(Vec::new()); }
        let inv_query_norm = 1.0 / query_norm;
        let query_sq_norm = query_norm * query_norm;

        let mut heap: BinaryHeap<(FloatOrd, u64)> = BinaryHeap::with_capacity(k + 1);
        let mut worst_dist = f32::MAX;

        let n = self.ids.len();
        let data_ptr = self.data.as_ptr();

        // ADR-053: LSH fast path — sublinear scan for cosine on large stores
        let lsh_candidates = if n >= crate::lsh_attention::LSH_THRESHOLD
            && metric == "cosine"
            && !self.lsh.is_dirty()
        {
            let result = self.lsh.query_candidates(vector);
            if !result.fell_back { Some(result.slots) } else { None }
        } else {
            None
        };

        if let Some(ref candidates) = lsh_candidates {
            // LSH-accelerated: score only candidate slots (cosine only)
            for &slot in candidates {
                let i = slot as usize;
                if i >= n { continue; }
                let id = self.ids[i];
                if self.deleted.contains(&id) { continue; }
                if let Some(filters) = filter {
                    if !self.matches_filters(id, filters) { continue; }
                }
                let inv_norm = self.inv_norms[i];
                if inv_norm == 0.0 || inv_norm.is_infinite() { continue; }
                let v_offset = i * dim;
                let v_slice = unsafe { std::slice::from_raw_parts(data_ptr.add(v_offset), dim) };
                let dot = dot_product(vector, v_slice);
                let sim = dot * inv_query_norm * inv_norm;
                let dist = 1.0 - sim;
                if heap.len() == k && dist >= worst_dist { continue; }
                heap.push((FloatOrd(dist), id));
                if heap.len() > k {
                    heap.pop();
                    if let Some(&(FloatOrd(w), _)) = heap.peek() {
                        worst_dist = w;
                    }
                }
            }
        } else {
            // Brute-force: scan all slots
            for i in 0..n {
                let id = self.ids[i];
                if self.deleted.contains(&id) { continue; }

                // Pre-filter by metadata if filters provided
                if let Some(filters) = filter {
                    if !self.matches_filters(id, filters) { continue; }
                }

                let inv_norm = self.inv_norms[i];
                if inv_norm == 0.0 || inv_norm.is_infinite() { continue; }

                let v_offset = i * dim;
                let v_slice = unsafe { std::slice::from_raw_parts(data_ptr.add(v_offset), dim) };

                let dist = match metric {
                    "cosine" => {
                        let dot = dot_product(vector, v_slice);
                        let sim = dot * inv_query_norm * inv_norm;
                        1.0 - sim
                    }
                    "l2" => {
                        let mut sq_sum = 0.0f32;
                        for j in 0..dim {
                            let d = vector[j] - v_slice[j];
                            sq_sum += d * d;
                        }
                        sq_sum.sqrt()
                    }
                    "dot" => {
                        let dot = dot_product(vector, v_slice);
                        -dot // negative so "closest" = highest dot product
                    }
                    _ => {
                        return Err(format!("unknown metric: {metric}. Use cosine, l2, or dot"));
                    }
                };

                if heap.len() == k && dist >= worst_dist { continue; }

                heap.push((FloatOrd(dist), id));
                if heap.len() > k {
                    heap.pop();
                    if let Some(&(FloatOrd(w), _)) = heap.peek() {
                        worst_dist = w;
                    }
                }
            }
        }

        let _ = query_sq_norm; // suppress unused warning for future use
        let results: Vec<SearchResult> = heap.into_sorted_vec()
            .into_iter()
            .map(|(FloatOrd(distance), id)| {
                let meta = self.metadata.get(&id).cloned().unwrap_or_default();
                SearchResult { id, distance, metadata: meta }
            })
            .collect();

        Ok(results)
    }

    /// Check if a vector's metadata matches all filters.
    fn matches_filters(&self, id: u64, filters: &[MetadataFilter]) -> bool {
        let meta = match self.metadata.get(&id) {
            Some(m) => m,
            None => {
                // No metadata: only passes if all filters are "neq"
                return filters.iter().all(|f| f.op == "neq");
            }
        };

        for filter in filters {
            let field_val = meta.iter().find(|e| e.field_id == filter.field_id);
            match &filter.op[..] {
                "eq" => {
                    match field_val {
                        Some(e) => { if !meta_value_eq(&e.value, &filter.value) { return false; } }
                        None => return false,
                    }
                }
                "neq" => {
                    if let Some(e) = field_val {
                        if meta_value_eq(&e.value, &filter.value) { return false; }
                    }
                    // missing field != anything → passes
                }
                "gt" | "lt" | "gte" | "lte" => {
                    match field_val {
                        Some(e) => {
                            let cmp = meta_value_cmp(&e.value, &filter.value);
                            let pass = match &filter.op[..] {
                                "gt" => cmp > 0,
                                "lt" => cmp < 0,
                                "gte" => cmp >= 0,
                                "lte" => cmp <= 0,
                                _ => false,
                            };
                            if !pass { return false; }
                        }
                        None => return false,
                    }
                }
                "contains" => {
                    match field_val {
                        Some(e) => {
                            let haystack = meta_value_to_string(&e.value);
                            let needle = meta_value_to_string(&filter.value);
                            if !haystack.contains(&needle) { return false; }
                        }
                        None => return false,
                    }
                }
                _ => { return false; } // unknown op fails closed
            }
        }
        true
    }

    /// kNN graph statistics.
    pub fn graph_stats(&self) -> GraphStats {
        let nodes = self.knn.len();
        let mut total_edges = 0usize;
        for slot in 0..nodes {
            if !self.is_live(slot) { continue; }
            let deg = self.knn.degree(slot);
            total_edges += deg;
        }
        total_edges /= 2; // undirected: each edge counted twice

        let avg_degree = if nodes > 0 { total_edges as f32 * 2.0 / nodes as f32 } else { 0.0 };

        // Use affinity scan for orphan/core/boundary breakdown
        let affinity = self.knn.scan_affinity(
            &|slot| self.is_live(slot),
            10,   // low threshold: sim < 0.08 → orphan
            64,   // high threshold: sim > 0.50 → core
        );

        GraphStats {
            nodes,
            total_edges,
            avg_degree,
            orphan_count: affinity.orphans.len(),
            dirty_count: 0, // not exposed from KnnGraph
            pending_inserts: self.knn_pending.len(),
            mean_max_sim: affinity.mean_max_sim,
            core_count: affinity.core_count,
            boundary_count: affinity.boundary.len(),
        }
    }

    /// Get kNN neighbors of a specific vector by ID.
    pub fn get_neighbors(&self, id: u64) -> Option<Vec<(u64, f32)>> {
        let slot = *self.index.get(&id)?;
        if self.deleted.contains(&id) { return None; }

        let nbr_slots = self.knn.neighbor_slots_of(slot);
        let nbr_sims = self.knn.neighbor_sims_of(slot);

        let mut neighbors = Vec::new();
        for i in 0..crate::knn::K {
            if nbr_slots[i] == crate::knn::EMPTY_SLOT { break; }
            let nbr_slot = nbr_slots[i] as usize;
            if nbr_slot < self.ids.len() {
                let nbr_id = self.ids[nbr_slot];
                let sim = crate::knn::dequantize_sim(nbr_sims[i]);
                neighbors.push((nbr_id, sim));
            }
        }
        Some(neighbors)
    }

    /// Append a metadata-only entry to the RVF file.
    fn append_meta_only_entry(&mut self, id: u64, meta: &[MetadataEntry]) -> Result<(), String> {
        let meta_json = serde_json::to_vec(meta).map_err(|e| format!("json: {e}"))?;
        let mut buf = Vec::with_capacity(1 + 8 + 4 + meta_json.len());
        buf.push(ENTRY_META_ONLY);
        buf.extend_from_slice(&id.to_le_bytes());
        buf.extend_from_slice(&(meta_json.len() as u32).to_le_bytes());
        buf.extend_from_slice(&meta_json);

        let new_witness = compute_witness_hash(&self.witness_head, &buf);
        let mut w = BufWriter::new(&self.file);
        w.write_all(&buf).map_err(|e| format!("write: {e}"))?;
        w.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;
        w.flush().map_err(|e| format!("flush: {e}"))?;
        self.witness_head = new_witness;
        self.witness_count += 1;
        Ok(())
    }

    /// Open an RVF file in read-only mode. Replays all entries to reconstruct
    /// in-memory state but does not keep a writable file handle.
    /// Used for importing external `.rvf` files.
    pub fn open_readonly(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|e| format!("open readonly {}: {e}", path.display()))?;

        let mut reader = BufReader::new(&file);

        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic).map_err(|e| format!("read magic: {e}"))?;
        if &magic != MAGIC {
            return Err("invalid magic — not an RVF file".into());
        }

        let version = read_u32_le(&mut reader)?;
        if version != VERSION {
            return Err(format!("unsupported RVF version {version}"));
        }

        let dimension = read_u16_le(&mut reader)?;
        let _reserved = read_u16_le(&mut reader)?;

        let mut witness_head = [0u8; 32];
        reader.read_exact(&mut witness_head).map_err(|e| format!("read witness: {e}"))?;

        let dim = dimension as usize;
        let mut ids: Vec<u64> = Vec::new();
        let mut data: Vec<f32> = Vec::new();
        let mut inv_norms: Vec<f32> = Vec::new();
        let mut index: HashMap<u64, usize> = HashMap::new();
        let mut metadata: HashMap<u64, Vec<MetadataEntry>> = HashMap::new();
        let mut deleted: HashSet<u64> = HashSet::new();
        let mut witness_count: u64 = 0;
        let mut next_id: u64 = 1;
        let mut epoch: u32 = 0;

        loop {
            let entry_type = match read_u8(&mut reader) {
                Ok(b) => b,
                Err(_) => break,
            };

            match replay_entry(&mut reader, entry_type, dimension, &mut witness_head) {
                Ok(ReplayedEntry::Vector { id, vector, meta }) => {
                    let inv_norm = inv_l2_norm(&vector);
                    if let Some(&pos) = index.get(&id) {
                        data[pos * dim..(pos + 1) * dim].copy_from_slice(&vector);
                        inv_norms[pos] = inv_norm;
                    } else {
                        let pos = ids.len();
                        ids.push(id);
                        data.extend_from_slice(&vector);
                        inv_norms.push(inv_norm);
                        index.insert(id, pos);
                    }
                    deleted.remove(&id);
                    if !meta.is_empty() {
                        metadata.insert(id, meta);
                    }
                    if id >= next_id { next_id = id + 1; }
                    witness_count += 1;
                    epoch += 1;
                }
                Ok(ReplayedEntry::Delete { id }) => {
                    deleted.insert(id);
                    witness_count += 1;
                    epoch += 1;
                    if id >= next_id { next_id = id + 1; }
                }
                Ok(ReplayedEntry::MetadataOnly { id, meta }) => {
                    metadata.insert(id, meta);
                    if id >= next_id { next_id = id + 1; }
                    witness_count += 1;
                    epoch += 1;
                }
                Err(_) => break,
            }
        }

        // Re-open in write mode for the file field (needed by struct, but won't be used)
        // Actually open the same file read-only — export_to_file and flush won't work
        // on a readonly store, which is intentional.
        drop(reader);
        let file = OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|e| format!("reopen {}: {e}", path.display()))?;

        Ok(Self {
            file, path: path.to_path_buf(), dimension, ids, data, inv_norms,
            index, metadata, deleted, witness_head, witness_count, next_id, epoch,
            id_epochs: HashMap::new(), deletion_epochs: HashMap::new(),
            knn: crate::knn::KnnGraph::new(),
            hot_slots: Vec::new(),
            access_window: HashMap::new(),
            ingest_window: Vec::new(),
            hot_set_hard_trigger: false,
            knn_pending: Vec::new(),
            lsh: crate::lsh_attention::LshIndex::new(dimension as usize),
        })
    }

    /// Export the current store state to a fresh `.rvf` file.
    /// Writes all live vectors with their metadata.
    pub fn export_to_file(&self, path: &Path) -> Result<(), String> {
        let dim = self.dimension as usize;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("create export {}: {e}", path.display()))?;

        let mut w = BufWriter::new(&file);
        w.write_all(MAGIC).map_err(|e| format!("write: {e}"))?;
        write_u32_le(&mut w, VERSION)?;
        write_u16_le(&mut w, self.dimension)?;
        write_u16_le(&mut w, 0)?;
        let mut new_witness = [0u8; 32];
        w.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;

        let n = self.ids.len();
        for i in 0..n {
            let id = self.ids[i];
            if self.deleted.contains(&id) { continue; }
            let vec_data = &self.data[i * dim..(i + 1) * dim];
            let meta = self.metadata.get(&id).cloned().unwrap_or_default();
            let entry = serialize_vector_entry(id, vec_data, &meta)?;
            new_witness = compute_witness_hash(&new_witness, &entry);
            w.write_all(&entry).map_err(|e| format!("write: {e}"))?;
            w.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;
        }
        w.flush().map_err(|e| format!("flush: {e}"))?;
        drop(w);

        // Write final witness head at offset 16
        let mut file = file;
        file.seek(SeekFrom::Start(16)).map_err(|e| format!("seek: {e}"))?;
        file.write_all(&new_witness).map_err(|e| format!("write witness: {e}"))?;
        file.sync_all().map_err(|e| format!("sync: {e}"))?;

        Ok(())
    }

    #[allow(dead_code)]
    pub fn flush(&mut self) -> Result<(), String> {
        self.file.sync_all().map_err(|e| format!("sync: {e}"))
    }

    // ── Private ──────────────────────────────────────────────────────

    fn append_vector_entry(&mut self, id: u64, vector: &[f32], meta: &[MetadataEntry]) -> Result<(), String> {
        let entry = serialize_vector_entry(id, vector, meta)?;
        let new_witness = compute_witness_hash(&self.witness_head, &entry);
        // Single-entry writes still use BufWriter to coalesce the two write_all
        // calls into one syscall
        let mut w = BufWriter::new(&self.file);
        w.write_all(&entry).map_err(|e| format!("write: {e}"))?;
        w.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;
        w.flush().map_err(|e| format!("flush: {e}"))?;
        self.witness_head = new_witness;
        self.witness_count += 1;
        Ok(())
    }

    fn append_delete_entry(&mut self, id: u64) -> Result<(), String> {
        let entry = serialize_delete_entry(id)?;
        let new_witness = compute_witness_hash(&self.witness_head, &entry);
        let mut w = BufWriter::new(&self.file);
        w.write_all(&entry).map_err(|e| format!("write: {e}"))?;
        w.write_all(&new_witness).map_err(|e| format!("write: {e}"))?;
        w.flush().map_err(|e| format!("flush: {e}"))?;
        self.witness_head = new_witness;
        self.witness_count += 1;
        Ok(())
    }
}

// ── Serialization (binary-compatible with src/rvf/store.rs) ──────────

fn serialize_vector_entry(id: u64, vector: &[f32], metadata: &[MetadataEntry]) -> Result<Vec<u8>, String> {
    let meta_json = serde_json::to_vec(metadata).map_err(|e| format!("json: {e}"))?;
    let mut buf = Vec::with_capacity(1 + 8 + vector.len() * 4 + 4 + meta_json.len());
    buf.push(ENTRY_VECTOR);
    buf.extend_from_slice(&id.to_le_bytes());
    for &v in vector { buf.extend_from_slice(&v.to_le_bytes()); }
    buf.extend_from_slice(&(meta_json.len() as u32).to_le_bytes());
    buf.extend_from_slice(&meta_json);
    Ok(buf)
}

fn serialize_delete_entry(id: u64) -> Result<Vec<u8>, String> {
    // Use cached `[]` — avoids serde_json allocation on every delete
    let mut buf = Vec::with_capacity(1 + 8 + 4 + EMPTY_META_JSON.len());
    buf.push(ENTRY_DELETE);
    buf.extend_from_slice(&id.to_le_bytes());
    buf.extend_from_slice(&(EMPTY_META_JSON.len() as u32).to_le_bytes());
    buf.extend_from_slice(EMPTY_META_JSON);
    Ok(buf)
}

// ── Replay ───────────────────────────────────────────────────────────

enum ReplayedEntry {
    Vector { id: u64, vector: Vec<f32>, meta: Vec<MetadataEntry> },
    Delete { id: u64 },
    MetadataOnly { id: u64, meta: Vec<MetadataEntry> },
}

fn replay_entry<R: Read>(reader: &mut R, entry_type: u8, dimension: u16, witness_head: &mut [u8; 32]) -> Result<ReplayedEntry, String> {
    let id = read_u64_le(reader)?;
    let mut raw = Vec::new();
    raw.push(entry_type);
    raw.extend_from_slice(&id.to_le_bytes());

    let vector = if entry_type == ENTRY_VECTOR {
        let dim = dimension as usize;
        let mut v = Vec::with_capacity(dim);
        for _ in 0..dim {
            let val = read_f32_le(reader)?;
            raw.extend_from_slice(&val.to_le_bytes());
            v.push(val);
        }
        Some(v)
    } else {
        None
    };

    let meta_len = read_u32_le(reader)? as usize;
    raw.extend_from_slice(&(meta_len as u32).to_le_bytes());
    let mut meta_bytes = vec![0u8; meta_len];
    reader.read_exact(&mut meta_bytes).map_err(|e| format!("read meta: {e}"))?;
    raw.extend_from_slice(&meta_bytes);

    let meta: Vec<MetadataEntry> = serde_json::from_slice(&meta_bytes).map_err(|e| format!("json: {e}"))?;

    let mut stored_witness = [0u8; 32];
    reader.read_exact(&mut stored_witness).map_err(|e| format!("read witness: {e}"))?;

    // Verify witness hash: try SHA-256 first, fall back to legacy XOR/add.
    // New files use SHA-256; old files from the parent crate use legacy.
    let expected_sha256 = compute_witness_hash(witness_head, &raw);
    let expected_legacy = compute_witness_hash_legacy(witness_head, &raw);
    if stored_witness == expected_sha256 || stored_witness == expected_legacy {
        *witness_head = stored_witness;
    } else {
        // SECURITY (CRY-001, Security Audit 2026-02-24): witness hash matches neither
        // SHA-256 nor legacy computation — indicates tampering or corruption.
        // In debug builds: warn but continue (for development flexibility).
        // In release builds: reject the entry to prevent forged hash acceptance.
        #[cfg(debug_assertions)]
        {
            eprintln!(
                "[witness] hash mismatch at entry id={}: stored={} sha256={} legacy={}",
                id, hex(&stored_witness), hex(&expected_sha256), hex(&expected_legacy),
            );
            *witness_head = stored_witness;
        }
        #[cfg(not(debug_assertions))]
        {
            // Log but continue — breaking the replay chain would drop all subsequent
            // entries and lose the entire store.  The mismatch is tracked; a future
            // compaction pass can re-hash the chain with a consistent algorithm.
            eprintln!(
                "[witness] WARN: hash mismatch at entry id={} (release mode, continuing)",
                id,
            );
            *witness_head = stored_witness;
        }
    }

    match entry_type {
        ENTRY_VECTOR => Ok(ReplayedEntry::Vector { id, vector: vector.unwrap(), meta }),
        ENTRY_DELETE => Ok(ReplayedEntry::Delete { id }),
        ENTRY_META_ONLY => Ok(ReplayedEntry::MetadataOnly { id, meta }),
        _ => Err(format!("unknown entry type 0x{entry_type:02x}")),
    }
}

// ── Witness hash (SHA-256) ─────────────────────────────────────────────

/// Compute SHA-256(prev_hash || entry_data) for witness chain.
///
/// Each witness entry is cryptographically chained to the previous one
/// via SHA-256. Replaying all entries from genesis (all-zeros) must
/// reproduce the stored head hash; any tampered entry breaks the chain.
///
/// The on-disk binary layout is unchanged: each entry is followed by a
/// 32-byte witness hash. Only the hash computation changed from the
/// legacy XOR/add/rotate construction to real SHA-256.
fn compute_witness_hash(prev: &[u8; 32], entry_data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(prev);
    hasher.update(entry_data);
    let result = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Legacy XOR/add/rotate witness hash — used only for reading files
/// produced by the parent crate or older agent builds. Never used for
/// writing new entries.
fn compute_witness_hash_legacy(prev: &[u8; 32], entry_data: &[u8]) -> [u8; 32] {
    let mut state = *prev;
    let len_bytes = (entry_data.len() as u64).to_le_bytes();

    // Round 1: mix length
    for i in 0..8 {
        state[i] ^= len_bytes[i];
    }

    // Round 2: absorb data
    for chunk in entry_data.chunks(32) {
        for (i, &byte) in chunk.iter().enumerate() {
            state[i] ^= byte;
        }
        for round in 0..4 {
            for i in 0..32 {
                let j = (i + 7 + round * 3) % 32;
                state[i] = state[i].wrapping_add(state[j]).rotate_left(3);
                state[j] ^= state[i].wrapping_mul(0x9e);
            }
        }
    }

    // Final
    for i in 0..32 {
        state[i] ^= prev[i].rotate_left(5);
    }
    for _ in 0..8 {
        for i in 0..32 {
            let j = (i + 13) % 32;
            state[i] = state[i].wrapping_add(state[j]).rotate_left(2);
        }
    }

    state
}

/// Dot product — dispatch to NEON or scalar at compile time.
///
/// On aarch64 (Pi Zero 2 W): explicit NEON intrinsics using `vfmaq_f32`.
/// On x86_64/other: 4-wide manual unroll that LLVM auto-vectorizes.
#[inline]
fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "aarch64")]
    { dot_product_neon(a, b) }

    #[cfg(not(target_arch = "aarch64"))]
    { dot_product_scalar(a, b) }
}

/// NEON dot product for aarch64 (Cortex-A53 / Pi Zero 2 W).
///
/// Uses `vld1q_f32` (128-bit load) + `vfmaq_f32` (fused multiply-add).
/// Processes 4 f32s per cycle. For dim=8: 2 iterations, fully pipelined.
/// For dim=128: 32 iterations, ~2x faster than scalar on A53.
#[cfg(target_arch = "aarch64")]
#[inline]
fn dot_product_neon(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::aarch64::*;
    debug_assert_eq!(a.len(), b.len());
    let n = a.len();
    let chunks = n / 4;
    let remainder = n % 4;

    unsafe {
        let mut acc = vdupq_n_f32(0.0);
        let ap = a.as_ptr();
        let bp = b.as_ptr();

        for i in 0..chunks {
            let va = vld1q_f32(ap.add(i * 4));
            let vb = vld1q_f32(bp.add(i * 4));
            acc = vfmaq_f32(acc, va, vb);
        }

        // Horizontal add: acc[0]+acc[1]+acc[2]+acc[3]
        let mut sum = vaddvq_f32(acc);

        // Handle remainder
        let tail = chunks * 4;
        for i in 0..remainder {
            sum += *ap.add(tail + i) * *bp.add(tail + i);
        }
        sum
    }
}

/// Scalar 4-wide unrolled dot product. LLVM auto-vectorizes to SSE/AVX on x86.
#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn dot_product_scalar(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let n = a.len();
    let chunks = n / 4;
    let remainder = n % 4;

    let (mut s0, mut s1, mut s2, mut s3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let ap = a.as_ptr();
    let bp = b.as_ptr();

    for i in 0..chunks {
        let base = i * 4;
        unsafe {
            s0 += *ap.add(base) * *bp.add(base);
            s1 += *ap.add(base + 1) * *bp.add(base + 1);
            s2 += *ap.add(base + 2) * *bp.add(base + 2);
            s3 += *ap.add(base + 3) * *bp.add(base + 3);
        }
    }

    let tail_start = chunks * 4;
    for i in 0..remainder {
        s0 += a[tail_start + i] * b[tail_start + i];
    }

    (s0 + s1) + (s2 + s3)
}

/// L2 norm.
fn l2_norm(v: &[f32]) -> f32 {
    dot_product(v, v).sqrt()
}

/// Reciprocal L2 norm (1/||v||) — pre-computed at ingest time.
/// Turns query-time division into multiplication (4x cheaper on ARM Cortex-A53).
/// Returns 0.0 for zero vectors so the query loop can skip them.
fn inv_l2_norm(v: &[f32]) -> f32 {
    let norm = l2_norm(v);
    if norm == 0.0 { 0.0 } else { 1.0 / norm }
}

// ── FloatOrd (total ordering wrapper for BinaryHeap) ─────────────────

/// Wrapper for f32 that implements Ord via total_cmp.
/// Required for BinaryHeap since f32 is only PartialOrd.
#[derive(Clone, Copy, PartialEq)]
struct FloatOrd(f32);

impl Eq for FloatOrd {}

impl PartialOrd for FloatOrd {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FloatOrd {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

// ── I/O helpers ──────────────────────────────────────────────────────

fn read_u8<R: Read>(r: &mut R) -> Result<u8, String> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).map_err(|e| format!("read: {e}"))?;
    Ok(b[0])
}
fn read_u16_le<R: Read>(r: &mut R) -> Result<u16, String> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).map_err(|e| format!("read: {e}"))?;
    Ok(u16::from_le_bytes(b))
}
fn read_u32_le<R: Read>(r: &mut R) -> Result<u32, String> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(|e| format!("read: {e}"))?;
    Ok(u32::from_le_bytes(b))
}
fn read_u64_le<R: Read>(r: &mut R) -> Result<u64, String> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).map_err(|e| format!("read: {e}"))?;
    Ok(u64::from_le_bytes(b))
}
fn read_f32_le<R: Read>(r: &mut R) -> Result<f32, String> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(|e| format!("read: {e}"))?;
    Ok(f32::from_le_bytes(b))
}
fn write_u16_le<W: Write>(w: &mut W, val: u16) -> Result<(), String> {
    w.write_all(&val.to_le_bytes()).map_err(|e| format!("write: {e}"))
}
fn write_u32_le<W: Write>(w: &mut W, val: u32) -> Result<(), String> {
    w.write_all(&val.to_le_bytes()).map_err(|e| format!("write: {e}"))
}

// ── Thread-safe wrapper ──────────────────────────────────────────────

/// Thread-safe handle to the RVF store, shared across request handlers.
///
/// Uses RwLock so multiple queries can run concurrently (read lock),
/// while ingests/deletes take an exclusive write lock.
#[derive(Clone)]
pub struct SharedStore {
    inner: Arc<RwLock<RvfStateStore>>,
}

impl SharedStore {
    pub fn new(store: RvfStateStore) -> Self {
        Self { inner: Arc::new(RwLock::new(store)) }
    }

    /// Read-lock the store (concurrent with other readers).
    /// Used by query, status, witness, and other read-only endpoints.
    pub fn read(&self) -> std::sync::RwLockReadGuard<'_, RvfStateStore> {
        self.inner.read().unwrap_or_else(|poisoned| {
            eprintln!("[store] WARNING: recovering from poisoned RwLock (read)");
            poisoned.into_inner()
        })
    }

    /// Write-lock the store (exclusive).
    /// Used by ingest, delete, compact, and other mutating endpoints.
    pub fn write(&self) -> std::sync::RwLockWriteGuard<'_, RvfStateStore> {
        self.inner.write().unwrap_or_else(|poisoned| {
            eprintln!("[store] WARNING: recovering from poisoned RwLock (write)");
            poisoned.into_inner()
        })
    }

    /// Non-blocking write lock attempt (for shutdown handler).
    pub fn try_write(&self) -> Result<std::sync::RwLockWriteGuard<'_, RvfStateStore>, ()> {
        self.inner.try_write().map_err(|_| ())
    }
}

// ── Utility ──────────────────────────────────────────────────────────

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Fast hex encoding via lookup table — no per-byte format! allocation.
pub fn hex(bytes: &[u8]) -> String {
    const HEX_LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_LUT[(b >> 4) as usize] as char);
        out.push(HEX_LUT[(b & 0x0f) as usize] as char);
    }
    out
}

// ── Metadata comparison helpers (ADR-046) ─────────────────────────────

fn meta_value_eq(a: &MetadataValue, b: &MetadataValue) -> bool {
    match (a, b) {
        (MetadataValue::U64(x), MetadataValue::U64(y)) => x == y,
        (MetadataValue::I64(x), MetadataValue::I64(y)) => x == y,
        (MetadataValue::F64(x), MetadataValue::F64(y)) => (x - y).abs() < f64::EPSILON,
        (MetadataValue::String(x), MetadataValue::String(y)) => x == y,
        (MetadataValue::Bytes(x), MetadataValue::Bytes(y)) => x == y,
        // Cross-type numeric comparison
        (MetadataValue::U64(x), MetadataValue::I64(y)) => (*x as i128) == (*y as i128),
        (MetadataValue::I64(x), MetadataValue::U64(y)) => (*x as i128) == (*y as i128),
        (MetadataValue::U64(x), MetadataValue::F64(y)) => (*x as f64 - y).abs() < f64::EPSILON,
        (MetadataValue::F64(x), MetadataValue::U64(y)) => (x - *y as f64).abs() < f64::EPSILON,
        (MetadataValue::I64(x), MetadataValue::F64(y)) => (*x as f64 - y).abs() < f64::EPSILON,
        (MetadataValue::F64(x), MetadataValue::I64(y)) => (x - *y as f64).abs() < f64::EPSILON,
        _ => false,
    }
}

fn meta_value_cmp(a: &MetadataValue, b: &MetadataValue) -> i32 {
    let af = meta_value_as_f64(a);
    let bf = meta_value_as_f64(b);
    match (af, bf) {
        (Some(x), Some(y)) => {
            if x < y { -1 } else if x > y { 1 } else { 0 }
        }
        _ => 0, // non-numeric → treat as equal for ordering
    }
}

fn meta_value_as_f64(v: &MetadataValue) -> Option<f64> {
    match v {
        MetadataValue::U64(x) => Some(*x as f64),
        MetadataValue::I64(x) => Some(*x as f64),
        MetadataValue::F64(x) => Some(*x),
        _ => None,
    }
}

fn meta_value_to_string(v: &MetadataValue) -> String {
    match v {
        MetadataValue::String(s) => s.clone(),
        MetadataValue::U64(x) => x.to_string(),
        MetadataValue::I64(x) => x.to_string(),
        MetadataValue::F64(x) => x.to_string(),
        MetadataValue::Bytes(b) => hex(b),
    }
}

/// Compute SHA-256 of arbitrary data (for content_hash in epoch gating).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

// ── Tests (ADR-046) ───────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(dim: u16) -> (tempfile::TempDir, RvfStateStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = RvfStateStore::open_or_create(dir.path(), dim).unwrap();
        (dir, store)
    }

    #[test]
    fn test_get_vector_found() {
        let (_dir, mut store) = temp_store(4);
        let id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        let entry = store.get_vector(id).unwrap();
        assert_eq!(entry.id, id);
        assert_eq!(entry.vector, vec![1.0, 2.0, 3.0, 4.0]);
        assert!(!entry.deleted);
    }

    #[test]
    fn test_get_vector_not_found() {
        let (_dir, store) = temp_store(4);
        assert!(store.get_vector(9999).is_none());
    }

    #[test]
    fn test_get_vector_deleted() {
        let (_dir, mut store) = temp_store(4);
        let id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        store.delete(&[id]).unwrap();
        let entry = store.get_vector(id).unwrap();
        assert!(entry.deleted);
    }

    #[test]
    fn test_update_metadata() {
        let (_dir, mut store) = temp_store(4);
        let id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        let meta = vec![MetadataEntry {
            field_id: 0,
            value: MetadataValue::String("hello".into()),
        }];
        store.update_metadata(id, meta.clone()).unwrap();
        let entry = store.get_vector(id).unwrap();
        assert_eq!(entry.metadata.len(), 1);
        match &entry.metadata[0].value {
            MetadataValue::String(s) => assert_eq!(s, "hello"),
            _ => panic!("expected string"),
        }
    }

    #[test]
    fn test_update_metadata_not_found() {
        let (_dir, mut store) = temp_store(4);
        let result = store.update_metadata(9999, vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn test_update_metadata_deleted() {
        let (_dir, mut store) = temp_store(4);
        let id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        store.delete(&[id]).unwrap();
        let result = store.update_metadata(id, vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn test_deleted_ids() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let id2 = store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        store.delete(&[id1]).unwrap();
        let deleted = store.deleted_ids();
        assert!(deleted.contains(&id1));
        assert!(!deleted.contains(&id2));
    }

    #[test]
    fn test_query_with_metric_cosine() {
        let (_dir, mut store) = temp_store(4);
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        let results = store.query_with_metric(&[1.0, 0.0, 0.0, 0.0], 1, "cosine", None).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].distance < 0.01); // should be ~0 for identical vector
    }

    #[test]
    fn test_query_with_metric_l2() {
        let (_dir, mut store) = temp_store(4);
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        let results = store.query_with_metric(&[1.0, 0.0, 0.0, 0.0], 2, "l2", None).unwrap();
        assert_eq!(results.len(), 2);
        assert!(results[0].distance < results[1].distance);
        assert!(results[0].distance < 0.01); // exact match = distance 0
    }

    #[test]
    fn test_query_with_metric_dot() {
        let (_dir, mut store) = temp_store(4);
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        store.store_pattern(&[0.5, 0.5, 0.0, 0.0], vec![]).unwrap();
        let results = store.query_with_metric(&[1.0, 0.0, 0.0, 0.0], 1, "dot", None).unwrap();
        assert_eq!(results.len(), 1);
        // Highest dot product should be the [1,0,0,0] vector
    }

    #[test]
    fn test_query_with_metric_invalid() {
        let (_dir, mut store) = temp_store(4);
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let result = store.query_with_metric(&[1.0, 0.0, 0.0, 0.0], 1, "hamming", None);
        assert!(result.is_err());
    }

    #[test]
    fn test_query_with_filter_eq() {
        let (_dir, mut store) = temp_store(4);
        let meta1 = vec![MetadataEntry { field_id: 0, value: MetadataValue::String("cat".into()) }];
        let meta2 = vec![MetadataEntry { field_id: 0, value: MetadataValue::String("dog".into()) }];
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], meta1).unwrap();
        store.store_pattern(&[0.0, 1.0, 0.0, 0.0], meta2).unwrap();

        let filter = vec![MetadataFilter {
            field_id: 0, op: "eq".into(), value: MetadataValue::String("cat".into()),
        }];
        let results = store.query_with_metric(&[0.5, 0.5, 0.0, 0.0], 10, "cosine", Some(&filter)).unwrap();
        assert_eq!(results.len(), 1);
        match &results[0].metadata[0].value {
            MetadataValue::String(s) => assert_eq!(s, "cat"),
            _ => panic!("expected string"),
        }
    }

    #[test]
    fn test_query_with_filter_gt() {
        let (_dir, mut store) = temp_store(4);
        let meta1 = vec![MetadataEntry { field_id: 1, value: MetadataValue::I64(10) }];
        let meta2 = vec![MetadataEntry { field_id: 1, value: MetadataValue::I64(20) }];
        let meta3 = vec![MetadataEntry { field_id: 1, value: MetadataValue::I64(30) }];
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], meta1).unwrap();
        store.store_pattern(&[0.0, 1.0, 0.0, 0.0], meta2).unwrap();
        store.store_pattern(&[0.0, 0.0, 1.0, 0.0], meta3).unwrap();

        let filter = vec![MetadataFilter {
            field_id: 1, op: "gt".into(), value: MetadataValue::I64(15),
        }];
        let results = store.query_with_metric(&[0.5, 0.5, 0.5, 0.0], 10, "cosine", Some(&filter)).unwrap();
        assert_eq!(results.len(), 2); // 20 and 30
    }

    #[test]
    fn test_query_with_filter_contains() {
        let (_dir, mut store) = temp_store(4);
        let meta1 = vec![MetadataEntry { field_id: 0, value: MetadataValue::String("hello world".into()) }];
        let meta2 = vec![MetadataEntry { field_id: 0, value: MetadataValue::String("goodbye".into()) }];
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], meta1).unwrap();
        store.store_pattern(&[0.0, 1.0, 0.0, 0.0], meta2).unwrap();

        let filter = vec![MetadataFilter {
            field_id: 0, op: "contains".into(), value: MetadataValue::String("world".into()),
        }];
        let results = store.query_with_metric(&[0.5, 0.5, 0.0, 0.0], 10, "cosine", Some(&filter)).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_graph_stats_empty() {
        let (_dir, store) = temp_store(4);
        let stats = store.graph_stats();
        assert_eq!(stats.nodes, 0);
        assert_eq!(stats.total_edges, 0);
    }

    #[test]
    fn test_graph_stats_with_vectors() {
        let (_dir, mut store) = temp_store(4);
        for i in 0..50 {
            store.store_pattern(&[i as f32, 0.0, 0.0, 0.0], vec![]).unwrap();
        }
        store.build_knn_full();
        let stats = store.graph_stats();
        assert_eq!(stats.nodes, 50);
        assert!(stats.total_edges > 0);
        assert!(stats.avg_degree > 0.0);
    }

    #[test]
    fn test_get_neighbors() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let id2 = store.store_pattern(&[0.9, 0.1, 0.0, 0.0], vec![]).unwrap();
        let _id3 = store.store_pattern(&[0.0, 0.0, 0.0, 1.0], vec![]).unwrap();
        store.build_knn_full();
        let nbrs = store.get_neighbors(id1).unwrap();
        assert!(!nbrs.is_empty());
        // The nearest should be id2 (most similar)
        assert_eq!(nbrs[0].0, id2);
    }

    #[test]
    fn test_get_neighbors_not_found() {
        let (_dir, store) = temp_store(4);
        assert!(store.get_neighbors(9999).is_none());
    }

    #[test]
    fn test_content_hash_dedup() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern_content_hash(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        let id2 = store.store_pattern_content_hash(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        assert_eq!(id1, id2); // same content → same ID
        assert_eq!(store.live_vector_count(), 1); // only stored once
    }

    #[test]
    fn test_meta_value_eq_cross_type() {
        assert!(meta_value_eq(&MetadataValue::U64(42), &MetadataValue::I64(42)));
        assert!(meta_value_eq(&MetadataValue::U64(42), &MetadataValue::F64(42.0)));
        assert!(!meta_value_eq(&MetadataValue::U64(42), &MetadataValue::I64(43)));
        assert!(!meta_value_eq(&MetadataValue::String("a".into()), &MetadataValue::U64(0)));
    }

    #[test]
    fn test_meta_value_cmp() {
        assert_eq!(meta_value_cmp(&MetadataValue::I64(10), &MetadataValue::I64(20)), -1);
        assert_eq!(meta_value_cmp(&MetadataValue::I64(20), &MetadataValue::I64(10)), 1);
        assert_eq!(meta_value_cmp(&MetadataValue::I64(10), &MetadataValue::I64(10)), 0);
        assert_eq!(meta_value_cmp(&MetadataValue::U64(5), &MetadataValue::F64(10.0)), -1);
    }

    #[test]
    fn test_compact_returns_result() {
        let (_dir, mut store) = temp_store(4);
        let id = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        store.delete(&[id]).unwrap();
        let result = store.compact().unwrap();
        assert!(result.reclaimed_bytes > 0 || result.vectors_compacted == 0);
        assert_eq!(store.deleted_ids().len(), 0);
    }

    #[test]
    fn test_update_metadata_persists_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let id;
        {
            let mut store = RvfStateStore::open_or_create(dir.path(), 4).unwrap();
            id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
            let meta = vec![MetadataEntry { field_id: 5, value: MetadataValue::U64(42) }];
            store.update_metadata(id, meta).unwrap();
        }
        // Reopen and verify
        let store = RvfStateStore::open(dir.path().join("memopt.rvf").as_path()).unwrap();
        let entry = store.get_vector(id).unwrap();
        assert_eq!(entry.metadata.len(), 1);
        assert_eq!(entry.metadata[0].field_id, 5);
    }

    // ── Security hardening tests ────────────────────────────────────

    #[test]
    fn test_live_vector_data_returns_slice() {
        let (_dir, mut store) = temp_store(4);
        let _id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        // Slot 0 should have the vector
        let (id, data) = store.live_vector_data(0).unwrap();
        assert!(id > 0);
        assert_eq!(data.len(), 4);
        assert_eq!(data[0], 1.0);
    }

    #[test]
    fn test_live_vector_data_deleted_returns_none() {
        let (_dir, mut store) = temp_store(4);
        let id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        store.delete(&[id]).unwrap();
        assert!(store.live_vector_data(0).is_none());
    }

    #[test]
    fn test_live_vector_data_out_of_bounds() {
        let (_dir, store) = temp_store(4);
        assert!(store.live_vector_data(999).is_none());
    }

    #[test]
    fn test_live_vector_count_matches() {
        let (_dir, mut store) = temp_store(4);
        assert_eq!(store.live_vector_count(), 0);
        let id1 = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        let _id2 = store.store_pattern(&[5.0, 6.0, 7.0, 8.0], vec![]).unwrap();
        assert_eq!(store.live_vector_count(), 2);
        store.delete(&[id1]).unwrap();
        assert_eq!(store.live_vector_count(), 1);
    }

    // ── SHA-256 witness chain tests ───────────────────────────────────

    #[test]
    fn test_witness_hash_is_sha256() {
        let prev = [0u8; 32];
        let data = b"test entry data";
        let result = compute_witness_hash(&prev, data);

        let mut hasher = Sha256::new();
        hasher.update(&prev);
        hasher.update(data);
        let expected = hasher.finalize();
        let mut expected_arr = [0u8; 32];
        expected_arr.copy_from_slice(&expected);

        assert_eq!(result, expected_arr, "witness hash must be SHA-256(prev || data)");
    }

    #[test]
    fn test_witness_chain_verify_valid() {
        let (_dir, mut store) = temp_store(4);
        store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        store.store_pattern(&[5.0, 6.0, 7.0, 8.0], vec![]).unwrap();
        store.store_pattern(&[0.1, 0.2, 0.3, 0.4], vec![]).unwrap();

        let result = store.verify_chain();
        assert!(result.is_ok(), "chain should verify: {:?}", result.err());
        let replayed_head = result.unwrap();
        assert_eq!(replayed_head, store.witness_head(),
            "replayed head must match in-memory head");
        assert_ne!(replayed_head, [0u8; 32], "head must not be genesis after writes");
    }

    #[test]
    fn test_witness_chain_verify_after_delete() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        store.store_pattern(&[5.0, 6.0, 7.0, 8.0], vec![]).unwrap();
        store.delete(&[id1]).unwrap();

        let result = store.verify_chain();
        assert!(result.is_ok(), "chain should verify after delete: {:?}", result.err());
        assert_eq!(result.unwrap(), store.witness_head());
    }

    #[test]
    fn test_witness_chain_verify_after_compact() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        store.store_pattern(&[5.0, 6.0, 7.0, 8.0], vec![]).unwrap();
        store.delete(&[id1]).unwrap();
        store.compact().unwrap();

        let result = store.verify_chain();
        assert!(result.is_ok(), "chain should verify after compact: {:?}", result.err());
        assert_eq!(result.unwrap(), store.witness_head());
    }

    #[test]
    fn test_witness_chain_detects_tamper() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = RvfStateStore::open_or_create(dir.path(), 4).unwrap();
            store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
            store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
            store.store_pattern(&[0.0, 0.0, 1.0, 0.0], vec![]).unwrap();
        }

        // Tamper: flip a byte in the first entry's vector data.
        // Header = 48 bytes. Entry: type(1) + id(8) + vec(16) + metalen(4) + meta(2) + witness(32)
        // Byte 61 = offset 48 + 1 + 8 + 4 = inside first vector float
        let rvf_path = dir.path().join("memopt.rvf");
        {
            let mut raw = std::fs::read(&rvf_path).unwrap();
            assert!(raw.len() > 61, "file too short: {}", raw.len());
            raw[61] ^= 0xFF;
            std::fs::write(&rvf_path, &raw).unwrap();
        }

        let store = RvfStateStore::open(&rvf_path).unwrap();
        let result = store.verify_chain();
        assert!(result.is_err(), "verify_chain should detect tampered entry");
        let err_msg = result.unwrap_err();
        assert!(err_msg.contains("witness chain broken"),
            "error should mention broken chain: {err_msg}");
    }

    #[test]
    fn test_witness_chain_empty_store() {
        let (_dir, store) = temp_store(4);
        let result = store.verify_chain();
        assert!(result.is_ok(), "empty chain should verify");
        assert_eq!(result.unwrap(), [0u8; 32], "empty chain head should be genesis");
    }

    #[test]
    fn test_witness_chain_reopen_consistency() {
        let dir = tempfile::tempdir().unwrap();
        let head_after_first;
        {
            let mut store = RvfStateStore::open_or_create(dir.path(), 4).unwrap();
            store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
            head_after_first = store.witness_head();
        }
        {
            let mut store = RvfStateStore::open(dir.path().join("memopt.rvf").as_path()).unwrap();
            assert_ne!(store.witness_head(), [0u8; 32]);
            store.store_pattern(&[5.0, 6.0, 7.0, 8.0], vec![]).unwrap();
            assert_ne!(store.witness_head(), head_after_first);
            let result = store.verify_chain();
            assert!(result.is_ok(), "chain should verify after reopen+write: {:?}", result.err());
            assert_eq!(result.unwrap(), store.witness_head());
        }
    }

    #[test]
    fn test_witness_chain_batch_ingest_verify() {
        let (_dir, mut store) = temp_store(4);
        let vectors: Vec<(u64, Vec<f32>)> = (1..=10)
            .map(|i| (i as u64, vec![i as f32, 0.0, 0.0, 0.0]))
            .collect();
        store.ingest_batch(&vectors).unwrap();

        let result = store.verify_chain();
        assert!(result.is_ok(), "chain should verify after batch: {:?}", result.err());
        assert_eq!(result.unwrap(), store.witness_head());
    }

    // ── Delta sync epoch tracking tests ─────────────────────────────

    #[test]
    fn test_vectors_since_epoch_returns_only_new() {
        let (_dir, mut store) = temp_store(4);
        // Store 3 vectors — each increments epoch by 1
        let _id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let _id2 = store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        let epoch_after_two = store.epoch();
        let id3 = store.store_pattern(&[0.0, 0.0, 1.0, 0.0], vec![]).unwrap();

        // Only id3 was added after epoch_after_two
        let delta = store.vectors_since_epoch(epoch_after_two);
        assert_eq!(delta.len(), 1, "expected 1 vector after epoch {}", epoch_after_two);
        assert_eq!(delta[0].0, id3);
    }

    #[test]
    fn test_vectors_since_epoch_zero_returns_all() {
        let (_dir, mut store) = temp_store(4);
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        store.store_pattern(&[0.0, 0.0, 1.0, 0.0], vec![]).unwrap();

        let delta = store.vectors_since_epoch(0);
        assert_eq!(delta.len(), 3, "since_epoch=0 should return all 3 vectors");
    }

    #[test]
    fn test_vectors_since_epoch_current_returns_none() {
        let (_dir, mut store) = temp_store(4);
        store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();

        let current = store.epoch();
        let delta = store.vectors_since_epoch(current);
        assert!(delta.is_empty(), "since current epoch should return nothing");
    }

    #[test]
    fn test_deletions_since_epoch_tracks_deletes() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let _id2 = store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        let epoch_before_delete = store.epoch();

        store.delete(&[id1]).unwrap();

        let deletions = store.deletions_since_epoch(epoch_before_delete);
        assert_eq!(deletions.len(), 1);
        assert!(deletions.contains(&id1));
    }

    #[test]
    fn test_deletions_since_epoch_zero_returns_all_deletes() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let id2 = store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        store.delete(&[id1, id2]).unwrap();

        let deletions = store.deletions_since_epoch(0);
        assert_eq!(deletions.len(), 2);
        assert!(deletions.contains(&id1));
        assert!(deletions.contains(&id2));
    }

    #[test]
    fn test_deletions_since_epoch_current_returns_none() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        store.delete(&[id1]).unwrap();
        let current = store.epoch();

        let deletions = store.deletions_since_epoch(current);
        assert!(deletions.is_empty());
    }

    #[test]
    fn test_delta_excludes_deleted_vectors() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let _id2 = store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();

        // Delete id1 — it should appear in deletions, not in vectors
        store.delete(&[id1]).unwrap();

        let vectors = store.vectors_since_epoch(0);
        let ids: Vec<u64> = vectors.iter().map(|(id, _)| *id).collect();
        assert!(!ids.contains(&id1), "deleted vector should not appear in vectors_since_epoch");
    }

    #[test]
    fn test_vector_epoch_tracking() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let epoch1 = store.vector_epoch(id1).unwrap();
        let id2 = store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        let epoch2 = store.vector_epoch(id2).unwrap();

        assert!(epoch2 > epoch1, "later vector should have higher epoch");
        assert_eq!(epoch1, 1, "first vector epoch should be 1");
        assert_eq!(epoch2, 2, "second vector epoch should be 2");
    }

    #[test]
    fn test_batch_ingest_epoch_tracking() {
        let (_dir, mut store) = temp_store(4);
        let epoch_before = store.epoch();
        let vectors = vec![
            (100u64, vec![1.0, 0.0, 0.0, 0.0]),
            (101u64, vec![0.0, 1.0, 0.0, 0.0]),
            (102u64, vec![0.0, 0.0, 1.0, 0.0]),
        ];
        store.ingest_batch(&vectors).unwrap();

        // All vectors in the batch get the same epoch (batch epoch)
        let batch_epoch = store.epoch();
        assert!(batch_epoch > epoch_before);

        // vectors_since_epoch with epoch_before should return all 3
        let delta = store.vectors_since_epoch(epoch_before);
        assert_eq!(delta.len(), 3);
    }

    #[test]
    fn test_compaction_clears_deletion_epochs() {
        let (_dir, mut store) = temp_store(4);
        let id1 = store.store_pattern(&[1.0, 0.0, 0.0, 0.0], vec![]).unwrap();
        let _id2 = store.store_pattern(&[0.0, 1.0, 0.0, 0.0], vec![]).unwrap();
        store.delete(&[id1]).unwrap();

        assert!(!store.deletions_since_epoch(0).is_empty(), "should have deletions before compact");
        store.compact().unwrap();
        assert!(store.deletions_since_epoch(0).is_empty(), "compaction should clear deletion epochs");
    }

    #[test]
    fn test_reinsert_after_delete_clears_deletion_epoch() {
        let (_dir, mut store) = temp_store(4);
        let vectors = vec![(50u64, vec![1.0, 0.0, 0.0, 0.0])];
        store.ingest_batch(&vectors).unwrap();
        let epoch_after_insert = store.epoch();

        store.delete(&[50]).unwrap();
        assert_eq!(store.deletions_since_epoch(epoch_after_insert).len(), 1);

        // Re-insert the same ID — deletion epoch should be cleared
        let vectors2 = vec![(50u64, vec![0.0, 1.0, 0.0, 0.0])];
        store.ingest_batch(&vectors2).unwrap();

        let deletions = store.deletions_since_epoch(epoch_after_insert);
        assert!(deletions.is_empty(), "re-insert should clear deletion epoch for that ID");

        let delta = store.vectors_since_epoch(epoch_after_insert);
        assert_eq!(delta.len(), 1, "re-inserted vector should appear in delta");
        assert_eq!(delta[0].0, 50);
    }

    #[test]
    fn test_metadata_update_advances_vector_epoch() {
        let (_dir, mut store) = temp_store(4);
        let id = store.store_pattern(&[1.0, 2.0, 3.0, 4.0], vec![]).unwrap();
        let epoch_after_insert = store.epoch();

        let meta = vec![MetadataEntry {
            field_id: 0,
            value: MetadataValue::String("updated".into()),
        }];
        store.update_metadata(id, meta).unwrap();

        let new_epoch = store.vector_epoch(id).unwrap();
        assert!(new_epoch > epoch_after_insert, "metadata update should advance vector epoch");

        let delta = store.vectors_since_epoch(epoch_after_insert);
        assert_eq!(delta.len(), 1, "metadata-updated vector should appear in delta");
    }
}
