//! Measured boot chain for Cognitum sealed appliance (ADR-045).
//!
//! On startup, computes a hash chain measuring the boot components:
//!   1. Kernel image hash (SHA-256)
//!   2. Root filesystem / squashfs slot hash (SHA-256)
//!   3. Agent binary hash (SHA-256)
//!
//! The chain is stored at `/var/lib/cognitum/measurements.json` and exposed
//! via `GET /api/v1/boot/measurements`. Each measurement includes the
//! component name, SHA-256 hash, and a cumulative chain hash linking all
//! prior measurements (any tampered step breaks the chain).
//!
//! On non-Linux platforms (virtual mode), stub measurements are returned.

use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A single measured boot component.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootMeasurement {
    /// Human-readable name of the measured component.
    pub component: String,
    /// Path that was hashed (or "virtual" in virtual mode).
    pub path: String,
    /// SHA-256 hex hash of the component contents.
    pub hash: String,
    /// Size in bytes of the component (0 if not available).
    pub size_bytes: u64,
    /// Whether this measurement was successfully computed.
    pub measured: bool,
    /// Error message if measurement failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The full measured boot chain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootMeasurementChain {
    /// Individual component measurements.
    pub measurements: Vec<BootMeasurement>,
    /// Cumulative chain hash: SHA-256(m1.hash || m2.hash || ... || mN.hash).
    /// If any component is tampered, this changes.
    pub chain_hash: String,
    /// Whether expected hashes were available for comparison.
    pub expected_hashes_available: bool,
    /// List of components that did NOT match expected hashes (empty = all good).
    pub tamper_detected: Vec<String>,
    /// Whether the chain was computed on a real Linux boot or virtual mode.
    pub virtual_mode: bool,
    /// Timestamp (Unix seconds) when measurements were taken.
    pub measured_at: u64,
}

/// Boot config (JSON format for ADR-045).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootConfig {
    pub active_slot: String,
    #[serde(default)]
    pub slot_a_hash: String,
    #[serde(default)]
    pub slot_b_hash: String,
    #[serde(default)]
    pub slot_a_verity_root: String,
    #[serde(default)]
    pub slot_b_verity_root: String,
    #[serde(default)]
    pub rollback_pending: bool,
    #[serde(default)]
    pub boot_count: u32,
    #[serde(default)]
    pub max_boot_attempts: u32,
    #[serde(default)]
    pub last_good_slot: String,
    #[serde(default)]
    pub firmware_version: String,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self {
            active_slot: "a".to_string(),
            slot_a_hash: String::new(),
            slot_b_hash: String::new(),
            slot_a_verity_root: String::new(),
            slot_b_verity_root: String::new(),
            rollback_pending: false,
            boot_count: 0,
            max_boot_attempts: 3,
            last_good_slot: "a".to_string(),
            firmware_version: String::new(),
        }
    }
}

impl BootConfig {
    /// Read boot config from the JSON file.
    /// Falls back to parsing legacy INI-style format for backward compat.
    pub fn load(path: &Path) -> Self {
        let data = match std::fs::read_to_string(path) {
            Ok(d) => d,
            Err(_) => return Self::default(),
        };

        // Try JSON first
        if let Ok(cfg) = serde_json::from_str::<BootConfig>(&data) {
            return cfg;
        }

        // Fall back to legacy INI-style parsing
        Self::parse_legacy(&data)
    }

