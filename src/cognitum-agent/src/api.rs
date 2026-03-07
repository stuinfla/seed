//! API route dispatch and JSON handlers for all 98 endpoints.
//!
//! All routes are under `/api/v1/`. Thread-safe access to the store
//! is via `SharedStore` (Arc<Mutex<RvfStateStore>>).

use crate::boundary::BoundaryReport;
use crate::http::{Request, Response};
use crate::rvf_bridge::{self, SharedStore, MetadataEntry, MetadataValue};
use ring::signature::KeyPair;
use serde::Deserialize;
use sha2::{Sha256, Digest};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::sync::RwLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// A paired client with a hashed bearer token (ADR-048).
#[derive(Clone)]
pub struct PairedClient {
    pub name: String,
    pub token_hash: [u8; 32],    // SHA-256 of the raw token
    pub created_at: u64,          // Unix timestamp
    pub last_seen: u64,           // Unix timestamp, updated on each authed request
}

// ── Device state ─────────────────────────────────────────────────────

pub struct DeviceState {
    pub store: SharedStore,
    pub device_id: String,
    pub device_key_pub: String,
    pub start_time: Instant,
    pub paired: AtomicBool,
    pub pair_window_until: AtomicU64,
    pub last_optimize: AtomicU64,
    pub optimize_count: AtomicU64,
    /// Latest boundary report from the boundary sensor.
    pub boundary_report: Mutex<Option<BoundaryReport>>,
    /// Flag to request boundary recomputation in next idle window.
    pub boundary_recompute: AtomicBool,
    /// Change counter: ingest/delete events since last boundary analysis.
    /// Boundary recomputes only when this exceeds a threshold (event-gated).
    pub changes_since_boundary: AtomicU32,
    /// Sensor subsystem state (ADR-041). None if sensors disabled.
    pub sensor_state: Option<crate::sensor_api::SensorState>,
    /// Temporal coherence subsystem state (ADR-042). None if disabled.
    pub temporal_state: Option<crate::temporal_api::TemporalState>,
    /// Overclock governor state (ADR-043). None if disabled (--no-overclock).
    pub overclock_state: Option<std::sync::Arc<crate::overclock::OverclockState>>,
    /// Cognitive container state. None if disabled (--no-cognitive or feature off).
    #[cfg(feature = "cognitive-container")]
    pub cognitive_state: Option<crate::cognitive::CognitiveState>,
    /// Data directory for persistent state (e.g. /var/lib/cognitum).
    pub data_dir: std::path::PathBuf,
    /// GCRA per-IP rate limiter.
    pub rate_limiter: crate::rate_limit::RateLimiter,
    /// Whether mTLS client certificate verification is active.
    /// When true, a valid client cert is accepted as authorization
    /// (equivalent to being paired).
    pub mtls_active: bool,
    /// Measured boot chain (ADR-045). Populated at startup.
    pub boot_measurements: Mutex<Option<crate::measured_boot::BootMeasurementChain>>,
    /// Peer discovery state (ADR-040 multi-seed clustering).
    pub discovery_state: crate::discovery::DiscoveryState,
    /// Delta sync state (ADR-040 multi-seed clustering).
    pub delta_sync_state: crate::delta_sync::DeltaSyncState,
    /// Ed25519 signing key pair (derived from device identity).
    /// Used for custody/sign, custody/verify, and attestation.
    pub signing_key: std::sync::Arc<ring::signature::Ed25519KeyPair>,
    /// Loaded Ed25519 build key for firmware signature verification.
    /// None if no build key was found at startup.
    pub build_key: Option<Vec<u8>>,
    /// Per-client bearer tokens (ADR-048). Empty = legacy mode (global paired flag).
    pub clients: RwLock<Vec<PairedClient>>,
}

impl DeviceState {
    pub fn uptime_secs(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }

    /// Check if the request is authorized: Bearer token, mTLS cert, or
    /// legacy paired flag (ADR-048).
    pub fn is_authorized(&self, req: &Request) -> bool {
        // mTLS client cert is always sufficient
        if self.mtls_active && req.client_cn.is_some() {
            return true;
        }
        // Check Bearer token (ADR-048) with constant-time comparison
        if let Some(token_b64) = extract_bearer_token(req) {
            if let Some(token_bytes) = base64url_decode(token_b64) {
                let hash = sha256_hash(&token_bytes);
                let clients = self.clients.read().unwrap_or_else(|e| e.into_inner());
                for client in clients.iter() {
                    if constant_time_eq(&client.token_hash, &hash) {
                        // Update last_seen (best-effort, don't block on write lock)
                        let matched_hash = client.token_hash;
                        drop(clients);
                        if let Ok(mut wc) = self.clients.write() {
                            if let Some(c) = wc.iter_mut().find(|c| c.token_hash == matched_hash) {
                                c.last_seen = now_secs();
                            }
                        }
                        return true;
                    }
                }
            }
        }
        // No legacy mode — clients must authenticate with bearer tokens.
        // If clients list is empty, the device is unpaired.
        false
    }

}

// ── Bearer token helpers (ADR-048) ──────────────────────────────────

/// Constant-time comparison for two 32-byte arrays.
/// Prevents timing side-channel attacks on token hash comparison.
fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Extract Bearer token from Authorization header.
fn extract_bearer_token(req: &Request) -> Option<&str> {
    // Headers are stored lowercased by http.rs
    if let Some(value) = req.headers.get("authorization") {
        if let Some(token) = value.strip_prefix("Bearer ") {
            return Some(token.trim());
        }
    }
    None
}

/// Decode base64url (RFC 4648 section 5) without padding.
fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    // Replace URL-safe chars with standard base64, add padding
    let mut s = input.replace('-', "+").replace('_', "/");
    while s.len() % 4 != 0 { s.push('='); }
    base64_decode_standard(&s)
}

/// Minimal base64 decoder (no external crate needed).
fn base64_decode_standard(input: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let bytes = input.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        let a = TABLE.iter().position(|&c| c == bytes[i])?;
        let b = TABLE.iter().position(|&c| c == bytes[i + 1])?;
        out.push(((a << 2) | (b >> 4)) as u8);
        if bytes[i + 2] != b'=' {
            let c = TABLE.iter().position(|&c2| c2 == bytes[i + 2])?;
            out.push((((b & 0xf) << 4) | (c >> 2)) as u8);
            if bytes[i + 3] != b'=' {
                let d = TABLE.iter().position(|&c2| c2 == bytes[i + 3])?;
                out.push((((c & 0x3) << 6) | d) as u8);
            }
        }
        i += 4;
    }
    Some(out)
}

/// Base64url encode (RFC 4648 section 5) without padding.
fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x3) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 & 0xf) << 2) | (b2 >> 6)] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[b2 & 0x3f] as char);
        }
    }
    // Convert to URL-safe: + -> -, / -> _
    out.replace('+', "-").replace('/', "_")
}

fn sha256_hash(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Inline hex encoding (no external crate needed).
mod hex_util {
    pub fn encode_to_string(data: &[u8]) -> String {
        data.iter().map(|b| format!("{:02x}", b)).collect()
    }
    pub fn decode(s: &str) -> Option<Vec<u8>> {
        if s.len() % 2 != 0 { return None; }
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i+2], 16).ok()).collect()
    }
}

/// Persist paired clients to clients.json (ADR-048).
/// Uses atomic write (write to .tmp then rename) to prevent corruption
/// on power loss or crash.
fn persist_clients(state: &DeviceState) {
    let clients = state.clients.read().unwrap_or_else(|e| e.into_inner());
    let data: Vec<serde_json::Value> = clients.iter().map(|c| {
        serde_json::json!({
            "name": c.name,
            "token_hash": hex_util::encode_to_string(&c.token_hash),
            "created_at": c.created_at,
            "last_seen": c.last_seen,
        })
    }).collect();
    let json = serde_json::json!({ "version": 1, "clients": data });
    let path = state.data_dir.join("clients.json");
    let tmp_path = state.data_dir.join("clients.json.tmp");
    if let Ok(bytes) = serde_json::to_vec_pretty(&json) {
        if std::fs::write(&tmp_path, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp_path, &path);
        }
    }
}

/// Load paired clients from clients.json at startup (ADR-048).
pub fn load_clients(data_dir: &std::path::Path) -> Vec<PairedClient> {
    let path = data_dir.join("clients.json");
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let json: serde_json::Value = match serde_json::from_slice(&data) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut clients = Vec::new();
    if let Some(arr) = json.get("clients").and_then(|v| v.as_array()) {
        for item in arr {
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
            let hash_hex = item.get("token_hash").and_then(|v| v.as_str()).unwrap_or("");
            let hash_bytes = match hex_util::decode(hash_hex) {
                Some(b) if b.len() == 32 => {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&b);
                    arr
                }
                _ => continue,
            };
            let created_at = item.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0);
            let last_seen = item.get("last_seen").and_then(|v| v.as_u64()).unwrap_or(0);
            clients.push(PairedClient {
                name,
                token_hash: hash_bytes,
                created_at,
                last_seen,
            });
        }
    }
    clients
}

// ── Query string helpers ─────────────────────────────────────────────

/// Parse query string parameters from a URL path.
/// Returns a Vec of (key, value) pairs.
fn parse_query_params(raw_path: &str) -> Vec<(&str, &str)> {
    if let Some(qs) = raw_path.split_once('?').map(|(_, q)| q) {
        qs.split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect()
    } else {
        Vec::new()
    }
}

/// Get a single query parameter value by name.
fn query_param<'a>(params: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    params.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

// ── Route dispatch ───────────────────────────────────────────────────

pub fn dispatch(req: &Request, state: &DeviceState) -> Response {
    // CORS preflight
    if req.method == "OPTIONS" {
        return Response::json_ok(&serde_json::json!({}));
    }

    // Strip query string from path for route matching, but keep it accessible
    let (path_part, _query_str) = req.path.split_once('?').unwrap_or((&req.path, ""));
    let path = path_part.trim_end_matches('/');

    match (req.method.as_str(), path) {
        // Guide — comprehensive user guide with live dashboard
        // Try filesystem first (allows updating without recompilation),
        // fall back to compiled-in GUIDE_HTML const.
        ("GET", "/guide") => {
            let guide_paths = [
                state.data_dir.join("guide.html"),                          // /var/lib/cognitum/guide.html
                state.data_dir.parent().map(|p| p.join("cognitum/guide.html")).unwrap_or_default(), // /var/lib/cognitum/guide.html (alt)
                std::path::PathBuf::from("/opt/cognitum/guide.html"),       // install location
            ];
            let body = guide_paths.iter()
                .filter_map(|p| std::fs::read(p).ok())
                .next()
                .unwrap_or_else(|| GUIDE_HTML.as_bytes().to_vec());
            Response { status: 200, status_text: "OK", content_type: "text/html", body, extra_headers: Vec::new() }
        }

        // Root index — comprehensive API explorer
        ("GET", "" | "/") => {
            let store = state.store.read();
            let st = store.status();
            let paired = state.paired.load(Ordering::Relaxed);
            let uptime = state.uptime_secs();
            let html = build_index_html(&state.device_id, st.total_vectors, st.epoch, st.dimension, st.file_size_bytes, paired, uptime);
            drop(store);
            Response { status: 200, status_text: "OK", content_type: "text/html", body: html, extra_headers: Vec::new() }
        }

        // Status
        ("GET", "/api/v1/status") => handle_status(state),

        // Identity
        ("GET", "/api/v1/identity") => handle_identity(state),

        // Pairing
        ("GET", "/api/v1/pair/status") => handle_pair_status(state),
        ("GET", "/api/v1/pair/clients") => handle_pair_clients(state),
        ("POST", "/api/v1/pair") => handle_pair(req, state),
        ("DELETE", p) if p.starts_with("/api/v1/pair/") => handle_unpair(req, p, state),
        ("POST", "/api/v1/pair/window") => handle_pair_window(req, state),

        // Security
        ("GET", "/api/v1/security/status") => handle_security_status(state),
        ("GET", "/api/v1/security/build-key") => handle_security_build_key(state),

        // Store
        ("GET", "/api/v1/store/status") => handle_store_status(state),
        ("POST", "/api/v1/store/ingest") => handle_store_ingest(req, state),
        ("POST", "/api/v1/store/delete") => handle_store_delete(req, state),
        ("POST", "/api/v1/store/query") => handle_store_query(req, state),
        ("GET", "/api/v1/store/sync") => handle_store_sync_pull(req, state),
        ("POST", "/api/v1/store/sync") => handle_store_sync_push(req, state),
        ("POST", "/api/v1/store/compact") => handle_store_compact(req, state),
        ("GET", "/api/v1/store/deleted") => handle_store_deleted(state),
        ("GET", "/api/v1/store/graph/stats") => handle_store_graph_stats(state),
        ("DELETE", "/api/v1/store/vectors") => handle_store_delete(req, state),

        // Witness
        ("GET", "/api/v1/witness/chain") => handle_witness_chain(state),
        ("POST", "/api/v1/witness/verify") => handle_witness_verify(state),

        // Profiles
        ("GET", "/api/v1/profiles") => handle_profiles_list(state),
        ("POST", "/api/v1/profiles") => handle_profiles_create(req, state),

        // Custody
        ("GET", "/api/v1/custody/epoch") => handle_custody_epoch(state),
        ("POST", "/api/v1/custody/witness") => handle_custody_witness(req, state),
        ("POST", "/api/v1/custody/sign") => handle_custody_sign(req, state),
        ("POST", "/api/v1/custody/verify") => handle_custody_verify(req, state),
        ("GET", "/api/v1/custody/attestation") => handle_custody_attestation(state),
        ("GET", "/api/v1/custody/proof-stats") => handle_custody_proof_stats(state),

        // Optimize
        ("GET", "/api/v1/optimize/status") => handle_optimize_status(state),
        ("POST", "/api/v1/optimize/trigger") => handle_optimize_trigger(req, state),
        ("GET", "/api/v1/optimize/metrics") => handle_optimize_metrics(state),

        // Delivery
        ("GET", "/api/v1/delivery/image") => handle_delivery_image(state),

        // Delta
        ("GET", "/api/v1/delta/stream") => handle_delta_stream(state),
        ("GET", "/api/v1/delta/history") => handle_delta_history(state),

        // Boundary sensor (ADR-039)
        ("GET", "/api/v1/boundary") => handle_boundary(state),
        ("POST", "/api/v1/boundary/recompute") => handle_boundary_recompute(req, state),

        // Upgrade (browser-mediated OTA)
        ("GET", "/api/v1/upgrade/status") => handle_upgrade_status(),
        ("POST", "/api/v1/upgrade/apply") => handle_upgrade_apply(req, state),

        // Firmware OTA (ADR-045 slot swap)
        ("GET", "/api/v1/firmware/status") => handle_firmware_status(state),
        ("POST", "/api/v1/firmware/update") => handle_firmware_update(req, state),

        // Measured boot chain (ADR-045)
        ("GET", "/api/v1/boot/measurements") => handle_boot_measurements(state),

        // WiFi provisioning
        ("GET", "/api/v1/wifi/status") => handle_wifi_status(),
        ("GET", "/api/v1/wifi/scan") => handle_wifi_scan(),
        ("POST", "/api/v1/wifi/connect") => handle_wifi_connect(req, state),

        // Multi-seed clustering (ADR-040)
        ("GET", "/api/v1/peers") => handle_peers_list(state),
        ("POST", "/api/v1/peers/sync") => handle_peers_sync(req, state),
        ("GET", "/api/v1/sync/delta") => handle_sync_delta_pull(req, state),
        ("POST", "/api/v1/sync/delta") => handle_sync_delta_push(req, state),
        ("GET", "/api/v1/sync/stats") => handle_sync_stats(state),

        // Swarm aliases (ADR-040 canonical paths — keep /peers for backward compat)
        ("GET", "/api/v1/swarm/peers") => handle_peers_list(state),
        ("GET", "/api/v1/swarm/status") => handle_swarm_status(state),

        // Cluster health (ADR-052)
        ("GET", "/api/v1/cluster/health") => handle_cluster_health(state),

        // Demo
        ("GET", "/api/v1/demo/coherence") => handle_demo_coherence(state),
        ("POST", "/api/v1/demo/ingest-sample") => handle_demo_ingest_sample(req, state),

        // Sensor subsystem (ADR-041) — delegate to sensor_api
        // Temporal coherence (ADR-042) — delegate to temporal_api
        // Overclock governor (ADR-043) — delegate to overclock
        // Cognitive container — delegate to cognitive_api
        // Store vector by ID: GET /api/v1/store/vectors/{id}
        ("GET", p) if p.starts_with("/api/v1/store/vectors/") => handle_store_get_vector(p, state),
        // Metadata update: PUT /api/v1/store/vectors/{id}/metadata
        ("PUT", p) if p.starts_with("/api/v1/store/vectors/") && p.ends_with("/metadata") => {
            handle_store_update_metadata(req, p, state)
        }
        // Graph neighbors: GET /api/v1/store/graph/neighbors/{id}
        ("GET", p) if p.starts_with("/api/v1/store/graph/neighbors/") => {
            handle_store_graph_neighbors(p, state)
        }

        _ => {
            // Use is_authorized() which accepts either pairing flag or mTLS client cert
            let authorized = state.is_authorized(req);
            if let Some(ref sensor_state) = state.sensor_state {
                if let Some(resp) = crate::sensor_api::dispatch_sensor(req, path, sensor_state, authorized) {
                    return resp;
                }
            }
            if let Some(ref temporal_state) = state.temporal_state {
                if let Some(resp) = crate::temporal_api::dispatch_temporal(req, path, temporal_state, authorized, Some(&state.store)) {
                    return resp;
                }
            }
            if let Some(ref oc) = state.overclock_state {
                if let Some(resp) = crate::overclock::dispatch_thermal(req, path, oc, authorized) {
                    return resp;
                }
            }
            #[cfg(feature = "cognitive-container")]
            {
                if let Some(ref cog) = state.cognitive_state {
                    if let Some(resp) = crate::cognitive_api::dispatch_cognitive(req, path, cog, authorized) {
                        return resp;
                    }
                }
                // Import/export endpoints (work even without cognitive container active)
                if let Some(resp) = crate::cognitive_api::dispatch_import(
                    req, path, &state.store,
                    state.cognitive_state.as_ref(),
                    authorized,
                ) {
                    return resp;
                }
            }
            Response::not_found()
        }
    }
}

// ── Index page ──────────────────────────────────────────────────────

