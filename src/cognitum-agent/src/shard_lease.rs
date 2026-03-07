//! Ed25519-signed shard lease tokens (ADR-040).
//!
//! Shard leases prevent split-brain during multi-seed clustering.
//! Only the lease holder may write to a shard. The lease has a TTL
//! and is signed with Ed25519 using the `ring` crate (already a dep).
//!
//! The lease payload is: shard_id || device_id || expires_at (as bytes).
//! The signature covers this payload, ensuring tamper-proof ownership.

use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// ── Types ────────────────────────────────────────────────────────────

/// A signed shard lease token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardLease {
    /// The shard this lease covers.
    pub shard_id: u64,
    /// The device_id of the lease holder.
    pub device_id: String,
    /// Expiration timestamp (seconds since epoch).
    pub expires_at: u64,
    /// Ed25519 signature over (shard_id || device_id || expires_at).
    /// Hex-encoded 64-byte signature.
    pub signature: String,
}

impl ShardLease {
    /// Check if this lease has expired.
    pub fn is_expired(&self) -> bool {
        crate::rvf_bridge::now_secs() >= self.expires_at
    }

    /// Check if this lease is valid (not expired and signature correct).
    pub fn is_valid(&self, public_key: &[u8]) -> bool {
        !self.is_expired() && verify_lease(self, public_key)
    }
}

/// Summary of active shard leases.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseStatus {
    pub active_leases: Vec<ShardLease>,
    pub expired_count: usize,
}

// ── Lease payload construction ───────────────────────────────────────

/// Build the canonical payload bytes for signing/verification.
fn lease_payload(shard_id: u64, device_id: &str, expires_at: u64) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8 + device_id.len() + 8);
    payload.extend_from_slice(&shard_id.to_le_bytes());
    payload.extend_from_slice(device_id.as_bytes());
    payload.extend_from_slice(&expires_at.to_le_bytes());
    payload
}

// ── Issue a lease ────────────────────────────────────────────────────

/// Issue a new shard lease signed with the given Ed25519 key pair.
///
/// `shard_id`: The shard to lease.
/// `device_id`: The device claiming the lease.
/// `ttl_secs`: How long the lease is valid.
/// `key_pair`: Ed25519 key pair for signing.
pub fn issue_lease(
    shard_id: u64,
    device_id: &str,
    ttl_secs: u64,
    key_pair: &Ed25519KeyPair,
) -> ShardLease {
    let expires_at = crate::rvf_bridge::now_secs() + ttl_secs;
    let payload = lease_payload(shard_id, device_id, expires_at);
    let sig = key_pair.sign(&payload);
    let sig_hex = crate::rvf_bridge::hex(sig.as_ref());

    ShardLease {
        shard_id,
        device_id: device_id.to_string(),
        expires_at,
        signature: sig_hex,
    }
}

// ── Verify a lease ───────────────────────────────────────────────────

/// Verify the Ed25519 signature on a shard lease.
///
/// `lease`: The lease to verify.
/// `public_key`: The 32-byte Ed25519 public key of the issuer.
pub fn verify_lease(lease: &ShardLease, public_key: &[u8]) -> bool {
    let payload = lease_payload(lease.shard_id, &lease.device_id, lease.expires_at);
    let sig_bytes = match hex_decode(&lease.signature) {
        Some(b) => b,
        None => return false,
    };

    signature::UnparsedPublicKey::new(&signature::ED25519, public_key)
        .verify(&payload, &sig_bytes)
        .is_ok()
}

// ── Key generation helper ────────────────────────────────────────────

/// Generate an Ed25519 key pair from a seed (deterministic for testing).
///
/// In production, the key pair comes from the device's Ed25519 private key.
/// This helper generates from a seed for tests and virtual mode.
///
/// Uses `ring::signature::Ed25519KeyPair::from_seed_unchecked` which accepts
/// a raw 32-byte seed directly, avoiding PKCS#8 DER encoding complexity.
pub fn generate_keypair_from_seed(seed_bytes: &[u8]) -> Result<Ed25519KeyPair, String> {
    // Hash the seed to get exactly 32 bytes for Ed25519
    let mut hasher = Sha256::new();
    hasher.update(seed_bytes);
    let hash = hasher.finalize();
    let seed = &hash[..32];

    Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|e| format!("failed to create Ed25519 key pair: {e}"))
}

/// Decode hex string to bytes.
fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 { return None; }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        match u8::from_str_radix(&hex[i..i + 2], 16) {
            Ok(b) => bytes.push(b),
            Err(_) => return None,
        }
    }
    Some(bytes)
}