    /// Parse the legacy INI-style boot config for backward compat.
    fn parse_legacy(data: &str) -> Self {
        let mut cfg = Self::default();
        for line in data.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, val)) = line.split_once('=') {
                let key = key.trim();
                let val = val.trim();
                match key {
                    "slot" | "active_slot" => cfg.active_slot = val.to_string(),
                    "boot_count" => cfg.boot_count = val.parse().unwrap_or(0),
                    "rollback_pending" => cfg.rollback_pending = val == "1" || val == "true",
                    "hash" | "firmware_hash" => {
                        // Store as hash for whichever slot is active
                        if cfg.active_slot == "b" {
                            cfg.slot_b_hash = val.to_string();
                        } else {
                            cfg.slot_a_hash = val.to_string();
                        }
                    }
                    "max_boot_attempts" => cfg.max_boot_attempts = val.parse().unwrap_or(3),
                    "last_good_slot" => cfg.last_good_slot = val.to_string(),
                    "firmware_version" => cfg.firmware_version = val.to_string(),
                    _ => {}
                }
            }
        }
        cfg
    }

    /// Write boot config as JSON.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        std::fs::write(path, json)
    }

    /// Get the hash for the active slot.
    pub fn active_slot_hash(&self) -> &str {
        if self.active_slot == "b" {
            &self.slot_b_hash
        } else {
            &self.slot_a_hash
        }
    }

    /// Get the verity root hash for the active slot.
    pub fn active_verity_root(&self) -> &str {
        if self.active_slot == "b" {
            &self.slot_b_verity_root
        } else {
            &self.slot_a_verity_root
        }
    }

    /// Get the inactive slot letter.
    pub fn inactive_slot(&self) -> &str {
        if self.active_slot == "b" { "a" } else { "b" }
    }

    /// Set the hash for the inactive slot.
    pub fn set_inactive_slot_hash(&mut self, hash: &str) {
        if self.active_slot == "b" {
            self.slot_a_hash = hash.to_string();
        } else {
            self.slot_b_hash = hash.to_string();
        }
    }

    /// Set the verity root hash for the inactive slot.
    pub fn set_inactive_verity_root(&mut self, root: &str) {
        if self.active_slot == "b" {
            self.slot_a_verity_root = root.to_string();
        } else {
            self.slot_b_verity_root = root.to_string();
        }
    }
}

/// Paths to boot components on real hardware.
const KERNEL_PATH: &str = "/boot/firmware/kernel8.img";
/// Squashfs image files for A/B OTA slots.
/// These are regular files on the data partition — NOT raw block devices.
/// Hashing raw /dev/mmcblk0pN would read the entire multi-GB partition.
const SLOT_A_PATH: &str = "/opt/cognitum/rootfs-a.squashfs";
const SLOT_B_PATH: &str = "/opt/cognitum/rootfs-b.squashfs";
const MEASUREMENTS_PATH: &str = "/var/lib/cognitum/measurements.json";
pub const BOOT_CFG_PATH: &str = "/boot/firmware/cognitum-boot.cfg";

/// Max size we'll hash (256 MB). Block devices like /dev/mmcblk0p2 report
/// size 0 via metadata but read forever — cap total bytes to avoid hashing
/// multi-GB partitions on Pi startup.
const MAX_HASH_BYTES: u64 = 256 * 1024 * 1024;

/// Hash a file, reading in 64 KB chunks to limit memory usage.
/// Rejects block devices and files larger than MAX_HASH_BYTES.
fn hash_file(path: &Path) -> Result<(String, u64), String> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let metadata = file.metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?;

    // Reject block devices / char devices / sockets — only hash regular files.
    // On Linux, /dev/mmcblk0p2 is a block device whose metadata.len() == 0,
    // but read() returns data until the entire partition is consumed (multi-GB).
    if !metadata.file_type().is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }

    let size = metadata.len();
    if size > MAX_HASH_BYTES {
        return Err(format!("too large ({} MB): {}", size / (1024 * 1024), path.display()));
    }

    let mut reader = std::io::BufReader::with_capacity(65536, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total: u64 = 0;
    loop {
        use std::io::Read;
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                if total > MAX_HASH_BYTES {
                    return Err(format!("exceeded {}MB read limit: {}", MAX_HASH_BYTES / (1024 * 1024), path.display()));
                }
                hasher.update(&buf[..n]);
            }
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        }
    }

    let hash = crate::rvf_bridge::hex(&hasher.finalize());
    Ok((hash, total))
}

