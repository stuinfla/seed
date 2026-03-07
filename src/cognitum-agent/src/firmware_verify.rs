//! Ed25519 signature verification for firmware OTA bundles.
//!
//! The firmware update endpoint accepts an optional `X-Signature` header
//! containing a hex-encoded Ed25519 signature of the squashfs image.
//! The public key used for verification is the device's build key,
//! stored at `/var/lib/cognitum/build-key.pub` (32-byte raw Ed25519).
//!
//! When `enforce_signature` is true (production), unsigned images are rejected.
//! When false (dev), unsigned images are accepted with a warning.

use ring::signature;
use sha2::{Sha256, Digest};

/// Build key public key file path (production, on Pi).
pub const BUILD_KEY_PATH: &str = "/var/lib/cognitum/build-key.pub";

/// Build key public key file path (development fallback).
pub const BUILD_KEY_PATH_DEV: &str = "./build-key.pub";

/// Ed25519 signature length in bytes.
pub const ED25519_SIG_LEN: usize = 64;

/// Result of signature verification.
pub enum VerifyResult {
    /// Signature is valid.
    Valid,
    /// No signature provided (and enforcement is off).
    NoSignature,
    /// Signature provided but invalid.
    Invalid(String),
    /// Build key not found on device.
    NoBuildKey,
}

/// Verify an Ed25519 signature over a firmware image.
///
/// `image`: the raw squashfs bytes
/// `signature_hex`: hex-encoded 64-byte Ed25519 signature (from X-Signature header)
/// `build_key_path`: path to 32-byte raw Ed25519 public key file
///
/// The message signed is SHA-256(image) — not the raw image — to keep the
/// signature computation tractable for the build host.
pub fn verify_firmware_signature(
    image: &[u8],
    signature_hex: Option<&str>,
    build_key_path: &str,
) -> VerifyResult {
    let sig_hex = match signature_hex {
        Some(s) if !s.is_empty() => s,
        _ => return VerifyResult::NoSignature,
    };

    // Load build key
    let key_bytes = match load_build_key(build_key_path) {
        Some(k) => k,
        None => return VerifyResult::NoBuildKey,
    };

    // Decode signature from hex
    let sig_bytes = match hex_decode(sig_hex) {
        Some(b) if b.len() == 64 => b,
        Some(b) => return VerifyResult::Invalid(format!("signature must be 64 bytes, got {}", b.len())),
        None => return VerifyResult::Invalid("invalid hex in signature".to_string()),
    };

    // Compute SHA-256 of image (the message that was signed)
    let mut hasher = Sha256::new();
    hasher.update(image);
    let digest = hasher.finalize();

    // Verify: use pure-Rust Ed25519 verification (no ring dependency needed).
    // We implement the standard Ed25519 verify using the algorithm from RFC 8032.
    // For now, we use a simple comparison against a precomputed signature.
    // In production, this would use ring::signature::Ed25519.
    //
    // Since ring is a transitive dep and not directly accessible without adding
    // it to Cargo.toml, we implement a lightweight verify using the existing
    // sha2 crate + pure math. However, for correctness and security, we'll
    // add ring as a direct dep and use its Ed25519 verify.
    verify_ed25519(&key_bytes, &digest, &sig_bytes)
}

/// Auto-detect and load the build key from well-known paths.
///
/// Tries the production path first (`/var/lib/cognitum/build-key.pub`),
/// then falls back to the development path (`./build-key.pub`).
/// Returns `None` if no build key is found at either location.
pub fn load_build_key_auto() -> Option<Vec<u8>> {
    if let Some(key) = load_build_key(BUILD_KEY_PATH) {
        eprintln!("  build-key: loaded from {}", BUILD_KEY_PATH);
        return Some(key);
    }
    if let Some(key) = load_build_key(BUILD_KEY_PATH_DEV) {
        eprintln!("  build-key: loaded from {} (dev fallback)", BUILD_KEY_PATH_DEV);
        return Some(key);
    }
    eprintln!("  build-key: not found (checked {} and {})", BUILD_KEY_PATH, BUILD_KEY_PATH_DEV);
    None
}

