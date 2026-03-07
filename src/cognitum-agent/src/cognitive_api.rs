//! API endpoints for the cognitive container subsystem.
//!
//! 7 endpoints under `/api/v1/cognitive/`:
//!   GET  /cognitive/status    — epoch, tick count, decision, SCS, chain validity
//!   GET  /cognitive/snapshot  — full ContainerSnapshot
//!   GET  /cognitive/witness   — latest receipt + chain verification
//!   GET  /cognitive/witness/chain — all retained receipts
//!   POST /cognitive/tick      — force immediate tick (requires pairing)
//!   GET  /cognitive/config    — current CognitiveConfig
//!   PUT  /cognitive/config    — update config (requires pairing)
//!
//! 3 import/export endpoints dispatched from api.rs:
//!   POST /store/import          — import .rvf from filesystem path
//!   POST /store/export          — export current store as .rvf
//!   GET  /store/import/formats  — supported formats and dimension info

use crate::cognitive::{self, CognitiveState, CognitiveConfig};
use crate::http::{Request, Response};
use crate::rvf_bridge::SharedStore;

// ── Cognitive dispatch ──────────────────────────────────────────────

/// Dispatch cognitive endpoints. Returns Some(Response) if matched.
pub fn dispatch_cognitive(
    req: &Request,
    path: &str,
    state: &CognitiveState,
    paired: bool,
) -> Option<Response> {
    match (req.method.as_str(), path) {
        ("GET", "/api/v1/cognitive/status") => Some(handle_cognitive_status(state)),
        ("GET", "/api/v1/cognitive/snapshot") => Some(handle_cognitive_snapshot(state)),
        ("GET", "/api/v1/cognitive/witness") => Some(handle_cognitive_witness(state)),
        ("GET", "/api/v1/cognitive/witness/chain") => Some(handle_cognitive_witness_chain(state)),
        ("POST", "/api/v1/cognitive/tick") => Some(handle_cognitive_tick(state, paired)),
        ("GET", "/api/v1/cognitive/config") => Some(handle_cognitive_config_get(state)),
        ("PUT", "/api/v1/cognitive/config") => Some(handle_cognitive_config_put(req, state, paired)),
        _ => None,
    }
}

/// Dispatch import/export endpoints. Returns Some(Response) if matched.
pub fn dispatch_import(
    req: &Request,
    path: &str,
    store: &SharedStore,
    cognitive_state: Option<&CognitiveState>,
    paired: bool,
) -> Option<Response> {
    match (req.method.as_str(), path) {
        ("POST", "/api/v1/store/import") => Some(handle_store_import(req, store, cognitive_state, paired)),
        ("POST", "/api/v1/store/export") => Some(handle_store_export(req, store, paired)),
        ("GET", "/api/v1/store/import/formats") => Some(handle_import_formats(store)),
        _ => None,
    }
}

// ── Cognitive handlers ──────────────────────────────────────────────

fn handle_cognitive_status(state: &CognitiveState) -> Response {
    let epoch = state.current_epoch();
    let chain = state.receipt_chain();
    let verification = state.verify_chain();
    let latest = state.latest_tick();

    let (decision, tick_time_us) = match &latest {
        Some(t) => (t.decision.clone(), t.tick_time_us),
        None => ("none".to_string(), 0),
    };

    // Extract SCS from snapshot if available
    let scs = state.latest_snapshot()
        .map(|s| s.spectral_scs)
        .unwrap_or(0.0);

    Response::json_ok(&serde_json::json!({
        "epoch": epoch,
        "tick_count": chain.len(),
        "decision": decision,
        "spectral_scs": scs,
        "chain_valid": cognitive::format_verification_json(&verification),
        "latest_tick_us": tick_time_us,
    }))
}