/// Hash the currently running agent binary by reading /proc/self/exe (Linux)
/// or std::env::current_exe() on other platforms.
fn hash_agent_binary() -> Result<(String, u64, String), String> {
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("current_exe: {e}"))?;
    let (hash, size) = hash_file(&exe_path)?;
    Ok((hash, size, exe_path.display().to_string()))
}

/// Collect measured boot chain.
///
/// On Linux: hashes kernel, active squashfs slot, and agent binary.
/// On other platforms: returns virtual/stub measurements.
pub fn collect_measurements(
    data_dir: &Path,
    virtual_mode: bool,
) -> BootMeasurementChain {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    if virtual_mode || !cfg!(target_os = "linux") {
        return collect_virtual_measurements(now);
    }

    collect_real_measurements(data_dir, now)
}

/// Collect real measurements on Linux.
#[cfg(target_os = "linux")]
fn collect_real_measurements(data_dir: &Path, now: u64) -> BootMeasurementChain {
    let mut measurements = Vec::new();

    // 1. Kernel image
    let kernel_path = Path::new(KERNEL_PATH);
    measurements.push(measure_component("kernel", kernel_path));

    // 2. Active squashfs slot
    let boot_cfg = BootConfig::load(Path::new(BOOT_CFG_PATH));
    let slot_path = if boot_cfg.active_slot == "b" {
        SLOT_B_PATH
    } else {
        SLOT_A_PATH
    };
    measurements.push(measure_component(
        &format!("rootfs_slot_{}", boot_cfg.active_slot),
        Path::new(slot_path),
    ));

    // 3. Agent binary
    match hash_agent_binary() {
        Ok((hash, size, path)) => {
            measurements.push(BootMeasurement {
                component: "agent_binary".to_string(),
                path,
                hash,
                size_bytes: size,
                measured: true,
                error: None,
            });
        }
        Err(e) => {
            measurements.push(BootMeasurement {
                component: "agent_binary".to_string(),
                path: "unknown".to_string(),
                hash: String::new(),
                size_bytes: 0,
                measured: false,
                error: Some(e),
            });
        }
    }

    // Compute chain hash
    let chain_hash = compute_chain_hash(&measurements);

    // Check against expected hashes from boot config
    let mut tamper_detected = Vec::new();
    let expected_available = !boot_cfg.active_slot_hash().is_empty();
    if expected_available {
        // Compare rootfs slot hash against boot config
        if let Some(rootfs_m) = measurements.iter().find(|m| m.component.starts_with("rootfs_slot_")) {
            if rootfs_m.measured && !boot_cfg.active_slot_hash().is_empty() {
                let expected = boot_cfg.active_slot_hash();
                // Strip "sha256:" prefix if present
                let expected_clean = expected.strip_prefix("sha256:").unwrap_or(expected);
                if rootfs_m.hash != expected_clean {
                    tamper_detected.push(rootfs_m.component.clone());
                }
            }
        }
    }

    // Persist measurements to disk
    let chain = BootMeasurementChain {
        measurements,
        chain_hash,
        expected_hashes_available: expected_available,
        tamper_detected,
        virtual_mode: false,
        measured_at: now,
    };

    let measurements_path = data_dir.join("measurements.json");
    if let Ok(json) = serde_json::to_string_pretty(&chain) {
        let _ = std::fs::write(&measurements_path, json);
    }

    chain
}

#[cfg(not(target_os = "linux"))]
fn collect_real_measurements(_data_dir: &Path, now: u64) -> BootMeasurementChain {
    collect_virtual_measurements(now)
}

/// Measure a single component file.
fn measure_component(name: &str, path: &Path) -> BootMeasurement {
    match hash_file(path) {
        Ok((hash, size)) => BootMeasurement {
            component: name.to_string(),
            path: path.display().to_string(),
            hash,
            size_bytes: size,
            measured: true,
            error: None,
        },
        Err(e) => BootMeasurement {
            component: name.to_string(),
            path: path.display().to_string(),
            hash: String::new(),
            size_bytes: 0,
            measured: false,
            error: Some(e),
        },
    }
}

