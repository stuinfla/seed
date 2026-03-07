//! Formal verification layer for proof-gated vector operations (ADR-049).
//!
//! Integrates `ruvector-verified` behind the `verified-proofs` feature flag.
//! When enabled, every store mutation requires a machine-checked proof term
//! from the `lean-agentic` type kernel. When disabled, this module provides
//! transparent no-op stubs with zero overhead.
//!
//! Architecture:
//!   seccomp  → what *instructions* can run      (OS level)
//!   lean-agentic → what *state transitions* are legal (logic level)
//!   Ed25519  → who performed the operation       (identity level)

use std::sync::atomic::{AtomicU64, Ordering};

// ── Proof statistics (always available, zero-cost when feature off) ──

/// Global proof statistics. Thread-safe via atomics.
pub struct ProofStats {
    pub proofs_constructed: AtomicU64,
    pub proofs_verified: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub total_reduction_steps: AtomicU64,
    pub verification_errors: AtomicU64,
}

impl ProofStats {
    pub const fn new() -> Self {
        Self {
            proofs_constructed: AtomicU64::new(0),
            proofs_verified: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            total_reduction_steps: AtomicU64::new(0),
            verification_errors: AtomicU64::new(0),
        }
    }

    pub fn snapshot(&self) -> ProofStatsSnapshot {
        ProofStatsSnapshot {
            proofs_constructed: self.proofs_constructed.load(Ordering::Relaxed),
            proofs_verified: self.proofs_verified.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            total_reduction_steps: self.total_reduction_steps.load(Ordering::Relaxed),
            verification_errors: self.verification_errors.load(Ordering::Relaxed),
        }
    }
}

/// Immutable snapshot of proof stats for JSON serialization.
#[derive(Debug, Clone)]
pub struct ProofStatsSnapshot {
    pub proofs_constructed: u64,
    pub proofs_verified: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub total_reduction_steps: u64,
    pub verification_errors: u64,
}

impl ProofStatsSnapshot {
    pub fn cache_hit_rate_bps(&self) -> u64 {
        let total = self.cache_hits + self.cache_misses;
        if total == 0 { return 0; }
        (self.cache_hits * 10_000) / total
    }
}

/// Global proof stats instance.
pub static PROOF_STATS: ProofStats = ProofStats::new();

// ── Proof ID (opaque handle) ────────────────────────────────────────