/// Extract the public key bytes from an Ed25519KeyPair.
pub fn public_key_bytes(key_pair: &Ed25519KeyPair) -> Vec<u8> {
    key_pair.public_key().as_ref().to_vec()
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn test_keypair() -> Ed25519KeyPair {
        generate_keypair_from_seed(b"test-seed-for-shard-lease-unit-tests").unwrap()
    }

    #[test]
    fn test_issue_and_verify_lease() {
        let kp = test_keypair();
        let pub_key = public_key_bytes(&kp);

        let lease = issue_lease(1, "device-a", 3600, &kp);
        assert_eq!(lease.shard_id, 1);
        assert_eq!(lease.device_id, "device-a");
        assert!(!lease.is_expired());
        assert!(verify_lease(&lease, &pub_key));
    }

    #[test]
    fn test_lease_wrong_key_fails() {
        let kp = test_keypair();
        let other_kp = generate_keypair_from_seed(b"different-seed-for-testing").unwrap();
        let other_pub = public_key_bytes(&other_kp);

        let lease = issue_lease(1, "device-a", 3600, &kp);
        // Verify with wrong key should fail
        assert!(!verify_lease(&lease, &other_pub));
    }

    #[test]
    fn test_lease_tampered_device_id_fails() {
        let kp = test_keypair();
        let pub_key = public_key_bytes(&kp);

        let mut lease = issue_lease(1, "device-a", 3600, &kp);
        // Tamper with device_id
        lease.device_id = "device-b".to_string();
        assert!(!verify_lease(&lease, &pub_key));
    }

    #[test]
    fn test_lease_tampered_shard_id_fails() {
        let kp = test_keypair();
        let pub_key = public_key_bytes(&kp);

        let mut lease = issue_lease(1, "device-a", 3600, &kp);
        // Tamper with shard_id
        lease.shard_id = 999;
        assert!(!verify_lease(&lease, &pub_key));
    }

    #[test]
    fn test_lease_tampered_expiry_fails() {
        let kp = test_keypair();
        let pub_key = public_key_bytes(&kp);

        let mut lease = issue_lease(1, "device-a", 3600, &kp);
        // Tamper with expiry
        lease.expires_at += 1;
        assert!(!verify_lease(&lease, &pub_key));
    }

    #[test]
    fn test_expired_lease() {
        let kp = test_keypair();
        let pub_key = public_key_bytes(&kp);

        // Issue with TTL=0 (already expired)
        let lease = issue_lease(1, "device-a", 0, &kp);
        assert!(lease.is_expired());
        // Signature is still valid...
        assert!(verify_lease(&lease, &pub_key));
        // ...but is_valid checks both
        assert!(!lease.is_valid(&pub_key));
    }

    #[test]
    fn test_lease_serde_roundtrip() {
        let kp = test_keypair();
        let lease = issue_lease(42, "test-device", 7200, &kp);

        let json = serde_json::to_string(&lease).unwrap();
        let parsed: ShardLease = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.shard_id, 42);
        assert_eq!(parsed.device_id, "test-device");
        assert_eq!(parsed.expires_at, lease.expires_at);
        assert_eq!(parsed.signature, lease.signature);
    }

    #[test]
    fn test_hex_decode_valid() {
        let decoded = hex_decode("48656c6c6f").unwrap();
        assert_eq!(decoded, b"Hello");
    }

    #[test]
    fn test_hex_decode_invalid() {
        assert!(hex_decode("xyz").is_none());
        assert!(hex_decode("abc").is_none()); // odd length
    }

    #[test]
    fn test_lease_payload_deterministic() {
        let p1 = lease_payload(1, "device-a", 1000);
        let p2 = lease_payload(1, "device-a", 1000);
        assert_eq!(p1, p2);

        let p3 = lease_payload(2, "device-a", 1000);
        assert_ne!(p1, p3);
    }

    #[test]
    fn test_generate_keypair_deterministic() {
        let kp1 = generate_keypair_from_seed(b"same-seed").unwrap();
        let kp2 = generate_keypair_from_seed(b"same-seed").unwrap();
        assert_eq!(
            kp1.public_key().as_ref(),
            kp2.public_key().as_ref()
        );
    }

    #[test]
    fn test_different_seeds_different_keys() {
        let kp1 = generate_keypair_from_seed(b"seed-one").unwrap();
        let kp2 = generate_keypair_from_seed(b"seed-two").unwrap();
        assert_ne!(
            kp1.public_key().as_ref(),
            kp2.public_key().as_ref()
        );
    }

    #[test]
    fn test_public_key_bytes_length() {
        let kp = test_keypair();
        let pub_bytes = public_key_bytes(&kp);
        assert_eq!(pub_bytes.len(), 32); // Ed25519 public key is 32 bytes
    }

    #[test]
    fn test_lease_status_serde() {
        let status = LeaseStatus {
            active_leases: vec![],
            expired_count: 0,
        };
        let json = serde_json::to_string(&status).unwrap();
        let parsed: LeaseStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.expired_count, 0);
        assert!(parsed.active_leases.is_empty());
    }

}