/// Compute chain hash: SHA-256(m1.hash || m2.hash || ... || mN.hash).
fn compute_chain_hash(measurements: &[BootMeasurement]) -> String {
    let mut hasher = Sha256::new();
    for m in measurements {
        hasher.update(m.hash.as_bytes());
    }
    crate::rvf_bridge::hex(&hasher.finalize())
}

/// Return virtual/stub measurements for non-Linux platforms.
fn collect_virtual_measurements(now: u64) -> BootMeasurementChain {
    let mut measurements = Vec::new();

    // Virtual kernel
    measurements.push(BootMeasurement {
        component: "kernel".to_string(),
        path: "virtual".to_string(),
        hash: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        size_bytes: 0,
        measured: false,
        error: Some("virtual mode — no kernel to measure".to_string()),
    });

    // Virtual rootfs
    measurements.push(BootMeasurement {
        component: "rootfs_slot_a".to_string(),
        path: "virtual".to_string(),
        hash: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        size_bytes: 0,
        measured: false,
        error: Some("virtual mode — no squashfs slot to measure".to_string()),
    });

    // Agent binary — we can measure this even in virtual mode
    match hash_agent_binary() {
        Ok((hash, size, path)) => {
            measurements.push(BootMeasurement {
                component: "agent_binary".to_string(),
                path,
                hash,
                size_bytes: size,
                measured: true,
                error: None,
            });
        }
        Err(e) => {
            measurements.push(BootMeasurement {
                component: "agent_binary".to_string(),
                path: "unknown".to_string(),
                hash: String::new(),
                size_bytes: 0,
                measured: false,
                error: Some(e),
            });
        }
    }

    let chain_hash = compute_chain_hash(&measurements);

    BootMeasurementChain {
        measurements,
        chain_hash,
        expected_hashes_available: false,
        tamper_detected: Vec::new(),
        virtual_mode: true,
        measured_at: now,
    }
}

/// Check if rollback should be confirmed (OTA succeeded).
///
/// Called after the agent has been running healthily for the specified duration.
/// Reads boot config; if `rollback_pending` is true, clears it and marks the
/// current slot as `last_good_slot`.
pub fn confirm_boot_success(boot_cfg_path: &Path) -> Result<bool, String> {
    let mut cfg = BootConfig::load(boot_cfg_path);
    if !cfg.rollback_pending {
        return Ok(false); // Nothing to confirm
    }

    cfg.rollback_pending = false;
    cfg.boot_count = 0;
    cfg.last_good_slot = cfg.active_slot.clone();

    cfg.save(boot_cfg_path)
        .map_err(|e| format!("save boot config: {e}"))?;

    Ok(true)
}

/// Generate dm-verity root hash for an image file by calling veritysetup.
///
/// Returns the root hash string on success.
/// Only works on Linux with `veritysetup` installed.
#[cfg(target_os = "linux")]
pub fn generate_verity_hash(image_path: &str, hash_device: &str) -> Result<String, String> {
    let output = std::process::Command::new("veritysetup")
        .args(["format", image_path, hash_device])
        .output()
        .map_err(|e| format!("veritysetup format: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("veritysetup format failed: {stderr}"));
    }

    // Parse root hash from output: "Root hash: <hex>"
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if line.starts_with("Root hash:") {
            if let Some(hash) = line.split(':').nth(1) {
                return Ok(hash.trim().to_string());
            }
        }
    }

    Err("veritysetup did not output root hash".to_string())
}