/// Opaque proof identifier. Only the verification layer can construct one.
/// Store mutation functions require this as a parameter — no proof = no mutation.
#[derive(Debug, Clone, Copy)]
pub struct ProofId(#[allow(dead_code)] u64);

impl ProofId {
    #[allow(dead_code)] // Used by tests and the verified-proofs feature path
    pub fn value(&self) -> u64 { self.0 }
}

// ── Witness type constant (extends existing 0x01=PROVENANCE, 0x02=COMPUTATION) ──

/// Witness chain entry type for formal proof attestations.
pub const WITNESS_TYPE_FORMAL_PROOF: u8 = 0x0E;

// ── ProofAttestation (82 bytes, recorded in witness chain) ──────────

/// 82-byte attestation structure for the witness chain.
/// Layout: proof_term_hash(32) + env_hash(32) + timestamp_ns(8) + reduction_steps(4) + cache_hit_rate_bps(2) + witness_type(1) + version(1) + flags(2) = 82 bytes
#[derive(Debug, Clone)]
pub struct ProofAttestation {
    pub proof_term_hash: [u8; 32],
    pub environment_hash: [u8; 32],
    pub verification_timestamp_ns: u64,
    pub reduction_steps: u32,
    pub cache_hit_rate_bps: u16,
    pub version: u8,
    pub flags: u16,
}

impl ProofAttestation {
    /// Serialize to exactly 82 bytes for the witness chain WITNESS_SEG.
    pub fn to_bytes(&self) -> [u8; 82] {
        let mut buf = [0u8; 82];
        buf[0..32].copy_from_slice(&self.proof_term_hash);
        buf[32..64].copy_from_slice(&self.environment_hash);
        buf[64..72].copy_from_slice(&self.verification_timestamp_ns.to_le_bytes());
        buf[72..76].copy_from_slice(&self.reduction_steps.to_le_bytes());
        buf[76..78].copy_from_slice(&self.cache_hit_rate_bps.to_le_bytes());
        buf[78] = WITNESS_TYPE_FORMAL_PROOF;
        buf[79] = self.version;
        buf[80..82].copy_from_slice(&self.flags.to_le_bytes());
        buf
    }

    /// Deserialize from 82-byte witness chain segment.
    #[allow(dead_code)] // Used by WASM verifier (Tier 7) and tests
    pub fn from_bytes(buf: &[u8; 82]) -> Self {
        let mut proof_term_hash = [0u8; 32];
        let mut environment_hash = [0u8; 32];
        proof_term_hash.copy_from_slice(&buf[0..32]);
        environment_hash.copy_from_slice(&buf[32..64]);
        Self {
            proof_term_hash,
            environment_hash,
            verification_timestamp_ns: u64::from_le_bytes(buf[64..72].try_into().unwrap()),
            reduction_steps: u32::from_le_bytes(buf[72..76].try_into().unwrap()),
            cache_hit_rate_bps: u16::from_le_bytes(buf[76..78].try_into().unwrap()),
            version: buf[79],
            flags: u16::from_le_bytes(buf[80..82].try_into().unwrap()),
        }
    }
}

// ══════════════════════════════════════════════════════════════════════
// Feature-gated implementation: real proofs via ruvector-verified
// ══════════════════════════════════════════════════════════════════════

#[cfg(feature = "verified-proofs")]
mod real {
    use super::*;
    use ruvector_verified::{ProofEnvironment, VerifiedOp};
    use sha2::{Sha256, Digest};
    use std::cell::RefCell;
    use std::time::{SystemTime, UNIX_EPOCH};

    thread_local! {
        /// Thread-local proof environment. Each thread gets its own instance
        /// to avoid contention. The lean-agentic kernel is pure computation
        /// with hash-consed terms — no shared mutable state.
        static ENV: RefCell<ProofEnvironment> = RefCell::new(ProofEnvironment::new());
    }

    /// Verify that a vector's dimension matches the store's expected dimension.
    /// Returns a ProofId that must be passed to the store mutation function.
    /// Returns Err if the dimensions do not match (proof cannot be constructed).
    pub fn verified_dim_check(
        store_dim: u32,
        vector: &[f32],
    ) -> Result<(ProofId, ProofAttestation), String> {
        let vec_dim = vector.len() as u32;

        ENV.with(|env_cell| {
            let mut env = env_cell.borrow_mut();

            let result = ruvector_verified::verified_dim_check(&mut env, store_dim, vec_dim);
            match result {
                Ok(op) => {
                    let proof_id = op.proof_id();
                    let steps = env.reduction_steps();
                    let (hits, misses) = env.cache_stats();

                    // Update global stats
                    PROOF_STATS.proofs_constructed.fetch_add(1, Ordering::Relaxed);
                    PROOF_STATS.proofs_verified.fetch_add(1, Ordering::Relaxed);
                    PROOF_STATS.cache_hits.fetch_add(hits as u64, Ordering::Relaxed);
                    PROOF_STATS.cache_misses.fetch_add(misses as u64, Ordering::Relaxed);
                    PROOF_STATS.total_reduction_steps.fetch_add(steps as u64, Ordering::Relaxed);

                    // Build attestation
                    let attestation = build_attestation(&env, proof_id, steps, hits, misses);

                    Ok((ProofId(proof_id), attestation))
                }
                Err(e) => {
                    PROOF_STATS.verification_errors.fetch_add(1, Ordering::Relaxed);
                    Err(format!("formal verification failed: {e}"))
                }
            }
        })
    }

    /// Verify a batch of vectors against a store dimension.
    /// Returns a single ProofId covering the entire batch.
    pub fn verified_batch_dim_check(
        store_dim: u32,
        vectors: &[(u64, Vec<f32>)],
    ) -> Result<(ProofId, ProofAttestation), String> {
        ENV.with(|env_cell| {
            let mut env = env_cell.borrow_mut();

            let dims: Vec<u32> = vectors.iter().map(|(_, v)| v.len() as u32).collect();
            let result = ruvector_verified::verify_batch_dimensions(&mut env, store_dim, &dims);
            match result {
                Ok(op) => {
                    let proof_id = op.proof_id();
                    let steps = env.reduction_steps();
                    let (hits, misses) = env.cache_stats();

                    PROOF_STATS.proofs_constructed.fetch_add(1, Ordering::Relaxed);
                    PROOF_STATS.proofs_verified.fetch_add(1, Ordering::Relaxed);
                    PROOF_STATS.cache_hits.fetch_add(hits as u64, Ordering::Relaxed);
                    PROOF_STATS.cache_misses.fetch_add(misses as u64, Ordering::Relaxed);
                    PROOF_STATS.total_reduction_steps.fetch_add(steps as u64, Ordering::Relaxed);

                    let attestation = build_attestation(&env, proof_id, steps, hits, misses);
                    Ok((ProofId(proof_id), attestation))
                }
                Err(e) => {
                    PROOF_STATS.verification_errors.fetch_add(1, Ordering::Relaxed);
                    Err(format!("batch formal verification failed: {e}"))
                }
            }
        })
    }

    /// Create a ProofAttestation from the current environment state.
    fn build_attestation(
        env: &ProofEnvironment,
        proof_id: u64,
        steps: u32,
        hits: u32,
        misses: u32,
    ) -> ProofAttestation {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;

        // Hash the proof term ID for the attestation
        let mut hasher = Sha256::new();
        hasher.update(proof_id.to_le_bytes());
        let proof_hash = hasher.finalize();
        let mut proof_term_hash = [0u8; 32];
        proof_term_hash.copy_from_slice(&proof_hash);

        // Hash the environment state
        let mut env_hasher = Sha256::new();
        env_hasher.update(env.term_count().to_le_bytes());
        env_hasher.update(steps.to_le_bytes());
        let env_hash = env_hasher.finalize();
        let mut environment_hash = [0u8; 32];
        environment_hash.copy_from_slice(&env_hash);

        let total = hits + misses;
        let cache_hit_rate_bps = if total > 0 {
            ((hits as u64 * 10_000) / total as u64) as u16
        } else {
            0
        };

        ProofAttestation {
            proof_term_hash,
            environment_hash,
            verification_timestamp_ns: now_ns,
            reduction_steps: steps,
            cache_hit_rate_bps,
            version: 1,
            flags: 0,
        }
    }
}

// ══════════════════════════════════════════════════════════════════════
// Fallback implementation: no-op stubs when feature is disabled
// ══════════════════════════════════════════════════════════════════════

#[cfg(not(feature = "verified-proofs"))]
mod stub {
    use super::*;
    use sha2::{Sha256, Digest};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Stub: always succeeds with a deterministic proof ID (SHA-256 of dimension + vector length).
    /// The runtime dimension check still runs — the stub just doesn't produce a formal proof.
    pub fn verified_dim_check(
        store_dim: u32,
        vector: &[f32],
    ) -> Result<(ProofId, ProofAttestation), String> {
        let vec_dim = vector.len() as u32;
        if vec_dim != store_dim {
            return Err(format!(
                "dimension mismatch: expected {}, got {} (stub verifier)",
                store_dim, vec_dim
            ));
        }

        PROOF_STATS.proofs_constructed.fetch_add(1, Ordering::Relaxed);
        PROOF_STATS.proofs_verified.fetch_add(1, Ordering::Relaxed);

        let proof_id = deterministic_proof_id(store_dim, vec_dim);
        let attestation = stub_attestation(proof_id);
        Ok((ProofId(proof_id), attestation))
    }

    /// Stub: batch dimension check — still validates dimensions, no formal proof.
    pub fn verified_batch_dim_check(
        store_dim: u32,
        vectors: &[(u64, Vec<f32>)],
    ) -> Result<(ProofId, ProofAttestation), String> {
        for (id, v) in vectors {
            let vec_dim = v.len() as u32;
            if vec_dim != store_dim {
                return Err(format!(
                    "dimension mismatch for vector {}: expected {}, got {} (stub verifier)",
                    id, store_dim, vec_dim
                ));
            }
        }

        PROOF_STATS.proofs_constructed.fetch_add(1, Ordering::Relaxed);
        PROOF_STATS.proofs_verified.fetch_add(1, Ordering::Relaxed);

        let proof_id = deterministic_proof_id(store_dim, vectors.len() as u32);
        let attestation = stub_attestation(proof_id);
        Ok((ProofId(proof_id), attestation))
    }

    fn deterministic_proof_id(a: u32, b: u32) -> u64 {
        let mut hasher = Sha256::new();
        hasher.update(a.to_le_bytes());
        hasher.update(b.to_le_bytes());
        let hash = hasher.finalize();
        u64::from_le_bytes(hash[0..8].try_into().unwrap())
    }

    fn stub_attestation(proof_id: u64) -> ProofAttestation {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;

        let mut hasher = Sha256::new();
        hasher.update(proof_id.to_le_bytes());
        let hash = hasher.finalize();
        let mut proof_term_hash = [0u8; 32];
        proof_term_hash.copy_from_slice(&hash);

        ProofAttestation {
            proof_term_hash,
            environment_hash: [0u8; 32], // stub: no environment
            verification_timestamp_ns: now_ns,
            reduction_steps: 0,           // stub: no reductions
            cache_hit_rate_bps: 0,
            version: 0,                   // version 0 = stub
            flags: 0x0001,                // bit 0 = stub mode
        }
    }
}

// ── Public API (delegates to real or stub) ──────────────────────────

/// Formally verify that a vector's dimension matches the store dimension.
/// Returns a ProofId (required for store mutation) and a ProofAttestation
/// (recorded in the witness chain).
///
/// When `verified-proofs` feature is enabled: uses lean-agentic dependent
/// type kernel for machine-checked proof. When disabled: runtime dimension
/// check with deterministic stub attestation.
pub fn verified_dim_check(
    store_dim: u32,
    vector: &[f32],
) -> Result<(ProofId, ProofAttestation), String> {
    #[cfg(feature = "verified-proofs")]
    { real::verified_dim_check(store_dim, vector) }
    #[cfg(not(feature = "verified-proofs"))]
    { stub::verified_dim_check(store_dim, vector) }
}

/// Formally verify that all vectors in a batch match the store dimension.
pub fn verified_batch_dim_check(
    store_dim: u32,
    vectors: &[(u64, Vec<f32>)],
) -> Result<(ProofId, ProofAttestation), String> {
    #[cfg(feature = "verified-proofs")]
    { real::verified_batch_dim_check(store_dim, vectors) }
    #[cfg(not(feature = "verified-proofs"))]
    { stub::verified_batch_dim_check(store_dim, vectors) }
}

/// Returns true if the `verified-proofs` feature is compiled in.
pub fn is_feature_enabled() -> bool {
    cfg!(feature = "verified-proofs")
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_attestation_round_trip() {
        let att = ProofAttestation {
            proof_term_hash: [0xAA; 32],
            environment_hash: [0xBB; 32],
            verification_timestamp_ns: 1234567890123456789,
            reduction_steps: 42,
            cache_hit_rate_bps: 9500,
            version: 1,
            flags: 0x0003,
        };
        let bytes = att.to_bytes();
        assert_eq!(bytes.len(), 82);
        let restored = ProofAttestation::from_bytes(&bytes);
        assert_eq!(restored.proof_term_hash, [0xAA; 32]);
        assert_eq!(restored.environment_hash, [0xBB; 32]);
        assert_eq!(restored.verification_timestamp_ns, 1234567890123456789);
        assert_eq!(restored.reduction_steps, 42);
        assert_eq!(restored.cache_hit_rate_bps, 9500);
        assert_eq!(restored.version, 1);
        assert_eq!(restored.flags, 0x0003);
    }

    #[test]
    fn test_attestation_size() {
        let att = ProofAttestation {
            proof_term_hash: [0; 32],
            environment_hash: [0; 32],
            verification_timestamp_ns: 0,
            reduction_steps: 0,
            cache_hit_rate_bps: 0,
            version: 0,
            flags: 0,
        };
        assert_eq!(att.to_bytes().len(), 82, "attestation must be exactly 82 bytes");
    }

    #[test]
    fn test_dim_check_matching() {
        let vector = vec![1.0f32, 2.0, 3.0, 4.0];
        let result = verified_dim_check(4, &vector);
        assert!(result.is_ok(), "matching dimensions should produce a proof");
        let (proof_id, attestation) = result.unwrap();
        assert_ne!(proof_id.value(), 0);
        assert_ne!(attestation.verification_timestamp_ns, 0);
    }

    #[test]
    fn test_dim_check_mismatch() {
        let vector = vec![1.0f32, 2.0, 3.0];
        let result = verified_dim_check(4, &vector);
        assert!(result.is_err(), "mismatched dimensions should fail");
    }

    #[test]
    fn test_batch_dim_check() {
        let vectors = vec![
            (1, vec![1.0f32, 2.0, 3.0, 4.0]),
            (2, vec![5.0, 6.0, 7.0, 8.0]),
        ];
        let result = verified_batch_dim_check(4, &vectors);
        assert!(result.is_ok());
    }

    #[test]
    fn test_batch_dim_check_mismatch() {
        let vectors = vec![
            (1, vec![1.0f32, 2.0, 3.0, 4.0]),
            (2, vec![5.0, 6.0, 7.0]),  // wrong dimension
        ];
        let result = verified_batch_dim_check(4, &vectors);
        assert!(result.is_err());
    }

    #[test]
    fn test_proof_stats() {
        let before = PROOF_STATS.snapshot();
        let _ = verified_dim_check(2, &[1.0, 2.0]);
        let after = PROOF_STATS.snapshot();
        assert!(after.proofs_constructed > before.proofs_constructed);
    }

    #[test]
    fn test_witness_type_constant() {
        assert_eq!(WITNESS_TYPE_FORMAL_PROOF, 0x0E);
    }

    #[test]
    fn test_feature_flag() {
        // In default test builds without the feature, this should be false
        #[cfg(not(feature = "verified-proofs"))]
        assert!(!is_feature_enabled());
        #[cfg(feature = "verified-proofs")]
        assert!(is_feature_enabled());
    }
}