fn handle_cognitive_snapshot(state: &CognitiveState) -> Response {
    match state.latest_snapshot() {
        Some(snapshot) => Response::json_ok(&serde_json::json!({
            "epoch": snapshot.epoch,
            "graph_edges": snapshot.graph_edges.len(),
            "spectral_scs": snapshot.spectral_scs,
            "evidence_accumulated": snapshot.evidence_accumulated,
            "config": {
                "instance_id": snapshot.config.instance_id,
                "max_receipts": snapshot.config.max_receipts,
                "slab_size": snapshot.config.memory.slab_size,
            },
        })),
        None => Response::json_ok(&serde_json::json!({
            "epoch": 0,
            "message": "no snapshot yet — run POST /cognitive/tick first",
        })),
    }
}

fn handle_cognitive_witness(state: &CognitiveState) -> Response {
    let chain = state.receipt_chain();
    let verification = state.verify_chain();

    match chain.last() {
        Some(receipt) => {
            Response::json_ok(&serde_json::json!({
                "receipt": {
                    "epoch": receipt.epoch,
                    "receipt_hash": crate::rvf_bridge::hex(&receipt.receipt_hash),
                    "prev_hash": crate::rvf_bridge::hex(&receipt.prev_hash),
                    "input_hash": crate::rvf_bridge::hex(&receipt.input_hash),
                    "mincut_hash": crate::rvf_bridge::hex(&receipt.mincut_hash),
                    "evidence_hash": crate::rvf_bridge::hex(&receipt.evidence_hash),
                    "spectral_scs": receipt.spectral_scs,
                    "decision": format!("{:?}", receipt.decision),
                },
                "verification": cognitive::format_verification_json(&verification),
            }))
        }
        None => Response::json_ok(&serde_json::json!({
            "receipt": null,
            "verification": cognitive::format_verification_json(&verification),
        })),
    }
}

fn handle_cognitive_witness_chain(state: &CognitiveState) -> Response {
    let chain = state.receipt_chain();
    let receipts: Vec<serde_json::Value> = chain.iter().map(|r| {
        serde_json::json!({
            "epoch": r.epoch,
            "receipt_hash": crate::rvf_bridge::hex(&r.receipt_hash),
            "prev_hash": crate::rvf_bridge::hex(&r.prev_hash),
            "spectral_scs": r.spectral_scs,
            "decision": format!("{:?}", r.decision),
        })
    }).collect();

    Response::json_ok(&serde_json::json!({
        "chain_length": receipts.len(),
        "receipts": receipts,
    }))
}

fn handle_cognitive_tick(state: &CognitiveState, paired: bool) -> Response {
    if !paired {
        return Response::error(403, "pairing required");
    }

    match state.run_tick() {
        Ok(result) => Response::json_ok(&serde_json::json!({
            "epoch": result.epoch,
            "partial": result.partial,
            "components_completed": result.components_completed,
            "tick_time_us": result.tick_time_us,
            "receipt_hash": result.receipt_hash,
            "decision": result.decision,
        })),
        Err(e) => Response::error(500, &format!("cognitive tick failed: {e}")),
    }
}

fn handle_cognitive_config_get(state: &CognitiveState) -> Response {
    let cfg = state.get_config();
    Response::json_ok(&serde_json::json!({
        "enabled": cfg.enabled,
        "tick_every_n_cycles": cfg.tick_every_n_cycles,
        "slab_size": cfg.slab_size,
        "max_receipts": cfg.max_receipts,
        "total_ticks": cfg.total_ticks,
    }))
}

fn handle_cognitive_config_put(req: &Request, state: &CognitiveState, paired: bool) -> Response {
    if !paired {
        return Response::error(403, "pairing required");
    }

    let new_config: CognitiveConfig = match serde_json::from_slice(&req.body) {
        Ok(c) => c,
        Err(e) => return Response::error(400, &format!("invalid config: {e}")),
    };

    match state.update_config(new_config) {
        Ok(()) => Response::json_ok(&serde_json::json!({ "ok": true })),
        Err(e) => Response::error(500, &format!("update config: {e}")),
    }
}

// ── Import/Export handlers ──────────────────────────────────────────