#[cfg(not(target_os = "linux"))]
pub fn generate_verity_hash(_image_path: &str, _hash_device: &str) -> Result<String, String> {
    Err("dm-verity only available on Linux".to_string())
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_boot_config_default() {
        let cfg = BootConfig::default();
        assert_eq!(cfg.active_slot, "a");
        assert_eq!(cfg.boot_count, 0);
        assert!(!cfg.rollback_pending);
        assert_eq!(cfg.max_boot_attempts, 3);
        assert_eq!(cfg.last_good_slot, "a");
    }

    #[test]
    fn test_boot_config_json_roundtrip() {
        let cfg = BootConfig {
            active_slot: "b".to_string(),
            slot_a_hash: "aaa".to_string(),
            slot_b_hash: "bbb".to_string(),
            slot_a_verity_root: "vra".to_string(),
            slot_b_verity_root: "vrb".to_string(),
            rollback_pending: true,
            boot_count: 2,
            max_boot_attempts: 3,
            last_good_slot: "a".to_string(),
            firmware_version: "0.2.0".to_string(),
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boot.cfg");
        cfg.save(&path).unwrap();

        let loaded = BootConfig::load(&path);
        assert_eq!(loaded.active_slot, "b");
        assert_eq!(loaded.slot_a_hash, "aaa");
        assert_eq!(loaded.slot_b_hash, "bbb");
        assert_eq!(loaded.slot_a_verity_root, "vra");
        assert_eq!(loaded.slot_b_verity_root, "vrb");
        assert!(loaded.rollback_pending);
        assert_eq!(loaded.boot_count, 2);
        assert_eq!(loaded.last_good_slot, "a");
        assert_eq!(loaded.firmware_version, "0.2.0");
    }

    #[test]
    fn test_boot_config_legacy_parse() {
        let legacy = "slot=b\nboot_count=1\nrollback_pending=1\nhash=abc123\n";
        let cfg = BootConfig::parse_legacy(legacy);
        assert_eq!(cfg.active_slot, "b");
        assert_eq!(cfg.boot_count, 1);
        assert!(cfg.rollback_pending);
        assert_eq!(cfg.slot_b_hash, "abc123");
    }

    #[test]
    fn test_boot_config_missing_file() {
        let cfg = BootConfig::load(Path::new("/nonexistent/boot.cfg"));
        assert_eq!(cfg.active_slot, "a");
        assert_eq!(cfg.boot_count, 0);
    }

    #[test]
    fn test_boot_config_active_slot_hash() {
        let mut cfg = BootConfig::default();
        cfg.slot_a_hash = "hash_a".to_string();
        cfg.slot_b_hash = "hash_b".to_string();

        cfg.active_slot = "a".to_string();
        assert_eq!(cfg.active_slot_hash(), "hash_a");

        cfg.active_slot = "b".to_string();
        assert_eq!(cfg.active_slot_hash(), "hash_b");
    }

    #[test]
    fn test_boot_config_inactive_slot() {
        let mut cfg = BootConfig::default();
        cfg.active_slot = "a".to_string();
        assert_eq!(cfg.inactive_slot(), "b");
        cfg.active_slot = "b".to_string();
        assert_eq!(cfg.inactive_slot(), "a");
    }

    #[test]
    fn test_boot_config_set_inactive_hash() {
        let mut cfg = BootConfig::default();
        cfg.active_slot = "a".to_string();
        cfg.set_inactive_slot_hash("new_hash");
        assert_eq!(cfg.slot_b_hash, "new_hash");

        cfg.active_slot = "b".to_string();
        cfg.set_inactive_slot_hash("other_hash");
        assert_eq!(cfg.slot_a_hash, "other_hash");
    }

    #[test]
    fn test_boot_config_set_inactive_verity() {
        let mut cfg = BootConfig::default();
        cfg.active_slot = "a".to_string();
        cfg.set_inactive_verity_root("root_b");
        assert_eq!(cfg.slot_b_verity_root, "root_b");

        cfg.active_slot = "b".to_string();
        cfg.set_inactive_verity_root("root_a");
        assert_eq!(cfg.slot_a_verity_root, "root_a");
    }

    #[test]
    fn test_chain_hash_deterministic() {
        let m1 = BootMeasurement {
            component: "kernel".to_string(),
            path: "/boot/kernel".to_string(),
            hash: "abc123".to_string(),
            size_bytes: 1000,
            measured: true,
            error: None,
        };
        let m2 = BootMeasurement {
            component: "rootfs".to_string(),
            path: "/dev/mmcblk0p2".to_string(),
            hash: "def456".to_string(),
            size_bytes: 2000,
            measured: true,
            error: None,
        };

        let h1 = compute_chain_hash(&[m1.clone(), m2.clone()]);
        let h2 = compute_chain_hash(&[m1.clone(), m2.clone()]);
        assert_eq!(h1, h2, "chain hash should be deterministic");

        // Different order => different hash
        let h3 = compute_chain_hash(&[m2, m1]);
        assert_ne!(h1, h3, "chain hash should depend on order");
    }

    #[test]
    fn test_virtual_measurements() {
        let chain = collect_virtual_measurements(1234567890);
        assert!(chain.virtual_mode);
        assert_eq!(chain.measurements.len(), 3);
        assert_eq!(chain.measurements[0].component, "kernel");
        assert!(!chain.measurements[0].measured);
        assert_eq!(chain.measurements[1].component, "rootfs_slot_a");
        assert!(!chain.measurements[1].measured);
        assert_eq!(chain.measurements[2].component, "agent_binary");
        // agent_binary may or may not be measurable depending on test runner
        assert!(!chain.chain_hash.is_empty());
        assert!(chain.tamper_detected.is_empty());
        assert_eq!(chain.measured_at, 1234567890);
    }

    #[test]
    fn test_confirm_boot_success_no_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boot.cfg");
        let cfg = BootConfig::default(); // rollback_pending = false
        cfg.save(&path).unwrap();

        let result = confirm_boot_success(&path).unwrap();
        assert!(!result, "should return false when no rollback pending");
    }

    #[test]
    fn test_confirm_boot_success_with_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boot.cfg");
        let mut cfg = BootConfig::default();
        cfg.rollback_pending = true;
        cfg.boot_count = 2;
        cfg.active_slot = "b".to_string();
        cfg.save(&path).unwrap();

        let result = confirm_boot_success(&path).unwrap();
        assert!(result, "should return true when rollback confirmed");

        // Verify the config was updated
        let reloaded = BootConfig::load(&path);
        assert!(!reloaded.rollback_pending);
        assert_eq!(reloaded.boot_count, 0);
        assert_eq!(reloaded.last_good_slot, "b");
    }

    #[test]
    fn test_confirm_boot_missing_file() {
        let path = Path::new("/nonexistent/boot.cfg");
        // Default config has rollback_pending=false, so returns Ok(false)
        // but saving will fail
        // Actually BootConfig::load returns default, then we check rollback_pending=false
        let result = confirm_boot_success(path);
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[test]
    fn test_hash_file_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.bin");
        std::fs::write(&path, b"hello world").unwrap();

        let (hash, size) = hash_file(&path).unwrap();
        assert_eq!(size, 11);
        // SHA-256("hello world") = b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9
        assert_eq!(hash, "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9");
    }

    #[test]
    fn test_hash_file_not_found() {
        let result = hash_file(Path::new("/nonexistent/file"));
        assert!(result.is_err());
    }

    #[test]
    fn test_collect_measurements_virtual() {
        let dir = tempfile::tempdir().unwrap();
        let chain = collect_measurements(dir.path(), true);
        assert!(chain.virtual_mode);
        assert_eq!(chain.measurements.len(), 3);
    }

    #[test]
    fn test_generate_verity_hash_non_linux() {
        // On non-Linux, should return error
        if !cfg!(target_os = "linux") {
            let result = generate_verity_hash("/dev/null", "/dev/null");
            assert!(result.is_err());
            assert!(result.unwrap_err().contains("only available on Linux"));
        }
    }
}