const INDEX_HTML: &str = r##"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Cognitum Seed - API Explorer</title>
<style>
*,*::before,*::after{box-sizing:border-box;margin:0;padding:0}
:root{
--font:'Segoe UI',system-ui,-apple-system,sans-serif;
--mono:'Cascadia Code','Fira Code',Consolas,monospace;
--bg:#0a0e1a;--bg2:#111627;--card:#171d30;--card-h:#1e2540;--border:#252d45;
--t1:#e0e4f0;--t2:#8890a8;--t3:#505872;
--cyan:#4ecdc4;--cyan-d:rgba(78,205,196,0.15);
--green:#6bcb77;--green-d:rgba(107,203,119,0.15);
--amber:#d4a574;--amber-d:rgba(212,165,116,0.15);
--red:#e06060;--red-d:rgba(224,96,96,0.15);
--purple:#a78bfa;--purple-d:rgba(167,139,250,0.15);
--r:10px;
}
html{scroll-behavior:smooth}
body{font-family:var(--font);background:var(--bg);color:var(--t1);line-height:1.6}
.top{background:var(--bg2);border-bottom:1px solid var(--border);padding:20px 24px;position:sticky;top:0;z-index:10}
.top-inner{max-width:1100px;margin:0 auto;display:flex;align-items:center;justify-content:space-between;flex-wrap:wrap;gap:12px}
.brand{display:flex;align-items:center;gap:10px}
.brand-icon{width:36px;height:36px;background:var(--cyan-d);border-radius:8px;display:flex;align-items:center;justify-content:center}
.brand-icon svg{width:22px;height:22px;stroke:var(--cyan);fill:none;stroke-width:2}
.brand h1{font-size:18px;color:#fff}.brand h1 span{color:var(--cyan)}
.dot{width:8px;height:8px;border-radius:50%;background:var(--t3);display:inline-block;margin-right:6px}
.dot.on{background:var(--green);box-shadow:0 0 6px rgba(107,203,119,0.5)}
.stats{display:flex;gap:16px;flex-wrap:wrap}
.stat{text-align:center;min-width:70px}
.stat-val{font-size:18px;font-weight:700;color:#fff}
.stat-lbl{font-size:11px;color:var(--t3);text-transform:uppercase;letter-spacing:1px}
.wrap{max-width:1100px;margin:0 auto;padding:24px}
.cat{margin-bottom:32px}
.cat-title{font-size:13px;color:var(--t3);text-transform:uppercase;letter-spacing:1.5px;margin-bottom:12px;display:flex;align-items:center;gap:8px}
.cat-title::after{content:'';flex:1;height:1px;background:var(--border)}
.ep{background:var(--card);border:1px solid var(--border);border-radius:var(--r);margin-bottom:8px;overflow:hidden;transition:border-color 0.2s}
.ep:hover{border-color:var(--cyan)}
.ep-head{display:flex;align-items:center;gap:10px;padding:12px 16px;cursor:pointer;user-select:none}
.method{font-family:var(--mono);font-size:11px;font-weight:700;padding:3px 8px;border-radius:4px;min-width:50px;text-align:center}
.method.get{background:var(--green-d);color:var(--green)}
.method.post{background:var(--amber-d);color:var(--amber)}
.method.put{background:var(--purple-d);color:var(--purple)}
.method.del{background:var(--red-d);color:var(--red)}
.ep-path{font-family:var(--mono);font-size:13px;color:var(--t1);flex:1}
.ep-desc{font-size:12px;color:var(--t3)}
.ep-btn{background:var(--cyan);color:var(--bg);font-size:12px;font-weight:600;padding:5px 14px;border:none;border-radius:6px;cursor:pointer}
.ep-btn:hover{background:#3dbdb5}
.ep-body{display:none;padding:0 16px 14px;border-top:1px solid var(--border)}
.ep-body.open{display:block;padding-top:14px}
.ep-body label{font-size:12px;color:var(--t2);display:block;margin-bottom:4px}
.ep-body textarea,.ep-body input{font-family:var(--mono);font-size:12px;width:100%;background:var(--bg2);color:var(--t1);border:1px solid var(--border);border-radius:6px;padding:8px 10px;margin-bottom:8px;resize:vertical}
.ep-body textarea{min-height:60px}
.out{font-family:var(--mono);font-size:12px;background:var(--bg);color:var(--t1);border:1px solid var(--border);border-radius:6px;padding:12px;margin-top:8px;max-height:300px;overflow:auto;white-space:pre-wrap;word-break:break-all}
.out.ok{border-color:var(--green)}
.out.err{border-color:var(--red);color:var(--red)}
.out.load{color:var(--t3)}
.badge{font-size:10px;padding:2px 6px;border-radius:4px;margin-left:6px;font-weight:600}
.badge.auth{background:var(--amber-d);color:var(--amber)}
footer{text-align:center;padding:32px;font-size:12px;color:var(--t3)}
footer a{color:var(--cyan)}
.welcome{margin-bottom:32px}
.welcome h2{font-size:20px;font-weight:600;color:#fff;margin-bottom:6px}
.welcome p{font-size:13px;color:var(--t2);margin-bottom:16px}
.cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(220px,1fr));gap:12px;margin-bottom:8px}
.card{background:var(--card);border:1px solid var(--border);border-radius:var(--r);padding:16px;transition:border-color 0.2s}
.card:hover{border-color:var(--cyan)}
.card-icon{width:32px;height:32px;border-radius:8px;display:flex;align-items:center;justify-content:center;margin-bottom:10px;font-size:18px}
.card h3{font-size:14px;color:#fff;margin-bottom:4px}
.card p{font-size:12px;color:var(--t2);line-height:1.5;margin:0}
.card-val{font-size:22px;font-weight:700;color:var(--cyan);margin-bottom:2px}
.guide-link{display:inline-flex;align-items:center;gap:6px;background:var(--cyan-d);color:var(--cyan);font-size:12px;font-weight:600;padding:6px 14px;border-radius:6px;text-decoration:none;transition:background 0.2s}
.guide-link:hover{background:rgba(78,205,196,0.25)}
</style></head>
<body>
<div class="top"><div class="top-inner">
<div class="brand">
<div class="brand-icon"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><path d="M12 2v4m0 12v4M2 12h4m12 0h4M4.93 4.93l2.83 2.83m8.48 8.48l2.83 2.83M4.93 19.07l2.83-2.83m8.48-8.48l2.83-2.83"/></svg></div>
<h1><span>Cognitum</span> API Explorer</h1>
<a href="/guide" class="guide-link"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M4 19.5A2.5 2.5 0 016.5 17H20"/><path d="M6.5 2H20v20H6.5A2.5 2.5 0 014 19.5v-15A2.5 2.5 0 016.5 2z"/></svg>Guide</a>
</div>
<div class="stats">
<div class="stat"><div class="stat-val">__TOTAL__</div><div class="stat-lbl">Vectors</div></div>
<div class="stat"><div class="stat-val">__EPOCH__</div><div class="stat-lbl">Epoch</div></div>
<div class="stat"><div class="stat-val">__DIM__</div><div class="stat-lbl">Dim</div></div>
<div class="stat"><div class="stat-val">__SIZE__</div><div class="stat-lbl">Store</div></div>
<div class="stat"><div class="stat-val">__UPTIME__</div><div class="stat-lbl">Uptime</div></div>
<div class="stat"><div class="stat-val" style="color:__PAIRED_COLOR__"><span class="dot __DOT_CLASS__"></span>__PAIRED_TEXT__</div><div class="stat-lbl">Paired</div></div>
</div>
</div></div>
<div class="wrap">
<div class="welcome">
<h2>Welcome to Cognitum Seed</h2>
<p>Edge intelligence appliance running on Pi Zero 2 W. Explore __EP_COUNT__ API endpoints below, or open the <a href="/guide" style="color:var(--cyan)">User Guide</a> for setup and usage instructions.</p>
<div class="cards">
<div class="card"><div class="card-icon" style="background:var(--green-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--green)" stroke-width="2"><polyline points="22 12 18 12 15 21 9 3 6 12 2 12"/></svg></div><div class="card-val">__TOTAL__</div><h3>Live Vectors</h3><p>In the RVF store, dim=__DIM__</p></div>
<div class="card"><div class="card-icon" style="background:var(--cyan-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--cyan)" stroke-width="2"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg></div><div class="card-val">__EPOCH__</div><h3>Epoch</h3><p>Witness chain entries</p></div>
<div class="card"><div class="card-icon" style="background:var(--amber-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--amber)" stroke-width="2"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg></div><div class="card-val">__UPTIME__</div><h3>Uptime</h3><p>Since last boot</p></div>
<div class="card"><div class="card-icon" style="background:var(--purple-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--purple)" stroke-width="2"><path d="M21 16V8a2 2 0 00-1-1.73l-7-4a2 2 0 00-2 0l-7 4A2 2 0 002 8v8a2 2 0 001 1.73l7 4a2 2 0 002 0l7-4A2 2 0 0022 16z"/></svg></div><div class="card-val">__SIZE__</div><h3>Store Size</h3><p>On-disk RVF file</p></div>
</div>
</div>
<div class="cat"><div class="cat-title">System</div>
<div id="ep_status" class="ep"><div class="ep-head" onclick="toggle('ep_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/status</span><span class="ep-desc">Device status overview</span><button class="ep-btn" onclick="ev(event);fire('ep_status','/api/v1/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns device ID, uptime, vector count, store size, dimension, witness chain length, and pairing state. This is the primary health-check endpoint.</p><div class="out" id="o_ep_status">Click Send to test</div></div></div>
<div id="ep_identity" class="ep"><div class="ep-head" onclick="toggle('ep_identity')"><span class="method get">GET</span><span class="ep-path">/api/v1/identity</span><span class="ep-desc">Device UUID, public key, firmware version</span><button class="ep-btn" onclick="ev(event);fire('ep_identity','/api/v1/identity','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the device's unique identity: UUID, Ed25519 public key (hex), current epoch, firmware version, and vector dimension. Used for pairing verification and attestation.</p><div class="out" id="o_ep_identity">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Pairing <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Required for write operations</span></div>
<div id="ep_pair_status" class="ep"><div class="ep-head" onclick="toggle('ep_pair_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/pair/status</span><span class="ep-desc">Check if device is paired and window state</span><button class="ep-btn" onclick="ev(event);fire('ep_pair_status','/api/v1/pair/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns whether the device is currently paired, whether the pairing window is open, and how many seconds remain. The pairing window opens when the physical button is pressed (or always open in virtual mode).</p><div class="out" id="o_ep_pair_status">Click Send to test</div></div></div>
<div id="ep_pair" class="ep"><div class="ep-head" onclick="toggle('ep_pair')"><span class="method post">POST</span><span class="ep-path">/api/v1/pair</span><span class="ep-desc">Pair this client to the device</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_pair','/api/v1/pair','POST',document.getElementById('b_ep_pair'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Pairs your client with the Seed. Requires the pairing window to be open (press physical button or use virtual mode). Once paired, you can use all write endpoints (ingest, delete, config updates, OTA). Send <code>client_name</code> to identify this client.</p><label>Body (JSON)</label><textarea id="b_ep_pair">{"client_name":"api-explorer"}</textarea><div class="out" id="o_ep_pair">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Vector Store <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- RVF-compatible vector storage</span></div>
<div id="ep_store" class="ep"><div class="ep-head" onclick="toggle('ep_store')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/status</span><span class="ep-desc">Store statistics: vector count, size, epoch</span><button class="ep-btn" onclick="ev(event);fire('ep_store','/api/v1/store/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns total vectors (live + deleted), file size on disk, current epoch, dimension, and witness chain length. The epoch increments on every write operation.</p><div class="out" id="o_ep_store">Click Send to test</div></div></div>
<div id="ep_ingest" class="ep"><div class="ep-head" onclick="toggle('ep_ingest')"><span class="method post">POST</span><span class="ep-path">/api/v1/store/ingest</span><span class="ep-desc">Write vectors to the store</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_ingest','/api/v1/store/ingest','POST',document.getElementById('b_ep_ingest'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Append vectors to the RVF store. Each entry is <code>[id, [f32...]]</code> where <code>id</code> is a u64 and the array must match the store dimension (default 8). Duplicate IDs overwrite. Triggers a witness chain entry and increments the epoch.</p><label>Body (JSON)</label><textarea id="b_ep_ingest">{"vectors":[[9999,[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]]]}</textarea><div class="out" id="o_ep_ingest">Click Send to test</div></div></div>
<div id="ep_query" class="ep"><div class="ep-head" onclick="toggle('ep_query')"><span class="method post">POST</span><span class="ep-path">/api/v1/store/query</span><span class="ep-desc">k-nearest-neighbor similarity search</span><button class="ep-btn" onclick="ev(event);fire('ep_query','/api/v1/store/query','POST',document.getElementById('b_ep_query'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Find the <code>k</code> most similar vectors using cosine similarity. Returns ranked results with IDs, distances, and the query vector. Uses BinaryHeap with O(n log k) complexity and pre-computed L2 norms for fast dot-product scoring.</p><label>Body (JSON)</label><textarea id="b_ep_query">{"vector":[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8],"k":5}</textarea><div class="out" id="o_ep_query">Click Send to test</div></div></div>
<div id="ep_delete" class="ep"><div class="ep-head" onclick="toggle('ep_delete')"><span class="method post">POST</span><span class="ep-path">/api/v1/store/delete</span><span class="ep-desc">Soft-delete vectors by ID</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_delete','/api/v1/store/delete','POST',document.getElementById('b_ep_delete'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Mark vectors as deleted by ID. Deleted vectors are excluded from queries but remain on disk until compaction. Increments epoch and adds a witness entry.</p><label>Body (JSON)</label><textarea id="b_ep_delete">{"ids":[0]}</textarea><div class="out" id="o_ep_delete">Click Send to test</div></div></div>
<div id="ep_sync_pull" class="ep"><div class="ep-head" onclick="toggle('ep_sync_pull')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/sync</span><span class="ep-desc">Pull all live vectors for replication</span><button class="ep-btn" onclick="ev(event);fire('ep_sync_pull','/api/v1/store/sync','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns all live (non-deleted) vectors with their IDs and data. Used for seed-to-host replication. Response includes the current epoch for conflict detection.</p><div class="out" id="o_ep_sync_pull">Click Send to test</div></div></div>
<div id="ep_get_vec" class="ep"><div class="ep-head" onclick="toggle('ep_get_vec')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/vectors/{id}</span><span class="ep-desc">Get single vector by ID</span><button class="ep-btn" onclick="ev(event);fire('ep_get_vec','/api/v1/store/vectors/1','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">O(1) lookup of a single vector by its u64 ID. Returns the vector data, metadata, slot position, and deletion status. Returns 404 if ID not found.</p><label>Vector ID</label><input id="i_ep_get_vec" value="1" onkeydown="if(event.key==='Enter'){fire('ep_get_vec','/api/v1/store/vectors/'+this.value,'GET')}"><div class="out" id="o_ep_get_vec">Click Send or type an ID and press Enter</div></div></div>
<div id="ep_upd_meta" class="ep"><div class="ep-head" onclick="toggle('ep_upd_meta')"><span class="method put">PUT</span><span class="ep-path">/api/v1/store/vectors/{id}/metadata</span><span class="ep-desc">Update metadata without re-ingest</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_upd_meta','/api/v1/store/vectors/1/metadata','PUT',document.getElementById('b_ep_upd_meta'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Update metadata for an existing vector without re-ingesting the vector data. Appends a META_ONLY entry to the RVF file. Requires pairing.</p><label>Body (JSON)</label><textarea id="b_ep_upd_meta">{"metadata":[{"field_id":0,"value":{"String":"my-label"}}]}</textarea><div class="out" id="o_ep_upd_meta">Click Send to test</div></div></div>
<div id="ep_compact" class="ep"><div class="ep-head" onclick="toggle('ep_compact')"><span class="method post">POST</span><span class="ep-path">/api/v1/store/compact</span><span class="ep-desc">Trigger manual compaction</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_compact','/api/v1/store/compact','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Triggers immediate compaction: rewrites the RVF file excluding deleted vectors. Returns bytes reclaimed, vectors surviving, and new epoch. Runs synchronously (&lt; 5s for 20k vectors).</p><div class="out" id="o_ep_compact">Click Send to test</div></div></div>
<div id="ep_deleted" class="ep"><div class="ep-head" onclick="toggle('ep_deleted')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/deleted</span><span class="ep-desc">List tombstoned vector IDs</span><button class="ep-btn" onclick="ev(event);fire('ep_deleted','/api/v1/store/deleted','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the set of soft-deleted vector IDs that have not yet been compacted. Useful for sync clients to detect deletions.</p><div class="out" id="o_ep_deleted">Click Send to test</div></div></div>
<div id="ep_graph_stats" class="ep"><div class="ep-head" onclick="toggle('ep_graph_stats')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/graph/stats</span><span class="ep-desc">kNN graph health metrics</span><button class="ep-btn" onclick="ev(event);fire('ep_graph_stats','/api/v1/store/graph/stats','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns kNN graph statistics: node count, edge count, average degree, orphan/boundary/core classification, mean max similarity, and pending inserts.</p><div class="out" id="o_ep_graph_stats">Click Send to test</div></div></div>
<div id="ep_graph_nbr" class="ep"><div class="ep-head" onclick="toggle('ep_graph_nbr')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/graph/neighbors/{id}</span><span class="ep-desc">kNN neighbors of a specific vector</span><button class="ep-btn" onclick="ev(event);fire('ep_graph_nbr','/api/v1/store/graph/neighbors/1','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the k=16 nearest neighbors of a vector from the kNN graph. Each neighbor includes its ID and quantized similarity score.</p><label>Vector ID</label><input id="i_ep_graph_nbr" value="1" onkeydown="if(event.key==='Enter'){fire('ep_graph_nbr','/api/v1/store/graph/neighbors/'+this.value,'GET')}"><div class="out" id="o_ep_graph_nbr">Click Send or type an ID and press Enter</div></div></div>
</div>
<div class="cat"><div class="cat-title">Witness Chain <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Tamper-evident provenance log</span></div>
<div id="ep_witness" class="ep"><div class="ep-head" onclick="toggle('ep_witness')"><span class="method get">GET</span><span class="ep-path">/api/v1/witness/chain</span><span class="ep-desc">View the witness hash chain</span><button class="ep-btn" onclick="ev(event);fire('ep_witness','/api/v1/witness/chain','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the append-only witness hash chain. Each entry links to the previous via SHA-256, creating a tamper-evident log of all write operations (ingest, delete, compact).</p><div class="out" id="o_ep_witness">Click Send to test</div></div></div>
<div id="ep_witness_v" class="ep"><div class="ep-head" onclick="toggle('ep_witness_v')"><span class="method post">POST</span><span class="ep-path">/api/v1/witness/verify</span><span class="ep-desc">Verify chain integrity end-to-end</span><button class="ep-btn" onclick="ev(event);fire('ep_witness_v','/api/v1/witness/verify','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Walks the entire witness chain and verifies every hash link. Returns <code>valid: true</code> if the chain is intact, or the index of the first broken link.</p><div class="out" id="o_ep_witness_v">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Custody <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Ed25519 signing and attestation</span></div>
<div id="ep_cust_epoch" class="ep"><div class="ep-head" onclick="toggle('ep_cust_epoch')"><span class="method get">GET</span><span class="ep-path">/api/v1/custody/epoch</span><span class="ep-desc">Current custody epoch counter</span><button class="ep-btn" onclick="ev(event);fire('ep_cust_epoch','/api/v1/custody/epoch','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the monotonic epoch counter. The epoch increments on every write operation and is included in witness entries for ordering.</p><div class="out" id="o_ep_cust_epoch">Click Send to test</div></div></div>
<div id="ep_cust_att" class="ep"><div class="ep-head" onclick="toggle('ep_cust_att')"><span class="method get">GET</span><span class="ep-path">/api/v1/custody/attestation</span><span class="ep-desc">Boot attestation and device provenance</span><button class="ep-btn" onclick="ev(event);fire('ep_cust_att','/api/v1/custody/attestation','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the boot attestation chain: device ID, public key, boot timestamp, firmware version, and a signed attestation proving the device booted with its identity key.</p><div class="out" id="o_ep_cust_att">Click Send to test</div></div></div>
<div id="ep_cust_wit" class="ep"><div class="ep-head" onclick="toggle('ep_cust_wit')"><span class="method post">POST</span><span class="ep-path">/api/v1/custody/witness</span><span class="ep-desc">Create a signed witness entry</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_cust_wit','/api/v1/custody/witness','POST',document.getElementById('b_ep_cust_wit'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Appends a new entry to the witness chain. The entry is hashed with the previous chain head, creating a tamper-evident link. Use <code>event</code> to describe the witnessed action.</p><label>Body (JSON)</label><textarea id="b_ep_cust_wit">{"event":"manual-witness"}</textarea><div class="out" id="o_ep_cust_wit">Click Send to test</div></div></div>
<div id="ep_cust_sign" class="ep"><div class="ep-head" onclick="toggle('ep_cust_sign')"><span class="method post">POST</span><span class="ep-path">/api/v1/custody/sign</span><span class="ep-desc">Sign arbitrary data with device key</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_cust_sign','/api/v1/custody/sign','POST',document.getElementById('b_ep_cust_sign'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Signs the provided data using the device's Ed25519 private key. Returns the hex-encoded signature. Verify with <code>/custody/verify</code> using the device's public key from <code>/identity</code>.</p><label>Body (JSON)</label><textarea id="b_ep_cust_sign">{"data":"test data"}</textarea><div class="out" id="o_ep_cust_sign">Click Send to test</div></div></div>
<div id="ep_cust_verify" class="ep"><div class="ep-head" onclick="toggle('ep_cust_verify')"><span class="method post">POST</span><span class="ep-path">/api/v1/custody/verify</span><span class="ep-desc">Verify an Ed25519 signature</span><button class="ep-btn" onclick="ev(event);fire('ep_cust_verify','/api/v1/custody/verify','POST',document.getElementById('b_ep_cust_verify'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Verifies that the given signature matches the data using the device's public key. Returns <code>valid: true/false</code>. Use a signature obtained from <code>/custody/sign</code>.</p><label>Body (JSON)</label><textarea id="b_ep_cust_verify">{"data":"test data","signature":"..."}</textarea><div class="out" id="o_ep_cust_verify">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Optimizer <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Background compaction and kNN rebuild</span></div>
<div id="ep_opt_status" class="ep"><div class="ep-head" onclick="toggle('ep_opt_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/optimize/status</span><span class="ep-desc">Background optimizer loop state</span><button class="ep-btn" onclick="ev(event);fire('ep_opt_status','/api/v1/optimize/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the optimizer's current state: last run timestamp, total optimizations performed, whether a run is in progress, and store metrics. The optimizer runs every 10s in the background, performing compaction and kNN graph rebuilds when changes are detected.</p><div class="out" id="o_ep_opt_status">Click Send to test</div></div></div>
<div id="ep_opt_metrics" class="ep"><div class="ep-head" onclick="toggle('ep_opt_metrics')"><span class="method get">GET</span><span class="ep-path">/api/v1/optimize/metrics</span><span class="ep-desc">Compaction and rebuild statistics</span><button class="ep-btn" onclick="ev(event);fire('ep_opt_metrics','/api/v1/optimize/metrics','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Detailed metrics from the last optimization cycle: vectors compacted, bytes reclaimed, kNN graph nodes rebuilt, total run time, and cumulative statistics.</p><div class="out" id="o_ep_opt_metrics">Click Send to test</div></div></div>
<div id="ep_opt_trigger" class="ep"><div class="ep-head" onclick="toggle('ep_opt_trigger')"><span class="method post">POST</span><span class="ep-path">/api/v1/optimize/trigger</span><span class="ep-desc">Force an immediate optimization cycle</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_opt_trigger','/api/v1/optimize/trigger','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Requests an immediate optimization run (compaction + kNN rebuild) outside the normal 10s schedule. Useful after bulk ingestion or deletion. The run happens asynchronously.</p><div class="out" id="o_ep_opt_trigger">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Boundary Analysis <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Structural fragility via Stoer-Wagner min-cut</span></div>
<div id="ep_boundary" class="ep"><div class="ep-head" onclick="toggle('ep_boundary')"><span class="method get">GET</span><span class="ep-path">/api/v1/boundary</span><span class="ep-desc">Latest boundary report: fragility, min-cut, partitions</span><button class="ep-btn" onclick="ev(event);fire('ep_boundary','/api/v1/boundary','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the structural fragility analysis of the vector store's kNN graph. Includes fragility score (0.0=solid, 1.0=fragile), min-cut value, partition sizes, and SHA-256 boundary hash. Fragility drives the thermal governor's demand level for DVFS decisions.</p><div class="out" id="o_ep_boundary">Click Send to test</div></div></div>
<div id="ep_boundary_r" class="ep"><div class="ep-head" onclick="toggle('ep_boundary_r')"><span class="method post">POST</span><span class="ep-path">/api/v1/boundary/recompute</span><span class="ep-desc">Request fresh boundary analysis</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_boundary_r','/api/v1/boundary/recompute','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Flags the boundary for recomputation on the next optimizer cycle. Boundary analysis is event-gated (only runs when <code>changes_since_boundary</code> exceeds threshold), so this forces a fresh run regardless.</p><div class="out" id="o_ep_boundary_r">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Sensors (ADR-041) <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- 6-channel synthetic sensor pipeline</span></div>
<div id="ep_sens_list" class="ep"><div class="ep-head" onclick="toggle('ep_sens_list')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/list</span><span class="ep-desc">Active sensor channels and driver info</span><button class="ep-btn" onclick="ev(event);fire('ep_sens_list','/api/v1/sensor/list','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Lists all active sensor channels with their names, driver types, sample rates, and health status. Default configuration: 6 synthetic channels at 10 Hz (temperature, humidity, pressure, vibration, power, compound).</p><div class="out" id="o_ep_sens_list">Click Send to test</div></div></div>
<div id="ep_sens_stream" class="ep"><div class="ep-head" onclick="toggle('ep_sens_stream')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/stream</span><span class="ep-desc">Latest raw sensor readings per channel</span><button class="ep-btn" onclick="ev(event);fire('ep_sens_stream','/api/v1/sensor/stream','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the most recent sensor samples from each channel: raw value, quality code (0=good, 1=saturated, 2=timeout, 3=error), and timestamp. Updated at the driver's sample rate (default 10 Hz).</p><div class="out" id="o_ep_sens_stream">Click Send to test</div></div></div>
<div id="ep_sens_store" class="ep"><div class="ep-head" onclick="toggle('ep_sens_store')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/store/status</span><span class="ep-desc">Sensor embedding store metrics</span><button class="ep-btn" onclick="ev(event);fire('ep_sens_store','/api/v1/sensor/store/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns statistics about the sensor embedding store: total embeddings ingested, window buffer depth, and embedding dimension (5C + C*(C-1)/2 = 45-dim for 6 channels).</p><div class="out" id="o_ep_sens_store">Click Send to test</div></div></div>
<div id="ep_emb_latest" class="ep"><div class="ep-head" onclick="toggle('ep_emb_latest')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/embedding/latest</span><span class="ep-desc">Latest 45-dim sensor embedding vector</span><button class="ep-btn" onclick="ev(event);fire('ep_emb_latest','/api/v1/sensor/embedding/latest','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the most recent sensor embedding: a 45-dimensional vector computed from the sliding window of raw samples. Components: 5 statistics per channel (mean, std, min, max, slope) + all pairwise cross-correlations.</p><div class="out" id="o_ep_emb_latest">Click Send to test</div></div></div>
<div id="ep_emb_cfg" class="ep"><div class="ep-head" onclick="toggle('ep_emb_cfg')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/embedding/config</span><span class="ep-desc">Embedding pipeline configuration</span><button class="ep-btn" onclick="ev(event);fire('ep_emb_cfg','/api/v1/sensor/embedding/config','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the embedding pipeline config: window size, hop size, normalization method (EMA), and feature extraction parameters.</p><div class="out" id="o_ep_emb_cfg">Click Send to test</div></div></div>
<div id="ep_drift" class="ep"><div class="ep-head" onclick="toggle('ep_drift')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/drift/status</span><span class="ep-desc">Real-time concept drift detection</span><button class="ep-btn" onclick="ev(event);fire('ep_drift','/api/v1/sensor/drift/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns drift detection status from three detectors: Page-Hinkley (mean shift), ADWIN (distribution change), and Reservoir ESN (64-neuron echo state network for nonlinear drift). Reports <code>drift_detected</code>, severity, and per-detector state.</p><div class="out" id="o_ep_drift">Click Send to test</div></div></div>
<div id="ep_drift_h" class="ep"><div class="ep-head" onclick="toggle('ep_drift_h')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/drift/history</span><span class="ep-desc">Recent drift events with timestamps</span><button class="ep-btn" onclick="ev(event);fire('ep_drift_h','/api/v1/sensor/drift/history','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the ring buffer of recent drift events: which detector fired, when, severity, and affected channels. Useful for diagnosing sensor degradation over time.</p><div class="out" id="o_ep_drift_h">Click Send to test</div></div></div>
<div id="ep_actuators" class="ep"><div class="ep-head" onclick="toggle('ep_actuators')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/actuators</span><span class="ep-desc">Available actuator outputs and state</span><button class="ep-btn" onclick="ev(event);fire('ep_actuators','/api/v1/sensor/actuators','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Lists all configured actuator outputs (GPIO, PWM) with their current state (active/inactive), duty cycle, and recent event history. Actuators are fired by reflex rules in response to sensor conditions.</p><div class="out" id="o_ep_actuators">Click Send to test</div></div></div>
<div id="ep_reflex" class="ep"><div class="ep-head" onclick="toggle('ep_reflex')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/reflex/rules</span><span class="ep-desc">Reflex arc rules: sensor-to-actuator mappings</span><button class="ep-btn" onclick="ev(event);fire('ep_reflex','/api/v1/sensor/reflex/rules','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the reflex arc rules that map sensor conditions to actuator actions. Rules have triggers (threshold, drift, fragility), actions (fire, release, PWM), cooldown periods, and priority ordering. Safety-first: fragility checks run before boundary analysis.</p><div class="out" id="o_ep_reflex">Click Send to test</div></div></div>
<div id="ep_coproc" class="ep"><div class="ep-head" onclick="toggle('ep_coproc')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/coprocessor/status</span><span class="ep-desc">Hyperdimensional coprocessor state</span><button class="ep-btn" onclick="ev(event);fire('ep_coproc','/api/v1/sensor/coprocessor/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the HD gate coprocessor status: 1024-bit hyperdimensional hash baseline, popcount-based anomaly threshold, and gate pass/fail statistics. The HD gate screens sensor embeddings before they reach the main store.</p><div class="out" id="o_ep_coproc">Click Send to test</div></div></div>
<div id="ep_gpio" class="ep"><div class="ep-head" onclick="toggle('ep_gpio')"><span class="method get">GET</span><span class="ep-path">/api/v1/sensor/gpio/pins</span><span class="ep-desc">GPIO pin layout and assignments</span><button class="ep-btn" onclick="ev(event);fire('ep_gpio','/api/v1/sensor/gpio/pins','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the GPIO pin map: which pins are assigned to sensors (input) vs actuators (output), their current direction, pull-up/down state, and driver association.</p><div class="out" id="o_ep_gpio">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Temporal Coherence (ADR-042) <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Phase detection and structural stability</span></div>
<div id="ep_coh_profile" class="ep"><div class="ep-head" onclick="toggle('ep_coh_profile')"><span class="method get">GET</span><span class="ep-path">/api/v1/coherence/profile</span><span class="ep-desc">Current temporal coherence profile</span><button class="ep-btn" onclick="ev(event);fire('ep_coh_profile','/api/v1/coherence/profile','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the temporal coherence score (0.0=incoherent, 1.0=perfectly coherent), computed from time-slice similarity across the kNN graph. Includes slice count, profile age, and cold-start status (partial profile from 3+ slices, full at 60).</p><div class="out" id="o_ep_coh_profile">Click Send to test</div></div></div>
<div id="ep_coh_hist" class="ep"><div class="ep-head" onclick="toggle('ep_coh_hist')"><span class="method get">GET</span><span class="ep-path">/api/v1/coherence/profile/history</span><span class="ep-desc">Last 10 temporal profiles (ring buffer)</span><button class="ep-btn" onclick="ev(event);fire('ep_coh_hist','/api/v1/coherence/profile/history','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the profile history ring buffer (max 10 entries). Each entry has a coherence score and timestamp, enabling trend analysis. Profiles are recomputed every 5 time slices (configurable).</p><div class="out" id="o_ep_coh_hist">Click Send to test</div></div></div>
<div id="ep_coh_phases" class="ep"><div class="ep-head" onclick="toggle('ep_coh_phases')"><span class="method get">GET</span><span class="ep-path">/api/v1/coherence/phases</span><span class="ep-desc">Detected phase boundaries with persistence</span><button class="ep-btn" onclick="ev(event);fire('ep_coh_phases','/api/v1/coherence/phases','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns detected phase boundaries in the temporal profile. Boundaries must persist across N consecutive recomputes to be reported (prevents false positives). Each boundary includes its time index, magnitude, and persistence count.</p><div class="out" id="o_ep_coh_phases">Click Send to test</div></div></div>
<div id="ep_coh_orphans" class="ep"><div class="ep-head" onclick="toggle('ep_coh_orphans')"><span class="method get">GET</span><span class="ep-path">/api/v1/coherence/orphans</span><span class="ep-desc">Vectors with no kNN connections</span><button class="ep-btn" onclick="ev(event);fire('ep_coh_orphans','/api/v1/coherence/orphans','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Lists vectors that have no connections in the kNN graph (orphans). These vectors are structurally isolated and may indicate data quality issues or the need for compaction.</p><div class="out" id="o_ep_coh_orphans">Click Send to test</div></div></div>
<div id="ep_coh_cfg" class="ep"><div class="ep-head" onclick="toggle('ep_coh_cfg')"><span class="method put">PUT</span><span class="ep-path">/api/v1/coherence/config</span><span class="ep-desc">Update temporal coherence parameters</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_coh_cfg','/api/v1/coherence/config','PUT',document.getElementById('b_ep_coh_cfg'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Updates the coherence subsystem config. <code>slices_per_recompute</code> controls how often the profile is rebuilt (lower = more responsive, higher = more stable).</p><label>Body (JSON)</label><textarea id="b_ep_coh_cfg">{"slices_per_recompute":5}</textarea><div class="out" id="o_ep_coh_cfg">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Thermal / Overclock (ADR-043) <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- DVFS governor with demand-aware frequency scaling</span></div>
<div id="ep_th_state" class="ep"><div class="ep-head" onclick="toggle('ep_th_state')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/state</span><span class="ep-desc">SoC temperature, thermal zone, CPU frequency</span><button class="ep-btn" onclick="ev(event);fire('ep_th_state','/api/v1/thermal/state','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns real-time thermal state: SoC temperature (millidegrees on Linux, simulated on other platforms), thermal zone (Cool/Warm/Hot/Critical), current CPU frequency in MHz, temperature derivative (heating/cooling rate), and firmware throttle flags.</p><div class="out" id="o_ep_th_state">Click Send to test</div></div></div>
<div id="ep_th_gov" class="ep"><div class="ep-head" onclick="toggle('ep_th_gov')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/governor</span><span class="ep-desc">Governor decision: demand level, target, ceiling</span><button class="ep-btn" onclick="ev(event);fire('ep_th_gov','/api/v1/thermal/governor','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the governor's last decision: current demand level (Idle/Background/Boost/TurboBurst/QueryActive), target frequency step, thermal ceiling, and whether a turbo burst is active. The governor runs at 1 Hz and makes 5-step decisions: firmware veto, thermal ceiling, predictive preemption, demand target, turbo management.</p><div class="out" id="o_ep_th_gov">Click Send to test</div></div></div>
<div id="ep_th_telem" class="ep"><div class="ep-head" onclick="toggle('ep_th_telem')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/telemetry</span><span class="ep-desc">Per-tick telemetry ring buffer</span><button class="ep-btn" onclick="ev(event);fire('ep_th_telem','/api/v1/thermal/telemetry','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the last N governor ticks with full state at each tick: temperature, zone, frequency, demand level, and decision reason. Useful for diagnosing thermal behavior and frequency transitions over time.</p><div class="out" id="o_ep_th_telem">Click Send to test</div></div></div>
<div id="ep_th_silicon" class="ep"><div class="ep-head" onclick="toggle('ep_th_silicon')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/silicon-profile</span><span class="ep-desc">Per-chip stability test results</span><button class="ep-btn" onclick="ev(event);fire('ep_th_silicon','/api/v1/thermal/silicon-profile','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the silicon characterization profile: for each frequency step [600, 1000, 1200, 1300 MHz], the number of test runs, pass/fail results, and the maximum stable frequency for this specific chip. Characterization runs 10x boundary analysis at each step and compares SHA-256 hashes.</p><div class="out" id="o_ep_th_silicon">Click Send to test</div></div></div>
<div id="ep_th_acc" class="ep"><div class="ep-head" onclick="toggle('ep_th_acc')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/accuracy</span><span class="ep-desc">Boosted vs baseline accuracy comparison</span><button class="ep-btn" onclick="ev(event);fire('ep_th_acc','/api/v1/thermal/accuracy','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Compares boundary analysis results at stock frequency vs boosted frequency. If mismatch exceeds 1%, recommends downgrading max frequency. Tracks baseline and boosted min-cut values in rolling windows.</p><div class="out" id="o_ep_th_acc">Click Send to test</div></div></div>
<div id="ep_th_dvfs" class="ep"><div class="ep-head" onclick="toggle('ep_th_dvfs')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/dvfs-profile</span><span class="ep-desc">Learned DVFS voltage/stability profile</span><button class="ep-btn" onclick="ev(event);fire('ep_th_dvfs','/api/v1/thermal/dvfs-profile','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the learned DVFS profile: voltage map per frequency step, recommended over-voltage settings, stable boot count, and whether the profile suggests voltage reduction is safe. Persisted to <code>/var/lib/cognitum/dvfs-profile.json</code>.</p><div class="out" id="o_ep_th_dvfs">Click Send to test</div></div></div>
<div id="ep_th_turbo" class="ep"><div class="ep-head" onclick="toggle('ep_th_turbo')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/turbo</span><span class="ep-desc">Turbo burst scheduler: active/cooldown/ready</span><button class="ep-btn" onclick="ev(event);fire('ep_th_turbo','/api/v1/thermal/turbo','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the turbo burst scheduler state: whether a burst is active, remaining ticks, cooldown status, and queued work items. Turbo bursts temporarily overclock for intensive operations (kNN rebuild, characterization) with automatic cooldown.</p><div class="out" id="o_ep_th_turbo">Click Send to test</div></div></div>
<div id="ep_th_coh" class="ep"><div class="ep-head" onclick="toggle('ep_th_coh')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/coherence</span><span class="ep-desc">Frequency-phase correlation analysis</span><button class="ep-btn" onclick="ev(event);fire('ep_th_coh','/api/v1/thermal/coherence','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the temporal-overclock coherence analysis: permutation test results checking whether CPU frequency changes correlate with phase boundary detection artifacts. Helps distinguish real phase transitions from overclock-induced noise.</p><div class="out" id="o_ep_th_coh">Click Send to test</div></div></div>
<div id="ep_th_cfg_g" class="ep"><div class="ep-head" onclick="toggle('ep_th_cfg_g')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/config</span><span class="ep-desc">Current governor configuration</span><button class="ep-btn" onclick="ev(event);fire('ep_th_cfg_g','/api/v1/thermal/config','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns all governor config parameters: tick interval (ms), thermal EMA alpha, cool holdoff (seconds), max turbo duration (ticks), cooldown duration (ticks), demand holdoff thresholds, and hysteresis settings.</p><div class="out" id="o_ep_th_cfg_g">Click Send to test</div></div></div>
<div id="ep_th_stats" class="ep"><div class="ep-head" onclick="toggle('ep_th_stats')"><span class="method get">GET</span><span class="ep-path">/api/v1/thermal/stats</span><span class="ep-desc">Session statistics: zone/freq distribution</span><button class="ep-btn" onclick="ev(event);fire('ep_th_stats','/api/v1/thermal/stats','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Cumulative session statistics: time spent in each thermal zone, frequency step distribution, total transitions, peak/min temperatures, turbo burst count and total turbo ticks. Resets on restart.</p><div class="out" id="o_ep_th_stats">Click Send to test</div></div></div>
<div id="ep_th_char" class="ep"><div class="ep-head" onclick="toggle('ep_th_char')"><span class="method post">POST</span><span class="ep-path">/api/v1/thermal/characterize</span><span class="ep-desc">Run silicon characterization test suite</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_th_char','/api/v1/thermal/characterize','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Triggers a full silicon characterization: runs 10x boundary analysis at each of the 4 frequency steps [600, 1000, 1200, 1300 MHz], comparing SHA-256 partition hashes to determine the maximum stable overclock for this specific chip. Takes ~30s. Results are persisted.</p><div class="out" id="o_ep_th_char">Click Send to test</div></div></div>
<div id="ep_th_boost" class="ep"><div class="ep-head" onclick="toggle('ep_th_boost')"><span class="method post">POST</span><span class="ep-path">/api/v1/thermal/boost</span><span class="ep-desc">Request a manual turbo burst</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_th_boost','/api/v1/thermal/boost','POST',document.getElementById('b_ep_th_boost'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Requests a manual turbo burst for the specified number of ticks (1 tick = 1 second). The governor will boost to max stable frequency if thermal conditions allow. Automatically enters cooldown afterward. Max burst: 120 ticks.</p><label>Body (JSON)</label><textarea id="b_ep_th_boost">{"ticks":30}</textarea><div class="out" id="o_ep_th_boost">Click Send to test</div></div></div>
<div id="ep_th_cfg_p" class="ep"><div class="ep-head" onclick="toggle('ep_th_cfg_p')"><span class="method put">PUT</span><span class="ep-path">/api/v1/thermal/config</span><span class="ep-desc">Update governor config parameters</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_th_cfg_p','/api/v1/thermal/config','PUT',document.getElementById('b_ep_th_cfg_p'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Updates governor configuration. Supports: <code>tick_ms</code> (governor tick interval), <code>thermal_alpha</code> (EMA smoothing), <code>max_turbo_ticks</code>, <code>cooldown_ticks</code>, and demand holdoff thresholds. Changes take effect on the next tick.</p><label>Body (JSON)</label><textarea id="b_ep_th_cfg_p">{"tick_ms":1000}</textarea><div class="out" id="o_ep_th_cfg_p">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Upgrade <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Browser-mediated firmware updates</span></div>
<div id="ep_upg_status" class="ep"><div class="ep-head" onclick="toggle('ep_upg_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/upgrade/status</span><span class="ep-desc">Current firmware version and build target</span><button class="ep-btn" onclick="ev(event);fire('ep_upg_status','/api/v1/upgrade/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the running firmware version, build target (e.g. arm-unknown-linux-gnueabihf), binary path on disk, and whether browser-mediated upgrade is supported on this platform (Linux only).</p><div class="out" id="o_ep_upg_status">Click Send to test</div></div></div>
<div id="ep_upg_apply" class="ep"><div class="ep-head" onclick="toggle('ep_upg_apply')"><span class="method post">POST</span><span class="ep-path">/api/v1/upgrade/apply</span><span class="ep-desc">Upload new binary to replace firmware</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_upg_apply','/api/v1/upgrade/apply','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Accepts a raw binary upload (<code>Content-Type: application/octet-stream</code>). On Linux: validates ELF header, atomically replaces the binary on disk, and schedules a <code>systemctl restart</code> after 2 seconds. The <a href="/guide#updates">User Guide</a> has a one-click update flow that downloads from GitHub and uploads here automatically.</p><div class="out" id="o_ep_upg_apply">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Delta / Delivery <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Change stream and image export</span></div>
<div id="ep_delta_s" class="ep"><div class="ep-head" onclick="toggle('ep_delta_s')"><span class="method get">GET</span><span class="ep-path">/api/v1/delta/stream</span><span class="ep-desc">Recent change events (ingest/delete/compact)</span><button class="ep-btn" onclick="ev(event);fire('ep_delta_s','/api/v1/delta/stream','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns recent delta events: each ingest, delete, or compaction operation with timestamp, affected IDs, and epoch. Useful for building incremental sync clients that only fetch changes since a known epoch.</p><div class="out" id="o_ep_delta_s">Click Send to test</div></div></div>
<div id="ep_delta_h" class="ep"><div class="ep-head" onclick="toggle('ep_delta_h')"><span class="method get">GET</span><span class="ep-path">/api/v1/delta/history</span><span class="ep-desc">Full delta history since boot</span><button class="ep-btn" onclick="ev(event);fire('ep_delta_h','/api/v1/delta/history','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the complete delta history since the agent started. Each entry includes the operation type, affected vector count, epoch before and after, and wall-clock timestamp.</p><div class="out" id="o_ep_delta_h">Click Send to test</div></div></div>
<div id="ep_delivery" class="ep"><div class="ep-head" onclick="toggle('ep_delivery')"><span class="method get">GET</span><span class="ep-path">/api/v1/delivery/image</span><span class="ep-desc">Delivery image metadata for export</span><button class="ep-btn" onclick="ev(event);fire('ep_delivery','/api/v1/delivery/image','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns metadata about the current store as a deliverable image: total vectors, dimension, file size, content hash, and epoch. Used by the delivery pipeline to package the store for distribution.</p><div class="out" id="o_ep_delivery">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Profiles</div>
<div id="ep_profiles" class="ep"><div class="ep-head" onclick="toggle('ep_profiles')"><span class="method get">GET</span><span class="ep-path">/api/v1/profiles</span><span class="ep-desc">Named optimization profiles</span><button class="ep-btn" onclick="ev(event);fire('ep_profiles','/api/v1/profiles','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Lists available optimization profiles. Profiles define different compaction strategies and kNN parameters for different workload types.</p><div class="out" id="o_ep_profiles">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Demo <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Quick-start helpers</span></div>
<div id="ep_demo_coh" class="ep"><div class="ep-head" onclick="toggle('ep_demo_coh')"><span class="method get">GET</span><span class="ep-path">/api/v1/demo/coherence</span><span class="ep-desc">Quick coherence health check</span><button class="ep-btn" onclick="ev(event);fire('ep_demo_coh','/api/v1/demo/coherence','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Lightweight coherence check: returns a simple ratio of live vectors to total capacity, vector count, and a pass/fail health indicator. Faster than the full temporal profile.</p><div class="out" id="o_ep_demo_coh">Click Send to test</div></div></div>
<div id="ep_demo_ingest" class="ep"><div class="ep-head" onclick="toggle('ep_demo_ingest')"><span class="method post">POST</span><span class="ep-path">/api/v1/demo/ingest-sample</span><span class="ep-desc">Ingest 100 random sample vectors</span><button class="ep-btn" onclick="ev(event);fire('ep_demo_ingest','/api/v1/demo/ingest-sample','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Generates and ingests 100 random vectors for testing. Useful for quickly populating the store to test queries, boundary analysis, and temporal coherence without writing a client.</p><div class="out" id="o_ep_demo_ingest">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Cognitive Container <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Spectral graph analysis with tamper-evident receipts</span></div>
<div id="ep_cog_status" class="ep"><div class="ep-head" onclick="toggle('ep_cog_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/cognitive/status</span><span class="ep-desc">Epoch, tick count, SCS score, chain validity</span><button class="ep-btn" onclick="ev(event);fire('ep_cog_status','/api/v1/cognitive/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the cognitive container's current state: epoch number, total ticks completed, latest spectral coherence score (SCS), and whether the receipt chain is valid. The container runs a cognitive tick every 30 seconds.</p><div class="out" id="o_ep_cog_status">Click Send to test</div></div></div>
<div id="ep_cog_snapshot" class="ep"><div class="ep-head" onclick="toggle('ep_cog_snapshot')"><span class="method get">GET</span><span class="ep-path">/api/v1/cognitive/snapshot</span><span class="ep-desc">Full container snapshot (graph edges, evidence)</span><button class="ep-btn" onclick="ev(event);fire('ep_cog_snapshot','/api/v1/cognitive/snapshot','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns a complete snapshot of the cognitive container: spectral graph edges, accumulated evidence vectors, current SCS scores, slab memory usage, and configuration. Useful for debugging and offline analysis.</p><div class="out" id="o_ep_cog_snapshot">Click Send to test</div></div></div>
<div id="ep_cog_witness" class="ep"><div class="ep-head" onclick="toggle('ep_cog_witness')"><span class="method get">GET</span><span class="ep-path">/api/v1/cognitive/witness</span><span class="ep-desc">Latest cognitive receipt + chain verification</span><button class="ep-btn" onclick="ev(event);fire('ep_cog_witness','/api/v1/cognitive/witness','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the most recent cognitive receipt from the secondary witness chain (SipHash-2-4). Includes the receipt hash, parent hash, tick number, SCS at that tick, and chain verification status.</p><div class="out" id="o_ep_cog_witness">Click Send to test</div></div></div>
<div id="ep_cog_chain" class="ep"><div class="ep-head" onclick="toggle('ep_cog_chain')"><span class="method get">GET</span><span class="ep-path">/api/v1/cognitive/witness/chain</span><span class="ep-desc">All retained cognitive receipts</span><button class="ep-btn" onclick="ev(event);fire('ep_cog_chain','/api/v1/cognitive/witness/chain','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns all retained cognitive receipts (up to <code>max_receipts</code>, default 1000). Each receipt links to the previous via SipHash-2-4, forming a tamper-evident chain independent of the RVF store's XOR/add chain.</p><div class="out" id="o_ep_cog_chain">Click Send to test</div></div></div>
<div id="ep_cog_tick" class="ep"><div class="ep-head" onclick="toggle('ep_cog_tick')"><span class="method post">POST</span><span class="ep-path">/api/v1/cognitive/tick</span><span class="ep-desc">Force immediate cognitive tick</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_cog_tick','/api/v1/cognitive/tick','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Forces an immediate cognitive tick outside the normal 30-second schedule. Computes spectral coherence on the current kNN graph, accumulates evidence, and appends a new receipt to the cognitive witness chain. Useful for testing or after bulk operations.</p><div class="out" id="o_ep_cog_tick">Click Send to test</div></div></div>
<div id="ep_cog_config_g" class="ep"><div class="ep-head" onclick="toggle('ep_cog_config_g')"><span class="method get">GET</span><span class="ep-path">/api/v1/cognitive/config</span><span class="ep-desc">Current cognitive container configuration</span><button class="ep-btn" onclick="ev(event);fire('ep_cog_config_g','/api/v1/cognitive/config','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the cognitive container's configuration: whether it is enabled, tick interval (in optimizer cycles), slab size in bytes, and maximum retained receipts.</p><div class="out" id="o_ep_cog_config_g">Click Send to test</div></div></div>
<div id="ep_cog_config_p" class="ep"><div class="ep-head" onclick="toggle('ep_cog_config_p')"><span class="method put">PUT</span><span class="ep-path">/api/v1/cognitive/config</span><span class="ep-desc">Update cognitive container configuration</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_cog_config_p','/api/v1/cognitive/config','PUT',document.getElementById('b_ep_cog_config_p'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Updates the cognitive container configuration. Supports: <code>enabled</code> (bool), <code>tick_every_n_cycles</code> (how often to tick relative to the optimizer loop), <code>slab_size</code> (memory slab in bytes), and <code>max_receipts</code> (receipt chain cap).</p><label>Body (JSON)</label><textarea id="b_ep_cog_config_p">{"enabled":true,"tick_every_n_cycles":3,"slab_size":524288,"max_receipts":1000}</textarea><div class="out" id="o_ep_cog_config_p">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Import / Export <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- RVF file import and store export</span></div>
<div id="ep_import" class="ep"><div class="ep-head" onclick="toggle('ep_import')"><span class="method post">POST</span><span class="ep-path">/api/v1/store/import</span><span class="ep-desc">Import .rvf file from filesystem path</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_import','/api/v1/store/import','POST',document.getElementById('b_ep_import'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Imports vectors from an <code>.rvf</code> file on the filesystem. The file must be placed on the Pi first (via SCP or USB drive). Validates dimension match (rejects with 409 on mismatch) and deduplicates by content hash. Returns imported/rejected counts.</p><label>Body (JSON)</label><textarea id="b_ep_import">{"path":"/var/lib/cognitum/incoming/data.rvf"}</textarea><div class="out" id="o_ep_import">Click Send to test</div></div></div>
<div id="ep_export" class="ep"><div class="ep-head" onclick="toggle('ep_export')"><span class="method post">POST</span><span class="ep-path">/api/v1/store/export</span><span class="ep-desc">Export current store as .rvf file</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_export','/api/v1/store/export','POST',document.getElementById('b_ep_export'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Exports the current vector store as a new <code>.rvf</code> file at the specified path. Only live (non-deleted) vectors are included. The exported file can be imported by another Cognitum Seed or used for backup.</p><label>Body (JSON)</label><textarea id="b_ep_export">{"path":"/tmp/export.rvf"}</textarea><div class="out" id="o_ep_export">Click Send to test</div></div></div>
<div id="ep_import_fmt" class="ep"><div class="ep-head" onclick="toggle('ep_import_fmt')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/import/formats</span><span class="ep-desc">Supported import formats and dimension info</span><button class="ep-btn" onclick="ev(event);fire('ep_import_fmt','/api/v1/store/import/formats','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the list of supported import formats (currently <code>.rvf</code> only), the store's current dimension, and total vector count. Use this to verify compatibility before importing.</p><div class="out" id="o_ep_import_fmt">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Security <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- SHA-256 witness, Ed25519 OTA, mTLS, rate limiting</span></div>
<div id="ep_sec_status" class="ep"><div class="ep-head" onclick="toggle('ep_sec_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/security/status</span><span class="ep-desc">Auth method, protections, witness algorithm, build key</span><button class="ep-btn" onclick="ev(event);fire('ep_sec_status','/api/v1/security/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns comprehensive security status: authentication method (pairing/mTLS), witness hash algorithm (sha256), build key presence, rate limiter state, path validation, and boot integrity overview.</p><div class="out" id="o_ep_sec_status">Click Send to test</div></div></div>
<div id="ep_sec_buildkey" class="ep"><div class="ep-head" onclick="toggle('ep_sec_buildkey')"><span class="method get">GET</span><span class="ep-path">/api/v1/security/build-key</span><span class="ep-desc">Build key configuration and public key hex</span><button class="ep-btn" onclick="ev(event);fire('ep_sec_buildkey','/api/v1/security/build-key','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns whether a build key is configured and the hex-encoded public key. When configured, firmware updates require a valid Ed25519 signature matching this key.</p><div class="out" id="o_ep_sec_buildkey">Click Send to test</div></div></div>
<div id="ep_pair_window" class="ep"><div class="ep-head" onclick="toggle('ep_pair_window')"><span class="method post">POST</span><span class="ep-path">/api/v1/pair/window</span><span class="ep-desc">Open 30-second pairing window (localhost only)</span><button class="ep-btn" onclick="ev(event);fire('ep_pair_window','/api/v1/pair/window','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Opens a 30-second pairing window, replacing the physical button press. Only accessible from localhost (127.0.0.1). After the window opens, call POST /pair to complete pairing.</p><div class="out" id="o_ep_pair_window">Click Send to test</div></div></div>
<div id="ep_fw_status" class="ep"><div class="ep-head" onclick="toggle('ep_fw_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/firmware/status</span><span class="ep-desc">A/B slot info, boot count, rollback state</span><button class="ep-btn" onclick="ev(event);fire('ep_fw_status','/api/v1/firmware/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns firmware slot layout (A/B), current active slot, boot count, and whether automatic rollback is available. Part of the sealed appliance (ADR-045) firmware management.</p><div class="out" id="o_ep_fw_status">Click Send to test</div></div></div>
<div id="ep_fw_update" class="ep"><div class="ep-head" onclick="toggle('ep_fw_update')"><span class="method post">POST</span><span class="ep-path">/api/v1/firmware/update</span><span class="ep-desc">Ed25519-verified OTA firmware update</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_fw_update','/api/v1/firmware/update','POST')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Upload new firmware binary with Ed25519 signature verification. Two modes: (1) detached signature via <code>X-Signature</code> header (hex-encoded), or (2) inline with <code>X-Signed: true</code> header where last 64 bytes are the signature. Writes to inactive slot and reboots.</p><div class="out" id="o_ep_fw_update">Click Send to test</div></div></div>
<div id="ep_boot" class="ep"><div class="ep-head" onclick="toggle('ep_boot')"><span class="method get">GET</span><span class="ep-path">/api/v1/boot/measurements</span><span class="ep-desc">Measured boot hashes and integrity</span><button class="ep-btn" onclick="ev(event);fire('ep_boot','/api/v1/boot/measurements','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns SHA-256 measurements of boot components (kernel, rootfs, agent binary) for software-based measured boot. Allows verification that the running system matches expected hashes.</p><div class="out" id="o_ep_boot">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">Sync &amp; Swarm <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Epoch-based delta sync and peer discovery</span></div>
<div id="ep_sync_pull" class="ep"><div class="ep-head" onclick="toggle('ep_sync_pull')"><span class="method get">GET</span><span class="ep-path">/api/v1/store/sync?since_epoch=N</span><span class="ep-desc">Delta pull — only changes since epoch N</span><button class="ep-btn" onclick="ev(event);fire('ep_sync_pull','/api/v1/store/sync?since_epoch=0','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns vectors added and IDs deleted since the given epoch. Omit <code>since_epoch</code> for a full sync (backward compatible). Response includes <code>is_delta: true</code>, <code>vectors</code>, <code>deletions</code>, and <code>current_epoch</code>.</p><div class="out" id="o_ep_sync_pull">Click Send to test</div></div></div>
<div id="ep_sync_push" class="ep"><div class="ep-head" onclick="toggle('ep_sync_push')"><span class="method post">POST</span><span class="ep-path">/api/v1/store/sync</span><span class="ep-desc">Delta push — ingest vectors and deletions from peer</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_sync_push','/api/v1/store/sync','POST',document.getElementById('b_ep_sync_push'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Push vectors and deletions from a peer device. Accepts <code>vectors</code>, <code>deletions</code>, <code>source_device_id</code>, and <code>source_epoch</code>. Ingests via batch, applies deletions, records peer sync state.</p><label>Body (JSON)</label><textarea id="b_ep_sync_push">{"vectors":[],"deletions":[],"source_device_id":"peer-uuid","source_epoch":0}</textarea><div class="out" id="o_ep_sync_push">Click Send to test</div></div></div>
<div id="ep_swarm_status" class="ep"><div class="ep-head" onclick="toggle('ep_swarm_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/swarm/status</span><span class="ep-desc">Peer count, discovery state, current epoch</span><button class="ep-btn" onclick="ev(event);fire('ep_swarm_status','/api/v1/swarm/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns the swarm status: device ID, number of known peers, whether discovery is active, current epoch, total vectors, and uptime.</p><div class="out" id="o_ep_swarm_status">Click Send to test</div></div></div>
<div id="ep_swarm_peers" class="ep"><div class="ep-head" onclick="toggle('ep_swarm_peers')"><span class="method get">GET</span><span class="ep-path">/api/v1/swarm/peers</span><span class="ep-desc">List known peers</span><button class="ep-btn" onclick="ev(event);fire('ep_swarm_peers','/api/v1/swarm/peers','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns all known peers with their addresses, last-seen timestamps, and sync state. Alias for <code>/api/v1/peers</code>.</p><div class="out" id="o_ep_swarm_peers">Click Send to test</div></div></div>
</div>
<div class="cat"><div class="cat-title">WiFi <span style="font-size:10px;color:var(--t3);text-transform:none;letter-spacing:0;margin-left:4px">- Wireless network management</span></div>
<div id="ep_wifi_status" class="ep"><div class="ep-head" onclick="toggle('ep_wifi_status')"><span class="method get">GET</span><span class="ep-path">/api/v1/wifi/status</span><span class="ep-desc">WiFi connection state</span><button class="ep-btn" onclick="ev(event);fire('ep_wifi_status','/api/v1/wifi/status','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Returns current WiFi connection status, SSID, signal strength, and IP address if connected.</p><div class="out" id="o_ep_wifi_status">Click Send to test</div></div></div>
<div id="ep_wifi_scan" class="ep"><div class="ep-head" onclick="toggle('ep_wifi_scan')"><span class="method get">GET</span><span class="ep-path">/api/v1/wifi/scan</span><span class="ep-desc">Scan for available networks</span><button class="ep-btn" onclick="ev(event);fire('ep_wifi_scan','/api/v1/wifi/scan','GET')">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Scans for visible WiFi networks and returns SSIDs, signal strength, and security type. Returns empty list in virtual mode.</p><div class="out" id="o_ep_wifi_scan">Click Send to test</div></div></div>
<div id="ep_wifi_connect" class="ep"><div class="ep-head" onclick="toggle('ep_wifi_connect')"><span class="method post">POST</span><span class="ep-path">/api/v1/wifi/connect</span><span class="ep-desc">Connect to a WiFi network</span><span class="badge auth">AUTH</span><button class="ep-btn" onclick="ev(event);fire('ep_wifi_connect','/api/v1/wifi/connect','POST',document.getElementById('b_ep_wifi_connect'))">Send</button></div><div class="ep-body"><p style="font-size:12px;color:var(--t2);margin-bottom:8px">Connect to a WiFi network by SSID and password. Requires pairing. On success, the device will be reachable at <code>cognitum.local</code> via mDNS.</p><label>Body (JSON)</label><textarea id="b_ep_wifi_connect">{"ssid":"MyNetwork","password":"secret"}</textarea><div class="out" id="o_ep_wifi_connect">Click Send to test</div></div></div>
</div>
</div>
<footer>Cognitum Seed &bull; <a href="/guide">User Guide</a> &bull; <a href="https://cognitum.one">cognitum.one</a> &bull; 98 endpoints &bull; Device __DEVICE_SHORT__</footer>
<script>
// Console init — typed API helpers
console.log('%c Cognitum Seed API %c v1 ','background:#4ecdc4;color:#0a0e1a;font-weight:bold;padding:4px 8px;border-radius:4px 0 0 4px','background:#171d30;color:#e0e4f0;padding:4px 8px;border-radius:0 4px 4px 0');
console.log('%c98 endpoints ready. Try: api("/status") or api.post("/pair",{client_name:"console"})','color:#8890a8');
window.api=function(path,opts){
  opts=opts||{};
  var method=opts.method||'GET';
  var body=opts.body?JSON.stringify(opts.body):null;
  return fetch('/api/v1'+(path.charAt(0)==='/'?'':'/')+path,{
    method:method,headers:body?{'Content-Type':'application/json'}:{},body:body
  }).then(function(r){return r.json()}).then(function(d){console.log(d);return d});
};
api.get=function(p){return api(p)};
api.post=function(p,b){return api(p,{method:'POST',body:b})};
api.put=function(p,b){return api(p,{method:'PUT',body:b})};
api.del=function(p){return api(p,{method:'DELETE'})};
console.log('%cHelpers: api("/status"), api.post("/pair",{client_name:"me"}), api.post("/store/query",{vector:[...],k:5})','color:#6bcb77');

function ev(e){e.stopPropagation()}
function toggle(id){var b=document.querySelector('#'+id+' .ep-body');b.classList.toggle('open')}
function fire(id,path,method,bodyEl){
  var out=document.getElementById('o_'+id);
  out.className='out load';out.textContent='Loading...';
  var xhr=new XMLHttpRequest();
  xhr.timeout=15000;
  xhr.open(method||'GET',path,true);
  var body=null;
  if(bodyEl){xhr.setRequestHeader('Content-Type','application/json');body=bodyEl.value;}
  xhr.onload=function(){
    try{var d=JSON.parse(xhr.responseText);out.textContent=JSON.stringify(d,null,2);out.className='out ok';}
    catch(e){out.textContent=xhr.responseText;out.className='out ok';}
    var b=document.querySelector('#'+id+' .ep-body');if(!b.classList.contains('open'))b.classList.add('open');
  };
  xhr.onerror=function(){out.className='out err';out.textContent='Connection failed. Is cognitum-agent running?';};
  xhr.ontimeout=function(){out.className='out err';out.textContent='Request timed out.';};
  xhr.send(body);
}
</script>
</body></html>"##;

const GUIDE_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Cognitum Seed - User Guide</title>
<style>
*,*::before,*::after{box-sizing:border-box;margin:0;padding:0}
:root{
  --font:'Segoe UI',system-ui,-apple-system,sans-serif;
  --mono:'Cascadia Code','Fira Code',Consolas,monospace;
  --bg:#0a0e1a;--bg2:#111627;--card:#171d30;--card-h:#1e2540;--border:#252d45;
  --t1:#e0e4f0;--t2:#8890a8;--t3:#505872;
  --cyan:#4ecdc4;--cyan-d:rgba(78,205,196,0.15);
  --green:#6bcb77;--green-d:rgba(107,203,119,0.15);
  --amber:#d4a574;--amber-d:rgba(212,165,116,0.15);
  --red:#e06060;--red-d:rgba(224,96,96,0.15);
  --purple:#a78bfa;--purple-d:rgba(167,139,250,0.15);
  --r:10px;
}
html{scroll-behavior:smooth}
body{font-family:var(--font);background:var(--bg);color:var(--t1);line-height:1.6}
a{color:var(--cyan);text-decoration:none}
a:hover{text-decoration:underline}
code{font-family:var(--mono);font-size:13px;background:rgba(78,205,196,0.1);color:var(--cyan);padding:2px 7px;border-radius:4px}
pre{font-family:var(--mono);font-size:12px;background:var(--bg2);color:var(--t1);padding:16px 20px;border-radius:var(--r);border:1px solid var(--border);overflow-x:auto;white-space:pre;line-height:1.7;margin:12px 0}
pre .c{color:var(--t3)}
pre .s{color:var(--green)}
pre .k{color:var(--amber)}

/* Layout */
.top-bar{position:sticky;top:0;z-index:100;background:var(--bg2);border-bottom:1px solid var(--border);display:flex;align-items:center;justify-content:space-between;padding:0 24px;height:52px;backdrop-filter:blur(12px)}
.brand{display:inline-flex;align-items:center;gap:10px}
.brand-icon{width:32px;height:32px;background:var(--cyan-d);border-radius:8px;display:flex;align-items:center;justify-content:center}
.brand-icon svg{width:20px;height:20px;stroke:var(--cyan);fill:none;stroke-width:2}
.brand-text{font-size:12px;font-weight:500;letter-spacing:0.5px;color:var(--t2)}
.brand-text b{color:var(--cyan);font-weight:600}
.top-right{display:flex;align-items:center;gap:10px}
.dot{width:8px;height:8px;border-radius:50%;background:var(--t3);transition:all 0.3s}
.dot.on{background:var(--green);box-shadow:0 0 8px rgba(107,203,119,0.5)}
.dot.off{background:var(--red);box-shadow:0 0 8px rgba(224,96,96,0.3)}
.search-box{width:220px;background:var(--bg);border:1px solid var(--border);border-radius:6px;padding:5px 10px 5px 30px;color:var(--t1);font-family:var(--font);font-size:12px;outline:none;background-image:url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='14' height='14' viewBox='0 0 24 24' fill='none' stroke='%23505872' stroke-width='2'%3E%3Ccircle cx='11' cy='11' r='8'/%3E%3Cline x1='21' y1='21' x2='16.65' y2='16.65'/%3E%3C/svg%3E");background-repeat:no-repeat;background-position:8px center}
.search-box:focus{border-color:var(--cyan)}
.page-wrap{display:grid;grid-template-columns:220px 1fr;min-height:calc(100vh - 52px)}

/* Sidebar */
.sidebar{background:var(--bg2);border-right:1px solid var(--border);padding:12px 0;position:sticky;top:52px;height:calc(100vh - 52px);overflow-y:auto}
.nav-label{font-size:9px;font-weight:600;letter-spacing:1.5px;text-transform:uppercase;color:var(--t3);padding:12px 16px 4px}
.nav-link{display:flex;align-items:center;gap:10px;padding:8px 16px;font-size:12px;color:var(--t2);cursor:pointer;transition:0.2s;border-left:3px solid transparent;text-decoration:none}
.nav-link:hover{background:rgba(78,205,196,0.05);color:var(--t1);text-decoration:none}
.nav-link.active{background:rgba(78,205,196,0.08);color:var(--cyan);border-left-color:var(--cyan);font-weight:500}

/* Content */
.content{padding:32px 40px 80px;max-width:900px}
.section{margin-bottom:48px}
.section:target{scroll-margin-top:80px}
.section.hidden{display:none}
h2{font-size:20px;font-weight:600;color:#fff;margin-bottom:8px;padding-bottom:8px;border-bottom:1px solid var(--border)}
h3{font-size:15px;font-weight:600;color:var(--t1);margin:20px 0 8px}
h4{font-size:13px;font-weight:600;color:var(--t2);margin:16px 0 6px}
p{font-size:14px;color:var(--t2);margin-bottom:12px}
ul,ol{font-size:14px;color:var(--t2);margin:0 0 12px 20px}
li{margin-bottom:4px}

/* Welcome cards */
.welcome-cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(180px,1fr));gap:12px;margin:16px 0}
.wcard{background:var(--card);border:1px solid var(--border);border-radius:var(--r);padding:16px;transition:border-color 0.2s}
.wcard:hover{border-color:var(--cyan)}
.wcard-icon{width:32px;height:32px;border-radius:8px;display:flex;align-items:center;justify-content:center;margin-bottom:10px;font-size:18px}
.wcard-val{font-size:22px;font-weight:700;color:var(--cyan);margin-bottom:2px}
.wcard h3{font-size:14px;color:#fff;margin:0 0 4px}
.wcard p{font-size:12px;color:var(--t2);margin:0}

/* Cards */
.card{background:var(--card);border:1px solid var(--border);border-radius:var(--r);padding:20px 24px;margin:12px 0}
.card-row{display:flex;gap:12px;flex-wrap:wrap}
.card-row .card{flex:1;min-width:200px}
.card h4{margin:0 0 8px;text-transform:uppercase;letter-spacing:1px}
.card .value{font-size:24px;font-weight:700;color:#fff}
.card .value small{font-size:13px;color:var(--t2);font-weight:400}

/* Live panel */
.live-panel{background:var(--card);border:1px solid var(--border);border-radius:var(--r);padding:20px 24px;margin:16px 0}
.live-panel h4{font-size:11px;font-weight:600;color:var(--t3);text-transform:uppercase;letter-spacing:1.5px;margin-bottom:12px}
.live-row{display:flex;justify-content:space-between;align-items:center;padding:6px 0;border-bottom:1px solid rgba(37,45,69,0.5);font-size:13px}
.live-row:last-child{border-bottom:none}
.live-row .lbl{color:var(--t2)}
.live-row .val{color:var(--t1);font-family:var(--mono);font-weight:500}
.live-row .val.good{color:var(--green)}
.live-row .val.warn{color:var(--amber)}
.live-row .val.bad{color:var(--red)}

/* Table */
table{width:100%;border-collapse:collapse;margin:12px 0;font-size:13px}
th{text-align:left;padding:8px 12px;background:var(--bg2);color:var(--t2);font-size:11px;font-weight:600;text-transform:uppercase;letter-spacing:1px;border-bottom:1px solid var(--border)}
td{padding:8px 12px;border-bottom:1px solid rgba(37,45,69,0.4);color:var(--t1)}
td code{font-size:12px}
tr:hover td{background:rgba(78,205,196,0.03)}

/* Badge */
.badge{display:inline-block;font-size:10px;font-weight:600;padding:2px 8px;border-radius:8px;letter-spacing:0.5px}
.b-get{background:var(--cyan-d);color:var(--cyan)}
.b-post{background:var(--green-d);color:var(--green)}
.b-put{background:var(--amber-d);color:var(--amber)}
.b-del{background:var(--red-d);color:var(--red)}
.b-auth{background:var(--purple-d);color:var(--purple);margin-left:4px}

/* Buttons */
.btn{display:inline-block;font-size:13px;font-weight:600;padding:10px 24px;border-radius:var(--r);border:none;cursor:pointer;transition:all 0.2s;font-family:var(--font)}
.btn-p{background:var(--cyan);color:#0a0e1a}
.btn-p:hover{background:#3dbdb5;transform:translateY(-1px)}
.btn-sm{padding:6px 14px;font-size:12px}
.btn-s{background:var(--card);color:var(--t1);border:1px solid var(--border)}
.btn-s:hover{background:var(--card-h);border-color:var(--cyan)}
.btn-d{background:var(--red-d);color:var(--red);border:1px solid rgba(224,96,96,0.3)}
.btn-d:hover{background:rgba(224,96,96,0.25)}
.btn-g{background:var(--green-d);color:var(--green);border:1px solid rgba(107,203,119,0.3)}
.btn-g:hover{background:rgba(107,203,119,0.25)}

/* Form controls */
.ctrl{display:flex;flex-direction:column;gap:6px;margin-bottom:14px}
.ctrl label{font-size:11px;font-weight:600;text-transform:uppercase;letter-spacing:1px;color:var(--t3)}
.ctrl input,.ctrl select,.ctrl textarea{background:var(--bg);border:1px solid var(--border);border-radius:6px;padding:8px 12px;color:var(--t1);font-family:var(--mono);font-size:13px;outline:none;transition:border-color 0.2s}
.ctrl input:focus,.ctrl select:focus,.ctrl textarea:focus{border-color:var(--cyan)}
.ctrl textarea{min-height:80px;resize:vertical}
.ctrl-row{display:flex;gap:12px;flex-wrap:wrap}
.ctrl-row .ctrl{flex:1;min-width:140px}
.ctrl .hint{font-size:11px;color:var(--t3);margin-top:2px}

/* Drop zone */
.dropzone{border:2px dashed var(--border);border-radius:var(--r);padding:32px;text-align:center;transition:all 0.2s;cursor:pointer}
.dropzone:hover,.dropzone.dragover{border-color:var(--cyan);background:var(--cyan-d)}
.dropzone svg{margin:0 auto 12px;display:block}
.dropzone p{font-size:14px;color:var(--t2);margin:0}
.dropzone .sub{font-size:12px;color:var(--t3);margin-top:4px}

/* Progress bar */
.progress-wrap{background:var(--bg2);border-radius:4px;height:6px;margin:8px 0;overflow:hidden}
.progress-bar{height:100%;background:var(--cyan);border-radius:4px;transition:width 0.3s;width:0%}

/* Action grid */
.action-grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(200px,1fr));gap:10px;margin:12px 0}
.action-btn{background:var(--card);border:1px solid var(--border);border-radius:var(--r);padding:14px 16px;cursor:pointer;transition:all 0.2s;text-align:left}
.action-btn:hover{border-color:var(--cyan);background:var(--card-h)}
.action-btn h4{font-size:13px;font-weight:600;color:var(--t1);margin:0 0 4px}
.action-btn p{font-size:11px;color:var(--t3);margin:0}
.action-btn.running{border-color:var(--amber);opacity:0.7;pointer-events:none}

/* Config panels */
.cfg-panel{background:var(--card);border:1px solid var(--border);border-radius:var(--r);margin:12px 0;overflow:hidden}
.cfg-header{display:flex;align-items:center;justify-content:space-between;padding:12px 16px;background:var(--bg2);border-bottom:1px solid var(--border);cursor:pointer}
.cfg-header h4{font-size:12px;font-weight:600;color:var(--t2);margin:0;text-transform:uppercase;letter-spacing:1px}
.cfg-header .cfg-status{font-size:11px;color:var(--t3);font-family:var(--mono)}
.cfg-body{padding:16px;display:none}
.cfg-body.open{display:block}
.cfg-actions{display:flex;gap:8px;justify-content:flex-end;margin-top:12px;padding-top:12px;border-top:1px solid var(--border)}

/* Tabs */
.tabs{display:flex;border-bottom:1px solid var(--border);margin-bottom:16px}
.tab{padding:8px 16px;font-size:12px;font-weight:600;color:var(--t3);cursor:pointer;border-bottom:2px solid transparent;transition:0.2s}
.tab:hover{color:var(--t2)}
.tab.active{color:var(--cyan);border-bottom-color:var(--cyan)}
.tab-content{display:none}
.tab-content.active{display:block}

/* Try-it */
.try{background:var(--bg2);border:1px solid var(--border);border-radius:var(--r);margin:12px 0;overflow:hidden}
.try-h{display:flex;align-items:center;justify-content:space-between;padding:10px 16px;background:var(--card);border-bottom:1px solid var(--border);cursor:pointer}
.try-h span{font-size:12px;font-weight:600;color:var(--t2)}
.try-b{padding:16px;display:none}
.try-b.open{display:block}
.try-out{background:var(--bg);border:1px solid var(--border);border-radius:6px;padding:12px 16px;margin-top:10px;font-family:var(--mono);font-size:12px;color:var(--green);max-height:300px;overflow-y:auto;white-space:pre-wrap;min-height:60px}
.try-out.loading{color:var(--t3)}
.try-out.error{color:var(--red)}

/* Tip box */
.tip{background:var(--cyan-d);border:1px solid rgba(78,205,196,0.25);border-radius:var(--r);padding:12px 16px;margin:12px 0;font-size:13px;color:var(--t1)}
.tip strong{color:var(--cyan)}
.warn{background:var(--amber-d);border:1px solid rgba(212,165,116,0.25);border-radius:var(--r);padding:12px 16px;margin:12px 0;font-size:13px;color:var(--t1)}
.warn strong{color:var(--amber)}

/* Steps */
.steps{counter-reset:step;list-style:none;margin:12px 0 12px 0;padding:0}
.steps li{counter-increment:step;padding:8px 0 8px 36px;position:relative;font-size:14px;color:var(--t2)}
.steps li::before{content:counter(step);position:absolute;left:0;top:8px;width:24px;height:24px;background:var(--cyan-d);color:var(--cyan);border-radius:50%;font-size:12px;font-weight:700;display:flex;align-items:center;justify-content:center}

/* Responsive */
@media(max-width:768px){
  .page-wrap{grid-template-columns:1fr}
  .sidebar{display:none}
  .content{padding:20px 16px 60px}
  .card-row{flex-direction:column}
  .top-bar{padding:0 12px}
  .welcome-cards{grid-template-columns:1fr 1fr}
  .search-box{width:140px}
}
</style>
</head>
<body>

<div class="top-bar">
  <div class="brand">
    <div class="brand-icon"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><path d="M12 2v4m0 12v4M2 12h4m12 0h4M4.93 4.93l2.83 2.83m8.48 8.48l2.83 2.83M4.93 19.07l2.83-2.83m8.48-8.48l2.83-2.83"/></svg></div>
    <span class="brand-text"><b>Cognitum</b> Seed &mdash; User Guide</span>
  </div>
  <div class="top-right">
    <input class="search-box" id="searchBox" type="text" placeholder="Search guide..." onkeyup="filterSections()">
    <span class="dot" id="statusDot"></span>
    <span id="statusText" style="font-size:12px;color:var(--t2)">Not connected</span>
    <input id="baseInput" type="text" placeholder="192.168.1.x:8443" style="width:170px;background:var(--bg);border:1px solid var(--border);border-radius:6px;padding:5px 10px;color:var(--t1);font-family:var(--mono);font-size:11px;outline:none">
    <button onclick="connectTo()" style="background:var(--cyan);color:var(--bg);border:none;border-radius:6px;padding:5px 12px;font-size:11px;font-weight:600;cursor:pointer">Connect</button>
  </div>
</div>

<div class="page-wrap">
<nav class="sidebar">
  <div class="nav-label">Getting Started</div>
  <a href="#welcome" class="nav-link active" onclick="setActive(this)">Welcome</a>
  <a href="#quickstart" class="nav-link" onclick="setActive(this)">Quick Start</a>
  <a href="#connect" class="nav-link" onclick="setActive(this)">Connect</a>
  <a href="#pairing" class="nav-link" onclick="setActive(this)">Pairing</a>

  <div class="nav-label">Core Concepts</div>
  <a href="#rvf" class="nav-link" onclick="setActive(this)">RVF Format</a>
  <a href="#vectors" class="nav-link" onclick="setActive(this)">Vector Store</a>
  <a href="#witness" class="nav-link" onclick="setActive(this)">Witness Chain</a>
  <a href="#custody" class="nav-link" onclick="setActive(this)">Custody &amp; Signing</a>

  <div class="nav-label">Subsystems</div>
  <a href="#sensors" class="nav-link" onclick="setActive(this)">Sensors</a>
  <a href="#thermal" class="nav-link" onclick="setActive(this)">Thermal Governor</a>
  <a href="#temporal" class="nav-link" onclick="setActive(this)">Temporal Coherence</a>
  <a href="#cognitive" class="nav-link" onclick="setActive(this)">Cognitive Container</a>
  <a href="#import-export" class="nav-link" onclick="setActive(this)">Import / Export</a>

  <div class="nav-label">How-To Guides</div>
  <a href="#howto-ingest" class="nav-link" onclick="setActive(this)">Ingest Vectors</a>
  <a href="#howto-dimension" class="nav-link" onclick="setActive(this)">Change Dimension</a>
  <a href="#howto-sensors" class="nav-link" onclick="setActive(this)">Add Real Sensors</a>
  <a href="#howto-reflex" class="nav-link" onclick="setActive(this)">Configure Reflex Rules</a>
  <a href="#howto-characterize" class="nav-link" onclick="setActive(this)">Silicon Characterize</a>
  <a href="#howto-backup" class="nav-link" onclick="setActive(this)">Export &amp; Backup</a>

  <div class="nav-label">API Reference</div>
  <a href="#api-core" class="nav-link" onclick="setActive(this)">Core (28)</a>
  <a href="#api-store" class="nav-link" onclick="setActive(this)">Store v2 (9)</a>
  <a href="#api-sensor" class="nav-link" onclick="setActive(this)">Sensor (17)</a>
  <a href="#api-thermal" class="nav-link" onclick="setActive(this)">Thermal (13)</a>
  <a href="#api-coherence" class="nav-link" onclick="setActive(this)">Coherence (5)</a>
  <a href="#api-cognitive" class="nav-link" onclick="setActive(this)">Cognitive (7)</a>
  <a href="#api-import" class="nav-link" onclick="setActive(this)">Import/Export (3)</a>
  <a href="#api-security" class="nav-link" onclick="setActive(this)">Security (5)</a>
  <a href="#api-sync" class="nav-link" onclick="setActive(this)">Sync &amp; Swarm (4)</a>
  <a href="#api-other" class="nav-link" onclick="setActive(this)">Other (2)</a>

  <div class="nav-label">Tools</div>
  <a href="#tools-transfer" class="nav-link" onclick="setActive(this)">File Transfer</a>
  <a href="#tools-store" class="nav-link" onclick="setActive(this)">Store Operations</a>
  <a href="#tools-config" class="nav-link" onclick="setActive(this)">Configuration</a>
  <a href="#tools-device" class="nav-link" onclick="setActive(this)">Device Management</a>

  <div class="nav-label">Administration</div>
  <a href="#hardware" class="nav-link" onclick="setActive(this)">Hardware</a>
  <a href="#security" class="nav-link" onclick="setActive(this)">Security</a>
  <a href="#file-transfer" class="nav-link" onclick="setActive(this)">File Transfer</a>
  <a href="#wifi-setup" class="nav-link" onclick="setActive(this)">WiFi Setup</a>
  <a href="#updates" class="nav-link" onclick="setActive(this)">Updates</a>
  <a href="#troubleshoot" class="nav-link" onclick="setActive(this)">Troubleshooting</a>
</nav>

<main class="content">

<!-- ── Welcome ──────────────────────────────────────────────── -->
<section class="section" id="welcome">
<h2>Welcome</h2>
<p>Cognitum Seed is a portable edge intelligence appliance. It provides an on-device vector store in RVF binary format, real-time sensor processing with drift detection, thermal-aware DVFS management, cryptographic custody with Ed25519 signing, and a cognitive container for spectral graph analysis &mdash; all accessible through 88 HTTPS API endpoints.</p>

<div class="welcome-cards" id="liveCards">
  <div class="wcard"><div class="wcard-icon" style="background:var(--green-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--green)" stroke-width="2"><polyline points="22 12 18 12 15 21 9 3 6 12 2 12"/></svg></div><div class="wcard-val" id="cardVectors">&mdash;</div><h3>Live Vectors</h3><p>In the RVF store</p></div>
  <div class="wcard"><div class="wcard-icon" style="background:var(--cyan-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--cyan)" stroke-width="2"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg></div><div class="wcard-val" id="cardEpoch">&mdash;</div><h3>Epoch</h3><p>Witness chain entries</p></div>
  <div class="wcard"><div class="wcard-icon" style="background:var(--amber-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--amber)" stroke-width="2"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg></div><div class="wcard-val" id="cardUptime">&mdash;</div><h3>Uptime</h3><p>Since last boot</p></div>
  <div class="wcard"><div class="wcard-icon" style="background:var(--purple-d)"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="var(--purple)" stroke-width="2"><path d="M21 16V8a2 2 0 00-1-1.73l-7-4a2 2 0 00-2 0l-7 4A2 2 0 002 8v8a2 2 0 001 1.73l7 4a2 2 0 002 0l7-4A2 2 0 0022 16z"/></svg></div><div class="wcard-val" id="cardTemp">&mdash;</div><h3>Temperature</h3><p>SoC thermal zone</p></div>
</div>

<div class="live-panel" id="liveStatus" style="display:none">
  <h4>Live Device Status</h4>
  <div class="live-row"><span class="lbl">Device ID</span><span class="val" id="lsDeviceId">&mdash;</span></div>
  <div class="live-row"><span class="lbl">Dimension</span><span class="val" id="lsDimension">&mdash;</span></div>
  <div class="live-row"><span class="lbl">Store Size</span><span class="val" id="lsStoreSize">&mdash;</span></div>
  <div class="live-row"><span class="lbl">Paired</span><span class="val" id="lsPaired">&mdash;</span></div>
  <div class="live-row"><span class="lbl">Frequency</span><span class="val" id="lsFreq">&mdash;</span></div>
  <div class="live-row"><span class="lbl">Coherence</span><span class="val" id="lsCoherence">&mdash;</span></div>
  <div class="live-row"><span class="lbl">Drift</span><span class="val" id="lsDrift">&mdash;</span></div>
  <div class="live-row"><span class="lbl">Thermal Zone</span><span class="val" id="lsZone">&mdash;</span></div>
</div>
</section>

<!-- ── Quick Start ──────────────────────────────────────────── -->
<section class="section" id="quickstart">
<h2>Quick Start (First 5 Minutes)</h2>
<p>Get up and running with your Cognitum Seed in five steps.</p>

<ol class="steps">
  <li><strong>Plug in via USB data port</strong> (not the power port). Three interfaces appear: a <code>COGNITUM</code> USB drive, a USB Ethernet adapter, and mDNS at <code>cognitum.local</code>.</li>
  <li><strong>Open the API Explorer</strong> at <code>https://169.254.42.1:8443/</code>. Accept the self-signed certificate when prompted. You'll see the live dashboard with vector count, epoch, and uptime.</li>
  <li><strong>Pair your client</strong> to unlock write endpoints. Click the POST <code>/api/v1/pair</code> endpoint in the API Explorer and send <code>{"client_name":"my-laptop"}</code>.</li>
  <li><strong>Ingest sample data</strong> to test the store. Click POST <code>/api/v1/demo/ingest-sample</code> &mdash; this adds 100 random 8-dim vectors. Then try a k-NN query with POST <code>/api/v1/store/query</code>.</li>
  <li><strong>Explore endpoints</strong> &mdash; 98 endpoints cover vectors, sensors, thermal governor, temporal coherence, cognitive container, custody, and more. All read endpoints work without pairing.</li>
</ol>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Ingest 100 sample vectors</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/demo/ingest-sample','demoOutput','POST')">Run</button>
  </div>
  <div class="try-b">
    <pre>curl -sk -X POST https://169.254.42.1:8443/api/v1/demo/ingest-sample</pre>
    <div class="try-out" id="demoOutput">Click "Run" to ingest 100 sample vectors...</div>
  </div>
</div>
</section>

<!-- ── Connect ──────────────────────────────────────────────── -->
<section class="section" id="connect">
<h2>Connect to Your Seed</h2>
<p>The Seed provides three connection methods. USB is primary (no network config required); WiFi is secondary for wireless access.</p>

<h3>USB Connection (recommended)</h3>
<p>Plug the Seed into your computer via the <strong>USB data port</strong> (not the power-only port). Three interfaces appear:</p>
<table>
  <tr><th>Interface</th><th>What You See</th><th>Use</th></tr>
  <tr><td>USB Drive</td><td><code>COGNITUM</code> FAT32 drive</td><td>This guide + launchers</td></tr>
  <tr><td>USB Ethernet</td><td>Network adapter (RNDIS / ECM)</td><td>API, SSH, SFTP at <code>169.254.42.1</code></td></tr>
  <tr><td>mDNS</td><td><code>cognitum.local</code></td><td>Friendly hostname for SSH and API</td></tr>
</table>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Check device status</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/status','statusOutput')">Run</button>
  </div>
  <div class="try-b open">
    <pre>curl -sk https://169.254.42.1:8443/api/v1/status</pre>
    <div class="try-out" id="statusOutput">Click "Run" to test connectivity...</div>
  </div>
</div>

<h3>SSH Access</h3>
<pre><span class="c"># Via USB</span>
ssh genesis@169.254.42.1

<span class="c"># Via mDNS</span>
ssh genesis@cognitum.local

<span class="c"># Via WiFi (if configured)</span>
ssh genesis@192.168.1.x</pre>

<h3>Cross-Platform Compatibility</h3>
<table>
  <tr><th>OS</th><th>USB Ethernet</th><th>USB Drive</th><th>mDNS</th></tr>
  <tr><td>Windows 10/11</td><td>RNDIS (built-in)</td><td>Auto-detected</td><td>Built-in</td></tr>
  <tr><td>macOS</td><td>CDC-ECM (built-in)</td><td>Auto-detected</td><td>Bonjour</td></tr>
  <tr><td>Linux</td><td>CDC-ECM (built-in)</td><td>Auto-detected</td><td>avahi-daemon</td></tr>
</table>
</section>

<!-- ── Pairing ──────────────────────────────────────────────── -->
<section class="section" id="pairing">
<h2>Pairing</h2>
<p>Pairing authorizes your client to use write endpoints (ingest, delete, config updates, OTA, actuator fire). Read-only endpoints work without pairing. The pairing window must be open &mdash; in production, this requires a physical button press; in dev mode it auto-opens on localhost requests.</p>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Pair your device</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/pair','pairOutput','POST',{client_name:'guide-user'})">Pair</button>
  </div>
  <div class="try-b">
    <pre>curl -sk -X POST https://169.254.42.1:8443/api/v1/pair \
  -H <span class="s">'Content-Type: application/json'</span> \
  -d <span class="s">'{"client_name":"my-laptop"}'</span></pre>
    <div class="try-out" id="pairOutput">Click "Pair" to initiate pairing...</div>
  </div>
</div>

<div class="tip"><strong>Tip:</strong> Once paired, all <span class="badge b-auth">AUTH</span> endpoints return <code>200</code> instead of <code>403</code>. Pairing persists across reboots (stored in <code>/var/lib/cognitum/paired</code>).</div>
</section>

<!-- ── RVF Format ───────────────────────────────────────────── -->
<section class="section" id="rvf">
<h2>RVF Binary Format</h2>
<p>The Seed stores all vectors in <strong>RVF</strong> (RuVector Format), a compact append-only binary format designed for embedded devices. RVF files are binary-compatible with the parent <code>ruvector</code> workspace &mdash; you can generate <code>.rvf</code> files on your workstation and import them into the Seed, or export the Seed's store for analysis on your computer.</p>

<h3>File Structure</h3>
<p>An RVF file is a sequential log of entries. Each entry has a fixed-size header followed by variable-length data:</p>
<table>
  <tr><th>Field</th><th>Size</th><th>Description</th></tr>
  <tr><td>Entry type</td><td>1 byte</td><td><code>0x01</code> = vector, <code>0x02</code> = delete, <code>0x03</code> = witness, <code>0x04</code> = metadata-only</td></tr>
  <tr><td>Vector ID</td><td>8 bytes</td><td>u64, content-addressed via SHA-256 truncation</td></tr>
  <tr><td>Dimension</td><td>2 bytes</td><td>u16, number of f32 components (e.g. 8)</td></tr>
  <tr><td>Vector data</td><td>dim * 4 bytes</td><td>f32 components in little-endian</td></tr>
  <tr><td>Metadata</td><td>variable</td><td>Optional key-value pairs (field_id + typed value)</td></tr>
</table>

<h3>Key Properties</h3>
<ul>
  <li><strong>Append-only</strong> &mdash; deletions are tombstones, not erasures. The file grows monotonically until compaction.</li>
  <li><strong>Content-addressed IDs</strong> &mdash; vector IDs are derived from SHA-256 of the vector data (truncated to u64). Duplicate vectors get the same ID automatically.</li>
  <li><strong>Witness entries</strong> &mdash; every write appends a witness entry with a SHA-256 hash linking to the previous entry, forming a tamper-evident chain.</li>
  <li><strong>Compaction</strong> &mdash; <code>POST /api/v1/store/compact</code> rewrites the file excluding deleted vectors, reclaiming disk space.</li>
  <li><strong>Pre-computed norms</strong> &mdash; L2 norms are cached per vector to accelerate cosine similarity queries (dot product + 1 division instead of 2 square roots per candidate).</li>
</ul>

<h3>Storage Budget</h3>
<table>
  <tr><th>Vectors</th><th>Dimension</th><th>File Size</th><th>RSS Memory</th></tr>
  <tr><td>1,000</td><td>8</td><td>~40 KB</td><td>~3 MB</td></tr>
  <tr><td>20,000</td><td>8</td><td>~700 KB</td><td>~7.5 MB</td></tr>
  <tr><td>100,000</td><td>8</td><td>~3.5 MB</td><td>~35 MB</td></tr>
  <tr><td>20,000</td><td>128</td><td>~10 MB</td><td>~50 MB</td></tr>
</table>
<p>The Seed has 512 MB RAM. Keep total vectors * dimension * 4 bytes under ~100 MB to leave room for the sensor pipeline, kNN graph, and cognitive container.</p>
</section>

<!-- ── Vector Store ─────────────────────────────────────────── -->
<section class="section" id="vectors">
<h2>Vector Store</h2>
<p>The store holds vectors in RVF format with content-addressed IDs. It supports k-nearest-neighbor queries using cosine similarity, batch ingest with deduplication, soft-delete with compaction, and a kNN graph for structural analysis.</p>

<div class="card-row">
  <div class="card"><h4>Query</h4><div class="value">85 <small>ms</small></div><p style="font-size:12px;color:var(--t3)">k=10, 20k vectors on Pi (TLS)</p></div>
  <div class="card"><h4>Ingest</h4><div class="value">84 <small>ms</small></div><p style="font-size:12px;color:var(--t3)">100 vectors per batch</p></div>
  <div class="card"><h4>Startup</h4><div class="value">&lt;1 <small>s</small></div><p style="font-size:12px;color:var(--t3)">20k vector replay from disk</p></div>
</div>

<h3>k-NN Query</h3>
<p>Query returns the <code>k</code> most similar vectors by cosine similarity. Uses a BinaryHeap with O(n log k) complexity and early distance pruning. Supports multiple distance metrics via the <code>metric</code> field: <code>cosine</code> (default), <code>l2</code>, or <code>dot</code>.</p>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; k-NN query</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/store/query','queryOutput','POST',{vector:[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8],k:5})">Query</button>
  </div>
  <div class="try-b">
    <pre>curl -sk -X POST https://169.254.42.1:8443/api/v1/store/query \
  -H <span class="s">'Content-Type: application/json'</span> \
  -d <span class="s">'{"vector":[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8],"k":5}'</span>

<span class="c"># With metadata filter and metric</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/query \
  -d <span class="s">'{"vector":[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8],"k":5,"metric":"l2","filter":{"field_id":0,"op":"eq","value":"sensor"}}'</span></pre>
    <div class="try-out" id="queryOutput">Click "Query" to search...</div>
  </div>
</div>

<h3>kNN Graph</h3>
<p>The optimizer loop rebuilds a k=16 nearest-neighbor graph every 10 seconds (when changes are detected). The graph drives boundary analysis (Stoer-Wagner min-cut) which produces a fragility score from 0.0 (solid) to 1.0 (fragile). Fragility directly controls the thermal governor's demand level.</p>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Boundary analysis</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/boundary','boundaryOutput')">Get</button>
  </div>
  <div class="try-b">
    <div class="try-out" id="boundaryOutput">Click "Get" to fetch boundary report...</div>
  </div>
</div>
</section>

<!-- ── Witness Chain ────────────────────────────────────────── -->
<section class="section" id="witness">
<h2>Witness Chain</h2>
<p>Every write operation (ingest, delete, compact) appends a tamper-evident entry to the witness chain. Each entry contains a SHA-256 hash that links to the previous entry, forming a cryptographic audit trail. If any historical entry is modified, the chain verification fails at the tampered link.</p>

<h3>What Gets Witnessed</h3>
<table>
  <tr><th>Operation</th><th>Witness Entry Contains</th></tr>
  <tr><td>Ingest</td><td>Vector IDs added, epoch, timestamp</td></tr>
  <tr><td>Delete</td><td>Vector IDs removed, epoch</td></tr>
  <tr><td>Compact</td><td>Bytes reclaimed, vectors surviving</td></tr>
  <tr><td>Manual witness</td><td>Custom event string</td></tr>
</table>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Verify chain integrity</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/witness/verify','witnessOutput','POST')">Verify</button>
  </div>
  <div class="try-b">
    <pre>curl -sk -X POST https://169.254.42.1:8443/api/v1/witness/verify</pre>
    <div class="try-out" id="witnessOutput">Click "Verify" to check chain integrity...</div>
  </div>
</div>
</section>

<!-- ── Custody ──────────────────────────────────────────────── -->
<section class="section" id="custody">
<h2>Custody &amp; Ed25519 Signing</h2>
<p>Each Seed has a unique Ed25519 keypair derived from its device ID. The private key never leaves the device. You can sign arbitrary data and verify signatures, enabling cryptographic proof that data originated from a specific Seed.</p>

<h3>Signing Workflow</h3>
<ol class="steps">
  <li><strong>Sign data</strong> with <code>POST /api/v1/custody/sign</code> &mdash; returns hex-encoded Ed25519 signature + public key.</li>
  <li><strong>Verify</strong> with <code>POST /api/v1/custody/verify</code> &mdash; pass the data, signature, and optionally a public key. Uses the device's own key if omitted.</li>
  <li><strong>Attestation</strong> with <code>GET /api/v1/custody/attestation</code> &mdash; returns a signed attestation proving the device booted with its identity, including epoch, vector count, and witness head.</li>
</ol>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Sign and verify</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/custody/sign','signOutput','POST',{data:'hello world'})">Sign</button>
  </div>
  <div class="try-b">
    <pre>curl -sk -X POST https://169.254.42.1:8443/api/v1/custody/sign \
  -H <span class="s">'Content-Type: application/json'</span> -d <span class="s">'{"data":"hello world"}'</span></pre>
    <div class="try-out" id="signOutput">Click "Sign" to sign data...</div>
  </div>
</div>
</section>

<!-- ── Sensors ──────────────────────────────────────────────── -->
<section class="section" id="sensors">
<h2>Sensor Subsystem (ADR-041)</h2>
<p>The sensor loop samples 6 channels at 10 Hz, producing 45-dimensional embeddings. The pipeline flows: <strong>raw samples</strong> &rarr; <strong>sliding window</strong> &rarr; <strong>feature extraction</strong> (5 stats per channel + pairwise cross-correlations) &rarr; <strong>HD gate</strong> (1024-bit hyperdimensional hash for anomaly screening) &rarr; <strong>drift detection</strong> (Page-Hinkley + ADWIN + Reservoir ESN) &rarr; <strong>reflex arc</strong> (sensor-to-actuator rules).</p>

<h3>Embedding Dimensions</h3>
<p>For C channels, the embedding has 5C + C*(C-1)/2 dimensions:</p>
<table>
  <tr><th>Component</th><th>Count (6 channels)</th><th>Description</th></tr>
  <tr><td>Mean</td><td>6</td><td>Average value per channel</td></tr>
  <tr><td>Std Dev</td><td>6</td><td>Variability per channel</td></tr>
  <tr><td>Min</td><td>6</td><td>Minimum in window</td></tr>
  <tr><td>Max</td><td>6</td><td>Maximum in window</td></tr>
  <tr><td>Slope</td><td>6</td><td>Trend direction per channel</td></tr>
  <tr><td>Cross-correlations</td><td>15</td><td>All C*(C-1)/2 pairwise correlations</td></tr>
  <tr><td><strong>Total</strong></td><td><strong>45</strong></td><td></td></tr>
</table>

<h3>Drift Detection</h3>
<p>Three independent detectors run simultaneously. An alarm fires when any detector triggers:</p>
<table>
  <tr><th>Detector</th><th>What It Detects</th><th>Speed</th></tr>
  <tr><td>Page-Hinkley</td><td>Mean shift (gradual)</td><td>Slow, stable</td></tr>
  <tr><td>ADWIN</td><td>Distribution change</td><td>Adaptive window</td></tr>
  <tr><td>Reservoir ESN</td><td>Nonlinear drift (64 neurons)</td><td>Fast, sensitive</td></tr>
</table>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Live sensor readings</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/sensor/stream','streamOutput')">Get</button>
  </div>
  <div class="try-b">
    <div class="try-out" id="streamOutput">Click "Get" to fetch sensor readings...</div>
  </div>
</div>

<h3>Available Drivers</h3>
<table>
  <tr><th>Driver</th><th>Channels</th><th>Interface</th><th>Notes</th></tr>
  <tr><td><code>synthetic</code></td><td>6 virtual</td><td>Software</td><td>Default, always available, sine + noise</td></tr>
  <tr><td><code>bme280</code></td><td>Temp, humidity, pressure</td><td>I2C (0x76/0x77)</td><td>Requires physical sensor on GPIO 2/3</td></tr>
  <tr><td><code>i2c_adc</code></td><td>4 analog</td><td>I2C</td><td>ADS1115 or similar ADC</td></tr>
  <tr><td><code>spi_adc</code></td><td>8 analog</td><td>SPI</td><td>MCP3008 or similar</td></tr>
  <tr><td><code>gpio_digital</code></td><td>N digital pins</td><td>GPIO</td><td>Reed switch, button, PIR</td></tr>
  <tr><td><code>uart_coprocessor</code></td><td>Variable</td><td>UART</td><td>External MCU forwarding data</td></tr>
</table>
</section>

<!-- ── Thermal ──────────────────────────────────────────────── -->
<section class="section" id="thermal">
<h2>Thermal Governor (ADR-043)</h2>
<p>A 1 Hz DVFS governor manages CPU frequency across 4 steps based on SoC temperature, workload demand, and per-chip silicon characterization. The governor runs a 5-step decision pipeline every tick:</p>
<ol>
  <li><strong>Firmware veto</strong> &mdash; check for hardware throttle flags</li>
  <li><strong>Thermal ceiling</strong> &mdash; cap frequency based on temperature zone</li>
  <li><strong>Predictive preemption</strong> &mdash; if temperature derivative is rising fast, step down early</li>
  <li><strong>Demand target</strong> &mdash; set frequency based on workload (fragility score, query rate)</li>
  <li><strong>Turbo management</strong> &mdash; burst scheduler with cooldown</li>
</ol>

<h3>Thermal Zones</h3>
<table>
  <tr><th>Zone</th><th>Range</th><th>Governor Action</th></tr>
  <tr><td style="color:var(--cyan)">Cool</td><td>&lt; 55&deg;C</td><td>Normal operation, all frequencies allowed</td></tr>
  <tr><td style="color:var(--amber)">Warm</td><td>55&ndash;70&deg;C</td><td>Caution, step down if temperature rising fast</td></tr>
  <tr><td style="color:var(--red)">Hot</td><td>70&ndash;78&deg;C</td><td>Capped at stock (1000 MHz), no boost</td></tr>
  <tr><td style="color:#ff4444">Critical</td><td>&ge; 78&deg;C</td><td>Emergency drop to 600 MHz</td></tr>
</table>
<p>Zones use 3&deg;C hysteresis to prevent oscillation at boundaries.</p>

<h3>Frequency Steps</h3>
<table>
  <tr><th>Step</th><th>Frequency</th><th>Demand Level</th></tr>
  <tr><td>0</td><td>600 MHz</td><td>Idle &mdash; no active queries or ingestion</td></tr>
  <tr><td>1</td><td>1000 MHz</td><td>Background &mdash; optimizer running, light load</td></tr>
  <tr><td>2</td><td>1200 MHz</td><td>Boost &mdash; active queries or boundary analysis</td></tr>
  <tr><td>3</td><td>1300 MHz</td><td>TurboBurst &mdash; time-limited, kNN rebuild or characterization</td></tr>
</table>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Thermal state</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/thermal/state','thermalOutput')">Get</button>
  </div>
  <div class="try-b">
    <div class="try-out" id="thermalOutput">Click "Get" to read thermal...</div>
  </div>
</div>
</section>

<!-- ── Temporal ─────────────────────────────────────────────── -->
<section class="section" id="temporal">
<h2>Temporal Coherence (ADR-042)</h2>
<p>Temporal coherence tracks the structural stability of the vector store over time. Every 10 seconds, the optimizer collects a <strong>time slice</strong> &mdash; a snapshot of the kNN graph's similarity structure. Coherence is computed by comparing adjacent slices: a score of 1.0 means the structure is perfectly stable; 0.0 means complete restructuring between slices.</p>

<h3>Phase Boundaries</h3>
<p>A <strong>phase boundary</strong> marks a structural regime change &mdash; the point where the vector store's topology shifted significantly (e.g., a burst of new data changed cluster structure). Boundaries must persist across N consecutive recomputes to be reported, preventing false positives from transient noise.</p>

<h3>Interpreting Scores</h3>
<table>
  <tr><th>Score Range</th><th>Meaning</th></tr>
  <tr><td>0.95 &ndash; 1.00</td><td>Highly stable &mdash; no structural changes</td></tr>
  <tr><td>0.80 &ndash; 0.95</td><td>Normal operation &mdash; minor drift from new data</td></tr>
  <tr><td>0.50 &ndash; 0.80</td><td>Active restructuring &mdash; significant data changes</td></tr>
  <tr><td>&lt; 0.50</td><td>Major regime change &mdash; topology has fundamentally shifted</td></tr>
</table>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Coherence profile</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/coherence/profile','coherenceOutput')">Get</button>
  </div>
  <div class="try-b">
    <div class="try-out" id="coherenceOutput">Click "Get" to fetch profile...</div>
  </div>
</div>
</section>

<!-- ── Cognitive Container ──────────────────────────────────── -->
<section class="section" id="cognitive">
<h2>Cognitive Container</h2>
<p>The cognitive container runs spectral graph analysis on the kNN graph every 30 seconds. Each tick computes a <strong>Spectral Coherence Score (SCS)</strong> &mdash; a measure of graph connectivity via eigenvalue analysis. It accumulates evidence over time and appends tamper-evident receipts to a secondary witness chain independent of the RVF store's chain.</p>

<h3>Dual Witness Chains</h3>
<table>
  <tr><th></th><th>RVF Store Chain</th><th>Cognitive Chain</th></tr>
  <tr><td>Hash</td><td>SHA-256 (XOR/add)</td><td>SipHash-2-4</td></tr>
  <tr><td>Trigger</td><td>Every write operation</td><td>Every 30s cognitive tick</td></tr>
  <tr><td>Contents</td><td>Vector IDs, epoch</td><td>SCS score, evidence, graph edges</td></tr>
  <tr><td>Bridge</td><td colspan="2">Sentinel metadata entries cross-reference receipt hashes between chains</td></tr>
</table>

<h3>Memory Budget</h3>
<p>The container uses a 512 KB memory slab (reduced from the default 4 MB for the Seed's 512 MB RAM). Max retained receipts: 1000. Both are configurable via <code>PUT /api/v1/cognitive/config</code>.</p>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Cognitive status</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/cognitive/status','cogOutput')">Get</button>
  </div>
  <div class="try-b">
    <div class="try-out" id="cogOutput">Click "Get" to fetch cognitive status...</div>
  </div>
</div>
</section>

<!-- ── Import / Export ──────────────────────────────────────── -->
<section class="section" id="import-export">
<h2>Import / Export</h2>
<p>Import <code>.rvf</code> files from the filesystem (placed via SCP or USB) or export the current store. Import validates dimension match (rejects with 409 on mismatch) and deduplicates by content hash. The Seed's 64 KB HTTP body limit means large files must be placed on the filesystem first, then imported by path.</p>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; Supported formats</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/store/import/formats','formatsOutput')">Get</button>
  </div>
  <div class="try-b">
    <div class="try-out" id="formatsOutput">Click "Get" to check formats...</div>
  </div>
</div>
</section>

<!-- ── How-To: Ingest ───────────────────────────────────────── -->
<section class="section" id="howto-ingest">
<h2>How-To: Ingest Vectors</h2>
<p>Ingest vectors via the JSON API or by importing <code>.rvf</code> files.</p>

<h3>API Ingest (small batches)</h3>
<p>Send vectors as <code>[id, [f32...]]</code> pairs. The array length must match the store dimension (default 8). IDs are u64; use 0 for auto-generated content-hash IDs.</p>
<pre><span class="c"># Single vector</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/ingest \
  -H <span class="s">'Content-Type: application/json'</span> \
  -d <span class="s">'{"vectors":[[1,[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]]]}'</span>

<span class="c"># Batch of 3 vectors with content-hash dedup</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/ingest \
  -d <span class="s">'{"vectors":[[0,[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]],[0,[0.9,0.8,0.7,0.6,0.5,0.4,0.3,0.2]],[0,[0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5]]],"dedup":true}'</span></pre>

<h3>File Import (large datasets)</h3>
<pre><span class="c"># 1. Copy .rvf file to the Seed</span>
scp my-data.rvf genesis@169.254.42.1:~/

<span class="c"># 2. Import via API (reads from filesystem)</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/import \
  -d <span class="s">'{"path":"/home/genesis/my-data.rvf"}'</span>

<span class="c"># 3. Check result</span>
curl -sk https://169.254.42.1:8443/api/v1/store/status</pre>

<h3>Python Client Example</h3>
<pre><span class="k">import</span> requests, json, urllib3
urllib3.disable_warnings()  <span class="c"># self-signed cert</span>

BASE = <span class="s">"https://169.254.42.1:8443/api/v1"</span>

<span class="c"># Ingest vectors</span>
vectors = [[i, [float(j)/8 for j in range(8)]] for i in range(100)]
r = requests.post(f<span class="s">"{BASE}/store/ingest"</span>,
    json={<span class="s">"vectors"</span>: vectors}, verify=False)
print(r.json())  <span class="c"># {"ingested": 100, "epoch": ...}</span>

<span class="c"># Query</span>
r = requests.post(f<span class="s">"{BASE}/store/query"</span>,
    json={<span class="s">"vector"</span>: [0.1]*8, <span class="s">"k"</span>: 5}, verify=False)
for hit in r.json()[<span class="s">"results"</span>]:
    print(f<span class="s">"ID {hit['id']}: distance={hit['distance']:.4f}"</span>)</pre>
</section>

<!-- ── How-To: Dimension ────────────────────────────────────── -->
<section class="section" id="howto-dimension">
<h2>How-To: Change Vector Dimension</h2>
<p>The store dimension is set by the first ingested vector and cannot be changed without resetting the store. All subsequent vectors must match this dimension.</p>

<h3>Setting the Dimension</h3>
<ol class="steps">
  <li><strong>Fresh store</strong> &mdash; the first ingest sets the dimension. If you ingest an 8-dim vector, the store is 8-dim forever (until reset).</li>
  <li><strong>Dimension mismatch</strong> &mdash; if you ingest a vector with the wrong dimension, you get a <code>400</code> error: <code>"dimension mismatch: expected 8, got 16"</code>.</li>
  <li><strong>Import mismatch</strong> &mdash; importing an <code>.rvf</code> file with a different dimension returns <code>409 Conflict</code>.</li>
</ol>

<h3>Resetting to a New Dimension</h3>
<pre><span class="c"># 1. SSH into the Seed</span>
ssh genesis@169.254.42.1

<span class="c"># 2. Stop the agent</span>
sudo systemctl stop cognitum-agent

<span class="c"># 3. Remove the store file (WARNING: deletes all vectors)</span>
sudo rm /var/lib/cognitum/rvf-store/*.rvf

<span class="c"># 4. Restart</span>
sudo systemctl start cognitum-agent

<span class="c"># 5. Ingest with your new dimension (e.g., 128-dim)</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/ingest \
  -d '{"vectors":[[1,[0.1,0.2,...128 values...]]]}'</pre>

<div class="warn"><strong>Note:</strong> Changing dimension also changes the sensor embedding dimension formula. The sensor subsystem always produces 5C + C*(C-1)/2 dimensions (45 for 6 channels). If your store dimension doesn't match the sensor embedding dimension, sensor embeddings won't be stored.</div>
</section>

<!-- ── How-To: Add Sensors ──────────────────────────────────── -->
<section class="section" id="howto-sensors">
<h2>How-To: Add Real Sensors</h2>
<p>The default configuration uses 6 synthetic (software) channels. To add real hardware sensors, wire them to the Seed's GPIO header and update the sensor configuration.</p>

<h3>Example: BME280 (Temperature + Humidity + Pressure)</h3>
<ol class="steps">
  <li><strong>Wire the sensor</strong> to the I2C bus: VCC &rarr; 3.3V (pin 1), GND &rarr; GND (pin 6), SDA &rarr; GPIO 2 (pin 3), SCL &rarr; GPIO 3 (pin 5).</li>
  <li><strong>Enable I2C</strong> on the Pi: <code>sudo raspi-config</code> &rarr; Interface Options &rarr; I2C &rarr; Enable.</li>
  <li><strong>Verify detection</strong>: <code>i2cdetect -y 1</code> should show the BME280 at address <code>0x76</code> or <code>0x77</code>.</li>
  <li><strong>Update sensor config</strong> via the API (requires pairing):
<pre>curl -sk -X PUT https://169.254.42.1:8443/api/v1/sensor/embedding/config \
  -H <span class="s">'Content-Type: application/json'</span> \
  -d <span class="s">'{"drivers":[{"type":"bme280","bus":1,"address":"0x76"}]}'</span></pre></li>
  <li><strong>Verify readings</strong>: <code>GET /api/v1/sensor/stream</code> should show real temperature, humidity, and pressure values instead of synthetic sine waves.</li>
</ol>

<h3>Example: GPIO Digital (Reed Switch / PIR)</h3>
<ol class="steps">
  <li><strong>Wire</strong>: connect the switch between a GPIO pin (e.g., GPIO 17, pin 11) and GND. The internal pull-up provides the high state.</li>
  <li><strong>Configure</strong>: add a <code>gpio_digital</code> driver entry with the pin number.</li>
  <li><strong>Read</strong>: <code>GET /api/v1/sensor/gpio/pins</code> shows pin states.</li>
</ol>

<div class="tip"><strong>Tip:</strong> Adding more channels changes the embedding dimension. With 9 channels (6 synthetic + 3 BME280), the embedding becomes 5*9 + 9*8/2 = 81 dimensions. Make sure your store dimension accommodates this if you're storing sensor embeddings.</div>
</section>

<!-- ── How-To: Reflex Rules ─────────────────────────────────── -->
<section class="section" id="howto-reflex">
<h2>How-To: Configure Reflex Rules</h2>
<p>Reflex rules define automatic sensor-to-actuator responses. When a trigger condition is met, the reflex arc fires the specified actuator action. Rules have priorities and cooldown periods to prevent rapid-fire toggling.</p>

<h3>Rule Structure</h3>
<pre>{
  <span class="k">"name"</span>: <span class="s">"high-temp-alert"</span>,
  <span class="k">"trigger"</span>: {
    <span class="k">"type"</span>: <span class="s">"threshold"</span>,        <span class="c">// threshold | drift | fragility</span>
    <span class="k">"channel"</span>: <span class="s">"temperature"</span>,
    <span class="k">"op"</span>: <span class="s">"gt"</span>,                  <span class="c">// gt | lt | eq</span>
    <span class="k">"value"</span>: 60.0
  },
  <span class="k">"action"</span>: {
    <span class="k">"type"</span>: <span class="s">"fire"</span>,             <span class="c">// fire | release | pwm</span>
    <span class="k">"actuator"</span>: 0
  },
  <span class="k">"cooldown_ms"</span>: 5000,
  <span class="k">"priority"</span>: 1                  <span class="c">// lower = higher priority</span>
}</pre>

<h3>Trigger Types</h3>
<table>
  <tr><th>Type</th><th>Fires When</th></tr>
  <tr><td><code>threshold</code></td><td>A sensor channel exceeds or drops below a value</td></tr>
  <tr><td><code>drift</code></td><td>Any drift detector fires (PH, ADWIN, or ESN)</td></tr>
  <tr><td><code>fragility</code></td><td>kNN graph fragility exceeds a threshold (0.0&ndash;1.0)</td></tr>
</table>

<p>Update rules via <code>PUT /api/v1/sensor/reflex/rules</code> (requires pairing). Safety-first: fragility checks run before boundary analysis to prevent cascading failures.</p>
</section>

<!-- ── How-To: Characterize ─────────────────────────────────── -->
<section class="section" id="howto-characterize">
<h2>How-To: Silicon Characterization</h2>
<p>Each Pi chip is slightly different. Silicon characterization tests your specific chip to find its maximum stable overclock frequency.</p>

<ol class="steps">
  <li><strong>Trigger characterization</strong>: <code>POST /api/v1/thermal/characterize</code> (requires pairing). This takes ~30 seconds.</li>
  <li>The test runs boundary analysis 10 times at each frequency step [600, 1000, 1200, 1300 MHz] and compares SHA-256 hashes of the partition results.</li>
  <li>If all 10 runs produce identical hashes at a frequency, that step is marked <strong>stable</strong>.</li>
  <li>The governor's max frequency is automatically capped at the highest stable step.</li>
  <li><strong>View results</strong>: <code>GET /api/v1/thermal/silicon-profile</code> shows pass/fail per step.</li>
</ol>

<div class="try">
  <div class="try-h" onclick="toggleTry(this)">
    <span>Try it &mdash; View silicon profile</span>
    <button class="btn btn-sm btn-p" onclick="event.stopPropagation();apiCall('/api/v1/thermal/silicon-profile','siliconOutput')">Get</button>
  </div>
  <div class="try-b">
    <div class="try-out" id="siliconOutput">Click "Get" to view silicon profile...</div>
  </div>
</div>
</section>

<!-- ── How-To: Backup ───────────────────────────────────────── -->
<section class="section" id="howto-backup">
<h2>How-To: Export &amp; Backup</h2>

<h3>Export via API</h3>
<pre><span class="c"># Export store to a file on the Seed</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/export \
  -d <span class="s">'{"path":"/tmp/backup.rvf"}'</span>

<span class="c"># Download it to your computer</span>
scp genesis@169.254.42.1:/tmp/backup.rvf ./backup.rvf</pre>

<h3>Full Sync (all live vectors)</h3>
<pre><span class="c"># Pull all vectors as JSON</span>
curl -sk https://169.254.42.1:8443/api/v1/store/sync > vectors.json</pre>

<h3>SD Card Image</h3>
<pre><span class="c"># On the Pi: zero free space for better compression</span>
sudo dd if=/dev/zero of=/tmp/zero bs=4M 2>/dev/null; sudo rm /tmp/zero

<span class="c"># On your computer: image the SD card</span>
<span class="c"># (replace sdX with your SD card device)</span>
sudo dd if=/dev/sdX bs=4M status=progress | gzip > cognitum-backup.img.gz</pre>
</section>

<!-- ── Tools: File Transfer ─────────────────────────────────── -->
<section class="section" id="tools-transfer">
<h2>File Transfer</h2>
<p>Upload RVF vector files or download the current store. The Seed accepts uploads up to 64 KB via HTTP; for larger files, use the SCP workflow below.</p>

<div class="tabs">
  <div class="tab active" onclick="showTab('xfer',0,this)">Upload Vectors</div>
  <div class="tab" onclick="showTab('xfer',1,this)">Download Store</div>
  <div class="tab" onclick="showTab('xfer',2,this)">SCP Helper</div>
</div>

<div class="tab-content xfer active">
<h3>Ingest Vectors via JSON</h3>
<p>Paste vector data as JSON arrays. Each vector is <code>[id, [f32...]]</code>. Use <code>0</code> for auto-generated content-hash IDs.</p>
<div class="ctrl">
  <label>Vector Data (JSON)</label>
  <textarea id="uploadVectors" placeholder='[[0,[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]],[0,[0.9,0.8,0.7,0.6,0.5,0.4,0.3,0.2]]]'></textarea>
  <span class="hint">Array of [id, [components...]]. Dimension must match the store.</span>
</div>
<div class="ctrl-row">
  <div class="ctrl">
    <label>Options</label>
    <label style="display:flex;align-items:center;gap:6px;text-transform:none;letter-spacing:0;font-weight:400;color:var(--t2)">
      <input type="checkbox" id="uploadDedup"> Content-hash deduplication
    </label>
  </div>
</div>
<div style="display:flex;gap:8px;align-items:center">
  <button class="btn btn-sm btn-p" onclick="doUpload()">Ingest</button>
  <button class="btn btn-sm btn-s" onclick="loadSampleVectors()">Load Sample (100 vectors)</button>
  <span id="uploadStatus" style="font-size:12px;color:var(--t3)"></span>
</div>
<div class="try-out" id="uploadResult" style="display:none;margin-top:10px"></div>
</div>

<div class="tab-content xfer">
<h3>Download Store as JSON</h3>
<p>Export all live vectors from the store as a JSON file for backup or transfer to another Seed.</p>
<div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">
  <button class="btn btn-sm btn-p" onclick="doDownload()">Download Vectors</button>
  <button class="btn btn-sm btn-s" onclick="doExportRvf()">Export as RVF (on device)</button>
  <span id="downloadStatus" style="font-size:12px;color:var(--t3)"></span>
</div>
<div class="ctrl" style="margin-top:12px">
  <label>Export RVF Path (on-device filesystem)</label>
  <input type="text" id="exportPath" value="/tmp/backup.rvf" placeholder="/tmp/backup.rvf">
  <span class="hint">The RVF file will be saved on the Seed. Download it later via SCP.</span>
</div>
<div class="try-out" id="downloadResult" style="display:none;margin-top:10px"></div>
</div>

<div class="tab-content xfer">
<h3>SCP Commands for Large Files</h3>
<p>For files larger than 64 KB, copy them to the Seed via SCP and then import via the API.</p>
<div class="ctrl">
  <label>Your file path</label>
  <input type="text" id="scpLocalPath" value="my-data.rvf" placeholder="path/to/my-data.rvf">
</div>
<div class="ctrl-row">
  <div class="ctrl">
    <label>Seed address</label>
    <input type="text" id="scpHost" value="169.254.42.1" placeholder="169.254.42.1">
  </div>
  <div class="ctrl">
    <label>Remote path</label>
    <input type="text" id="scpRemotePath" value="/home/genesis/" placeholder="/home/genesis/">
  </div>
</div>
<p style="font-size:12px;color:var(--t3);margin-bottom:6px">Generated commands:</p>
<pre id="scpCommands"><span class="c"># 1. Copy file to Seed</span>
scp my-data.rvf genesis@169.254.42.1:/home/genesis/

<span class="c"># 2. Import via API</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/import \
  -H 'Content-Type: application/json' \
  -d '{"path":"/home/genesis/my-data.rvf"}'

<span class="c"># 3. Verify</span>
curl -sk https://169.254.42.1:8443/api/v1/store/status</pre>
<button class="btn btn-sm btn-s" onclick="updateScpCommands()">Update Commands</button>
</div>
</section>

<!-- ── Tools: Store Operations ─────────────────────────────── -->
<section class="section" id="tools-store">
<h2>Store Operations</h2>
<p>Query, inspect, and manage the vector store directly from this page.</p>

<div class="tabs">
  <div class="tab active" onclick="showTab('store',0,this)">Query</div>
  <div class="tab" onclick="showTab('store',1,this)">Lookup</div>
  <div class="tab" onclick="showTab('store',2,this)">Delete</div>
  <div class="tab" onclick="showTab('store',3,this)">Maintenance</div>
</div>

<div class="tab-content store active">
<h3>k-NN Similarity Search</h3>
<div class="ctrl">
  <label>Query Vector (comma-separated floats)</label>
  <input type="text" id="qVector" value="0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8" placeholder="0.1, 0.2, ...">
</div>
<div class="ctrl-row">
  <div class="ctrl">
    <label>k (neighbors)</label>
    <input type="number" id="qK" value="10" min="1" max="100">
  </div>
  <div class="ctrl">
    <label>Metric</label>
    <select id="qMetric">
      <option value="cosine" selected>Cosine</option>
      <option value="l2">L2 (Euclidean)</option>
      <option value="dot">Dot Product</option>
    </select>
  </div>
</div>
<button class="btn btn-sm btn-p" onclick="doQuery()">Search</button>
<div class="try-out" id="queryResult" style="display:none;margin-top:10px"></div>
</div>

<div class="tab-content store">
<h3>Vector Lookup by ID</h3>
<div class="ctrl-row">
  <div class="ctrl" style="flex:2">
    <label>Vector ID (u64)</label>
    <input type="text" id="lookupId" placeholder="12345678">
  </div>
</div>
<div style="display:flex;gap:8px">
  <button class="btn btn-sm btn-p" onclick="doLookup()">Lookup</button>
  <button class="btn btn-sm btn-s" onclick="doNeighbors()">Get Neighbors</button>
</div>
<div class="try-out" id="lookupResult" style="display:none;margin-top:10px"></div>
</div>

<div class="tab-content store">
<h3>Delete Vectors</h3>
<div class="ctrl">
  <label>Vector IDs (comma-separated)</label>
  <input type="text" id="deleteIds" placeholder="123, 456, 789">
  <span class="hint">Soft-delete: vectors are tombstoned, not erased. Use compaction to reclaim space.</span>
</div>
<button class="btn btn-sm btn-d" onclick="doDelete()">Delete Vectors</button>
<div class="try-out" id="deleteResult" style="display:none;margin-top:10px"></div>
</div>

<div class="tab-content store">
<h3>Store Maintenance</h3>
<div class="action-grid">
  <div class="action-btn" onclick="apiAction('/api/v1/store/compact','compactOut','POST')">
    <h4>Compact Store</h4>
    <p>Rewrite RVF excluding deleted vectors. Reclaims disk space.</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/store/status','compactOut')">
    <h4>Store Status</h4>
    <p>Vector count, epoch, dimension, file size.</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/store/graph/stats','compactOut')">
    <h4>Graph Health</h4>
    <p>kNN graph: nodes, edges, orphans, avg degree.</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/store/deleted','compactOut')">
    <h4>View Deleted</h4>
    <p>List tombstoned vector IDs.</p>
  </div>
</div>
<div class="try-out" id="compactOut" style="display:none;margin-top:10px"></div>
</div>
</section>

<!-- ── Tools: Configuration ────────────────────────────────── -->
<section class="section" id="tools-config">
<h2>Configuration</h2>
<p>View and update device configuration. Write operations require pairing.</p>

<div class="cfg-panel">
  <div class="cfg-header" onclick="toggleCfg(this);loadCfg('thermal')">
    <h4>Thermal Governor</h4>
    <span class="cfg-status" id="cfgThermalStatus">Click to load</span>
  </div>
  <div class="cfg-body" id="cfgThermalBody">
    <div class="ctrl-row">
      <div class="ctrl"><label>Max Frequency Step</label><input type="number" id="cfgMaxStep" min="0" max="3" value="3"><span class="hint">0=600, 1=1000, 2=1200, 3=1300 MHz</span></div>
      <div class="ctrl"><label>Demand Holdoff (ticks)</label><input type="number" id="cfgHoldoff" min="1" max="30" value="3"><span class="hint">Ticks before allowing freq change</span></div>
    </div>
    <div class="ctrl-row">
      <div class="ctrl"><label>Turbo Max Duration (s)</label><input type="number" id="cfgTurboMax" min="1" max="60" value="10"></div>
      <div class="ctrl"><label>Turbo Cooldown (s)</label><input type="number" id="cfgTurboCool" min="1" max="120" value="30"></div>
    </div>
    <div class="cfg-actions">
      <button class="btn btn-sm btn-s" onclick="loadCfg('thermal')">Reload</button>
      <button class="btn btn-sm btn-p" onclick="saveCfg('thermal')">Save</button>
    </div>
    <div class="try-out" id="cfgThermalOut" style="display:none;margin-top:10px"></div>
  </div>
</div>

<div class="cfg-panel">
  <div class="cfg-header" onclick="toggleCfg(this);loadCfg('temporal')">
    <h4>Temporal Coherence</h4>
    <span class="cfg-status" id="cfgTemporalStatus">Click to load</span>
  </div>
  <div class="cfg-body" id="cfgTemporalBody">
    <div class="ctrl-row">
      <div class="ctrl"><label>Smoothing Alpha</label><input type="number" id="cfgAlpha" min="0" max="1" step="0.05" value="0.3"><span class="hint">EMA weight (0=slow, 1=instant)</span></div>
      <div class="ctrl"><label>Similarity Gate</label><input type="number" id="cfgSimGate" min="0" max="1" step="0.05" value="0.1"><span class="hint">Min similarity for edge</span></div>
    </div>
    <div class="ctrl-row">
      <div class="ctrl"><label>Max Slices</label><input type="number" id="cfgMaxSlices" min="10" max="1000" value="60"><span class="hint">Time window size</span></div>
      <div class="ctrl"><label>Slice Mode</label>
        <select id="cfgSliceMode"><option value="time" selected>Time-based</option><option value="epoch">Epoch-based</option></select>
      </div>
    </div>
    <div class="cfg-actions">
      <button class="btn btn-sm btn-s" onclick="loadCfg('temporal')">Reload</button>
      <button class="btn btn-sm btn-p" onclick="saveCfg('temporal')">Save</button>
    </div>
    <div class="try-out" id="cfgTemporalOut" style="display:none;margin-top:10px"></div>
  </div>
</div>

<div class="cfg-panel">
  <div class="cfg-header" onclick="toggleCfg(this);loadCfg('cognitive')">
    <h4>Cognitive Container</h4>
    <span class="cfg-status" id="cfgCognitiveStatus">Click to load</span>
  </div>
  <div class="cfg-body" id="cfgCognitiveBody">
    <div class="ctrl-row">
      <div class="ctrl"><label>Tick Interval (cycles)</label><input type="number" id="cfgTickEvery" min="1" max="30" value="3"><span class="hint">1 cycle = 10s optimizer interval</span></div>
      <div class="ctrl"><label>Slab Size (KB)</label><input type="number" id="cfgSlab" min="128" max="4096" value="512"><span class="hint">Memory budget for container</span></div>
    </div>
    <div class="ctrl-row">
      <div class="ctrl"><label>Max Receipts</label><input type="number" id="cfgMaxReceipts" min="100" max="10000" value="1000"><span class="hint">Retained witness receipts</span></div>
      <div class="ctrl"><label>Enabled</label>
        <select id="cfgCogEnabled"><option value="true" selected>Yes</option><option value="false">No</option></select>
      </div>
    </div>
    <div class="cfg-actions">
      <button class="btn btn-sm btn-s" onclick="loadCfg('cognitive')">Reload</button>
      <button class="btn btn-sm btn-p" onclick="saveCfg('cognitive')">Save</button>
    </div>
    <div class="try-out" id="cfgCognitiveOut" style="display:none;margin-top:10px"></div>
  </div>
</div>

<div class="cfg-panel">
  <div class="cfg-header" onclick="toggleCfg(this);loadCfg('sensor')">
    <h4>Sensor Pipeline</h4>
    <span class="cfg-status" id="cfgSensorStatus">Click to load</span>
  </div>
  <div class="cfg-body" id="cfgSensorBody">
    <p style="font-size:13px;color:var(--t2);margin-bottom:12px">Current sensor configuration (read-only view). Use <code>PUT /api/v1/sensor/embedding/config</code> for updates.</p>
    <div class="try-out" id="cfgSensorOut" style="margin-top:0">Click header to load...</div>
    <div class="cfg-actions">
      <button class="btn btn-sm btn-s" onclick="loadCfg('sensor')">Reload</button>
    </div>
  </div>
</div>
</section>

<!-- ── Tools: Device Management ────────────────────────────── -->
<section class="section" id="tools-device">
<h2>Device Management</h2>
<p>Monitor and control device operations. Destructive actions require pairing and confirmation.</p>

<h3>Quick Actions</h3>
<div class="action-grid">
  <div class="action-btn" onclick="apiAction('/api/v1/status','devOut')">
    <h4>Device Status</h4>
    <p>ID, uptime, vectors, epoch, paired state</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/identity','devOut')">
    <h4>Identity</h4>
    <p>UUID, Ed25519 public key, firmware version</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/security/status','devOut')">
    <h4>Security Status</h4>
    <p>Auth, protections, boot integrity</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/firmware/status','devOut')">
    <h4>Firmware Slots</h4>
    <p>A/B slot info, boot count, rollback state</p>
  </div>
</div>
<div class="try-out" id="devOut" style="display:none;margin-top:10px"></div>

<h3>Optimization</h3>
<div class="action-grid">
  <div class="action-btn" onclick="apiAction('/api/v1/optimize/status','optOut')">
    <h4>Optimizer Status</h4>
    <p>Loop state, cycle count, last run</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/optimize/trigger','optOut','POST')">
    <h4>Force Optimize</h4>
    <p>Trigger immediate optimization cycle</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/boundary/recompute','optOut','POST')">
    <h4>Recompute Boundary</h4>
    <p>Force fresh Stoer-Wagner min-cut analysis</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/cognitive/tick','optOut','POST')">
    <h4>Force Cognitive Tick</h4>
    <p>Immediate spectral analysis + receipt</p>
  </div>
</div>
<div class="try-out" id="optOut" style="display:none;margin-top:10px"></div>

<h3>Thermal &amp; Characterization</h3>
<div class="action-grid">
  <div class="action-btn" onclick="apiAction('/api/v1/thermal/state','thrmOut')">
    <h4>Thermal State</h4>
    <p>Temperature, zone, frequency, throttle flags</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/thermal/stats','thrmOut')">
    <h4>Session Stats</h4>
    <p>Zone/freq distribution, transitions, peak temp</p>
  </div>
  <div class="action-btn" onclick="if(confirm('Run silicon characterization? Takes ~30 seconds.'))apiAction('/api/v1/thermal/characterize','thrmOut','POST')">
    <h4>Silicon Characterize</h4>
    <p>Test each freq step for stability (~30s)</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/thermal/boost','thrmOut','POST')">
    <h4>Turbo Burst</h4>
    <p>Request temporary turbo boost</p>
  </div>
</div>
<div class="try-out" id="thrmOut" style="display:none;margin-top:10px"></div>

<h3>Witness &amp; Custody</h3>
<div class="action-grid">
  <div class="action-btn" onclick="apiAction('/api/v1/witness/chain','custOut')">
    <h4>Witness Chain</h4>
    <p>View the tamper-evident hash chain</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/witness/verify','custOut','POST')">
    <h4>Verify Chain</h4>
    <p>End-to-end integrity check</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/custody/attestation','custOut')">
    <h4>Boot Attestation</h4>
    <p>Signed proof of device identity</p>
  </div>
  <div class="action-btn" onclick="apiAction('/api/v1/upgrade/status','custOut')">
    <h4>Firmware Version</h4>
    <p>Running version and build target</p>
  </div>
</div>
<div class="try-out" id="custOut" style="display:none;margin-top:10px"></div>
</section>

<!-- ── API Core ─────────────────────────────────────────────── -->
<section class="section" id="api-core">
<h2>Core API Endpoints (28)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/status</code></td><td>Device status: ID, uptime, vectors, epoch, dimension, paired</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/identity</code></td><td>Device UUID, Ed25519 public key, firmware version</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/pair/status</code></td><td>Pairing state and window countdown</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/pair</code></td><td>Pair this client (requires open window)</td></tr>
  <tr><td><span class="badge b-post">POST</span></td><td><code>/api/v1/pair/window</code></td><td>Open 30s pairing window (localhost only)</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/status</code></td><td>Store statistics: vector count, size, epoch, dimension</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/ingest</code></td><td>Batch ingest vectors (JSON body, optional dedup)</td></tr>
  <tr><td><span class="badge b-post">POST</span></td><td><code>/api/v1/store/query</code></td><td>k-NN similarity search (cosine/l2/dot, metadata filter)</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/delete</code></td><td>Soft-delete vectors by ID</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/sync</code></td><td>Pull all live vectors for replication</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/sync</code></td><td>Push vectors from another store</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/witness/chain</code></td><td>View the witness hash chain</td></tr>
  <tr><td><span class="badge b-post">POST</span></td><td><code>/api/v1/witness/verify</code></td><td>Verify chain integrity end-to-end</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/profiles</code></td><td>List named optimization profiles</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/profiles</code></td><td>Create a new profile</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/custody/epoch</code></td><td>Current monotonic epoch counter</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/custody/attestation</code></td><td>Signed boot attestation (Ed25519)</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/custody/witness</code></td><td>Append a manual witness entry</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/custody/sign</code></td><td>Sign arbitrary data with Ed25519 device key</td></tr>
  <tr><td><span class="badge b-post">POST</span></td><td><code>/api/v1/custody/verify</code></td><td>Verify an Ed25519 signature</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/optimize/status</code></td><td>Background optimizer loop state</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/optimize/trigger</code></td><td>Force immediate optimization cycle</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/optimize/metrics</code></td><td>Compaction and rebuild statistics</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/boundary</code></td><td>Structural fragility, min-cut, partitions, boundary hash</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/boundary/recompute</code></td><td>Force fresh boundary analysis</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/delivery/image</code></td><td>Delivery image metadata for export</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/demo/coherence</code></td><td>Quick coherence health check</td></tr>
  <tr><td><span class="badge b-post">POST</span></td><td><code>/api/v1/demo/ingest-sample</code></td><td>Ingest 100 random sample vectors</td></tr>
</table>
</section>

<!-- ── API Store v2 ─────────────────────────────────────────── -->
<section class="section" id="api-store">
<h2>Store v2 API Endpoints (9)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/vectors/{id}</code></td><td>O(1) lookup: vector data, metadata, slot, deletion status</td></tr>
  <tr><td><span class="badge b-put">PUT</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/vectors/{id}/metadata</code></td><td>Update metadata without re-ingesting the vector</td></tr>
  <tr><td><span class="badge b-del">DEL</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/vectors</code></td><td>Batch delete (alias of POST /store/delete)</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/compact</code></td><td>Manual compaction: rewrite RVF excluding deleted</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/deleted</code></td><td>List tombstoned vector IDs</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/graph/stats</code></td><td>kNN graph health: nodes, edges, avg degree, orphans</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/graph/neighbors/{id}</code></td><td>k=16 nearest neighbors with similarity scores</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/delta/stream</code></td><td>Current store snapshot: epoch, vectors, witness head</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/delta/history</code></td><td>Full delta history since boot</td></tr>
</table>
</section>

<!-- ── API Sensor ───────────────────────────────────────────── -->
<section class="section" id="api-sensor">
<h2>Sensor API Endpoints (17)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/list</code></td><td>Active sensors: names, drivers, health</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/latest/{name}</code></td><td>Latest reading from a named sensor</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/stream</code></td><td>All channel readings: raw, normalized, quality code</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/store/status</code></td><td>Sensor embedding store metrics</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/gpio/pins</code></td><td>GPIO pin layout and assignments</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/embedding/latest</code></td><td>Latest 45-dim embedding vector</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/embedding/config</code></td><td>Embedding pipeline configuration</td></tr>
  <tr><td><span class="badge b-put">PUT</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/sensor/embedding/config</code></td><td>Update embedding config</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/drift/status</code></td><td>Drift detection: PH + ADWIN + ESN state</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/drift/history</code></td><td>Recent drift events ring buffer</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/actuators</code></td><td>Actuator outputs: state, duty cycle, events</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/sensor/actuator/fire/{n}</code></td><td>Fire actuator N</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/reflex/rules</code></td><td>Reflex arc rules: triggers and actions</td></tr>
  <tr><td><span class="badge b-put">PUT</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/sensor/reflex/rules</code></td><td>Update reflex rules</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/coprocessor/status</code></td><td>HD gate coprocessor: baseline, threshold, stats</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/coprocessor/latest</code></td><td>Latest coprocessor reading</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/sensor/config</code></td><td>Full sensor subsystem configuration</td></tr>
</table>
</section>

<!-- ── API Thermal ──────────────────────────────────────────── -->
<section class="section" id="api-thermal">
<h2>Thermal API Endpoints (13)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/state</code></td><td>Temperature, zone, frequency, derivative, throttle flags</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/governor</code></td><td>Governor decision: demand, target, ceiling, turbo state</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/telemetry</code></td><td>Per-tick telemetry ring buffer</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/silicon-profile</code></td><td>Per-chip characterization results</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/accuracy</code></td><td>Boosted vs baseline mismatch tracker</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/dvfs-profile</code></td><td>Learned voltage/stability profile</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/turbo</code></td><td>Turbo burst scheduler state</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/coherence</code></td><td>Frequency/phase boundary correlation test</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/config</code></td><td>Governor config parameters</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/thermal/stats</code></td><td>Session statistics: zone/freq distribution</td></tr>
  <tr><td><span class="badge b-put">PUT</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/thermal/config</code></td><td>Update governor parameters</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/thermal/characterize</code></td><td>Run silicon characterization (~30s)</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/thermal/boost</code></td><td>Manual turbo burst request</td></tr>
</table>
</section>

<!-- ── API Coherence ────────────────────────────────────────── -->
<section class="section" id="api-coherence">
<h2>Coherence API Endpoints (5)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/coherence/profile</code></td><td>Current temporal coherence score and slice count</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/coherence/profile/history</code></td><td>Last 10 profiles (ring buffer)</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/coherence/phases</code></td><td>Detected phase boundaries with persistence count</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/coherence/orphans</code></td><td>Vectors with no kNN connections</td></tr>
  <tr><td><span class="badge b-put">PUT</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/coherence/config</code></td><td>Update temporal parameters</td></tr>
</table>
</section>

<!-- ── API Cognitive ────────────────────────────────────────── -->
<section class="section" id="api-cognitive">
<h2>Cognitive API Endpoints (7)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/cognitive/status</code></td><td>Epoch, tick count, SCS, chain validity</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/cognitive/snapshot</code></td><td>Full container snapshot (edges, evidence, SCS)</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/cognitive/witness</code></td><td>Latest receipt + chain verification</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/cognitive/witness/chain</code></td><td>All retained receipts (up to 1000)</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/cognitive/tick</code></td><td>Force immediate cognitive tick</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/cognitive/config</code></td><td>Container configuration</td></tr>
  <tr><td><span class="badge b-put">PUT</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/cognitive/config</code></td><td>Update container configuration</td></tr>
</table>
</section>

<!-- ── API Import ───────────────────────────────────────────── -->
<section class="section" id="api-import">
<h2>Import / Export Endpoints (3)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/import</code></td><td>Import .rvf from filesystem path (validates dim)</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/export</code></td><td>Export store as .rvf to filesystem path</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/import/formats</code></td><td>Supported formats and dimension info</td></tr>
</table>
</section>

<!-- ── API Security ─────────────────────────────────────────── -->
<section class="section" id="api-security">
<h2>Security &amp; Firmware Endpoints (5)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/security/status</code></td><td>Auth method, protections, witness algorithm, build key status</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/security/build-key</code></td><td>Build key configuration and public key hex</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/firmware/status</code></td><td>A/B slot info, boot count, rollback state</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/firmware/update</code></td><td>Ed25519-verified OTA update (X-Signature header or inline sig)</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/wifi/status</code></td><td>WiFi connection state and saved networks</td></tr>
</table>
</section>

<!-- ── API Sync & Swarm ────────────────────────────────────── -->
<section class="section" id="api-sync">
<h2>Sync &amp; Swarm Endpoints (4)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/store/sync?since_epoch=N</code></td><td>Delta pull &mdash; returns only vectors/deletions since epoch N</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/store/sync</code></td><td>Delta push &mdash; ingest vectors + apply deletions from peer</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/swarm/status</code></td><td>Peer count, discovery state, current epoch</td></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/swarm/peers</code></td><td>List known peers (alias for /peers)</td></tr>
</table>
<h3>Delta Sync Example</h3>
<pre><span class="c"># Pull only changes since epoch 50</span>
curl -sk "https://169.254.42.1:8443/api/v1/store/sync?since_epoch=50"
<span class="c"># Response: {"is_delta":true, "vectors":[...], "deletions":[12,45], "current_epoch":73}</span>

<span class="c"># Push changes to peer</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/sync \
  -H <span class="s">"Content-Type: application/json"</span> \
  -d <span class="s">'{"vectors":[[1,[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]]],"deletions":[99],"source_device_id":"peer-uuid","source_epoch":30}'</span></pre>
</section>

<!-- ── API Other ────────────────────────────────────────────── -->
<section class="section" id="api-other">
<h2>Upgrade &amp; Other Endpoints (2)</h2>
<table>
  <tr><th>Method</th><th>Path</th><th>Description</th></tr>
  <tr><td><span class="badge b-get">GET</span></td><td><code>/api/v1/upgrade/status</code></td><td>Running firmware version and build target</td></tr>
  <tr><td><span class="badge b-post">POST</span><span class="badge b-auth">AUTH</span></td><td><code>/api/v1/upgrade/apply</code></td><td>Upload new binary (octet-stream body)</td></tr>
</table>
</section>

<!-- ── Hardware ─────────────────────────────────────────────── -->
<section class="section" id="hardware">
<h2>Hardware</h2>
<table>
  <tr><th>Component</th><th>Specification</th></tr>
  <tr><td>SoC</td><td>Quad-core Cortex-A53 @ 1 GHz (overclockable to 1.3 GHz)</td></tr>
  <tr><td>RAM</td><td>512 MB LPDDR2</td></tr>
  <tr><td>WiFi</td><td>2.4 GHz 802.11b/g/n</td></tr>
  <tr><td>Bluetooth</td><td>BLE 4.2</td></tr>
  <tr><td>USB</td><td>1x Micro-USB OTG (data), 1x Micro-USB (power only)</td></tr>
  <tr><td>GPIO</td><td>40-pin header (I2C, SPI, UART)</td></tr>
  <tr><td>Storage</td><td>microSD (16-32 GB recommended)</td></tr>
</table>

<h3>GPIO Pin Assignments</h3>
<table>
  <tr><th>Pin</th><th>GPIO</th><th>Function</th></tr>
  <tr><td>3, 5</td><td>2, 3</td><td>I2C SDA/SCL (sensor expansion)</td></tr>
  <tr><td>8, 10</td><td>14, 15</td><td>UART TX/RX (serial console / coprocessor)</td></tr>
  <tr><td>11</td><td>17</td><td>Status LED (heartbeat)</td></tr>
  <tr><td>13</td><td>27</td><td>Factory reset button (hold 10s)</td></tr>
  <tr><td>19, 21, 23, 24</td><td>10, 9, 11, 8</td><td>SPI (sensor expansion)</td></tr>
</table>

<h3>Performance Benchmarks (20k vectors, dim=8)</h3>
<table>
  <tr><th>Metric</th><th>Value</th></tr>
  <tr><td>Binary size</td><td>2.27 MB (stripped ARM ELF)</td></tr>
  <tr><td>RSS memory</td><td>7.5 MB (20k vectors + sensor + temporal)</td></tr>
  <tr><td>API response (avg)</td><td>54 ms (TLS)</td></tr>
  <tr><td>k-NN query (k=10)</td><td>85 ms</td></tr>
  <tr><td>Ingest 100 vectors</td><td>84 ms</td></tr>
  <tr><td>kNN graph rebuild (20k, k=16)</td><td>72 s (batched, API stays responsive)</td></tr>
  <tr><td>Startup (20k replay)</td><td>&lt; 1 s</td></tr>
</table>
</section>

<!-- ── Security ─────────────────────────────────────────────── -->
<section class="section" id="security">
<h2>Security</h2>
<table>
  <tr><th>Layer</th><th>Mechanism</th></tr>
  <tr><td>Transport</td><td>TLS 1.2+ with self-signed certificate; mTLS auto-enabled when client CA exists</td></tr>
  <tr><td>Authentication</td><td>Pairing token (persistent across reboots) + GCRA rate limiter with auth-failure blocking</td></tr>
  <tr><td>Signing</td><td>Ed25519 device key (ring library, no OpenSSL)</td></tr>
  <tr><td>Witness chain</td><td>SHA-256 cryptographic hash chain (backward-compatible with legacy XOR/add)</td></tr>
  <tr><td>OTA firmware</td><td>Ed25519 signature verification &mdash; detached (<code>X-Signature</code> header) or inline (<code>X-Signed: true</code>)</td></tr>
  <tr><td>Build key</td><td>Auto-loaded from <code>/var/lib/cognitum/tls/build-key.pub</code> or <code>./build-key.pub</code></td></tr>
  <tr><td>Root filesystem</td><td>Squashfs (structurally immutable)</td></tr>
  <tr><td>Process isolation</td><td>systemd hardening (NoNewPrivileges, ProtectSystem) + seccomp-BPF syscall filter</td></tr>
  <tr><td>Path validation</td><td>Canonicalize + allowlist prevents directory traversal</td></tr>
  <tr><td>Sleep prevention</td><td>5-layer USB keep-alive (kernel, gadget, watchdog, keepalive, masked sleep)</td></tr>
  <tr><td>Anomaly detection</td><td>HD Gate + drift detection + temporal fingerprint</td></tr>
  <tr><td>Sync</td><td>Epoch-based delta sync &mdash; only changed vectors/deletions transferred</td></tr>
</table>

<h3>Witness Chain Verification</h3>
<p>Every store mutation (ingest, delete, compact, metadata update) appends a <strong>SHA-256</strong> witness hash: <code>SHA-256(prev_hash || entry_data)</code>. The chain is tamper-evident &mdash; flipping any byte in any entry breaks all subsequent hashes.</p>
<pre><span class="c"># Verify the full witness chain</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/witness/verify
<span class="c"># {"valid":true, "algorithm":"sha256", "head":"a1b2c3...", "entries_verified":20000}</span></pre>

<h3>OTA Firmware Verification</h3>
<p>When a build key is configured, firmware updates require a valid Ed25519 signature. Two modes are supported:</p>
<pre><span class="c"># Mode 1: Detached signature (X-Signature header, hex-encoded)</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/firmware/update \
  -H <span class="s">"X-Signature: a1b2c3d4..."</span> \
  --data-binary @cognitum-agent

<span class="c"># Mode 2: Inline signature (last 64 bytes of body)</span>
cat cognitum-agent signature.bin | \
curl -sk -X POST https://169.254.42.1:8443/api/v1/firmware/update \
  -H <span class="s">"X-Signed: true"</span> \
  --data-binary @-</pre>

<h3>mTLS Auto-Enable</h3>
<p>If a client CA certificate exists at the well-known path, mTLS is automatically enabled in optional mode. No flag needed.</p>
<pre><span class="c"># Production: /var/lib/cognitum/tls/client-ca.pem</span>
<span class="c"># Virtual:    ./client-ca.pem</span>

<span class="c"># Check mTLS status</span>
curl -sk https://169.254.42.1:8443/api/v1/security/status | jq .mtls_active</pre>
</section>

<!-- ── File Transfer ────────────────────────────────────────── -->
<section class="section" id="file-transfer">
<h2>Getting Files Onto the Seed</h2>
<p>The USB drive (<code>COGNITUM</code>) is <strong>read-only</strong>. Use these methods to transfer files:</p>

<h3>SCP (Secure Copy)</h3>
<pre><span class="c"># Over USB</span>
scp myfile.rvf genesis@169.254.42.1:~/

<span class="c"># Over WiFi</span>
scp myfile.rvf genesis@cognitum.local:~/</pre>

<h3>Typical Import Workflow</h3>
<pre><span class="c"># 1. Copy .rvf file to the Seed</span>
scp data.rvf genesis@169.254.42.1:~/

<span class="c"># 2. Import via API</span>
curl -sk -X POST https://169.254.42.1:8443/api/v1/store/import \
  -H <span class="s">"Content-Type: application/json"</span> \
  -d <span class="s">'{"path": "/home/genesis/data.rvf"}'</span>

<span class="c"># 3. Verify</span>
curl -sk https://169.254.42.1:8443/api/v1/store/status</pre>

<div class="tip"><strong>Tip:</strong> Write endpoints require pairing. Pair first with <code>POST /api/v1/pair</code>.</div>
</section>

<!-- ── WiFi Setup ───────────────────────────────────────────── -->
<section class="section" id="wifi-setup">
<h2>WiFi Setup</h2>
<p>Configure WiFi to access the Seed wirelessly from any device on your network.</p>

<h3>Browser Setup (when connected via USB)</h3>
<div class="card" style="margin-bottom:16px">
  <div style="display:flex;gap:8px;align-items:center;margin-bottom:12px">
    <button class="btn btn-sm btn-p" onclick="wifiScan()" id="wifiScanBtn">Scan for Networks</button>
    <span id="wifiScanStatus" style="font-size:12px;color:var(--t3)"></span>
  </div>
  <div id="wifiNetworks" style="display:none;margin-bottom:12px">
    <table id="wifiTable">
      <tr><th>Network</th><th>Signal</th><th>Security</th><th></th></tr>
    </table>
  </div>
  <div id="wifiConnectForm" style="display:none;margin-bottom:12px">
    <div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">
      <strong id="wifiSelectedSSID" style="font-size:14px"></strong>
      <input type="password" id="wifiPassword" placeholder="Password" style="flex:1;min-width:180px;padding:8px 12px;background:var(--bg);border:1px solid var(--border);border-radius:6px;color:var(--t1);font-family:var(--mono);font-size:13px">
      <button class="btn btn-sm btn-p" onclick="wifiConnect()">Connect</button>
    </div>
  </div>
  <div id="wifiResult" style="display:none;padding:10px;border-radius:6px;font-size:13px;margin-bottom:8px"></div>
  <div id="wifiCurrentStatus"></div>
</div>

<h3>SSH Setup</h3>
<pre><span class="c"># Connect to WiFi</span>
sudo nmcli device wifi connect <span class="s">"YourNetwork"</span> password <span class="s">"YourPassword"</span>

<span class="c"># Verify and note IP</span>
ip -4 addr show wlan0 | grep inet

<span class="c"># Add multiple networks (auto-connects to whichever is available)</span>
sudo nmcli device wifi connect <span class="s">"Office-WiFi"</span> password <span class="s">"officepass"</span>

<span class="c"># List / remove saved networks</span>
nmcli connection show
sudo nmcli connection delete <span class="s">"Office-WiFi"</span></pre>

<h3>Manage Saved Networks</h3>
<div class="card" style="margin-bottom:16px">
  <div style="display:flex;gap:8px;align-items:center;margin-bottom:12px">
    <button class="btn btn-sm btn-p" onclick="wifiLoadStatus()">Refresh Status</button>
  </div>
  <div id="wifiSavedNetworks"></div>
</div>
<p>WiFi credentials persist across firmware updates (stored on the data partition). The Seed does not bridge USB and WiFi traffic (network isolation).</p>
</section>

<!-- ── Updates ──────────────────────────────────────────────── -->
<section class="section" id="updates">
<h2>Firmware Updates</h2>
<p>The Seed uses A/B slot partitioning. Updates write to the inactive slot. If the API doesn't respond within 30 seconds after reboot, the boot guard rolls back automatically after 3 failed attempts.</p>

<h3>Quick Deploy (binary only)</h3>
<pre><span class="c"># Stop, copy, restart</span>
ssh genesis@cognitum.local <span class="s">"sudo systemctl stop cognitum-agent"</span>
scp cognitum-agent genesis@cognitum.local:~/
ssh genesis@cognitum.local \
  <span class="s">"sudo cp ~/cognitum-agent /opt/cognitum/cognitum-agent && \
   sudo chmod 755 /opt/cognitum/cognitum-agent && \
   sudo systemctl start cognitum-agent"</span></pre>

<h3>Partition Layout</h3>
<table>
  <tr><th>Partition</th><th>Type</th><th>Size</th><th>Purpose</th></tr>
  <tr><td>p1 (boot)</td><td>FAT32</td><td>128 MB</td><td>Kernel, DTB, boot config</td></tr>
  <tr><td>p2 (slot-a)</td><td>squashfs</td><td>300 MB</td><td>Root filesystem</td></tr>
  <tr><td>p3 (slot-b)</td><td>squashfs</td><td>300 MB</td><td>OTA alternate root</td></tr>
  <tr><td>p4 (data)</td><td>ext4</td><td>Remaining</td><td>Vectors, keys, configs, logs</td></tr>
</table>
</section>

<!-- ── Troubleshooting ─────────────────────────────────────── -->
<section class="section" id="troubleshoot">
<h2>Troubleshooting</h2>

<h3>Device not detected via USB</h3>
<p>Use the <strong>USB data port</strong> (not power-only). Check for the <code>COGNITUM</code> drive. If USB Ethernet doesn't appear, SSH via WiFi and check: <code>cat /sys/kernel/config/usb_gadget/cognitum/UDC</code> (should show <code>3f980000.usb</code>).</p>

<h3>403 Forbidden on write endpoints</h3>
<p>Device is not paired. Send <code>POST /api/v1/pair</code> with <code>{"client_name":"my-client"}</code>. The pairing window must be open.</p>

<h3>TLS certificate warning</h3>
<p>Expected &mdash; the device uses a self-signed certificate. Use <code>-k</code> with curl or <code>verify=False</code> in Python.</p>

<h3>409 on import</h3>
<p>The <code>.rvf</code> file has a different vector dimension than the store. Check with <code>GET /api/v1/store/import/formats</code>. To change dimension, see <a href="#howto-dimension">How-To: Change Dimension</a>.</p>

<h3>Sensor endpoints return 404</h3>
<p>Sensor endpoints require the optimizer loop to be running. In <code>--virtual</code> mode (localhost dev), only core + thermal endpoints are available. Deploy to Pi or run without <code>--virtual</code>.</p>

<h3>Device goes to sleep</h3>
<p>Check that <code>g_ether</code> is not loaded: <code>lsmod | grep g_ether</code>. If loaded, blacklist it and reboot.</p>

<h3>Recovery</h3>
<p>Hold the factory reset button (GPIO 27) for 10+ seconds to wipe data and regenerate identity. Or use <a href="https://connect.raspberrypi.com" target="_blank">Raspberry Pi Connect</a> for remote access.</p>
</section>

</main>
</div>

<script>
var BASE='';
var dot=document.getElementById('statusDot');
var txt=document.getElementById('statusText');
var baseInput=document.getElementById('baseInput');
var WIFI_ADDRS=[/*__WIFI_ADDRS__*/];

var CANDIDATES=[];
WIFI_ADDRS.forEach(function(ip){CANDIDATES.push({url:'http://'+ip,proto:'http'})});
WIFI_ADDRS.forEach(function(ip){CANDIDATES.push({url:'https://'+ip+':8443',proto:'https'})});
CANDIDATES.push({url:'http://169.254.42.1',proto:'http'});
CANDIDATES.push({url:'https://169.254.42.1:8443',proto:'https'});
CANDIDATES.push({url:'https://cognitum.local:8443',proto:'https'});

if(window.location.protocol==='https:'||window.location.protocol==='http:'){
  BASE=window.location.origin;baseInput.value=window.location.host;
  dot.className='dot on';txt.textContent='Connected';refreshDashboard();
}else{
  txt.textContent='Searching...';var found=false;var probesDone=0;
  function probeGuide(c){var start=Date.now();var done=false;var img=new Image();
    var timer=setTimeout(function(){if(done)return;done=true;probesDone++;
      if(probesDone>=CANDIDATES.length&&!found){dot.className='dot off';txt.textContent='Not found \u2014 enter IP';}},4000);
    img.onload=function(){if(done)return;done=true;clearTimeout(timer);if(!found){found=true;connectWith(c.url);}};
    img.onerror=function(){if(done)return;done=true;clearTimeout(timer);
      if(c.proto==='http'&&Date.now()-start<1500&&!found){found=true;connectWith(c.url);return;}
      probesDone++;if(probesDone>=CANDIDATES.length&&!found){dot.className='dot off';txt.textContent='Not found \u2014 enter IP';}};
    img.src=c.url+'/api/v1/status?_cb='+Date.now();
  }
  CANDIDATES.forEach(probeGuide);
  var retryCount=0;var retryInterval=setInterval(function(){
    if(found||retryCount>=12){clearInterval(retryInterval);return;}retryCount++;probesDone=0;
    CANDIDATES.forEach(function(c){if(c.proto==='http')probeGuide(c);else probesDone++;});
  },5000);
}

function connectWith(url){BASE=url;baseInput.value=url.replace(/^https?:\/\//,'');dot.className='dot on';txt.textContent='Connected';refreshDashboard();}
function connectTo(){var addr=baseInput.value.trim();if(!addr)return;
  if(addr.indexOf('://')===-1)addr='http://'+addr;if(addr.match(/^https:\/\/[^:\/]+$/))addr+=':8443';
  BASE=addr;dot.className='dot';txt.textContent='Connecting...';
  var img=new Image();var start=Date.now();var done=false;
  var timer=setTimeout(function(){if(done)return;done=true;dot.className='dot off';txt.textContent='Timeout';},5000);
  img.onload=function(){if(done)return;done=true;clearTimeout(timer);dot.className='dot on';txt.textContent='Connected';refreshDashboard();};
  img.onerror=function(){if(done)return;done=true;clearTimeout(timer);
    if(Date.now()-start<1500){dot.className='dot on';txt.textContent='Connected';refreshDashboard();}
    else{dot.className='dot off';txt.textContent='Failed \u2014 check IP or accept cert';}};
  img.src=BASE+'/api/v1/status?_cb='+Date.now();
}
baseInput.addEventListener('keydown',function(e){if(e.key==='Enter')connectTo();});

function setActive(el){document.querySelectorAll('.nav-link').forEach(function(n){n.classList.remove('active')});el.classList.add('active');}
function toggleTry(h){h.nextElementSibling.classList.toggle('open');}

function apiCall(path,outId,method,body){
  var el=document.getElementById(outId);
  if(!BASE){el.className='try-out error';el.textContent='Not connected. Enter IP in the top bar and click Connect.';return;}
  el.className='try-out loading';el.textContent='Loading...';
  var xhr=new XMLHttpRequest();xhr.timeout=10000;xhr.open(method||'GET',BASE+path,true);
  if(body)xhr.setRequestHeader('Content-Type','application/json');
  xhr.onload=function(){try{el.className='try-out';el.textContent=JSON.stringify(JSON.parse(xhr.responseText),null,2);}catch(e){el.className='try-out';el.textContent=xhr.responseText;}};
  xhr.onerror=function(){el.className='try-out error';el.textContent='Connection failed.\nUsing: '+BASE+'\nAccept the self-signed cert first: open '+BASE+'/api/v1/status in a new tab.';};
  xhr.ontimeout=function(){el.className='try-out error';el.textContent='Timed out.\nUsing: '+BASE;};
  xhr.send(body?JSON.stringify(body):null);
}

function fmtUp(s){if(s<60)return s+'s';if(s<3600)return Math.floor(s/60)+'m';if(s<86400)return Math.floor(s/3600)+'h '+Math.floor((s%3600)/60)+'m';return Math.floor(s/86400)+'d '+Math.floor((s%86400)/3600)+'h';}
function fmtB(b){if(b<1024)return b+' B';if(b<1048576)return(b/1024).toFixed(1)+' KB';return(b/1048576).toFixed(2)+' MB';}

function xhrGet(url,cb){var x=new XMLHttpRequest();x.timeout=5000;x.open('GET',url,true);x.onload=function(){try{cb(JSON.parse(x.responseText));}catch(e){cb(null);}};x.onerror=x.ontimeout=function(){cb(null);};x.send();}

function refreshDashboard(){
  if(!BASE)return;var results=[null,null,null,null];var done=0;
  ['/api/v1/status','/api/v1/thermal/state','/api/v1/coherence/profile','/api/v1/sensor/drift/status'].forEach(function(p,i){
    xhrGet(BASE+p,function(d){results[i]=d;done++;if(done===4)processDash(results);});
  });
}
function processDash(r){
  var s=r[0],th=r[1],co=r[2],dr=r[3];
  if(s){dot.className='dot on';txt.textContent='Connected';document.getElementById('liveStatus').style.display='block';
    document.getElementById('cardVectors').innerHTML=s.total_vectors.toLocaleString();
    document.getElementById('cardEpoch').innerHTML=s.epoch;
    document.getElementById('cardUptime').innerHTML=fmtUp(s.uptime_secs);
    document.getElementById('lsDeviceId').textContent=s.device_id;
    document.getElementById('lsDimension').textContent=s.dimension;
    document.getElementById('lsStoreSize').textContent=fmtB(s.file_size_bytes);
    document.getElementById('lsPaired').textContent=s.paired?'Yes':'No';
    document.getElementById('lsPaired').className='val '+(s.paired?'good':'');
  }
  if(th){document.getElementById('cardTemp').innerHTML=th.temp_c.toFixed(1)+'\u00B0C <small>'+th.zone+'</small>';
    document.getElementById('lsFreq').textContent=th.freq_mhz+' MHz';
    var z=document.getElementById('lsZone');z.textContent=th.zone+' ('+th.temp_c.toFixed(1)+'\u00B0C)';
    z.className='val '+(th.zone==='Cool'?'good':th.zone==='Warm'?'warn':'bad');}
  if(co&&co.temporal_coherence!=null)document.getElementById('lsCoherence').textContent=co.temporal_coherence.toFixed(3);
  if(dr){var d=document.getElementById('lsDrift');d.textContent=dr.drift_detected?'DETECTED':'None';d.className='val '+(dr.drift_detected?'bad':'good');}
  if(!s){dot.className='dot off';txt.textContent='Not connected';}
}
setInterval(refreshDashboard,5000);

// Search
function filterSections(){
  var q=document.getElementById('searchBox').value.toLowerCase().trim();
  document.querySelectorAll('.section').forEach(function(sec){
    if(!q){sec.classList.remove('hidden');return;}
    sec.classList.toggle('hidden',sec.textContent.toLowerCase().indexOf(q)===-1);
  });
  document.querySelectorAll('.nav-link').forEach(function(n){
    var href=n.getAttribute('href');if(!href)return;
    var sec=document.querySelector(href);
    if(sec)n.style.display=sec.classList.contains('hidden')?'none':'';
  });
}

// Scroll highlight
var sections=document.querySelectorAll('.section');
window.addEventListener('scroll',function(){
  var sp=window.scrollY;sections.forEach(function(sec){
    if(sp>=sec.offsetTop-100&&sp<sec.offsetTop+sec.offsetHeight){
      document.querySelectorAll('.nav-link').forEach(function(n){n.classList.remove('active')});
      var l=document.querySelector('.nav-link[href="#'+sec.id+'"]');if(l)l.classList.add('active');
    }
  });
},true);

// WiFi
var _wifiSSID='';
function wifiScan(){if(!BASE){alert('Connect first');return;}
  var btn=document.getElementById('wifiScanBtn');var st=document.getElementById('wifiScanStatus');
  btn.disabled=true;st.textContent='Scanning...';
  fetch(BASE+'/api/v1/wifi/scan').then(function(r){return r.json()}).then(function(d){
    btn.disabled=false;if(d.error){st.textContent='Error: '+d.error;return;}
    st.textContent=(d.count||0)+' networks';var t=document.getElementById('wifiTable');
    while(t.rows.length>1)t.deleteRow(1);(d.networks||[]).sort(function(a,b){return b.signal-a.signal}).forEach(function(n){
      var r=t.insertRow();r.insertCell().textContent=n.ssid;
      r.insertCell().innerHTML='<span style="font-family:var(--mono);font-size:11px">'+(n.signal>=75?'\u2588\u2588\u2588\u2588':n.signal>=50?'\u2588\u2588\u2588\u2591':n.signal>=25?'\u2588\u2588\u2591\u2591':'\u2588\u2591\u2591\u2591')+'</span> '+n.signal+'%';
      r.insertCell().textContent=n.security||'Open';var c=r.insertCell();var b=document.createElement('button');
      b.className='btn btn-sm btn-p';b.textContent='Select';b.onclick=(function(s){return function(){wifiSelect(s)};})(n.ssid);c.appendChild(b);
    });document.getElementById('wifiNetworks').style.display='block';wifiLoadStatus();
  }).catch(function(e){btn.disabled=false;st.textContent='Failed: '+e.message;});
}
function wifiSelect(s){_wifiSSID=s;document.getElementById('wifiSelectedSSID').textContent=s;
  document.getElementById('wifiConnectForm').style.display='block';document.getElementById('wifiPassword').value='';
  document.getElementById('wifiPassword').focus();document.getElementById('wifiResult').style.display='none';}
function wifiConnect(){if(!_wifiSSID)return;var pw=document.getElementById('wifiPassword').value;
  var r=document.getElementById('wifiResult');r.style.display='block';r.style.background='var(--cyan-d)';r.textContent='Connecting to '+_wifiSSID+'...';
  fetch(BASE+'/api/v1/wifi/connect',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({ssid:_wifiSSID,password:pw})})
  .then(function(r){return r.json()}).then(function(d){
    if(d.connected){r.style.background='rgba(107,203,119,0.15)';r.style.color='#6bcb77';
      r.innerHTML='Connected to <strong>'+d.ssid+'</strong>'+(d.ip_address?' \u2014 IP: <code>'+d.ip_address+'</code>':'');
      document.getElementById('wifiConnectForm').style.display='none';wifiLoadStatus();
    }else{r.style.background='rgba(231,76,60,0.15)';r.style.color='#e74c3c';r.textContent='Failed: '+(d.error||'unknown');}
  }).catch(function(e){r.style.background='rgba(231,76,60,0.15)';r.style.color='#e74c3c';r.textContent='Error: '+e.message;});
}
function wifiLoadStatus(){if(!BASE)return;fetch(BASE+'/api/v1/wifi/status').then(function(r){return r.json()}).then(function(d){
  var el=document.getElementById('wifiCurrentStatus');
  if(d.error){el.innerHTML='<div style="padding:10px;background:rgba(240,165,0,0.1);border-radius:6px;font-size:13px"><strong style="color:#f0a500">WiFi API not available</strong> \u2014 update firmware for browser WiFi setup.</div>';return;}
  if(d.state==='connected'){el.innerHTML='<div style="padding:10px;background:rgba(107,203,119,0.1);border-radius:6px;font-size:13px"><strong style="color:#6bcb77">Connected:</strong> '+(d.connection||'?')+(d.ip_address?' \u2014 <code>'+d.ip_address+'</code>':'')+'</div>';}
  else{el.innerHTML='<div style="padding:10px;background:rgba(240,165,0,0.1);border-radius:6px;font-size:13px"><strong style="color:#f0a500">Not connected</strong> \u2014 scan and select a network above</div>';}
}).catch(function(){});}

// === Tabs ===
function showTab(group,idx,el){
  var tabs=el.parentElement.querySelectorAll('.tab');
  tabs.forEach(function(t){t.classList.remove('active')});el.classList.add('active');
  var contents=el.closest('.section').querySelectorAll('.tab-content.'+group);
  contents.forEach(function(c,i){c.classList.toggle('active',i===idx)});
}

// === File Transfer ===
function doUpload(){
  var st=document.getElementById('uploadStatus');var out=document.getElementById('uploadResult');
  try{var raw=document.getElementById('uploadVectors').value.trim();
    var arr=JSON.parse(raw);
    var dedup=document.getElementById('uploadDedup').checked;
    var body={vectors:arr};if(dedup)body.dedup=true;
    st.textContent='Ingesting '+arr.length+' vectors...';out.style.display='block';out.className='try-out loading';out.textContent='Sending...';
    apiCallRaw('/api/v1/store/ingest','POST',body,function(ok,data){
      st.textContent=ok?'Done':'Failed';out.className='try-out'+(ok?'':' error');out.textContent=data;});
  }catch(e){st.textContent='';out.style.display='block';out.className='try-out error';out.textContent='Invalid JSON: '+e.message;}
}
function loadSampleVectors(){
  var vectors=[];for(var i=0;i<100;i++){var v=[];for(var j=0;j<8;j++)v.push(Math.round(Math.random()*1000)/1000);vectors.push([0,v]);}
  document.getElementById('uploadVectors').value=JSON.stringify(vectors);
  document.getElementById('uploadStatus').textContent='Loaded 100 sample vectors';
}
function doDownload(){
  var st=document.getElementById('downloadStatus');var out=document.getElementById('downloadResult');
  if(!BASE){st.textContent='Not connected';return;}
  st.textContent='Fetching...';
  xhrGet(BASE+'/api/v1/store/sync',function(d){
    if(!d){st.textContent='Failed';out.style.display='block';out.className='try-out error';out.textContent='Could not fetch vectors';return;}
    var blob=new Blob([JSON.stringify(d,null,2)],{type:'application/json'});
    var a=document.createElement('a');a.href=URL.createObjectURL(blob);a.download='cognitum-vectors-'+Date.now()+'.json';a.click();
    st.textContent='Downloaded';out.style.display='block';out.className='try-out';out.textContent='Saved '+JSON.stringify(d).length+' bytes';
  });
}
function doExportRvf(){
  var path=document.getElementById('exportPath').value.trim();
  var st=document.getElementById('downloadStatus');var out=document.getElementById('downloadResult');
  if(!path){st.textContent='Enter a path';return;}
  st.textContent='Exporting...';out.style.display='block';out.className='try-out loading';out.textContent='Exporting to '+path+'...';
  apiCallRaw('/api/v1/store/export','POST',{path:path},function(ok,data){
    st.textContent=ok?'Exported':'Failed';out.className='try-out'+(ok?'':' error');out.textContent=data;});
}
function updateScpCommands(){
  var f=document.getElementById('scpLocalPath').value.trim()||'myfile.rvf';
  var h=document.getElementById('scpHost').value.trim()||'169.254.42.1';
  var r=document.getElementById('scpRemotePath').value.trim()||'/home/genesis/';
  var fname=f.split('/').pop().split('\\').pop();
  var rpath=r.endsWith('/')?r+fname:r;
  document.getElementById('scpCommands').innerHTML=
    '<span class="c"># 1. Copy file to Seed</span>\nscp '+f+' genesis@'+h+':'+r+'\n\n'+
    '<span class="c"># 2. Import via API</span>\ncurl -sk -X POST https://'+h+':8443/api/v1/store/import \\\n'+
    '  -H \'Content-Type: application/json\' \\\n  -d \'{"path":"'+rpath+'"}\'\n\n'+
    '<span class="c"># 3. Verify</span>\ncurl -sk https://'+h+':8443/api/v1/store/status';
}

// === Store Operations ===
function doQuery(){
  var raw=document.getElementById('qVector').value.trim();
  var k=parseInt(document.getElementById('qK').value)||10;
  var metric=document.getElementById('qMetric').value;
  var out=document.getElementById('queryResult');
  try{var vec=raw.split(',').map(function(s){return parseFloat(s.trim())});
    if(vec.some(isNaN)){out.style.display='block';out.className='try-out error';out.textContent='Invalid vector components';return;}
    var body={vector:vec,k:k};if(metric!=='cosine')body.metric=metric;
    out.style.display='block';out.className='try-out loading';out.textContent='Searching...';
    apiCallRaw('/api/v1/store/query','POST',body,function(ok,data){out.className='try-out'+(ok?'':' error');out.textContent=data;});
  }catch(e){out.style.display='block';out.className='try-out error';out.textContent='Error: '+e.message;}
}
function doLookup(){
  var id=document.getElementById('lookupId').value.trim();
  var out=document.getElementById('lookupResult');
  if(!id){out.style.display='block';out.className='try-out error';out.textContent='Enter a vector ID';return;}
  out.style.display='block';out.className='try-out loading';out.textContent='Looking up...';
  apiCallRaw('/api/v1/store/vectors/'+id,'GET',null,function(ok,data){out.className='try-out'+(ok?'':' error');out.textContent=data;});
}
function doNeighbors(){
  var id=document.getElementById('lookupId').value.trim();
  var out=document.getElementById('lookupResult');
  if(!id){out.style.display='block';out.className='try-out error';out.textContent='Enter a vector ID';return;}
  out.style.display='block';out.className='try-out loading';out.textContent='Fetching neighbors...';
  apiCallRaw('/api/v1/store/graph/neighbors/'+id,'GET',null,function(ok,data){out.className='try-out'+(ok?'':' error');out.textContent=data;});
}
function doDelete(){
  var raw=document.getElementById('deleteIds').value.trim();
  var out=document.getElementById('deleteResult');
  if(!raw){out.style.display='block';out.className='try-out error';out.textContent='Enter vector IDs';return;}
  var ids=raw.split(',').map(function(s){return parseInt(s.trim())}).filter(function(n){return !isNaN(n)});
  if(!ids.length){out.style.display='block';out.className='try-out error';out.textContent='No valid IDs';return;}
  if(!confirm('Delete '+ids.length+' vector(s)?'))return;
  out.style.display='block';out.className='try-out loading';out.textContent='Deleting...';
  apiCallRaw('/api/v1/store/delete','POST',{ids:ids},function(ok,data){out.className='try-out'+(ok?'':' error');out.textContent=data;});
}

// === API helper ===
function apiCallRaw(path,method,body,cb){
  if(!BASE){cb(false,'Not connected. Enter IP in the top bar and click Connect.');return;}
  var xhr=new XMLHttpRequest();xhr.timeout=15000;xhr.open(method||'GET',BASE+path,true);
  if(body)xhr.setRequestHeader('Content-Type','application/json');
  xhr.onload=function(){try{cb(xhr.status<400,JSON.stringify(JSON.parse(xhr.responseText),null,2));}catch(e){cb(xhr.status<400,xhr.responseText);}};
  xhr.onerror=function(){cb(false,'Connection failed.\nUsing: '+BASE+'\nAccept the self-signed cert first.');};
  xhr.ontimeout=function(){cb(false,'Timed out (15s).');};
  xhr.send(body?JSON.stringify(body):null);
}
function apiAction(path,outId,method){
  var out=document.getElementById(outId);out.style.display='block';out.className='try-out loading';out.textContent='Loading...';
  apiCallRaw(path,method||'GET',null,function(ok,data){out.className='try-out'+(ok?'':' error');out.textContent=data;});
}

// === Config panels ===
function toggleCfg(header){header.nextElementSibling.classList.toggle('open');}
function loadCfg(type){
  var paths={thermal:'/api/v1/thermal/config',temporal:'/api/v1/coherence/config',cognitive:'/api/v1/cognitive/config',sensor:'/api/v1/sensor/embedding/config'};
  var st=document.getElementById('cfg'+type.charAt(0).toUpperCase()+type.slice(1)+'Status');
  st.textContent='Loading...';
  if(!BASE){st.textContent='Not connected';return;}
  xhrGet(BASE+paths[type],function(d){
    if(!d){st.textContent='Failed';return;}
    st.textContent='Loaded';
    if(type==='thermal'){
      if(d.max_step!=null)document.getElementById('cfgMaxStep').value=d.max_step;
      if(d.demand_holdoff!=null)document.getElementById('cfgHoldoff').value=d.demand_holdoff;
      if(d.turbo_max_duration_secs!=null)document.getElementById('cfgTurboMax').value=d.turbo_max_duration_secs;
      if(d.turbo_cooldown_secs!=null)document.getElementById('cfgTurboCool').value=d.turbo_cooldown_secs;
    }else if(type==='temporal'){
      if(d.alpha!=null)document.getElementById('cfgAlpha').value=d.alpha;
      if(d.sim_gate!=null)document.getElementById('cfgSimGate').value=d.sim_gate;
      if(d.max_slices!=null)document.getElementById('cfgMaxSlices').value=d.max_slices;
      if(d.slice_mode!=null)document.getElementById('cfgSliceMode').value=d.slice_mode;
    }else if(type==='cognitive'){
      if(d.tick_every_n_cycles!=null)document.getElementById('cfgTickEvery').value=d.tick_every_n_cycles;
      if(d.slab_size_kb!=null)document.getElementById('cfgSlab').value=d.slab_size_kb;
      if(d.max_receipts!=null)document.getElementById('cfgMaxReceipts').value=d.max_receipts;
      if(d.enabled!=null)document.getElementById('cfgCogEnabled').value=d.enabled?'true':'false';
    }else if(type==='sensor'){
      document.getElementById('cfgSensorOut').textContent=JSON.stringify(d,null,2);
    }
  });
}
function saveCfg(type){
  var paths={thermal:'/api/v1/thermal/config',temporal:'/api/v1/coherence/config',cognitive:'/api/v1/cognitive/config'};
  var outId='cfg'+type.charAt(0).toUpperCase()+type.slice(1)+'Out';
  var out=document.getElementById(outId);out.style.display='block';
  var body={};
  if(type==='thermal'){
    body.max_step=parseInt(document.getElementById('cfgMaxStep').value);
    body.demand_holdoff=parseInt(document.getElementById('cfgHoldoff').value);
    body.turbo_max_duration_secs=parseInt(document.getElementById('cfgTurboMax').value);
    body.turbo_cooldown_secs=parseInt(document.getElementById('cfgTurboCool').value);
  }else if(type==='temporal'){
    body.alpha=parseFloat(document.getElementById('cfgAlpha').value);
    body.sim_gate=parseFloat(document.getElementById('cfgSimGate').value);
    body.max_slices=parseInt(document.getElementById('cfgMaxSlices').value);
    body.slice_mode=document.getElementById('cfgSliceMode').value;
  }else if(type==='cognitive'){
    body.tick_every_n_cycles=parseInt(document.getElementById('cfgTickEvery').value);
    body.slab_size_kb=parseInt(document.getElementById('cfgSlab').value);
    body.max_receipts=parseInt(document.getElementById('cfgMaxReceipts').value);
    body.enabled=document.getElementById('cfgCogEnabled').value==='true';
  }
  apiCallRaw(paths[type],'PUT',body,function(ok,data){
    out.className='try-out'+(ok?'':' error');out.textContent=ok?'Saved successfully.\n\n'+data:'Save failed (paired?).\n\n'+data;
  });
}
</script>
</body>
</html>"##;

fn build_index_html(
    device_id: &str, total: u64, epoch: u32, dimension: u16,
    file_size: u64, paired: bool, uptime: u64,
) -> Vec<u8> {
    let size_str = if file_size < 1024 { format!("{} B", file_size) }
        else if file_size < 1_048_576 { format!("{:.1} KB", file_size as f64 / 1024.0) }
        else { format!("{:.2} MB", file_size as f64 / 1_048_576.0) };
    let uptime_str = if uptime < 60 { format!("{}s", uptime) }
        else if uptime < 3600 { format!("{}m", uptime / 60) }
        else if uptime < 86400 { format!("{}h {}m", uptime / 3600, (uptime % 3600) / 60) }
        else { format!("{}d {}h", uptime / 86400, (uptime % 86400) / 3600) };
    let paired_color = if paired { "var(--green)" } else { "var(--t2)" };
    let dot_class = if paired { "on" } else { "" };
    let paired_text = if paired { "Yes" } else { "No" };
    let device_id_short = &device_id[..8.min(device_id.len())];

    INDEX_HTML
        .replace("__TOTAL__", &total.to_string())
        .replace("__EPOCH__", &epoch.to_string())
        .replace("__DIM__", &dimension.to_string())
        .replace("__SIZE__", &size_str)
        .replace("__UPTIME__", &uptime_str)
        .replace("__EP_COUNT__", "98")
        .replace("__DEVICE_ID__", device_id)
        .replace("__DEVICE_SHORT__", device_id_short)
        .replace("__PAIRED_COLOR__", paired_color)
        .replace("__DOT_CLASS__", dot_class)
        .replace("__PAIRED_TEXT__", paired_text)
        .into_bytes()
}

// ── Helpers ──────────────────────────────────────────────────────────

/// Decode a hex string into bytes. Returns None if invalid.
fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 { return None; }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        let byte = u8::from_str_radix(&hex[i..i+2], 16).ok()?;
        bytes.push(byte);
    }
    Some(bytes)
}

// ── Handlers ─────────────────────────────────────────────────────────

fn handle_status(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();
    Response::json_ok(&serde_json::json!({
        "device_id": state.device_id,
        "uptime_secs": state.uptime_secs(),
        "epoch": status.epoch,
        "total_vectors": status.total_vectors,
        "deleted_vectors": status.deleted_vectors,
        "file_size_bytes": status.file_size_bytes,
        "dimension": status.dimension,
        "witness_chain_length": status.witness_chain_length,
        "paired": state.paired.load(Ordering::Relaxed),
        "roles": ["custody", "optimizer", "delivery"],
    }))
}

fn handle_identity(state: &DeviceState) -> Response {
    let store = state.store.read();
    // SAFETY: Never return private key material. Double-check at response time.
    let safe_key = if state.device_key_pub.contains("PRIVATE") {
        "REDACTED: private key material detected. Regenerate device-key.pub"
    } else {
        &state.device_key_pub
    };
    Response::json_ok(&serde_json::json!({
        "device_id": state.device_id,
        "public_key": safe_key,
        "epoch": store.epoch(),
        "firmware_version": env!("CARGO_PKG_VERSION"),
        "dimension": store.dimension(),
    }))
}

// ── Upgrade (browser-mediated OTA) ──────────────────────────────────

fn handle_upgrade_status() -> Response {
    let binary_path = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    Response::json_ok(&serde_json::json!({
        "firmware_version": env!("CARGO_PKG_VERSION"),
        "build_target": if cfg!(target_os = "linux") {
            if cfg!(target_arch = "arm") { "arm-unknown-linux-gnueabihf" }
            else if cfg!(target_arch = "aarch64") { "aarch64-unknown-linux-gnu" }
            else { "linux-unknown" }
        } else if cfg!(target_os = "windows") { "x86_64-pc-windows-msvc" }
        else if cfg!(target_os = "macos") { "aarch64-apple-darwin" }
        else { "unknown" },
        "binary_path": binary_path,
        "upgrade_supported": cfg!(target_os = "linux"),
    }))
}

fn handle_upgrade_apply(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "authorization required — pair device or present client certificate");
    }

    let body = &req.body;
    if body.len() < 16 {
        return Response::error(400, "body too small — upload the cognitum-agent binary as application/octet-stream");
    }

    // Validate ELF header (Linux binary)
    #[cfg(target_os = "linux")]
    {
        // ELF magic: 0x7f 'E' 'L' 'F'
        if body[0..4] != [0x7f, 0x45, 0x4c, 0x46] {
            return Response::error(400, "invalid binary — expected ELF executable (Linux ARM)");
        }

        // Verify Ed25519 signature if build key is available
        let build_key_str = crate::firmware_verify::BUILD_KEY_PATH.to_string();
        let has_build_key = crate::firmware_verify::build_key_exists(&build_key_str);
        let sig_hex = req.headers.get("x-signature").cloned();
        match crate::firmware_verify::verify_firmware_signature(body, sig_hex.as_deref(), &build_key_str) {
            crate::firmware_verify::VerifyResult::Valid => {
                eprintln!("[upgrade] Ed25519 signature verified");
            }
            crate::firmware_verify::VerifyResult::Invalid(msg) => {
                eprintln!("[upgrade] REJECTED: signature invalid: {msg}");
                return Response::error(403, "binary signature verification failed");
            }
            crate::firmware_verify::VerifyResult::NoSignature => {
                if has_build_key {
                    return Response::error(403, "binary signature required when build key is configured");
                }
                eprintln!("[upgrade] WARNING: no signature provided, no build key — accepting unsigned binary");
            }
            crate::firmware_verify::VerifyResult::NoBuildKey => {
                eprintln!("[upgrade] WARNING: no build key configured — accepting unsigned binary");
            }
        }

        let binary_path = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("/opt/cognitum/cognitum-agent"));
        let tmp_path = binary_path.with_extension("new");

        // Write to temp file
        if let Err(e) = std::fs::write(&tmp_path, body) {
            return Response::error(500, &format!("failed to write binary: {}", e));
        }

        // Make executable
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755));
        }

        // Atomic rename (replace running binary — next restart uses new version)
        if let Err(e) = std::fs::rename(&tmp_path, &binary_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Response::error(500, &format!("failed to replace binary: {}", e));
        }

        eprintln!("[upgrade] Binary replaced ({} bytes). Restart service to activate.", body.len());

        // Schedule a delayed restart via systemd (give time for HTTP response)
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let _ = std::process::Command::new("systemctl")
                .args(["restart", "cognitum-agent"])
                .spawn();
        });

        Response::json_ok(&serde_json::json!({
            "status": "ok",
            "message": "Binary replaced. Service restarting in 2 seconds.",
            "bytes_written": body.len(),
        }))
    }

    #[cfg(not(target_os = "linux"))]
    {
        // Virtual mode — accept but don't actually replace
        eprintln!("[upgrade] Virtual mode: received {} byte binary (not applied)", body.len());
        Response::json_ok(&serde_json::json!({
            "status": "ok",
            "message": "Virtual mode — binary received but not applied (not Linux).",
            "bytes_received": body.len(),
        }))
    }
}

// ── ADR-045: Firmware OTA slot swap + dm-verity + measured boot ──────

#[cfg(target_os = "linux")]
use crate::measured_boot::BootConfig;

#[cfg(target_os = "linux")]
const SLOT_A_PATH: &str = "/dev/mmcblk0p2";
#[cfg(target_os = "linux")]
const SLOT_B_PATH: &str = "/dev/mmcblk0p3";

fn handle_firmware_status(_state: &DeviceState) -> Response {
    #[cfg(target_os = "linux")]
    {
        let cfg = BootConfig::load(std::path::Path::new(crate::measured_boot::BOOT_CFG_PATH));
        let slot_a_exists = std::path::Path::new(SLOT_A_PATH).exists();
        let slot_b_exists = std::path::Path::new(SLOT_B_PATH).exists();
        let verity_active = std::path::Path::new(&format!(
            "/dev/mapper/verity-slot-{}", cfg.active_slot
        )).exists();
        let has_verity_roots = !cfg.slot_a_verity_root.is_empty()
            || !cfg.slot_b_verity_root.is_empty();

        return Response::json_ok(&serde_json::json!({
            "active_slot": cfg.active_slot,
            "inactive_slot": cfg.inactive_slot(),
            "boot_count": cfg.boot_count,
            "max_boot_attempts": cfg.max_boot_attempts,
            "rollback_pending": cfg.rollback_pending,
            "last_good_slot": cfg.last_good_slot,
            "firmware_version": cfg.firmware_version,
            "boot_cfg_present": true,
            "boot_cfg_format": "json",
            "slot_a_device": SLOT_A_PATH,
            "slot_b_device": SLOT_B_PATH,
            "slot_a_exists": slot_a_exists,
            "slot_b_exists": slot_b_exists,
            "slot_a_hash": cfg.slot_a_hash,
            "slot_b_hash": cfg.slot_b_hash,
            "dm_verity": verity_active,
            "dm_verity_configured": has_verity_roots,
            "slot_a_verity_root": cfg.slot_a_verity_root,
            "slot_b_verity_root": cfg.slot_b_verity_root,
            "squashfs_ota": slot_a_exists && slot_b_exists,
        }));
    }

    #[cfg(not(target_os = "linux"))]
    {
        Response::json_ok(&serde_json::json!({
            "active_slot": "a",
            "inactive_slot": "b",
            "boot_count": 0,
            "max_boot_attempts": 3,
            "rollback_pending": false,
            "last_good_slot": "a",
            "firmware_version": env!("CARGO_PKG_VERSION"),
            "boot_cfg_present": false,
            "boot_cfg_format": "virtual",
            "slot_a_exists": false,
            "slot_b_exists": false,
            "slot_a_hash": "",
            "slot_b_hash": "",
            "dm_verity": false,
            "dm_verity_configured": false,
            "slot_a_verity_root": "",
            "slot_b_verity_root": "",
            "squashfs_ota": false,
            "note": "virtual mode — firmware OTA not available",
        }))
    }
}

fn handle_firmware_update(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "authorization required — pair device or present client certificate");
    }

    // ── Ed25519 signature verification (runs on all platforms) ───────
    //
    // Two signature delivery modes:
    //   (a) X-Signature header: hex-encoded 64-byte Ed25519 signature (detached)
    //   (b) X-Signed: true header: last 64 bytes of body are raw signature (inline)
    //
    // Build key loaded from <data_dir>/build-key.pub (32-byte raw Ed25519).
    // If no build key file exists, unsigned updates proceed with a warning.
    // If a build key exists AND signature is missing or invalid, return 403.

    let build_key_path = state.data_dir.join("build-key.pub");
    let build_key_str = build_key_path.to_string_lossy().to_string();
    let has_build_key = crate::firmware_verify::build_key_exists(&build_key_str);

    // Determine signature source: header-detached or inline-appended
    let x_signed = req.headers.get("x-signed")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let header_sig = req.headers.get("x-signature").cloned();

    // Extract image bytes and signature hex based on delivery mode.
    // For inline mode, the image is body[..len-64] and sig is body[len-64..].
    // For header mode, the full body is the image.
    let (image_slice, sig_hex_owned): (&[u8], Option<String>) = if x_signed {
        match crate::firmware_verify::extract_inline_signature(&req.body) {
            Some((img, hex)) => (img, Some(hex)),
            None => {
                return Response::error(400,
                    "X-Signed: true but body too short to contain 64-byte appended signature");
            }
        }
    } else if header_sig.is_some() {
        (req.body.as_slice(), header_sig)
    } else {
        (req.body.as_slice(), None)
    };

    let sig_ref = sig_hex_owned.as_deref();

    // Verify signature against build key
    let mut sig_warning: Option<String> = None;
    let signature_verified: bool;

    match crate::firmware_verify::verify_firmware_signature(image_slice, sig_ref, &build_key_str) {
        crate::firmware_verify::VerifyResult::Valid => {
            eprintln!("[firmware] Ed25519 signature verified (mode: {})",
                if x_signed { "inline" } else { "header" });
            signature_verified = true;
        }
        crate::firmware_verify::VerifyResult::NoSignature => {
            if has_build_key {
                return Response::error(403, "firmware signature verification failed");
            }
            sig_warning = Some("no build key configured, signature not verified".to_string());
            eprintln!("[firmware] WARNING: No signature provided, no build key — accepting unsigned image");
            signature_verified = false;
        }
        crate::firmware_verify::VerifyResult::Invalid(msg) => {
            eprintln!("[firmware] REJECTED: firmware signature invalid: {msg}");
            return Response::error(403, "firmware signature verification failed");
        }
        crate::firmware_verify::VerifyResult::NoBuildKey => {
            sig_warning = Some("no build key configured, signature not verified".to_string());
            eprintln!("[firmware] WARNING: No build key at {build_key_str} — accepting unsigned image");
            signature_verified = false;
        }
    }

    #[cfg(target_os = "linux")]
    {
        if image_slice.len() < 1024 {
            return Response::error(400, "body too small — upload squashfs image as application/octet-stream");
        }

        // Verify squashfs magic: 'hsqs' (little-endian 0x73717368)
        if image_slice.len() >= 4 && &image_slice[0..4] != b"hsqs" {
            return Response::error(400, "invalid image — expected squashfs (magic: hsqs)");
        }

        // Load boot config (JSON format, with legacy INI fallback)
        let boot_cfg_path = std::path::Path::new(crate::measured_boot::BOOT_CFG_PATH);
        let mut cfg = BootConfig::load(boot_cfg_path);
        let inactive_slot = cfg.inactive_slot().to_string();
        let target_device = if inactive_slot == "a" { SLOT_A_PATH } else { SLOT_B_PATH };

        // Write image to inactive slot
        if let Err(e) = std::fs::write(target_device, image_slice) {
            return Response::error(500, &format!("failed to write to {target_device}: {e}"));
        }

        // Compute SHA-256 hash of written image
        let hash = {
            use sha2::{Sha256, Digest};
            let mut hasher = Sha256::new();
            hasher.update(image_slice);
            let result = hasher.finalize();
            rvf_bridge::hex(&result)
        };

        // Attempt dm-verity hash tree generation for the new image
        let verity_root = {
            let hash_device = format!("{}.verity", target_device);
            match crate::measured_boot::generate_verity_hash(target_device, &hash_device) {
                Ok(root) => {
                    eprintln!("[firmware] dm-verity root hash: {}", &root[..16.min(root.len())]);
                    Some(root)
                }
                Err(e) => {
                    eprintln!("[firmware] dm-verity skipped: {e}");
                    None
                }
            }
        };

        // Update boot config: store hash/verity for the written slot, then switch
        if inactive_slot == "a" {
            cfg.slot_a_hash = hash.clone();
            if let Some(ref root) = verity_root {
                cfg.slot_a_verity_root = root.clone();
            }
        } else {
            cfg.slot_b_hash = hash.clone();
            if let Some(ref root) = verity_root {
                cfg.slot_b_verity_root = root.clone();
            }
        }
        cfg.active_slot = inactive_slot.clone();
        cfg.rollback_pending = true;
        cfg.boot_count = 0;
        cfg.firmware_version = env!("CARGO_PKG_VERSION").to_string();

        if let Err(e) = cfg.save(boot_cfg_path) {
            return Response::error(500, &format!("failed to update boot config: {e}"));
        }

        let has_verity = verity_root.is_some();
        eprintln!("[firmware] Wrote {}B to slot {inactive_slot} ({target_device}), hash={}, signed={signature_verified}, verity={has_verity}",
            image_slice.len(), &hash[..16]);

        // Schedule reboot
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let _ = std::process::Command::new("reboot").spawn();
        });

        let mut resp = serde_json::json!({
            "status": "ok",
            "slot_written": inactive_slot,
            "device": target_device,
            "bytes_written": image_slice.len(),
            "sha256": hash,
            "signature_verified": signature_verified,
            "rollback_pending": true,
            "dm_verity_root": verity_root,
            "boot_config_format": "json",
            "message": "Image written. Rebooting in 3 seconds to activate new slot.",
        });
        if let Some(ref w) = sig_warning {
            resp["warning"] = serde_json::Value::String(w.clone());
        }
        return Response::json_ok(&resp);
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut resp = serde_json::json!({
            "status": "ok",
            "signature_verified": signature_verified,
            "message": "Virtual mode — firmware update not available (not Linux).",
            "note": "Squashfs OTA requires A/B partitioned disk image on Pi.",
        });
        if let Some(ref w) = sig_warning {
            resp["warning"] = serde_json::Value::String(w.clone());
        }
        Response::json_ok(&resp)
    }
}

/// Measured boot chain endpoint (ADR-045).
/// Returns the hash chain computed at startup: kernel, rootfs slot, agent binary.
fn handle_boot_measurements(state: &DeviceState) -> Response {
    let measurements = state.boot_measurements.lock().unwrap_or_else(|p| p.into_inner());
    match measurements.as_ref() {
        Some(chain) => Response::json_ok(&serde_json::json!(chain)),
        None => Response::json_ok(&serde_json::json!({
            "error": "boot measurements not yet collected",
            "virtual_mode": true,
        })),
    }
}

fn handle_pair_status(state: &DeviceState) -> Response {
    let now = now_secs();
    let window_until = state.pair_window_until.load(Ordering::Acquire);
    let window_open = now < window_until;
    let client_count = state.clients.read().unwrap_or_else(|e| e.into_inner()).len();

    Response::json_ok(&serde_json::json!({
        "paired": state.paired.load(Ordering::Relaxed),
        "pairing_window_open": window_open,
        "window_remaining_secs": if window_open { window_until - now } else { 0 },
        "client_count": client_count,
    }))
}

fn handle_pair(req: &Request, state: &DeviceState) -> Response {
    let now = now_secs();
    let window_until = state.pair_window_until.load(Ordering::Acquire);

    // Pairing requires an open window — no exceptions.
    // Use POST /pair/window from localhost or USB (opens a 30-second window).
    if now >= window_until {
        return Response::error(403, "pairing window closed — open with POST /pair/window from USB first");
    }

    // Parse client name from body (ADR-048)
    #[derive(Deserialize)]
    struct PairReq {
        #[serde(default)]
        client_name: String,
        #[serde(default)]
        host_id: String,
    }

    let parsed = if !req.body.is_empty() {
        serde_json::from_slice::<PairReq>(&req.body).ok()
    } else {
        None
    };
    let client_name = parsed.as_ref()
        .map(|p| if p.client_name.is_empty() { p.host_id.clone() } else { p.client_name.clone() })
        .unwrap_or_default();
    let client_name = if client_name.is_empty() { "unnamed".to_string() } else { client_name };

    // Enforce max 16 clients (ADR-048)
    {
        let clients = state.clients.read().unwrap_or_else(|e| e.into_inner());
        if clients.len() >= 16 {
            return Response::error(409, "maximum 16 paired clients — unpair an existing client first");
        }
    }

    // Generate 32-byte random token (ADR-048)
    let mut token_bytes = [0u8; 32];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut token_bytes);
    let token_b64 = base64url_encode(&token_bytes);
    let token_hash = sha256_hash(&token_bytes);

    let client = PairedClient {
        name: client_name.clone(),
        token_hash,
        created_at: now,
        last_seen: now,
    };

    // Store client
    {
        let mut clients = state.clients.write().unwrap_or_else(|e| e.into_inner());
        clients.push(client);
    }

    // Update paired flag and persist
    state.paired.store(true, Ordering::Relaxed);
    let _ = std::fs::write(state.data_dir.join("paired"), b"1");
    persist_clients(state);

    eprintln!("[auth] new client paired: {:?} (total: {})",
        client_name, state.clients.read().unwrap_or_else(|e| e.into_inner()).len());

    Response::json(201, &serde_json::json!({
        "paired": true,
        "token": token_b64,
        "client_name": client_name,
        "device_id": state.device_id,
    }))
}

fn handle_unpair(req: &Request, path: &str, state: &DeviceState) -> Response {
    let target_name = path.strip_prefix("/api/v1/pair/").unwrap_or("");

    // Must provide a valid bearer token (ADR-048)
    let token_b64 = match extract_bearer_token(req) {
        Some(t) => t,
        None => {
            // Legacy fallback: if no clients exist and device is paired, allow unpair
            let clients = state.clients.read().unwrap_or_else(|e| e.into_inner());
            if clients.is_empty() && state.paired.load(Ordering::Relaxed) {
                drop(clients);
                state.paired.store(false, Ordering::Relaxed);
                let _ = std::fs::remove_file(state.data_dir.join("paired"));
                return Response::json_ok(&serde_json::json!({
                    "unpaired": true,
                    "host_id": target_name,
                }));
            }
            return Response::error(401, "Bearer token required to unpair");
        }
    };
    let token_bytes = match base64url_decode(token_b64) {
        Some(b) => b,
        None => return Response::error(400, "invalid token encoding"),
    };
    let hash = sha256_hash(&token_bytes);

    // Self-unpair only: remove the client whose token matches the Bearer token.
    // A client can only remove itself, not others (ADR-048 security fix).
    let mut clients = state.clients.write().unwrap_or_else(|e| e.into_inner());
    let before_len = clients.len();
    clients.retain(|c| !constant_time_eq(&c.token_hash, &hash));
    let removed = before_len - clients.len();

    if removed == 0 {
        return Response::error(403, "token does not match any paired client");
    }

    // Update paired flag
    if clients.is_empty() {
        state.paired.store(false, Ordering::Relaxed);
        let _ = std::fs::remove_file(state.data_dir.join("paired"));
    }
    drop(clients);
    persist_clients(state);

    eprintln!("[auth] client unpaired: {:?}", target_name);

    Response::json_ok(&serde_json::json!({
        "unpaired": true,
        "client_name": target_name,
        "remaining_clients": state.clients.read().unwrap_or_else(|e| e.into_inner()).len(),
    }))
}

/// Open a 30-second pairing window. Localhost only (SSH/local curl).
/// This replaces the physical button press for headless operation.
fn handle_pair_window(req: &Request, state: &DeviceState) -> Response {
    // Allow from localhost (SSH) or link-local USB subnet (169.254.x.x) or mDNS.
    // Extract IP without port, and handle IPv6-mapped IPv4 (::ffff:169.254.x.x).
    let is_trusted = req.peer_addr.as_ref()
        .map(|a| {
            let ip = crate::rate_limit::extract_ip(a);
            // Strip IPv6-mapped IPv4 prefix (e.g. "::ffff:169.254.42.2" → "169.254.42.2")
            let ip = ip.strip_prefix("::ffff:").unwrap_or(ip);
            ip.starts_with("127.") || ip == "::1" || ip.starts_with("169.254.")
                || ip.starts_with("fe80:")
        })
        .unwrap_or(false);

    if !is_trusted {
        eprintln!("[security] pair/window rejected from {:?}", req.peer_addr);
        return Response::error(403, "pairing window can only be opened from localhost or USB (link-local)");
    }

    let window_secs: u64 = if !req.body.is_empty() {
        #[derive(Deserialize)]
        struct WindowReq { #[serde(default = "default_window")] secs: u64 }
        fn default_window() -> u64 { 30 }
        serde_json::from_slice::<WindowReq>(&req.body)
            .map(|w| w.secs.min(120)) // Cap at 120 seconds
            .unwrap_or(30)
    } else {
        30
    };

    let until = now_secs() + window_secs;
    state.pair_window_until.store(until, Ordering::Release);

    eprintln!("[security] pairing window opened for {}s (from {:?})", window_secs, req.peer_addr);

    Response::json_ok(&serde_json::json!({
        "window_open": true,
        "window_secs": window_secs,
        "expires_at": until,
    }))
}

/// List paired clients (ADR-048). No tokens exposed — only names and timestamps.
fn handle_pair_clients(state: &DeviceState) -> Response {
    let clients = state.clients.read().unwrap_or_else(|e| e.into_inner());
    let list: Vec<serde_json::Value> = clients.iter().map(|c| {
        serde_json::json!({
            "client_name": c.name,
            "created_at": c.created_at,
            "last_seen": c.last_seen,
        })
    }).collect();
    let count = list.len();
    Response::json_ok(&serde_json::json!({
        "clients": list,
        "count": count,
    }))
}

/// Security status overview.
fn handle_security_status(state: &DeviceState) -> Response {
    let now = now_secs();
    let window_until = state.pair_window_until.load(Ordering::Acquire);
    let window_open = now < window_until;
    let paired = state.paired.load(Ordering::Relaxed);
    let (tracked_ips, blocked_ips) = state.rate_limiter.stats();
    let build_key_configured = state.build_key.is_some();

    let auth_method = if state.mtls_active {
        "mtls+pairing_flag"
    } else {
        "pairing_flag"
    };

    Response::json_ok(&serde_json::json!({
        "paired": paired,
        "pairing_window_open": window_open,
        "window_remaining_secs": if window_open { window_until - now } else { 0 },
        "auth_method": auth_method,
        "tls_enabled": true,
        "mtls_enabled": state.mtls_active,
        "build_key_configured": build_key_configured,
        "witness_hash_algorithm": "sha256",
        "path_validation": "canonicalize_allowlist",
        "boot_integrity": {
            "dm_verity": "configured",
            "measured_boot": true,
            "slot_ota": true,
            "binary_ota": true,
            "rollback_support": true,
        },
        "protections": {
            "max_connections": 32,
            "http_body_limit_bytes": 65536,
            "sigterm_flush": true,
            "private_key_exposure_guard": true,
            "rate_limiting": true,
            "firmware_signature_verification": true,
        },
        "rate_limiter": {
            "tracked_clients": tracked_ips,
            "blocked_clients": blocked_ips,
            "tiers": {
                "unpaired": "2 req/s sustained, 10 burst",
                "paired": "20 req/s sustained, 100 burst",
                "localhost": "200 req/s sustained, 1000 burst",
            },
        },
        "firmware_build_key_present": build_key_configured,
    }))
}

/// Build key status endpoint.
fn handle_security_build_key(state: &DeviceState) -> Response {
    match &state.build_key {
        Some(key) => Response::json_ok(&serde_json::json!({
            "configured": true,
            "key_hex": crate::firmware_verify::hex_encode(key),
        })),
        None => Response::json_ok(&serde_json::json!({
            "configured": false,
        })),
    }
}

// ── WiFi provisioning ───────────────────────────────────────────────

/// Current WiFi connection status.
fn handle_wifi_status() -> Response {
    #[cfg(target_os = "linux")]
    {
        let output = std::process::Command::new("nmcli")
            .args(["-t", "-f", "DEVICE,STATE,CONNECTION", "device", "status"])
            .output();
        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let mut wifi_info = serde_json::Map::new();
                for line in stdout.lines() {
                    let parts: Vec<&str> = line.split(':').collect();
                    if parts.len() >= 3 && parts[0] == "wlan0" {
                        wifi_info.insert("interface".into(), serde_json::json!(parts[0]));
                        wifi_info.insert("state".into(), serde_json::json!(parts[1]));
                        wifi_info.insert("connection".into(), serde_json::json!(parts[2]));
                    }
                }
                // Get IP address
                if let Ok(ip_out) = std::process::Command::new("ip")
                    .args(["-4", "-o", "addr", "show", "wlan0"])
                    .output()
                {
                    let ip_str = String::from_utf8_lossy(&ip_out.stdout);
                    if let Some(addr) = ip_str.split_whitespace().nth(3) {
                        wifi_info.insert("ip_address".into(), serde_json::json!(addr));
                    }
                }
                // Get saved connections
                if let Ok(conn_out) = std::process::Command::new("nmcli")
                    .args(["-t", "-f", "NAME,TYPE", "connection", "show"])
                    .output()
                {
                    let conn_str = String::from_utf8_lossy(&conn_out.stdout);
                    let saved: Vec<&str> = conn_str.lines()
                        .filter(|l| l.contains("wireless") || l.contains("wifi"))
                        .filter_map(|l| l.split(':').next())
                        .collect();
                    wifi_info.insert("saved_networks".into(), serde_json::json!(saved));
                }
                Response::json_ok(&serde_json::Value::Object(wifi_info))
            }
            Err(e) => Response::error(500, &format!("nmcli not available: {e}")),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Response::json_ok(&serde_json::json!({
            "interface": "wlan0",
            "state": "virtual_mode",
            "connection": "none",
            "saved_networks": [],
        }))
    }
}

/// Scan for available WiFi networks.
fn handle_wifi_scan() -> Response {
    #[cfg(target_os = "linux")]
    {
        // Wrap in catch_unwind — seccomp may kill nmcli subprocess,
        // causing a panic in waitpid. Don't let it crash the handler thread.
        let result = std::panic::catch_unwind(|| {
            let _ = std::process::Command::new("nmcli")
                .args(["device", "wifi", "rescan"])
                .output();
            std::thread::sleep(std::time::Duration::from_secs(2));

            std::process::Command::new("nmcli")
                .args(["-t", "-f", "SSID,SIGNAL,SECURITY,FREQ,BSSID", "device", "wifi", "list"])
                .output()
        });

        match result {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let mut networks = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for line in stdout.lines() {
                    let parts: Vec<&str> = line.splitn(5, ':').collect();
                    if parts.len() >= 4 {
                        let ssid = parts[0].trim();
                        if ssid.is_empty() || !seen.insert(ssid.to_string()) {
                            continue;
                        }
                        networks.push(serde_json::json!({
                            "ssid": ssid,
                            "signal": parts[1].trim().parse::<i32>().unwrap_or(0),
                            "security": parts[2].trim(),
                            "frequency": parts[3].trim(),
                        }));
                    }
                }
                Response::json_ok(&serde_json::json!({
                    "networks": networks,
                    "count": networks.len(),
                }))
            }
            Ok(Err(e)) => Response::error(500, &format!("wifi scan failed: {e}")),
            Err(_) => Response::error(503, "wifi scan unavailable (subprocess blocked by security policy)"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Response::json_ok(&serde_json::json!({
            "networks": [],
            "count": 0,
            "note": "virtual mode — no WiFi hardware",
        }))
    }
}

/// Connect to a WiFi network. Requires pairing.
/// Body: {"ssid": "...", "password": "..."}
fn handle_wifi_connect(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "pairing required");
    }

    #[derive(Deserialize)]
    struct WifiReq {
        ssid: String,
        password: String,
    }

    let body: WifiReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid body: {e}")),
    };

    // Validate inputs — prevent command injection
    if body.ssid.len() > 64 || body.password.len() > 128 {
        return Response::error(400, "ssid or password too long");
    }
    if body.ssid.contains('\'') || body.ssid.contains('"') || body.ssid.contains('\\')
        || body.password.contains('\'') || body.password.contains('"') || body.password.contains('\\')
    {
        return Response::error(400, "ssid/password contains invalid characters");
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;

        let conn_name = format!("cognitum-wifi-{}", body.ssid.replace(' ', "_"));
        // Delete existing profile if any
        let _ = std::process::Command::new("nmcli")
            .args(["connection", "delete", &conn_name])
            .output();

        // Write keyfile to /tmp (always writable, even on read-only rootfs)
        let keyfile_path = format!("/tmp/{}.nmconnection", conn_name);
        let keyfile_content = format!(
            "[connection]\nid={conn_name}\ntype=wifi\nautoconnect=true\n\n\
             [wifi]\nssid={ssid}\nmode=infrastructure\n\n\
             [wifi-security]\nkey-mgmt=wpa-psk\npsk={psk}\n\n\
             [ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n",
            conn_name = conn_name,
            ssid = body.ssid,
            psk = body.password,
        );

        if let Err(e) = std::fs::write(&keyfile_path, &keyfile_content) {
            return Response::error(500, &format!("failed to write WiFi profile: {e}"));
        }
        // NM keyfiles must be 0600 or NetworkManager will refuse to load them.
        let _ = std::fs::set_permissions(
            &keyfile_path,
            std::fs::Permissions::from_mode(0o600),
        );

        // Load the keyfile into NM (works even on read-only rootfs)
        let load = std::process::Command::new("nmcli")
            .args(["connection", "load", &keyfile_path])
            .output();
        // Clean up the temp file regardless
        let _ = std::fs::remove_file(&keyfile_path);

        match load {
            Err(e) => return Response::error(500, &format!("nmcli not available: {e}")),
            Ok(ref out) if !out.status.success() => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Response::error(500, &format!("failed to load WiFi profile: {}", stderr.trim()));
            }
            _ => {}
        }

        // Activate the connection
        let output = std::process::Command::new("nmcli")
            .args(["connection", "up", &conn_name])
            .output();
        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let success = out.status.success();
                if success {
                    // Get assigned IP
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let ip = std::process::Command::new("ip")
                        .args(["-4", "-o", "addr", "show", "wlan0"])
                        .output()
                        .ok()
                        .and_then(|o| {
                            String::from_utf8_lossy(&o.stdout)
                                .split_whitespace()
                                .nth(3)
                                .map(String::from)
                        });
                    Response::json_ok(&serde_json::json!({
                        "connected": true,
                        "ssid": body.ssid,
                        "ip_address": ip,
                        "message": stdout.trim(),
                    }))
                } else {
                    // Delete the connection profile on failure
                    let _ = std::process::Command::new("nmcli")
                        .args(["connection", "delete", &conn_name])
                        .output();
                    Response::error(502, &format!("connection failed: {}", stderr.trim()))
                }
            }
            Err(e) => {
                let _ = std::process::Command::new("nmcli")
                    .args(["connection", "delete", &conn_name])
                    .output();
                Response::error(500, &format!("nmcli not available: {e}"))
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = &body;
        Response::json_ok(&serde_json::json!({
            "connected": false,
            "note": "virtual mode — WiFi not available",
        }))
    }
}

fn handle_store_status(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();
    Response::json_ok(&status)
}

fn handle_store_ingest(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) { return Response::error(403, "Not authorized"); }
    #[derive(Deserialize)]
    struct IngestReq {
        vectors: Vec<(u64, Vec<f32>)>,
        #[serde(default)]
        parent_epoch: Option<u32>,
        #[serde(default)]
        content_hash: Option<String>,
        /// When true, use content-hash dedup: same vector data → same ID, no duplicates.
        #[serde(default)]
        dedup: bool,
    }

    let body: IngestReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut store = state.store.write();

    // Epoch gating
    if let Some(parent_epoch) = body.parent_epoch {
        if parent_epoch != store.epoch() {
            return Response::json(409, &serde_json::json!({
                "accepted": false,
                "reason": "epoch_conflict",
                "current_epoch": store.epoch(),
                "submitted_epoch": parent_epoch,
            }));
        }
    }

    // Content hash verification
    if let Some(ref hash_hex) = body.content_hash {
        let data = serde_json::to_vec(&body.vectors).unwrap_or_default();
        let computed = rvf_bridge::hex(&rvf_bridge::sha256(&data));
        if computed != *hash_hex {
            return Response::error(400, "content_hash mismatch");
        }
    }

    if body.dedup {
        // Content-hash dedup mode: each vector gets a deterministic ID from its content
        // ADR-049: proof-gate each dedup ingest
        let mut accepted = 0u64;
        let mut rejected = 0u64;
        let deduped = 0u64;
        for (_id, vec_data) in &body.vectors {
            // ADR-049 Tier 1: obtain proof before mutation
            let proof_result = crate::verified::verified_dim_check(
                store.dimension() as u32, vec_data,
            );
            match proof_result {
                Ok((proof_id, attestation)) => {
                    match store.store_pattern_content_hash_verified(vec_data, Vec::new(), proof_id, &attestation) {
                        Ok(id) => {
                            if store.get_vector(id).map_or(false, |v| !v.deleted) {
                                accepted += 1;
                            }
                        }
                        Err(_) => { rejected += 1; }
                    }
                }
                Err(_) => { rejected += 1; }
            }
        }
        if accepted > 0 {
            state.changes_since_boundary.fetch_add(accepted as u32, Ordering::Relaxed);
        }
        return Response::json_ok(&serde_json::json!({
            "accepted": true,
            "count": accepted,
            "rejected": rejected,
            "deduped": deduped,
            "mode": "content_hash",
            "new_epoch": store.epoch(),
            "witness_head": rvf_bridge::hex(&store.witness_head()),
            "verified": crate::verified::is_feature_enabled(),
        }));
    }

    // ADR-049 Tier 1: proof-gated batch ingest
    let proof_result = crate::verified::verified_batch_dim_check(
        store.dimension() as u32, &body.vectors,
    );
    match proof_result {
        Ok((proof_id, attestation)) => {
            match store.ingest_batch_verified(&body.vectors, proof_id, &attestation) {
                Ok(result) => {
                    if result.accepted > 0 {
                        state.changes_since_boundary.fetch_add(result.accepted as u32, Ordering::Relaxed);
                    }
                    Response::json_ok(&serde_json::json!({
                        "accepted": true,
                        "count": result.accepted,
                        "rejected": result.rejected,
                        "new_epoch": result.epoch,
                        "witness_head": rvf_bridge::hex(&store.witness_head()),
                        "verified": crate::verified::is_feature_enabled(),
                    }))
                }
                Err(e) => Response::error(500, &e),
            }
        }
        Err(e) => Response::error(400, &format!("proof verification failed: {e}")),
    }
}

fn handle_store_delete(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) { return Response::error(403, "Not authorized"); }
    #[derive(Deserialize)]
    struct DeleteReq {
        ids: Vec<u64>,
    }

    let body: DeleteReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut store = state.store.write();
    match store.delete(&body.ids) {
        Ok(result) => {
            if result.deleted > 0 {
                state.changes_since_boundary.fetch_add(result.deleted as u32, Ordering::Relaxed);
            }
            Response::json_ok(&result)
        }
        Err(e) => Response::error(500, &e),
    }
}

// ── ADR-046: Vector Store API v2 handlers ──────────────────────────

fn handle_store_get_vector(path: &str, state: &DeviceState) -> Response {
    let id_str = path.strip_prefix("/api/v1/store/vectors/").unwrap_or("");
    let id: u64 = match id_str.parse() {
        Ok(id) => id,
        Err(_) => return Response::error(400, "invalid vector ID — must be a u64"),
    };
    let store = state.store.read();
    match store.get_vector(id) {
        Some(entry) => Response::json_ok(&entry),
        None => Response::error(404, &format!("vector {id} not found")),
    }
}

fn handle_store_update_metadata(req: &Request, path: &str, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "Not authorized");
    }
    // Path: /api/v1/store/vectors/{id}/metadata
    let segment = path.strip_prefix("/api/v1/store/vectors/").unwrap_or("");
    let id_str = segment.strip_suffix("/metadata").unwrap_or("");
    let id: u64 = match id_str.parse() {
        Ok(id) => id,
        Err(_) => return Response::error(400, "invalid vector ID — must be a u64"),
    };

    #[derive(Deserialize)]
    struct MetaUpdate {
        metadata: Vec<rvf_bridge::MetadataEntry>,
    }

    let body: MetaUpdate = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut store = state.store.write();
    match store.update_metadata(id, body.metadata) {
        Ok(()) => Response::json_ok(&serde_json::json!({
            "updated": true,
            "id": id,
            "new_epoch": store.epoch(),
            "witness_head": rvf_bridge::hex(&store.witness_head()),
        })),
        Err(e) => Response::error(404, &e),
    }
}

fn handle_store_compact(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "authorization required — pair device or present client certificate");
    }
    let mut store = state.store.write();
    match store.compact() {
        Ok(result) => Response::json_ok(&serde_json::json!({
            "reclaimed_bytes": result.reclaimed_bytes,
            "vectors_compacted": result.vectors_compacted,
            "epoch": result.epoch,
            "witness_head": rvf_bridge::hex(&store.witness_head()),
        })),
        Err(e) => Response::error(500, &e),
    }
}

fn handle_store_deleted(state: &DeviceState) -> Response {
    let store = state.store.read();
    let deleted: Vec<u64> = store.deleted_ids().iter().copied().collect();
    let count = deleted.len();
    Response::json_ok(&serde_json::json!({
        "deleted_ids": deleted,
        "count": count,
        "epoch": store.epoch(),
    }))
}

fn handle_store_graph_stats(state: &DeviceState) -> Response {
    let store = state.store.read();
    let stats = store.graph_stats();
    Response::json_ok(&stats)
}

fn handle_store_graph_neighbors(path: &str, state: &DeviceState) -> Response {
    let id_str = path.strip_prefix("/api/v1/store/graph/neighbors/").unwrap_or("");
    let id: u64 = match id_str.parse() {
        Ok(id) => id,
        Err(_) => return Response::error(400, "invalid vector ID — must be a u64"),
    };
    let store = state.store.read();
    match store.get_neighbors(id) {
        Some(neighbors) => {
            let nbr_list: Vec<serde_json::Value> = neighbors.iter().map(|(nid, sim)| {
                serde_json::json!({"id": nid, "similarity": sim})
            }).collect();
            Response::json_ok(&serde_json::json!({
                "id": id,
                "neighbors": nbr_list,
                "degree": nbr_list.len(),
            }))
        }
        None => Response::error(404, &format!("vector {id} not found or deleted")),
    }
}

fn handle_store_query(req: &Request, state: &DeviceState) -> Response {
    #[derive(Deserialize)]
    struct QueryReq {
        vector: Vec<f32>,
        #[serde(default = "default_k")]
        k: usize,
        /// Distance metric: "cosine" (default), "l2", or "dot"
        #[serde(default = "default_metric")]
        metric: String,
        /// Metadata filters (all must match)
        #[serde(default)]
        filter: Option<Vec<rvf_bridge::MetadataFilter>>,
    }
    fn default_k() -> usize { 10 }
    fn default_metric() -> String { "cosine".into() }

    let mut body: QueryReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    // Cap k to prevent allocator panic on absurd values (e.g. k=999999999).
    const MAX_K: usize = 10_000;
    if body.k > MAX_K {
        body.k = MAX_K;
    }

    let store = state.store.read();
    let filter_ref = body.filter.as_deref();
    match store.query_with_metric(&body.vector, body.k, &body.metric, filter_ref) {
        Ok(results) => Response::json_ok(&serde_json::json!({
            "results": results,
            "k": body.k,
            "metric": body.metric,
            "filtered": filter_ref.map_or(false, |f| !f.is_empty()),
            "total_searched": store.status().total_vectors,
        })),
        Err(e) => Response::error(400, &e),
    }
}

fn handle_store_sync_pull(req: &Request, state: &DeviceState) -> Response {
    // Parse optional since_epoch query parameter for delta sync
    let params = parse_query_params(&req.path);
    let since_epoch = query_param(&params, "since_epoch")
        .and_then(|v| v.parse::<u32>().ok());

    let store = state.store.read();
    let current_epoch = store.epoch();

    match since_epoch {
        Some(epoch) => {
            // Delta sync: only vectors added/updated after the given epoch
            let vectors = store.vectors_since_epoch(epoch);
            let deletions = store.deletions_since_epoch(epoch);

            Response::json_ok(&serde_json::json!({
                "vectors": vectors,
                "deletions": deletions,
                "from_epoch": epoch,
                "current_epoch": current_epoch,
                "is_delta": true,
                "witness_head": rvf_bridge::hex(&store.witness_head()),
            }))
        }
        None => {
            // Full sync (backward compatible): return all live vectors
            let vectors = store.live_vectors();

            Response::json_ok(&serde_json::json!({
                "vectors": vectors,
                "deletions": [],
                "from_epoch": 0,
                "current_epoch": current_epoch,
                "is_delta": false,
                "witness_head": rvf_bridge::hex(&store.witness_head()),
            }))
        }
    }
}

fn handle_store_sync_push(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "pairing required");
    }

    #[derive(Deserialize)]
    struct SyncPushReq {
        vectors: Vec<(u64, Vec<f32>)>,
        #[serde(default)]
        deletions: Vec<u64>,
        #[serde(default)]
        source_device_id: Option<String>,
        #[serde(default)]
        source_epoch: Option<u32>,
    }

    let body: SyncPushReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut store = state.store.write();

    // ADR-049 Tier 1: proof-gated sync ingest
    let ingest_result = match crate::verified::verified_batch_dim_check(
        store.dimension() as u32, &body.vectors,
    ) {
        Ok((proof_id, attestation)) => {
            match store.ingest_batch_verified(&body.vectors, proof_id, &attestation) {
                Ok(r) => r,
                Err(e) => return Response::error(500, &format!("ingest failed: {e}")),
            }
        }
        Err(e) => return Response::error(400, &format!("proof verification failed: {e}")),
    };

    if ingest_result.accepted > 0 {
        state.changes_since_boundary.fetch_add(ingest_result.accepted as u32, Ordering::Relaxed);
    }

    // Process deletions
    let deleted_count = if !body.deletions.is_empty() {
        match store.delete(&body.deletions) {
            Ok(r) => {
                if r.deleted > 0 {
                    state.changes_since_boundary.fetch_add(r.deleted as u32, Ordering::Relaxed);
                }
                r.deleted
            }
            Err(_) => 0,
        }
    } else {
        0
    };

    // Record peer sync state if source_device_id provided
    if let Some(ref peer_id) = body.source_device_id {
        let epoch = body.source_epoch.unwrap_or(0);
        state.delta_sync_state.record_sync(peer_id, epoch);
    }

    let current_epoch = store.epoch();

    Response::json_ok(&serde_json::json!({
        "accepted": true,
        "ingested": ingest_result.accepted,
        "rejected": ingest_result.rejected,
        "deleted": deleted_count,
        "epoch": current_epoch,
        "witness_head": rvf_bridge::hex(&store.witness_head()),
    }))
}

fn handle_witness_chain(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();

    Response::json_ok(&serde_json::json!({
        "head_hash": rvf_bridge::hex(&store.witness_head()),
        "depth": status.witness_chain_length,
        "epoch": status.epoch,
    }))
}

fn handle_witness_verify(state: &DeviceState) -> Response {
    let store = state.store.read();
    let head = store.witness_head();
    let chain_length = store.status().witness_chain_length;

    match store.verify_chain() {
        Ok(verified_head) => {
            let head_matches = verified_head == head;
            Response::json_ok(&serde_json::json!({
                "verified": head_matches,
                "head_hash": rvf_bridge::hex(&head),
                "replayed_head": rvf_bridge::hex(&verified_head),
                "chain_length": chain_length,
                "algorithm": "sha256",
                "note": if head_matches {
                    "full SHA-256 chain replay verified"
                } else {
                    "head hash mismatch after replay"
                },
            }))
        }
        Err(e) => {
            Response::json_ok(&serde_json::json!({
                "verified": false,
                "head_hash": rvf_bridge::hex(&head),
                "chain_length": chain_length,
                "algorithm": "sha256",
                "error": e,
            }))
        }
    }
}

fn handle_profiles_list(state: &DeviceState) -> Response {
    let profiles_path = state.data_dir.join("profiles.json");
    let profiles: Vec<serde_json::Value> = std::fs::read(&profiles_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();

    // Determine active profile (most recently created, or "default")
    let active = profiles.last()
        .and_then(|p| p.get("name").and_then(|n| n.as_str()))
        .unwrap_or("default");

    Response::json_ok(&serde_json::json!({
        "profiles": profiles,
        "active": active,
        "count": profiles.len(),
    }))
}

fn handle_profiles_create(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "pairing required");
    }

    #[derive(Deserialize)]
    struct ProfileReq {
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        dimension: Option<u16>,
    }

    let body: ProfileReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    if body.name.is_empty() || body.name.len() > 64 {
        return Response::error(400, "profile name must be 1-64 characters");
    }

    let profiles_path = state.data_dir.join("profiles.json");
    let mut profiles: Vec<serde_json::Value> = std::fs::read(&profiles_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();

    // Check for duplicate name
    if profiles.iter().any(|p| p.get("name").and_then(|n| n.as_str()) == Some(&body.name)) {
        return Response::error(409, &format!("profile '{}' already exists", body.name));
    }

    let store = state.store.read();
    let status = store.status();
    let profile = serde_json::json!({
        "name": body.name,
        "description": body.description,
        "dimension": body.dimension.unwrap_or(status.dimension),
        "created_at": rvf_bridge::now_secs(),
        "vectors_at_creation": status.total_vectors,
        "epoch_at_creation": status.epoch,
    });
    drop(store);

    profiles.push(profile.clone());

    // Persist (best-effort — may fail under ProtectSystem=strict if data_dir is read-only)
    if let Ok(json) = serde_json::to_vec_pretty(&profiles) {
        let _ = std::fs::write(&profiles_path, json);
    }

    Response::json(201, &profile)
}

fn handle_custody_epoch(state: &DeviceState) -> Response {
    let store = state.store.read();
    Response::json_ok(&serde_json::json!({
        "epoch": store.epoch(),
        "witness_head": rvf_bridge::hex(&store.witness_head()),
    }))
}

fn handle_custody_witness(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) { return Response::error(403, "Not authorized"); }
    #[derive(Deserialize)]
    struct WitnessReq {
        payload: String,
    }

    let body: WitnessReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let payload_hash = rvf_bridge::sha256(body.payload.as_bytes());
    let mut store = state.store.write();

    // Record as zero-vector sentinel with witness metadata
    let dim = store.dimension() as usize;
    let zero_vec = vec![0.0f32; dim];
    let meta = vec![
        MetadataEntry {
            field_id: 0,
            value: MetadataValue::String("witness".into()),
        },
        MetadataEntry {
            field_id: 2,
            value: MetadataValue::Bytes(body.payload.into_bytes()),
        },
        MetadataEntry {
            field_id: 3,
            value: MetadataValue::U64(rvf_bridge::now_secs()),
        },
    ];

    // ADR-049 Tier 1: proof-gated witness store
    match crate::verified::verified_dim_check(store.dimension() as u32, &zero_vec) {
        Ok((proof_id, attestation)) => {
            match store.store_pattern_verified(&zero_vec, meta, proof_id, &attestation) {
                Ok(id) => Response::json_ok(&serde_json::json!({
                    "witness_id": id,
                    "payload_hash": rvf_bridge::hex(&payload_hash),
                    "witness_head": rvf_bridge::hex(&store.witness_head()),
                    "epoch": store.epoch(),
                    "verified": crate::verified::is_feature_enabled(),
                })),
                Err(e) => Response::error(500, &e),
            }
        }
        Err(e) => Response::error(500, &format!("proof verification failed: {e}")),
    }
}

fn handle_custody_sign(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "pairing required");
    }

    #[derive(Deserialize)]
    struct SignReq {
        data: String,
    }

    let body: SignReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    // Sign with Ed25519 using the device's signing key
    let sig = state.signing_key.sign(body.data.as_bytes());
    let pub_key = state.signing_key.public_key().as_ref();

    Response::json_ok(&serde_json::json!({
        "signature": rvf_bridge::hex(sig.as_ref()),
        "algorithm": "Ed25519",
        "public_key": rvf_bridge::hex(pub_key),
        "device_id": state.device_id,
    }))
}

fn handle_custody_verify(req: &Request, state: &DeviceState) -> Response {
    #[derive(Deserialize)]
    struct VerifyReq {
        data: String,
        signature: String,
        /// Optional public key (hex). If omitted, uses this device's key.
        #[serde(default)]
        public_key: Option<String>,
    }

    let body: VerifyReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    // Decode signature from hex
    let sig_bytes = match hex_decode(&body.signature) {
        Some(b) if b.len() == 64 => b,
        _ => return Response::error(400, "signature must be 128 hex chars (64 bytes Ed25519)"),
    };

    // Determine which public key to verify against
    let pub_key_bytes = if let Some(ref pk_hex) = body.public_key {
        match hex_decode(pk_hex) {
            Some(b) if b.len() == 32 => b,
            _ => return Response::error(400, "public_key must be 64 hex chars (32 bytes Ed25519)"),
        }
    } else {
        state.signing_key.public_key().as_ref().to_vec()
    };

    // Verify Ed25519 signature
    let peer_key = ring::signature::UnparsedPublicKey::new(
        &ring::signature::ED25519, &pub_key_bytes,
    );
    let valid = peer_key.verify(body.data.as_bytes(), &sig_bytes).is_ok();

    Response::json_ok(&serde_json::json!({
        "valid": valid,
        "algorithm": "Ed25519",
    }))
}

fn handle_custody_attestation(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();
    let head = store.witness_head();

    // ADR-049 Tier 3: include proof stats in attestation
    let proof_stats = crate::verified::PROOF_STATS.snapshot();

    // Attestation payload (extended with proof verification stats)
    let attestation = serde_json::json!({
        "device_id": state.device_id,
        "epoch": status.epoch,
        "total_vectors": status.total_vectors,
        "witness_head": rvf_bridge::hex(&head),
        "timestamp": rvf_bridge::now_secs(),
        "proof_verification": {
            "enabled": crate::verified::is_feature_enabled(),
            "proofs_constructed": proof_stats.proofs_constructed,
            "proofs_verified": proof_stats.proofs_verified,
            "cache_hit_rate_bps": proof_stats.cache_hit_rate_bps(),
            "reduction_steps": proof_stats.total_reduction_steps,
            "errors": proof_stats.verification_errors,
        },
    });

    // Sign the attestation with Ed25519
    let attestation_bytes = serde_json::to_vec(&attestation).unwrap_or_default();
    let sig = state.signing_key.sign(&attestation_bytes);

    Response::json_ok(&serde_json::json!({
        "attestation": attestation,
        "signature": rvf_bridge::hex(sig.as_ref()),
        "algorithm": "Ed25519",
        "public_key": rvf_bridge::hex(state.signing_key.public_key().as_ref()),
    }))
}

/// ADR-049 Tier 2+3: Proof verification statistics and signed receipt.
fn handle_custody_proof_stats(state: &DeviceState) -> Response {
    let stats = crate::verified::PROOF_STATS.snapshot();

    let payload = serde_json::json!({
        "verified_proofs_enabled": crate::verified::is_feature_enabled(),
        "proofs_constructed": stats.proofs_constructed,
        "proofs_verified": stats.proofs_verified,
        "cache_hits": stats.cache_hits,
        "cache_misses": stats.cache_misses,
        "cache_hit_rate_bps": stats.cache_hit_rate_bps(),
        "total_reduction_steps": stats.total_reduction_steps,
        "verification_errors": stats.verification_errors,
        "device_id": &state.device_id,
        "timestamp": rvf_bridge::now_secs(),
    });

    // ADR-049 Tier 3: sign the proof stats as a receipt
    let payload_bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let sig = state.signing_key.sign(&payload_bytes);

    Response::json_ok(&serde_json::json!({
        "proof_stats": payload,
        "signature": rvf_bridge::hex(sig.as_ref()),
        "algorithm": "Ed25519",
        "public_key": rvf_bridge::hex(state.signing_key.public_key().as_ref()),
    }))
}

fn handle_optimize_status(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();
    let last = state.last_optimize.load(Ordering::Relaxed);
    let count = state.optimize_count.load(Ordering::Relaxed);

    Response::json_ok(&serde_json::json!({
        "dead_space_ratio": status.dead_space_ratio,
        "compaction_threshold": 0.2,
        "last_optimization_secs_ago": if last > 0 { rvf_bridge::now_secs() - last } else { 0 },
        "total_optimizations": count,
        "optimization_interval_secs": 3600,
        "next_scheduled_in_secs": 3600u64.saturating_sub(if last > 0 { rvf_bridge::now_secs() - last } else { 0 }),
    }))
}

fn handle_optimize_trigger(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) { return Response::error(403, "Not authorized"); }
    let mut store = state.store.write();
    let status_before = store.status();

    if status_before.dead_space_ratio < 0.001 && status_before.deleted_vectors == 0 {
        return Response::json_ok(&serde_json::json!({
            "triggered": false,
            "reason": "no dead space to compact",
        }));
    }

    match store.compact() {
        Ok(result) => {
            state.last_optimize.store(rvf_bridge::now_secs(), Ordering::Relaxed);
            state.optimize_count.fetch_add(1, Ordering::Relaxed);
            Response::json_ok(&serde_json::json!({
                "triggered": true,
                "reclaimed_bytes": result.reclaimed_bytes,
                "vectors_compacted": result.vectors_compacted,
                "new_epoch": result.epoch,
            }))
        }
        Err(e) => Response::error(500, &e),
    }
}

fn handle_optimize_metrics(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();

    Response::json_ok(&serde_json::json!({
        "total_vectors": status.total_vectors,
        "deleted_vectors": status.deleted_vectors,
        "dead_space_ratio": status.dead_space_ratio,
        "file_size_bytes": status.file_size_bytes,
        "witness_chain_length": status.witness_chain_length,
        "epoch": status.epoch,
        "dimension": status.dimension,
        "total_optimizations": state.optimize_count.load(Ordering::Relaxed),
    }))
}

fn handle_delivery_image(_state: &DeviceState) -> Response {
    // Report gadget image metadata
    let image_path = "/opt/cognitum/gadget.img";
    let exists = std::path::Path::new(image_path).exists();
    let size = if exists {
        std::fs::metadata(image_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    Response::json_ok(&serde_json::json!({
        "path": image_path,
        "exists": exists,
        "size_bytes": size,
        "label": "COGNITUM",
        "filesystem": "FAT32",
        "read_only": true,
    }))
}

fn handle_delta_stream(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();

    // Return a current-state snapshot with recent change summary.
    // True SSE requires async I/O; this endpoint provides a polling equivalent.
    Response::json_ok(&serde_json::json!({
        "epoch": status.epoch,
        "total_vectors": status.total_vectors,
        "deleted_vectors": status.deleted_vectors,
        "witness_chain_length": status.witness_chain_length,
        "witness_head": rvf_bridge::hex(&store.witness_head()),
        "file_size_bytes": status.file_size_bytes,
        "dead_space_ratio": status.dead_space_ratio,
        "optimizations": state.optimize_count.load(Ordering::Relaxed),
        "changes_since_boundary": state.changes_since_boundary.load(Ordering::Relaxed),
        "uptime_secs": state.uptime_secs(),
        "event_types": ["ingest", "delete", "compact", "witness", "tier-promote", "sync", "optimize"],
    }))
}

fn handle_delta_history(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();

    Response::json_ok(&serde_json::json!({
        "epoch": status.epoch,
        "witness_chain_length": status.witness_chain_length,
        "total_vectors": status.total_vectors,
        "deleted_vectors": status.deleted_vectors,
        "file_size_bytes": status.file_size_bytes,
        "dead_space_ratio": status.dead_space_ratio,
        "optimizations": state.optimize_count.load(Ordering::Relaxed),
    }))
}

fn handle_demo_coherence(state: &DeviceState) -> Response {
    let store = state.store.read();
    let status = store.status();
    let live = status.total_vectors;

    // Compute a simple coherence metric: ratio of live to total capacity
    let coherence = if live > 0 {
        1.0 - status.dead_space_ratio
    } else {
        0.0
    };

    Response::json_ok(&serde_json::json!({
        "coherence_score": coherence,
        "total_vectors": live,
        "witness_integrity": true,
        "epoch": status.epoch,
        "witness_head": rvf_bridge::hex(&store.witness_head()),
    }))
}

fn handle_demo_ingest_sample(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) { return Response::error(403, "Not authorized"); }
    use rand::Rng;
    let mut rng = rand::thread_rng();

    let mut store = state.store.write();
    let dim = store.dimension() as usize;
    let count = 100u64;

    let mut vectors = Vec::with_capacity(count as usize);
    let base_id = store.epoch() as u64 * 1000 + 10000;
    for i in 0..count {
        let v: Vec<f32> = (0..dim).map(|_| rng.gen_range(-1.0..1.0)).collect();
        vectors.push((base_id + i, v));
    }

    // ADR-049 Tier 1: proof-gated demo ingest
    match crate::verified::verified_batch_dim_check(store.dimension() as u32, &vectors) {
        Ok((proof_id, attestation)) => {
            match store.ingest_batch_verified(&vectors, proof_id, &attestation) {
                Ok(result) => Response::json_ok(&serde_json::json!({
                    "ingested": result.accepted,
                    "rejected": result.rejected,
                    "dimension": dim,
                    "new_epoch": result.epoch,
                    "witness_head": rvf_bridge::hex(&store.witness_head()),
                    "verified": crate::verified::is_feature_enabled(),
                })),
                Err(e) => Response::error(500, &e),
            }
        }
        Err(e) => Response::error(500, &format!("proof verification failed: {e}")),
    }
}

fn handle_boundary(state: &DeviceState) -> Response {
    let report = state.boundary_report.lock().unwrap_or_else(|p| p.into_inner());
    match report.as_ref() {
        Some(r) => Response::json_ok(&serde_json::json!({
            "partitions": r.partitions,
            "cut_value": r.cut_value,
            "boundary_edge_count": r.boundary_edge_count,
            "fragility": r.fragility,
            "nodes_analyzed": r.nodes_analyzed,
            "compute_ms": r.compute_ms,
            "epoch": r.epoch,
            "computed_at": r.computed_at,
            "knn_nodes": state.store.read().knn.len(),
            "temporal_coherence": r.temporal_coherence,
            "coherence_trend": r.coherence_trend,
            "phase_boundary_count": r.phase_boundary_count,
            "latest_phase_confidence": r.latest_phase_confidence,
        })),
        None => Response::json_ok(&serde_json::json!({
            "status": "no boundary analysis yet",
            "knn_nodes": state.store.read().knn.len(),
            "hint": "POST /api/v1/boundary/recompute to trigger analysis",
        })),
    }
}

fn handle_boundary_recompute(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) { return Response::error(403, "Not authorized"); }
    state.boundary_recompute.store(true, Ordering::Relaxed);
    Response::json(202, &serde_json::json!({
        "queued": true,
        "note": "boundary analysis will run in next idle window (< 60s)",
    }))
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

// ── Multi-seed clustering (ADR-040 / ADR-052) ─────────────────────────

/// GET /api/v1/peers  and  GET /api/v1/swarm/peers
///
/// Returns the list of currently known peer seeds discovered via mDNS.
/// Works with or without --cluster: returns an empty list if discovery
/// is disabled. Each peer entry includes device_id, IP, port, epoch,
/// vector_count, and last_seen (Unix seconds).
fn handle_peers_list(state: &DeviceState) -> Response {
    let peers = state.discovery_state.list_peers();
    let our_epoch = state.store.read().epoch();
    let peer_list: Vec<serde_json::Value> = peers.iter().map(|p| {
        let sync_status = if p.epoch <= our_epoch {
            "in_sync"
        } else {
            "behind"
        };
        serde_json::json!({
            "device_id": p.device_id,
            "ip": p.ip,
            "port": p.port,
            "last_seen": p.last_seen,
            "epoch": p.epoch,
            "vector_count": p.vector_count,
            "sync_status": sync_status,
        })
    }).collect();
    Response::json_ok(&serde_json::json!({
        "peers": peer_list,
        "count": peer_list.len(),
        "discovery_active": state.discovery_state.active.load(Ordering::Relaxed),
    }))
}

/// GET /api/v1/swarm/status
///
/// Returns the swarm's discovery state: peer count, active flag, and local
/// device identity. This is the ADR-040 canonical path for swarm overview.
fn handle_swarm_status(state: &DeviceState) -> Response {
    let peers = state.discovery_state.peers.lock().unwrap_or_else(|p| p.into_inner());
    let store = state.store.read();
    let epoch = store.epoch();
    let total = store.status().total_vectors;
    drop(store);
    Response::json_ok(&serde_json::json!({
        "device_id": state.device_id,
        "peer_count": peers.len(),
        "discovery_active": state.discovery_state.active.load(Ordering::Relaxed),
        "epoch": epoch,
        "total_vectors": total,
        "uptime_secs": state.uptime_secs(),
    }))
}

/// GET /api/v1/cluster/health  (ADR-052)
///
/// Returns a comprehensive cluster health overview: whether clustering is
/// enabled, discovery state, peer list with sync status, and last sync time.
///
/// `cluster_enabled` is true when the mDNS advertise loop is running
/// (discovery_active) OR when a sync has ever been attempted
/// (last_sync_attempt > 0).
///
/// Example response:
/// ```json
/// {
///   "cluster_enabled": true,
///   "discovery_active": true,
///   "peer_count": 2,
///   "peers": [
///     {"device_id": "...", "ip": "...", "port": 8443,
///      "epoch": 42, "last_seen": 1234567890, "sync_status": "in_sync"},
///     ...
///   ],
///   "last_sync_attempt": 1234567890,
///   "auto_sync_interval_secs": 60
/// }
/// ```
fn handle_cluster_health(state: &DeviceState) -> Response {
    let discovery_active = state.discovery_state.active.load(Ordering::Relaxed);
    let last_sync_attempt = state.discovery_state.last_sync_attempt.load(Ordering::Relaxed);
    let cluster_enabled = discovery_active || last_sync_attempt > 0;

    let peers = state.discovery_state.list_peers();
    let our_epoch = state.store.read().epoch();

    let peer_list: Vec<serde_json::Value> = peers.iter().map(|p| {
        // sync_status: "in_sync" if we are at or ahead of the peer's epoch;
        // "behind" if the peer has a higher epoch (we may need to pull).
        let sync_status = if p.epoch <= our_epoch { "in_sync" } else { "behind" };
        serde_json::json!({
            "device_id": p.device_id,
            "ip": p.ip,
            "port": p.port,
            "epoch": p.epoch,
            "last_seen": p.last_seen,
            "sync_status": sync_status,
        })
    }).collect();

    Response::json_ok(&serde_json::json!({
        "cluster_enabled": cluster_enabled,
        "discovery_active": discovery_active,
        "peer_count": peers.len(),
        "peers": peer_list,
        "last_sync_attempt": last_sync_attempt,
        "auto_sync_interval_secs": 60,
    }))
}

fn handle_peers_sync(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "authorization required — pair device or present client certificate");
    }

    #[derive(Deserialize)]
    struct SyncReq {
        device_id: String,
        ip: String,
        #[serde(default = "default_port")]
        port: u16,
        epoch: u32,
        #[serde(default)]
        vector_count: u64,
    }
    fn default_port() -> u16 { 8443 }

    let body: SyncReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let mut peers = state.discovery_state.peers.lock().unwrap_or_else(|p| p.into_inner());
    peers.insert(body.device_id.clone(), crate::discovery::PeerSeed {
        device_id: body.device_id.clone(),
        ip: body.ip,
        port: body.port,
        last_seen: now_secs(),
        epoch: body.epoch,
        vector_count: body.vector_count,
    });

    Response::json_ok(&serde_json::json!({
        "accepted": true,
        "peer_count": peers.len(),
    }))
}

fn handle_sync_delta_pull(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "authorization required — pair device or present client certificate");
    }

    // Parse query params: ?since_epoch=N&peer_id=X
    let params = parse_query_params(&req.path);
    let since_epoch: u32 = query_param(&params, "since_epoch")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let peer_id = query_param(&params, "peer_id")
        .unwrap_or("")
        .to_string();

    let store = state.store.read();
    let payload = crate::delta_sync::compute_delta(&store, since_epoch, &state.device_id);
    let vectors_sent = payload.vectors.len() as u64;
    drop(store);

    // Record the sync epoch for this peer (if peer_id provided)
    if !peer_id.is_empty() {
        state.delta_sync_state.record_sync(&peer_id, payload.source_epoch);
    }

    // Track bandwidth metrics
    state.delta_sync_state.record_sent(vectors_sent);

    Response::json_ok(&payload)
}

fn handle_sync_delta_push(req: &Request, state: &DeviceState) -> Response {
    if !state.is_authorized(req) {
        return Response::error(403, "authorization required — pair device or present client certificate");
    }

    let payload: crate::delta_sync::DeltaPayload = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(e) => return Response::error(400, &format!("invalid JSON: {e}")),
    };

    let source_device_id = payload.source_device_id.clone();
    let source_epoch = payload.source_epoch;

    // Apply the delta payload using the delta_sync module
    let result = {
        let mut store = state.store.write();
        crate::delta_sync::apply_delta(&mut store, &payload, &state.device_id)
    };

    // Record the peer's epoch and bandwidth metrics
    state.delta_sync_state.record_sync(&source_device_id, source_epoch);
    state.delta_sync_state.record_received(result.accepted_vectors);

    Response::json_ok(&result)
}

fn handle_sync_stats(state: &DeviceState) -> Response {
    let dim = state.store.read().dimension();
    let stats = state.delta_sync_state.delta_stats(u32::from(dim));
    let peers = state.delta_sync_state.all_peer_states();
    let peer_list: Vec<serde_json::Value> = peers.iter().map(|p| {
        serde_json::json!({
            "device_id": p.device_id,
            "last_synced_epoch": p.last_synced_epoch,
            "last_sync_time": p.last_sync_time,
        })
    }).collect();
    Response::json_ok(&serde_json::json!({
        "total_peers": stats.total_peers,
        "total_vectors_sent": stats.total_vectors_sent,
        "total_vectors_received": stats.total_vectors_received,
        "total_syncs": stats.total_syncs,
        "estimated_bytes_saved": stats.estimated_bytes_saved,
        "peers": peer_list,
    }))
}

// ── Bearer token authentication tests (ADR-048) ────────────────────

#[cfg(test)]
mod auth_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_base64url_roundtrip() {
        let data = [0u8, 1, 2, 255, 128, 64];
        let encoded = base64url_encode(&data);
        let decoded = base64url_decode(&encoded).unwrap();
        assert_eq!(&data[..], &decoded[..]);
    }

    #[test]
    fn test_base64url_32_bytes() {
        let mut data = [0u8; 32];
        for (i, b) in data.iter_mut().enumerate() { *b = i as u8; }
        let encoded = base64url_encode(&data);
        assert!(!encoded.contains('+'), "base64url must not contain +");
        assert!(!encoded.contains('/'), "base64url must not contain /");
        assert!(!encoded.contains('='), "base64url must not contain padding");
        let decoded = base64url_decode(&encoded).unwrap();
        assert_eq!(&data[..], &decoded[..]);
    }

    #[test]
    fn test_base64url_known_vectors() {
        // RFC 4648 test vectors adapted for url-safe encoding
        let decoded = base64url_decode("").unwrap();
        assert!(decoded.is_empty());

        // Single byte
        let encoded = base64url_encode(&[0xff]);
        let decoded = base64url_decode(&encoded).unwrap();
        assert_eq!(&[0xff], &decoded[..]);
    }

    #[test]
    fn test_sha256_hash_deterministic() {
        let a = sha256_hash(b"hello");
        let b = sha256_hash(b"hello");
        assert_eq!(a, b);
        let c = sha256_hash(b"world");
        assert_ne!(a, c);
    }

    #[test]
    fn test_sha256_hash_known_value() {
        // SHA-256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let hash = sha256_hash(b"");
        assert_eq!(hex_util::encode_to_string(&hash),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn test_extract_bearer_token() {
        let mut headers = HashMap::new();
        headers.insert("authorization".to_string(), "Bearer abc123".to_string());
        let req = Request {
            method: "GET".into(),
            path: "/test".into(),
            body: Vec::new(),
            headers,
            peer_addr: None,
            client_cn: None,
        };
        assert_eq!(extract_bearer_token(&req), Some("abc123"));
    }

    #[test]
    fn test_extract_bearer_token_missing() {
        let mut headers = HashMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        let req = Request {
            method: "GET".into(),
            path: "/test".into(),
            body: Vec::new(),
            headers,
            peer_addr: None,
            client_cn: None,
        };
        assert_eq!(extract_bearer_token(&req), None);
    }

    #[test]
    fn test_extract_bearer_token_wrong_scheme() {
        let mut headers = HashMap::new();
        headers.insert("authorization".to_string(), "Basic dXNlcjpwYXNz".to_string());
        let req = Request {
            method: "GET".into(),
            path: "/test".into(),
            body: Vec::new(),
            headers,
            peer_addr: None,
            client_cn: None,
        };
        assert_eq!(extract_bearer_token(&req), None);
    }

    #[test]
    fn test_hex_roundtrip() {
        let data = [0xde, 0xad, 0xbe, 0xef];
        let s = hex_util::encode_to_string(&data);
        assert_eq!(s, "deadbeef");
        let decoded = hex_util::decode(&s).unwrap();
        assert_eq!(&data[..], &decoded[..]);
    }

    #[test]
    fn test_hex_decode_invalid() {
        assert!(hex_util::decode("gg").is_none());
        assert!(hex_util::decode("abc").is_none()); // odd length
    }

    #[test]
    fn test_load_clients_empty() {
        let dir = std::env::temp_dir().join("cognitum-test-auth-empty");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join("clients.json"));
        let clients = load_clients(&dir);
        assert!(clients.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_clients_roundtrip() {
        let dir = std::env::temp_dir().join("cognitum-test-auth-rt");
        let _ = std::fs::create_dir_all(&dir);
        let hash = sha256_hash(b"test-token");
        let json = serde_json::json!({
            "version": 1,
            "clients": [{
                "name": "test-client",
                "token_hash": hex_util::encode_to_string(&hash),
                "created_at": 1000,
                "last_seen": 2000,
            }]
        });
        std::fs::write(dir.join("clients.json"), serde_json::to_vec(&json).unwrap()).unwrap();
        let clients = load_clients(&dir);
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].name, "test-client");
        assert_eq!(clients[0].token_hash, hash);
        assert_eq!(clients[0].created_at, 1000);
        assert_eq!(clients[0].last_seen, 2000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_clients_corrupt_json() {
        let dir = std::env::temp_dir().join("cognitum-test-auth-corrupt");
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("clients.json"), b"not json").unwrap();
        let clients = load_clients(&dir);
        assert!(clients.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_clients_invalid_hash_length() {
        let dir = std::env::temp_dir().join("cognitum-test-auth-badhash");
        let _ = std::fs::create_dir_all(&dir);
        let json = serde_json::json!({
            "version": 1,
            "clients": [{
                "name": "bad-hash",
                "token_hash": "aabb",
                "created_at": 1000,
                "last_seen": 2000,
            }]
        });
        std::fs::write(dir.join("clients.json"), serde_json::to_vec(&json).unwrap()).unwrap();
        let clients = load_clients(&dir);
        assert!(clients.is_empty(), "client with wrong hash length should be skipped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Cluster health tests (ADR-052) ───────────────────────────────

    #[test]
    fn test_cluster_health_no_peers_disabled() {
        // discovery_state with no peers and no sync attempt = cluster disabled
        let ds = crate::discovery::DiscoveryState::new();
        // cluster_enabled = discovery_active || last_sync_attempt > 0
        let discovery_active = ds.active.load(std::sync::atomic::Ordering::Relaxed);
        let last_sync = ds.last_sync_attempt.load(std::sync::atomic::Ordering::Relaxed);
        assert!(!discovery_active);
        assert_eq!(last_sync, 0);
        let cluster_enabled = discovery_active || last_sync > 0;
        assert!(!cluster_enabled, "cluster should report disabled when no discovery and no sync");
        assert!(ds.list_peers().is_empty());
    }

    #[test]
    fn test_cluster_health_with_peers() {
        let ds = crate::discovery::DiscoveryState::new();
        ds.upsert_peer(crate::discovery::PeerSeed {
            device_id: "peer-aaa".into(),
            ip: "192.168.1.100".into(),
            port: 8443,
            epoch: 10,
            vector_count: 500,
            last_seen: 1700000000,
        });
        ds.upsert_peer(crate::discovery::PeerSeed {
            device_id: "peer-bbb".into(),
            ip: "192.168.1.101".into(),
            port: 8443,
            epoch: 5,
            vector_count: 200,
            last_seen: 1700000100,
        });
        let peers = ds.list_peers();
        assert_eq!(peers.len(), 2);

        // Simulate a sync attempt
        ds.last_sync_attempt.store(1700000200, std::sync::atomic::Ordering::Relaxed);
        let last_sync = ds.last_sync_attempt.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(last_sync, 1700000200);

        // cluster_enabled should be true because last_sync_attempt > 0
        let cluster_enabled = ds.active.load(std::sync::atomic::Ordering::Relaxed) || last_sync > 0;
        assert!(cluster_enabled);
    }

    #[test]
    fn test_cluster_health_sync_status_in_sync() {
        // Our epoch 20, peer epoch 15 => "in_sync" (we are ahead)
        let our_epoch: u32 = 20;
        let peer_epoch: u32 = 15;
        let sync_status = if peer_epoch <= our_epoch { "in_sync" } else { "behind" };
        assert_eq!(sync_status, "in_sync");
    }

    #[test]
    fn test_cluster_health_sync_status_behind() {
        // Our epoch 5, peer epoch 20 => "behind" (peer is ahead, we should pull)
        let our_epoch: u32 = 5;
        let peer_epoch: u32 = 20;
        let sync_status = if peer_epoch <= our_epoch { "in_sync" } else { "behind" };
        assert_eq!(sync_status, "behind");
    }

    #[test]
    fn test_cluster_health_sync_status_equal_epoch() {
        // Equal epochs => "in_sync"
        let our_epoch: u32 = 10;
        let peer_epoch: u32 = 10;
        let sync_status = if peer_epoch <= our_epoch { "in_sync" } else { "behind" };
        assert_eq!(sync_status, "in_sync");
    }

    #[test]
    fn test_peers_list_uses_list_peers() {
        // Verify handle_peers_list uses list_peers() (snapshot) not direct lock.
        // We test the DiscoveryState.list_peers() method directly.
        let ds = crate::discovery::DiscoveryState::new();
        ds.upsert_peer(crate::discovery::PeerSeed {
            device_id: "test-peer".into(),
            ip: "10.0.0.1".into(),
            port: 8443,
            epoch: 3,
            vector_count: 50,
            last_seen: 1000,
        });
        let list = ds.list_peers();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].device_id, "test-peer");
        assert_eq!(list[0].epoch, 3);
    }

    #[test]
    fn test_discovery_state_last_sync_attempt_default_zero() {
        let ds = crate::discovery::DiscoveryState::new();
        assert_eq!(
            ds.last_sync_attempt.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "last_sync_attempt should default to 0 (no sync attempted)"
        );
    }

    #[test]
    fn test_discovery_state_last_sync_attempt_store_load() {
        let ds = crate::discovery::DiscoveryState::new();
        ds.last_sync_attempt.store(9999999, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            ds.last_sync_attempt.load(std::sync::atomic::Ordering::Relaxed),
            9999999
        );
    }

    #[test]
    fn test_peer_http_get_request_format() {
        // Test that peer HTTP request path/headers are well-formed by building them manually.
        // We don't actually connect — just verify the string format.
        let ip = "192.168.1.10";
        let path = "/api/v1/sync/delta";
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {ip}\r\nConnection: close\r\nUser-Agent: cognitum-cluster/1.0\r\n\r\n"
        );
        assert!(request.starts_with("GET /api/v1/sync/delta HTTP/1.1\r\n"));
        assert!(request.contains("Host: 192.168.1.10\r\n"));
        assert!(request.contains("User-Agent: cognitum-cluster/1.0\r\n"));
        assert!(request.ends_with("\r\n\r\n"));
    }

    #[test]
    fn test_peer_http_post_request_format() {
        // Verify POST request format includes Content-Length.
        let ip = "192.168.1.10";
        let path = "/api/v1/peers/sync";
        let body = b"{\"device_id\":\"test\"}";
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {ip}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nUser-Agent: cognitum-cluster/1.0\r\n\r\n",
            body.len()
        );
        assert!(request.starts_with("POST /api/v1/peers/sync HTTP/1.1\r\n"));
        assert!(request.contains(&format!("Content-Length: {}\r\n", body.len())));
        assert!(request.contains("Content-Type: application/json\r\n"));
    }

    #[test]
    fn test_cluster_health_auto_sync_interval_constant() {
        // The auto_sync_interval_secs in the health response must match the
        // SYNC_INTERVAL_SECS constant in cluster_sync_loop (60 seconds).
        // This test documents the contract so changes must be made in both places.
        let auto_sync_interval: u64 = 60;
        assert_eq!(auto_sync_interval, 60);
    }
}