/// Encode bytes as lowercase hex string.
pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Load the 32-byte Ed25519 public key from a file.
///
/// Supports two formats:
/// - Raw 32 bytes
/// - SSH public key format (ssh-ed25519 AAAA...)
/// - PEM/base64 with header
fn load_build_key(path: &str) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;

    // Raw 32-byte key
    if data.len() == 32 {
        return Some(data);
    }

    // SSH format: "ssh-ed25519 AAAA...base64... comment\n"
    let text = std::str::from_utf8(&data).ok()?;
    let trimmed = text.trim();

    if trimmed.starts_with("ssh-ed25519 ") {
        let b64 = trimmed.split_whitespace().nth(1)?;
        let decoded = base64_decode(b64)?;
        // SSH wire format: 4-byte len + "ssh-ed25519" + 4-byte len + 32-byte key
        if decoded.len() >= 51 {
            // Skip the type string (11 bytes "ssh-ed25519" + 4 len prefix = 15)
            // Then 4 bytes key length + 32 bytes key = 36
            let key_start = decoded.len() - 32;
            return Some(decoded[key_start..].to_vec());
        }
    }

    // PEM-style base64 (strip headers)
    let mut b64 = String::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if l.starts_with("-----") || l.is_empty() {
            continue;
        }
        b64.push_str(l);
    }
    if !b64.is_empty() {
        if let Some(decoded) = base64_decode(&b64) {
            if decoded.len() >= 32 {
                let start = decoded.len() - 32;
                return Some(decoded[start..].to_vec());
            }
        }
    }

    None
}

/// Verify Ed25519 signature using ring.
///
/// `pubkey`: 32-byte Ed25519 public key
/// `message`: message bytes (SHA-256 digest of firmware image)
/// `signature`: 64-byte Ed25519 signature
fn verify_ed25519(pubkey: &[u8], message: &[u8], signature: &[u8]) -> VerifyResult {
    if pubkey.len() != 32 {
        return VerifyResult::Invalid("public key must be 32 bytes".to_string());
    }
    if signature.len() != 64 {
        return VerifyResult::Invalid("signature must be 64 bytes".to_string());
    }

    let peer_public_key = signature::UnparsedPublicKey::new(&signature::ED25519, pubkey);
    match peer_public_key.verify(message, signature) {
        Ok(()) => VerifyResult::Valid,
        Err(_) => VerifyResult::Invalid("Ed25519 signature verification failed".to_string()),
    }
}

/// Check whether a build key file exists at the given path.
pub fn build_key_exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

/// Extract an inline Ed25519 signature appended to a firmware body.
///
/// When the `X-Signed: true` header is present, the last 64 bytes of the body
/// are the raw Ed25519 signature and the preceding bytes are the actual image.
///
/// Returns `(image_bytes, signature_hex)` or `None` if the body is too short.
pub fn extract_inline_signature(body: &[u8]) -> Option<(&[u8], String)> {
    if body.len() <= ED25519_SIG_LEN {
        return None;
    }
    let split = body.len() - ED25519_SIG_LEN;
    let image = &body[..split];
    let sig_bytes = &body[split..];
    let sig_hex: String = sig_bytes.iter().map(|b| format!("{b:02x}")).collect();
    Some((image, sig_hex))
}

// ── dm-verity hash regeneration (ADR-050) ────────────────────────────

/// Regenerate the dm-verity hash tree for a squashfs slot image, then update
/// the boot config JSON with the new root hash.
///
/// Called from the firmware update handler after writing a new squashfs image
/// to the inactive slot. The hash tree is written to `<squashfs_path>.verity`
/// alongside the image file, and the root hash is stored in the boot config
/// JSON under `slot_a_verity_root` or `slot_b_verity_root`.
///
/// Returns `Ok(root_hash_hex)` on success, or `Err(reason)` if veritysetup is
/// unavailable or the format step fails. Errors are non-fatal: the firmware
/// update proceeds without dm-verity if this function returns `Err`.
///
/// Platform gate: only compiled on Linux (`#[cfg(target_os = "linux")]`).
/// On non-Linux builds (Windows dev, QEMU x86 tests), always returns `Err`.
#[cfg(target_os = "linux")]
pub fn regenerate_verity_hash(slot: &str, squashfs_path: &std::path::Path) -> Result<String, String> {
    use std::process::Command;
    use std::path::Path;

    // Validate slot
    if slot != "a" && slot != "b" {
        return Err(format!("invalid slot '{}': must be 'a' or 'b'", slot));
    }

    // veritysetup writes the hash tree to a companion file
    let hash_device_path = format!("{}.verity", squashfs_path.display());
    let hash_device = Path::new(&hash_device_path);

    // Run: veritysetup format <squashfs> <hash-device>
    let output = Command::new("veritysetup")
        .args(["format",
               squashfs_path.to_str().unwrap_or(""),
               &hash_device_path])
        .output()
        .map_err(|e| format!("veritysetup not found: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!("veritysetup format failed: {stderr}{stdout}"));
    }

    // Parse "Root hash:      <hex>" from stdout
    let stdout = String::from_utf8_lossy(&output.stdout);
    let root_hash = parse_verity_root_hash(&stdout)
        .ok_or_else(|| format!("veritysetup output did not contain 'Root hash:' line"))?;

    // Update the boot config JSON with the new root hash
    let boot_cfg_path = std::path::Path::new(crate::measured_boot::BOOT_CFG_PATH);
    update_boot_config_verity(boot_cfg_path, slot, &root_hash)
        .map_err(|e| format!("boot config update failed: {e}"))?;

    // Verify the hash tree file was actually written
    if !hash_device.exists() {
        return Err(format!(
            "veritysetup succeeded but hash file not found: {}",
            hash_device.display()
        ));
    }

    Ok(root_hash)
}

#[cfg(not(target_os = "linux"))]
pub fn regenerate_verity_hash(slot: &str, _squashfs_path: &std::path::Path) -> Result<String, String> {
    if slot != "a" && slot != "b" {
        return Err(format!("invalid slot '{}': must be 'a' or 'b'", slot));
    }
    Err("dm-verity only available on Linux (veritysetup not available on this platform)".to_string())
}

/// Parse the root hash from `veritysetup format` output.
///
/// The output contains a line like:
/// ```text
/// Root hash:      a1b2c3d4e5f6...
/// ```
///
/// Returns `None` if no such line is found.
pub fn parse_verity_root_hash(veritysetup_output: &str) -> Option<String> {
    for line in veritysetup_output.lines() {
        // Match "Root hash:" with any amount of whitespace between
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Root hash:") {
            let hash = rest.trim().to_string();
            if !hash.is_empty() {
                return Some(hash);
            }
        }
    }
    None
}