fn handle_store_import(
    req: &Request,
    store: &SharedStore,
    cognitive_state: Option<&CognitiveState>,
    paired: bool,
) -> Response {
    if !paired {
        return Response::error(403, "pairing required");
    }

    #[derive(serde::Deserialize)]
    struct ImportReq {
        path: String,
    }

    let import_req: ImportReq = match serde_json::from_slice(&req.body) {
        Ok(r) => r,
        Err(e) => return Response::error(400, &format!("invalid request: {e}")),
    };

    let path = std::path::Path::new(&import_req.path);
    if !path.exists() {
        return Response::error(404, &format!("file not found: {}", import_req.path));
    }

    // Security: canonicalize path and verify it stays within allowed directories.
    // Prevents traversal via "..", symlinks, or path tricks.
    let canonical = match path.canonicalize() {
        Ok(p) => p,
        Err(e) => return Response::error(400, &format!("invalid path: {e}")),
    };
    if !is_path_allowed(&canonical) {
        return Response::error(403, "path outside allowed directories");
    }

    match cognitive::import_rvf_file(store, path, cognitive_state) {
        Ok(result) => Response::json_ok(&serde_json::json!({
            "imported": result.imported,
            "rejected": result.rejected,
            "source_epoch": result.source_epoch,
            "source_dimension": result.source_dimension,
            "new_epoch": result.new_epoch,
        })),
        Err(cognitive::ImportError::DimensionMismatch { expected, got }) => {
            Response::error(409, &format!("dimension mismatch: store has dim={expected}, source has dim={got}"))
        }
        Err(cognitive::ImportError::Io(msg)) => {
            Response::error(500, &format!("import error: {msg}"))
        }
    }
}

fn handle_store_export(
    req: &Request,
    store: &SharedStore,
    paired: bool,
) -> Response {
    if !paired {
        return Response::error(403, "pairing required");
    }

    #[derive(serde::Deserialize)]
    struct ExportReq {
        path: String,
    }

    let export_req: ExportReq = match serde_json::from_slice(&req.body) {
        Ok(r) => r,
        Err(e) => return Response::error(400, &format!("invalid request: {e}")),
    };

    // Security: for export, the file may not exist yet — validate the parent directory.
    let path = std::path::Path::new(&export_req.path);
    {
        let parent = path.parent().unwrap_or(std::path::Path::new("/"));
        let canonical_parent = match parent.canonicalize() {
            Ok(p) => p,
            Err(e) => return Response::error(400, &format!("invalid export directory: {e}")),
        };
        if !is_path_allowed(&canonical_parent) {
            return Response::error(403, "export path outside allowed directories");
        }
    }
    match cognitive::export_rvf_file(store, path) {
        Ok(result) => Response::json_ok(&serde_json::json!({
            "vectors": result.vectors,
            "epoch": result.epoch,
            "dimension": result.dimension,
            "file_size_bytes": result.file_size_bytes,
        })),
        Err(e) => Response::error(500, &format!("export error: {e}")),
    }
}

fn handle_import_formats(store: &SharedStore) -> Response {
    let dim = store.read().dimension();
    let status = store.read().status();

    Response::json_ok(&serde_json::json!({
        "formats": ["rvf"],
        "current_dimension": dim,
        "current_vectors": status.total_vectors,
        "current_epoch": status.epoch,
        "notes": "Import via POST /store/import with {\"path\": \"/path/to/file.rvf\"}. Source dimension must match."
    }))
}

// ── Path validation ─────────────────────────────────────────────────