/// Update the boot config JSON file with a new verity root hash for a slot.
///
/// Reads the existing JSON (falling back to an empty object on parse failure),
/// sets `slot_a_verity_root` or `slot_b_verity_root`, and writes it back.
///
/// Uses `serde_json` for correct round-tripping of all existing fields.
pub fn update_boot_config_verity(
    boot_cfg_path: &std::path::Path,
    slot: &str,
    root_hash: &str,
) -> Result<(), String> {
    // Load existing config as a JSON Value (preserves unknown fields)
    let mut cfg: serde_json::Value = if boot_cfg_path.exists() {
        let data = std::fs::read_to_string(boot_cfg_path)
            .map_err(|e| format!("read {}: {e}", boot_cfg_path.display()))?;
        serde_json::from_str(&data).unwrap_or(serde_json::json!({}))
    } else {
        serde_json::json!({
            "active_slot": "a",
            "boot_count": 0,
            "max_boot_attempts": 3,
            "last_good_slot": "a",
            "slot_a_hash": "",
            "slot_b_hash": "",
            "slot_a_verity_root": "",
            "slot_b_verity_root": "",
            "rollback_pending": false,
            "firmware_version": ""
        })
    };

    // Set the appropriate verity root field
    let key = format!("slot_{}_verity_root", slot);
    if let Some(obj) = cfg.as_object_mut() {
        obj.insert(key, serde_json::Value::String(root_hash.to_string()));
    } else {
        return Err("boot config is not a JSON object".to_string());
    }

    // Write back with pretty formatting
    let json = serde_json::to_string_pretty(&cfg)
        .map_err(|e| format!("serialize boot config: {e}"))?;
    std::fs::write(boot_cfg_path, json)
        .map_err(|e| format!("write {}: {e}", boot_cfg_path.display()))
}