/// Check if a canonicalized path is within allowed directories for import/export.
/// Allowed: /var/lib/cognitum/, /tmp/, /home/ (for SCP uploads), and the current
/// working directory (for virtual mode development).
fn is_path_allowed(canonical: &std::path::Path) -> bool {
    let allowed_prefixes: &[&str] = &[
        "/var/lib/cognitum",
        "/tmp",
        "/home",
        "/opt/cognitum",
    ];

    let path_str = canonical.to_string_lossy();

    // Check Linux allowed prefixes
    for prefix in allowed_prefixes {
        if path_str.starts_with(prefix) {
            return true;
        }
    }

    // On non-Linux (virtual mode), allow current working directory and temp dirs
    #[cfg(not(target_os = "linux"))]
    {
        if let Ok(cwd) = std::env::current_dir() {
            if let Ok(cwd_canonical) = cwd.canonicalize() {
                if canonical.starts_with(&cwd_canonical) {
                    return true;
                }
            }
        }
        if let Ok(tmp) = std::env::temp_dir().canonicalize() {
            if canonical.starts_with(&tmp) {
                return true;
            }
        }
    }

    false
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_req(method: &str, path: &str, body: Vec<u8>) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            headers: HashMap::new(),
            body,
            peer_addr: None,
            client_cn: None,
        }
    }

    #[test]
    fn test_dispatch_cognitive_routes() {
        let tmp = std::env::temp_dir().join("cognitum-test-api-dispatch");
        let _ = std::fs::create_dir_all(&tmp);
        let cfg = CognitiveConfig::default();
        let state = CognitiveState::new(cfg, "test-device", &tmp).unwrap();

        let req = make_req("GET", "/api/v1/cognitive/status", Vec::new());
        assert!(dispatch_cognitive(&req, &req.path, &state, false).is_some());

        let req = make_req("GET", "/api/v1/cognitive/snapshot", Vec::new());
        assert!(dispatch_cognitive(&req, &req.path, &state, false).is_some());

        let req = make_req("GET", "/api/v1/cognitive/config", Vec::new());
        assert!(dispatch_cognitive(&req, &req.path, &state, false).is_some());

        // Unknown route returns None
        let req = make_req("GET", "/api/v1/cognitive/unknown", Vec::new());
        assert!(dispatch_cognitive(&req, &req.path, &state, false).is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_tick_requires_pairing() {
        let tmp = std::env::temp_dir().join("cognitum-test-tick-auth");
        let _ = std::fs::create_dir_all(&tmp);
        let cfg = CognitiveConfig::default();
        let state = CognitiveState::new(cfg, "test-device", &tmp).unwrap();

        let req = make_req("POST", "/api/v1/cognitive/tick", Vec::new());
        let resp = dispatch_cognitive(&req, &req.path, &state, false).unwrap();
        assert_eq!(resp.status, 403);

        let resp = dispatch_cognitive(&req, &req.path, &state, true).unwrap();
        assert_eq!(resp.status, 200);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_config_put_requires_pairing() {
        let tmp = std::env::temp_dir().join("cognitum-test-config-auth");
        let _ = std::fs::create_dir_all(&tmp);
        let cfg = CognitiveConfig::default();
        let state = CognitiveState::new(cfg, "test-device", &tmp).unwrap();

        let body = serde_json::to_vec(&CognitiveConfig::default()).unwrap();
        let req = make_req("PUT", "/api/v1/cognitive/config", body);
        let resp = dispatch_cognitive(&req, &req.path, &state, false).unwrap();
        assert_eq!(resp.status, 403);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── Path validation tests ───────────────────────────────────────

    #[test]
    fn test_path_allowed_var_lib() {
        let p = std::path::Path::new("/var/lib/cognitum/incoming/data.rvf");
        assert!(is_path_allowed(p));
    }

    #[test]
    fn test_path_allowed_tmp() {
        let p = std::path::Path::new("/tmp/test.rvf");
        assert!(is_path_allowed(p));
    }

    #[test]
    fn test_path_allowed_home() {
        let p = std::path::Path::new("/home/genesis/uploads/data.rvf");
        assert!(is_path_allowed(p));
    }

    #[test]
    fn test_path_blocked_etc() {
        let p = std::path::Path::new("/etc/shadow");
        assert!(!is_path_allowed(p));
    }

    #[test]
    fn test_path_blocked_root() {
        let p = std::path::Path::new("/root/.ssh/authorized_keys");
        assert!(!is_path_allowed(p));
    }

    #[test]
    fn test_path_blocked_sys() {
        let p = std::path::Path::new("/sys/class/thermal/thermal_zone0/temp");
        assert!(!is_path_allowed(p));
    }
}