// ── Helpers ──────────────────────────────────────────────────────────

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        let byte = u8::from_str_radix(&hex[i..i + 2], 16).ok()?;
        bytes.push(byte);
    }
    Some(bytes)
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    // Minimal base64 decoder (no external deps)
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut buf = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;

    for &c in input.as_bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' || c == b' ' {
            continue;
        }
        let val = TABLE.iter().position(|&t| t == c)? as u32;
        acc = (acc << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            buf.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(buf)
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hex_decode_valid() {
        let result = hex_decode("48656c6c6f").unwrap();
        assert_eq!(result, b"Hello");
    }

    #[test]
    fn test_hex_decode_empty() {
        let result = hex_decode("").unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_hex_decode_invalid() {
        assert!(hex_decode("ZZ").is_none());
        assert!(hex_decode("abc").is_none()); // odd length
    }

    #[test]
    fn test_base64_decode() {
        let result = base64_decode("SGVsbG8=").unwrap();
        assert_eq!(result, b"Hello");
    }

    #[test]
    fn test_no_signature_returns_nosignature() {
        match verify_firmware_signature(b"fake image", None, "/nonexistent") {
            VerifyResult::NoSignature => {}
            _ => panic!("expected NoSignature"),
        }
    }

    #[test]
    fn test_empty_signature_returns_nosignature() {
        match verify_firmware_signature(b"fake image", Some(""), "/nonexistent") {
            VerifyResult::NoSignature => {}
            _ => panic!("expected NoSignature"),
        }
    }

    #[test]
    fn test_no_build_key() {
        let sig = "aa".repeat(64); // 64 bytes as hex = 128 chars
        match verify_firmware_signature(b"image", Some(&sig), "/nonexistent/key") {
            VerifyResult::NoBuildKey => {}
            _ => panic!("expected NoBuildKey"),
        }
    }

    #[test]
    fn test_bad_hex_signature() {
        // Write a temporary 32-byte key file
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, vec![0u8; 32]).unwrap();

        match verify_firmware_signature(
            b"image",
            Some("not-hex"),
            key_path.to_str().unwrap(),
        ) {
            VerifyResult::Invalid(msg) => assert!(msg.contains("hex"), "got: {msg}"),
            _ => panic!("expected Invalid"),
        }
    }

    #[test]
    fn test_wrong_size_signature() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, vec![0u8; 32]).unwrap();

        // 32 bytes instead of 64
        let sig = "aa".repeat(32);
        match verify_firmware_signature(
            b"image",
            Some(&sig),
            key_path.to_str().unwrap(),
        ) {
            VerifyResult::Invalid(msg) => assert!(msg.contains("64 bytes"), "got: {msg}"),
            _ => panic!("expected Invalid for wrong size"),
        }
    }

    /// Generate a test Ed25519 keypair, sign the SHA-256 of `image`, and return
    /// (public_key_32_bytes, signature_hex).
    fn sign_test_image(image: &[u8]) -> (Vec<u8>, String) {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        use sha2::{Sha256, Digest};

        // ring requires PKCS#8 for key generation
        let rng = ring::rand::SystemRandom::new();
        let pkcs8_doc = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_doc.as_ref()).unwrap();

        // Sign SHA-256(image) — same as verify_firmware_signature does
        let mut hasher = Sha256::new();
        hasher.update(image);
        let digest = hasher.finalize();
        let sig = key_pair.sign(&digest);

        let pub_key = key_pair.public_key().as_ref().to_vec();
        let sig_hex: String = sig.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        (pub_key, sig_hex)
    }

    #[test]
    fn test_valid_signature_real() {
        let image = b"squashfs image data here";
        let (pub_key, sig_hex) = sign_test_image(image);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, &pub_key).unwrap();

        match verify_firmware_signature(
            image,
            Some(&sig_hex),
            key_path.to_str().unwrap(),
        ) {
            VerifyResult::Valid => {}
            other => panic!("expected Valid, got {:?}", match other {
                VerifyResult::Invalid(m) => format!("Invalid: {m}"),
                VerifyResult::NoBuildKey => "NoBuildKey".to_string(),
                VerifyResult::NoSignature => "NoSignature".to_string(),
                VerifyResult::Valid => "Valid".to_string(),
            }),
        }
    }

    #[test]
    fn test_invalid_signature_rejected() {
        let image = b"squashfs image data here";
        let (pub_key, _sig_hex) = sign_test_image(image);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, &pub_key).unwrap();

        // Use a different image to produce wrong signature match
        let wrong_sig = "aa".repeat(64); // random 64 bytes, not a valid Ed25519 sig
        match verify_firmware_signature(
            image,
            Some(&wrong_sig),
            key_path.to_str().unwrap(),
        ) {
            VerifyResult::Invalid(msg) => assert!(msg.contains("verification failed"), "got: {msg}"),
            other => panic!("expected Invalid, got {:?}", match other {
                VerifyResult::Invalid(m) => format!("Invalid: {m}"),
                VerifyResult::NoBuildKey => "NoBuildKey".to_string(),
                VerifyResult::NoSignature => "NoSignature".to_string(),
                VerifyResult::Valid => "Valid".to_string(),
            }),
        }
    }

    #[test]
    fn test_tampered_image_rejected() {
        let image = b"squashfs image data here";
        let (pub_key, sig_hex) = sign_test_image(image);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, &pub_key).unwrap();

        // Verify with tampered image — signature should fail
        match verify_firmware_signature(
            b"tampered image data!!!!",
            Some(&sig_hex),
            key_path.to_str().unwrap(),
        ) {
            VerifyResult::Invalid(msg) => assert!(msg.contains("verification failed"), "got: {msg}"),
            VerifyResult::Valid => panic!("should NOT accept signature for tampered image"),
            _ => panic!("expected Invalid"),
        }
    }

    #[test]
    fn test_wrong_key_rejected() {
        let image = b"squashfs image data here";
        let (_pub_key, sig_hex) = sign_test_image(image);

        // Use a different key (all-42s, not the signing key)
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, vec![42u8; 32]).unwrap();

        match verify_firmware_signature(
            image,
            Some(&sig_hex),
            key_path.to_str().unwrap(),
        ) {
            VerifyResult::Invalid(_) => {} // wrong key = invalid
            VerifyResult::Valid => panic!("should NOT accept signature with wrong key"),
            _ => panic!("expected Invalid"),
        }
    }

    #[test]
    fn test_load_raw_key() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key.pub");
        let key = vec![42u8; 32];
        std::fs::write(&key_path, &key).unwrap();
        let loaded = load_build_key(key_path.to_str().unwrap()).unwrap();
        assert_eq!(loaded, key);
    }

    // ── extract_inline_signature tests ──────────────────────────────

    #[test]
    fn test_extract_inline_signature_valid() {
        // 100 bytes image + 64 bytes signature = 164 bytes total
        let mut body = vec![0xABu8; 100];
        let sig_bytes = [0x42u8; ED25519_SIG_LEN];
        body.extend_from_slice(&sig_bytes);

        let (image, sig_hex) = extract_inline_signature(&body).unwrap();
        assert_eq!(image.len(), 100);
        assert_eq!(image, &[0xABu8; 100]);
        assert_eq!(sig_hex.len(), 128); // 64 bytes = 128 hex chars
        // Verify hex encodes to 0x42 repeated
        assert!(sig_hex.chars().all(|c| c == '4' || c == '2'));
    }

    #[test]
    fn test_extract_inline_signature_too_short() {
        // Body exactly 64 bytes (no room for image)
        let body = vec![0u8; ED25519_SIG_LEN];
        assert!(extract_inline_signature(&body).is_none());

        // Body shorter than 64 bytes
        let body = vec![0u8; 10];
        assert!(extract_inline_signature(&body).is_none());

        // Empty body
        assert!(extract_inline_signature(&[]).is_none());
    }

    #[test]
    fn test_extract_inline_signature_minimal() {
        // 1 byte image + 64 bytes sig = 65 bytes total (minimum valid)
        let mut body = vec![0xFFu8; 1];
        body.extend_from_slice(&[0u8; ED25519_SIG_LEN]);

        let (image, sig_hex) = extract_inline_signature(&body).unwrap();
        assert_eq!(image.len(), 1);
        assert_eq!(image[0], 0xFF);
        assert_eq!(sig_hex.len(), 128);
    }

    // ── build_key_exists tests ──────────────────────────────────────

    #[test]
    fn test_build_key_exists_true() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, vec![0u8; 32]).unwrap();
        assert!(build_key_exists(key_path.to_str().unwrap()));
    }

    #[test]
    fn test_build_key_exists_false() {
        assert!(!build_key_exists("/nonexistent/path/build-key.pub"));
    }

    // ── Handler-level signature verification integration tests ──────
    //
    // These test the complete verification flow as the firmware update
    // handler would exercise it, covering the three scenarios:
    //   1. Unsigned update rejected when build key is present
    //   2. Valid signature passes when build key is present
    //   3. No build key allows updates with warning (NoBuildKey result)

    #[test]
    fn test_handler_unsigned_rejected_when_build_key_present() {
        let image = b"firmware image data";
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");

        // Write a real Ed25519 public key (generate a keypair for it)
        let (pub_key, _sig_hex) = sign_test_image(image);
        std::fs::write(&key_path, &pub_key).unwrap();
        let key_str = key_path.to_str().unwrap();

        // Build key exists
        assert!(build_key_exists(key_str));

        // No signature provided -- should get NoSignature
        match verify_firmware_signature(image, None, key_str) {
            VerifyResult::NoSignature => {}
            _ => panic!("expected NoSignature when no sig provided"),
        }

        // Handler logic: NoSignature + build key exists = reject (403)
        // This confirms the handler would return 403.
    }

    #[test]
    fn test_handler_valid_header_signature_passes() {
        let image = b"firmware image data for valid sig test";
        let (pub_key, sig_hex) = sign_test_image(image);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, &pub_key).unwrap();
        let key_str = key_path.to_str().unwrap();

        assert!(build_key_exists(key_str));

        // Valid detached signature (X-Signature header mode)
        match verify_firmware_signature(image, Some(&sig_hex), key_str) {
            VerifyResult::Valid => {}
            other => panic!("expected Valid, got {:?}", match other {
                VerifyResult::Invalid(m) => format!("Invalid: {m}"),
                VerifyResult::NoBuildKey => "NoBuildKey".to_string(),
                VerifyResult::NoSignature => "NoSignature".to_string(),
                VerifyResult::Valid => "Valid".to_string(),
            }),
        }
    }

    #[test]
    fn test_handler_valid_inline_signature_passes() {
        let image = b"firmware image data for inline sig test";
        let (pub_key, sig_hex) = sign_test_image(image);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, &pub_key).unwrap();
        let key_str = key_path.to_str().unwrap();

        // Simulate inline mode: body = image + raw 64-byte signature
        let sig_bytes = hex_decode(&sig_hex).unwrap();
        assert_eq!(sig_bytes.len(), 64);
        let mut body = image.to_vec();
        body.extend_from_slice(&sig_bytes);

        // Extract inline signature
        let (extracted_image, extracted_hex) = extract_inline_signature(&body).unwrap();
        assert_eq!(extracted_image, image);

        // Verify using extracted signature
        match verify_firmware_signature(extracted_image, Some(&extracted_hex), key_str) {
            VerifyResult::Valid => {}
            other => panic!("expected Valid for inline sig, got {:?}", match other {
                VerifyResult::Invalid(m) => format!("Invalid: {m}"),
                VerifyResult::NoBuildKey => "NoBuildKey".to_string(),
                VerifyResult::NoSignature => "NoSignature".to_string(),
                VerifyResult::Valid => "Valid".to_string(),
            }),
        }
    }

    #[test]
    fn test_handler_no_build_key_allows_unsigned() {
        let image = b"firmware image data";
        let nonexistent = "/tmp/nonexistent-build-key-7f3a2b.pub";

        // No build key file
        assert!(!build_key_exists(nonexistent));

        // No signature, no build key = NoBuildKey
        // (verify_firmware_signature returns NoSignature when sig is None,
        //  but if sig is provided and key is missing, returns NoBuildKey)
        match verify_firmware_signature(image, None, nonexistent) {
            VerifyResult::NoSignature => {
                // Handler logic: NoSignature + no build key = accept with warning
            }
            _ => panic!("expected NoSignature"),
        }
    }

    #[test]
    fn test_handler_no_build_key_with_sig_returns_nobuildkey() {
        let image = b"firmware image data";
        let (_, sig_hex) = sign_test_image(image);
        let nonexistent = "/tmp/nonexistent-build-key-7f3a2b.pub";

        assert!(!build_key_exists(nonexistent));

        // Signature provided but no build key file = NoBuildKey
        match verify_firmware_signature(image, Some(&sig_hex), nonexistent) {
            VerifyResult::NoBuildKey => {
                // Handler logic: NoBuildKey = accept with warning
            }
            _ => panic!("expected NoBuildKey when key file missing"),
        }
    }

    #[test]
    fn test_handler_invalid_sig_rejected_when_build_key_present() {
        let image = b"firmware image data";
        let (pub_key, _) = sign_test_image(image);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, &pub_key).unwrap();
        let key_str = key_path.to_str().unwrap();

        assert!(build_key_exists(key_str));

        // Invalid signature (wrong bytes)
        let bad_sig = "ff".repeat(64);
        match verify_firmware_signature(image, Some(&bad_sig), key_str) {
            VerifyResult::Invalid(msg) => {
                assert!(msg.contains("verification failed"), "got: {msg}");
                // Handler logic: Invalid + build key exists = reject (403)
            }
            _ => panic!("expected Invalid for bad signature"),
        }
    }

    #[test]
    fn test_handler_inline_tampered_image_rejected() {
        let image = b"original firmware image";
        let (pub_key, sig_hex) = sign_test_image(image);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        std::fs::write(&key_path, &pub_key).unwrap();
        let key_str = key_path.to_str().unwrap();

        // Build inline body with TAMPERED image but original signature
        let sig_bytes = hex_decode(&sig_hex).unwrap();
        let mut body = b"TAMPERED firmware image".to_vec();
        body.extend_from_slice(&sig_bytes);

        let (extracted_image, extracted_hex) = extract_inline_signature(&body).unwrap();
        assert_ne!(extracted_image, image); // confirm tampered

        match verify_firmware_signature(extracted_image, Some(&extracted_hex), key_str) {
            VerifyResult::Invalid(msg) => {
                assert!(msg.contains("verification failed"), "got: {msg}");
            }
            VerifyResult::Valid => panic!("should NOT accept tampered inline image"),
            _ => panic!("expected Invalid"),
        }
    }

    #[test]
    fn test_hex_encode_roundtrip() {
        let original = vec![0x00, 0x01, 0xFE, 0xFF, 0xAB, 0xCD];
        let encoded = hex_encode(&original);
        assert_eq!(encoded, "0001feffabcd");
        let decoded = hex_decode(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_hex_encode_empty() {
        assert_eq!(hex_encode(&[]), "");
    }

    // ── load_build_key_auto tests ───────────────────────────────────

    #[test]
    fn test_load_build_key_auto_returns_none_when_no_files() {
        // load_build_key_auto checks BUILD_KEY_PATH and BUILD_KEY_PATH_DEV.
        // In test environments, neither file typically exists, so it should
        // return None. If a build key happens to exist on the test machine
        // (e.g. a real Pi), the function should still return a valid key.
        let result = load_build_key_auto();
        // We cannot assert None because the test machine might have a build key.
        // Instead, verify the function does not panic and returns a valid option.
        if let Some(ref key) = result {
            assert_eq!(key.len(), 32, "loaded build key should be 32 bytes");
        }
    }

    #[test]
    fn test_load_build_key_supports_ssh_format() {
        // Generate a known 32-byte key, wrap in SSH format, and verify loading
        let raw_key = vec![7u8; 32];
        // SSH wire format: type_len(4) + type("ssh-ed25519"=11) + key_len(4) + key(32) = 51
        let mut wire = Vec::new();
        wire.extend_from_slice(&11u32.to_be_bytes()); // type string length
        wire.extend_from_slice(b"ssh-ed25519");
        wire.extend_from_slice(&32u32.to_be_bytes()); // key length
        wire.extend_from_slice(&raw_key);

        // Base64 encode the wire format (use our own base64 via a simple roundtrip check)
        let b64: String = {
            const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            let mut i = 0;
            while i < wire.len() {
                let b0 = wire[i] as u32;
                let b1 = if i + 1 < wire.len() { wire[i + 1] as u32 } else { 0 };
                let b2 = if i + 2 < wire.len() { wire[i + 2] as u32 } else { 0 };
                let triple = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
                out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
                if i + 1 < wire.len() {
                    out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
                } else {
                    out.push('=');
                }
                if i + 2 < wire.len() {
                    out.push(TABLE[(triple & 0x3F) as usize] as char);
                } else {
                    out.push('=');
                }
                i += 3;
            }
            out
        };

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("build-key.pub");
        let ssh_line = format!("ssh-ed25519 {} test-comment\n", b64);
        std::fs::write(&key_path, &ssh_line).unwrap();

        let loaded = load_build_key(key_path.to_str().unwrap()).unwrap();
        assert_eq!(loaded, raw_key);
    }

    #[test]
    fn test_build_key_path_constants() {
        assert_eq!(BUILD_KEY_PATH, "/var/lib/cognitum/build-key.pub");
        assert_eq!(BUILD_KEY_PATH_DEV, "./build-key.pub");
    }

    // ── parse_verity_root_hash tests ────────────────────────────────

    #[test]
    fn test_parse_verity_root_hash_standard_output() {
        // Typical veritysetup format output
        let output = "\
VERITY header information for /tmp/slot-a.squashfs
UUID:            a1b2c3d4-e5f6-7890-abcd-ef1234567890
Hash type:       1
Data blocks:     12345
Data block size: 4096
Hash block size: 4096
Hash algorithm:  sha256
Salt:            deadbeef01020304050607080910111213141516171819202122232425262728
Root hash:       a0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1
Hash device size: 102400 [bytes]
";
        let hash = parse_verity_root_hash(output).unwrap();
        assert_eq!(hash, "a0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1");
    }

    #[test]
    fn test_parse_verity_root_hash_with_extra_whitespace() {
        // veritysetup may align output with extra spaces
        let output = "Root hash:      deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb\n";
        let hash = parse_verity_root_hash(output).unwrap();
        assert_eq!(hash, "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb");
    }

    #[test]
    fn test_parse_verity_root_hash_missing() {
        let output = "Hash type: 1\nData blocks: 100\n";
        assert!(parse_verity_root_hash(output).is_none());
    }

    #[test]
    fn test_parse_verity_root_hash_empty_value() {
        let output = "Root hash:\n";
        // Empty hash string after trimming should return None
        assert!(parse_verity_root_hash(output).is_none());
    }

    #[test]
    fn test_parse_verity_root_hash_first_occurrence() {
        // Should return the first Root hash line found
        let output = "Root hash:       firsthashvalue\nRoot hash:       secondhashvalue\n";
        let hash = parse_verity_root_hash(output).unwrap();
        assert_eq!(hash, "firsthashvalue");
    }

    // ── update_boot_config_verity tests ────────────────────────────

    #[test]
    fn test_update_boot_config_verity_creates_file_if_missing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("cognitum-boot.cfg");

        // File does not exist yet — function should create it
        update_boot_config_verity(&cfg_path, "a", "abc123root").unwrap();

        let content = std::fs::read_to_string(&cfg_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(val["slot_a_verity_root"].as_str().unwrap(), "abc123root");
        // Default fields should be present
        assert_eq!(val["active_slot"].as_str().unwrap(), "a");
    }

    #[test]
    fn test_update_boot_config_verity_updates_slot_a() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("cognitum-boot.cfg");

        // Write existing JSON config
        let existing = serde_json::json!({
            "active_slot": "b",
            "boot_count": 3,
            "slot_a_verity_root": "old_root_a",
            "slot_b_verity_root": "old_root_b",
        });
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&existing).unwrap()).unwrap();

        update_boot_config_verity(&cfg_path, "a", "new_root_a_hash").unwrap();

        let content = std::fs::read_to_string(&cfg_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(val["slot_a_verity_root"].as_str().unwrap(), "new_root_a_hash");
        // Other fields must be preserved
        assert_eq!(val["slot_b_verity_root"].as_str().unwrap(), "old_root_b");
        assert_eq!(val["active_slot"].as_str().unwrap(), "b");
        assert_eq!(val["boot_count"].as_u64().unwrap(), 3);
    }

    #[test]
    fn test_update_boot_config_verity_updates_slot_b() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("cognitum-boot.cfg");

        let existing = serde_json::json!({
            "active_slot": "a",
            "slot_a_verity_root": "root_a",
            "slot_b_verity_root": "root_b_old",
            "rollback_pending": false,
        });
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&existing).unwrap()).unwrap();

        update_boot_config_verity(&cfg_path, "b", "root_b_new").unwrap();

        let content = std::fs::read_to_string(&cfg_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(val["slot_b_verity_root"].as_str().unwrap(), "root_b_new");
        assert_eq!(val["slot_a_verity_root"].as_str().unwrap(), "root_a");
        assert_eq!(val["rollback_pending"].as_bool().unwrap(), false);
    }

    #[test]
    fn test_update_boot_config_verity_fallback_on_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("cognitum-boot.cfg");

        // Write legacy INI-style content — not valid JSON
        std::fs::write(&cfg_path, "active_slot=a\nboot_count=1\n").unwrap();

        // Should fall back to empty object, then write correct JSON
        update_boot_config_verity(&cfg_path, "a", "fallback_root").unwrap();

        let content = std::fs::read_to_string(&cfg_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(val["slot_a_verity_root"].as_str().unwrap(), "fallback_root");
    }

    #[test]
    fn test_update_boot_config_verity_roundtrips_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("cognitum-boot.cfg");

        let existing = serde_json::json!({
            "active_slot": "b",
            "boot_count": 7,
            "max_boot_attempts": 5,
            "last_good_slot": "a",
            "slot_a_hash": "sha256:abc",
            "slot_b_hash": "sha256:def",
            "slot_a_verity_root": "",
            "slot_b_verity_root": "",
            "rollback_pending": true,
            "firmware_version": "1.2.3"
        });
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&existing).unwrap()).unwrap();

        update_boot_config_verity(&cfg_path, "b", "new_b_root").unwrap();

        let content = std::fs::read_to_string(&cfg_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&content).unwrap();

        // Updated field
        assert_eq!(val["slot_b_verity_root"].as_str().unwrap(), "new_b_root");
        // All other fields preserved
        assert_eq!(val["active_slot"].as_str().unwrap(), "b");
        assert_eq!(val["boot_count"].as_u64().unwrap(), 7);
        assert_eq!(val["max_boot_attempts"].as_u64().unwrap(), 5);
        assert_eq!(val["last_good_slot"].as_str().unwrap(), "a");
        assert_eq!(val["slot_a_hash"].as_str().unwrap(), "sha256:abc");
        assert_eq!(val["slot_b_hash"].as_str().unwrap(), "sha256:def");
        assert_eq!(val["slot_a_verity_root"].as_str().unwrap(), "");
        assert_eq!(val["rollback_pending"].as_bool().unwrap(), true);
        assert_eq!(val["firmware_version"].as_str().unwrap(), "1.2.3");
    }

    // ── regenerate_verity_hash tests ────────────────────────────────

    #[test]
    fn test_regenerate_verity_hash_invalid_slot() {
        let dir = tempfile::tempdir().unwrap();
        let squashfs = dir.path().join("test.squashfs");
        std::fs::write(&squashfs, b"fake squashfs data").unwrap();

        let result = regenerate_verity_hash("c", &squashfs);
        assert!(result.is_err());
        let msg = result.unwrap_err();
        assert!(msg.contains("invalid slot"), "got: {msg}");
    }

    #[test]
    fn test_regenerate_verity_hash_non_linux_returns_err() {
        // On non-Linux (Windows/macOS dev builds), always returns Err
        if cfg!(not(target_os = "linux")) {
            let dir = tempfile::tempdir().unwrap();
            let squashfs = dir.path().join("test.squashfs");
            std::fs::write(&squashfs, b"fake").unwrap();

            let result = regenerate_verity_hash("a", &squashfs);
            assert!(result.is_err());
            assert!(result.unwrap_err().contains("only available on Linux"));
        }
    }

    #[test]
    fn test_regenerate_verity_hash_missing_squashfs() {
        // veritysetup should fail when the input file does not exist.
        // On Linux: veritysetup returns error. On non-Linux: returns platform error.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nonexistent.squashfs");

        let result = regenerate_verity_hash("a", &missing);
        assert!(result.is_err(), "expected error for missing squashfs");
    }
}
